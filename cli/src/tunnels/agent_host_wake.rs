/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/

//! Restarts a retired agent host backend when the Automation scheduler has
//! scheduled work due.
//!
//! The backend runs with `--enable-remote-auto-shutdown` and exits once it
//! has had no clients and no running turns for a while, which also stops its
//! in-process Automation scheduler. Before it retires, the scheduler publishes
//! the earliest time it has work to a credential-free text file next to its
//! `agent-host-storage.json`
//! (`<server-data-dir>/data/User/globalStorage/agent-host-next-wake`). While
//! the backend isn't running, the supervisor reads that file and, shortly
//! before the deadline, starts the backend through the normal
//! [`AgentHostManager::ensure_server`] path, which uses the same
//! version-matched release as a client connection would. The scheduler then
//! claims and runs the work and the backend retires again on its own; this
//! module never runs Automations itself and never keeps a backend alive.
//!
//! Provisional file contract: one line, `<epochMillis> <ISO-8601>`. Only the
//! first token is read. The file is absent when there is no scheduled work.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::log;
use crate::tunnels::agent_host::AgentHostManager;
use crate::tunnels::idle_timeout::IdleSleeper;

/// Name of the next-wake file published by the agent host's scheduler.
pub const NEXT_WAKE_FILE_NAME: &str = "agent-host-next-wake";

/// How long before the deadline the backend is started, so it has time to
/// start and restore its scheduler before the work is due.
pub const WAKE_LEAD: Duration = Duration::from_secs(30);

/// Longest wait between reads of the file, which bounds how long a replaced
/// or cleared deadline goes unnoticed.
pub const POLL_INTERVAL: Duration = Duration::from_secs(60);

/// Returns the next-wake file for a backend whose server data directory is
/// `server_data_dir`, matching the backend's
/// `<user-data-dir>/User/globalStorage` with the default
/// `<server-data-dir>/data` user data directory.
pub fn next_wake_file(server_data_dir: &Path) -> PathBuf {
	server_data_dir
		.join("data")
		.join("User")
		.join("globalStorage")
		.join(NEXT_WAKE_FILE_NAME)
}

/// Parses the file contents into the deadline in epoch milliseconds.
pub fn parse_next_wake(contents: &str) -> Option<u64> {
	contents.split_whitespace().next()?.parse().ok()
}

/// What the waiter should do next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WakeDecision {
	/// Read the file again after this long.
	Wait(Duration),
	/// Start the backend for the deadline, in epoch milliseconds.
	Wake(u64),
}

/// State that survives between reads of the file.
#[derive(Debug, Default)]
pub struct WakeState {
	/// The deadline the backend was last started for, so an overdue deadline
	/// that the backend didn't replace starts it only once.
	woken_for: Option<u64>,
	/// The last invalid contents, so they are reported only once.
	invalid: Option<String>,
}

impl WakeState {
	/// Records that the backend was started for `deadline` at `now_ms`. Only a
	/// start at or after the deadline suppresses it: after an early start,
	/// the backend may still stop before the deadline without replacing it.
	pub fn mark_woken(&mut self, deadline: u64, now_ms: u64) {
		if now_ms >= deadline {
			self.woken_for = Some(deadline);
		}
	}
}

/// Decides the next step from the file contents (`None` when the file is
/// missing), whether the backend is running, and the current time.
/// Never returns a zero wait, so the waiter can't busy-loop.
pub fn decide(
	state: &mut WakeState,
	contents: Option<&str>,
	server_running: bool,
	now_ms: u64,
	log: Option<&log::Logger>,
) -> WakeDecision {
	if server_running {
		// The running backend's own scheduler owns its work.
		return WakeDecision::Wait(POLL_INTERVAL);
	}
	let Some(contents) = contents else {
		state.woken_for = None;
		return WakeDecision::Wait(POLL_INTERVAL);
	};
	let Some(deadline) = parse_next_wake(contents) else {
		if state.invalid.as_deref() != Some(contents) {
			state.invalid = Some(contents.to_string());
			if let Some(log) = log {
				warning!(
					log,
					"Ignoring invalid agent host next-wake contents: {:?}",
					contents
				);
			}
		}
		return WakeDecision::Wait(POLL_INTERVAL);
	};
	state.invalid = None;
	if state.woken_for == Some(deadline) {
		return WakeDecision::Wait(POLL_INTERVAL);
	}
	let wake_at = deadline.saturating_sub(WAKE_LEAD.as_millis() as u64);
	if wake_at <= now_ms {
		return WakeDecision::Wake(deadline);
	}
	WakeDecision::Wait(Duration::from_millis(wake_at - now_ms).min(POLL_INTERVAL))
}

fn now_ms() -> u64 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.map(|d| d.as_millis() as u64)
		.unwrap_or(0)
}

/// Waits for scheduled work published to `file` and starts the backend for
/// it while it isn't running. Never returns.
pub async fn run_wake_loop(
	log: log::Logger,
	manager: Arc<AgentHostManager>,
	file: PathBuf,
	sleeper: &dyn IdleSleeper,
) {
	info!(log, "Agent host scheduled wake watching {}", file.display());
	let mut state = WakeState::default();
	loop {
		let contents = tokio::fs::read_to_string(&file).await.ok();
		let running = manager.is_server_running().await;
		let now = now_ms();
		match decide(&mut state, contents.as_deref(), running, now, Some(&log)) {
			WakeDecision::Wait(duration) => sleeper.sleep(duration).await,
			WakeDecision::Wake(deadline) => {
				info!(
					log,
					"Starting retired agent host for scheduled work due at {} (epoch ms)", deadline
				);
				match manager.ensure_server().await {
					Ok(_) => {
						state.mark_woken(deadline, now);
						info!(
							log,
							"Agent host started for scheduled work due at {} (epoch ms)", deadline
						);
					}
					Err(e) => warning!(log, "Failed to start agent host for scheduled work: {}", e),
				}
				sleeper.sleep(POLL_INTERVAL).await;
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const MINUTE: u64 = 60_000;

	#[test]
	fn reads_the_first_token_as_epoch_millis() {
		assert_eq!(
			parse_next_wake("1767229200000 2026-01-01T01:00:00.000Z\n"),
			Some(1_767_229_200_000)
		);
		assert_eq!(parse_next_wake("2026-01-01T01:00:00.000Z"), None);
		assert_eq!(parse_next_wake(""), None);
	}

	#[test]
	fn resolves_the_file_next_to_agent_host_storage() {
		let path = next_wake_file(Path::new("server-data"));
		assert_eq!(
			path,
			Path::new("server-data")
				.join("data")
				.join("User")
				.join("globalStorage")
				.join("agent-host-next-wake")
		);
	}

	#[test]
	fn waits_without_work_or_while_the_backend_runs() {
		let mut state = WakeState::default();
		assert_eq!(
			decide(&mut state, None, false, 0, None),
			WakeDecision::Wait(POLL_INTERVAL)
		);
		assert_eq!(
			decide(&mut state, Some("0 x"), true, MINUTE, None),
			WakeDecision::Wait(POLL_INTERVAL)
		);
	}

	#[test]
	fn waits_until_shortly_before_the_deadline_then_wakes_once() {
		let mut state = WakeState::default();
		let deadline = 10 * MINUTE;
		let contents = format!("{deadline} x");
		assert_eq!(
			decide(&mut state, Some(&contents), false, deadline - 40_000, None),
			WakeDecision::Wait(Duration::from_secs(10))
		);
		assert_eq!(
			decide(&mut state, Some(&contents), false, 0, None),
			WakeDecision::Wait(POLL_INTERVAL)
		);
		assert_eq!(
			decide(&mut state, Some(&contents), false, deadline - 30_000, None),
			WakeDecision::Wake(deadline)
		);
		state.mark_woken(deadline, deadline);
		assert_eq!(
			decide(&mut state, Some(&contents), false, deadline + MINUTE, None),
			WakeDecision::Wait(POLL_INTERVAL)
		);
	}

	#[test]
	fn an_overdue_deadline_wakes_once_and_a_replacement_wakes_again() {
		let mut state = WakeState::default();
		let overdue = format!("{} x", MINUTE);
		assert_eq!(
			decide(&mut state, Some(&overdue), false, 100 * MINUTE, None),
			WakeDecision::Wake(MINUTE)
		);
		state.mark_woken(MINUTE, 100 * MINUTE);
		assert_eq!(
			decide(&mut state, Some(&overdue), false, 101 * MINUTE, None),
			WakeDecision::Wait(POLL_INTERVAL)
		);
		let replacement = format!("{} x", 200 * MINUTE);
		assert_eq!(
			decide(
				&mut state,
				Some(&replacement),
				false,
				199 * MINUTE + 30_000,
				None
			),
			WakeDecision::Wake(200 * MINUTE)
		);
	}

	#[test]
	fn an_early_wake_is_retried_once_overdue_if_the_backend_stopped_without_replacing_it() {
		let mut state = WakeState::default();
		let deadline = 10 * MINUTE;
		let contents = format!("{deadline} x");
		let early = deadline - 30_000;
		assert_eq!(
			decide(&mut state, Some(&contents), false, early, None),
			WakeDecision::Wake(deadline)
		);
		state.mark_woken(deadline, early);
		let overdue = deadline + MINUTE;
		assert_eq!(
			decide(&mut state, Some(&contents), false, overdue, None),
			WakeDecision::Wake(deadline)
		);
		state.mark_woken(deadline, overdue);
		assert_eq!(
			decide(&mut state, Some(&contents), false, overdue + MINUTE, None),
			WakeDecision::Wait(POLL_INTERVAL)
		);
		// Clearing the file forgets the suppressed deadline.
		decide(&mut state, None, false, overdue + MINUTE, None);
		assert_eq!(
			decide(
				&mut state,
				Some(&contents),
				false,
				overdue + 2 * MINUTE,
				None
			),
			WakeDecision::Wake(deadline)
		);
	}

	#[test]
	fn a_failed_start_is_retried_after_a_wait() {
		let mut state = WakeState::default();
		let contents = format!("{} x", MINUTE);
		assert_eq!(
			decide(&mut state, Some(&contents), false, MINUTE, None),
			WakeDecision::Wake(MINUTE)
		);
		// The loop waits POLL_INTERVAL before asking again; without mark_woken it retries.
		assert_eq!(
			decide(&mut state, Some(&contents), false, 2 * MINUTE, None),
			WakeDecision::Wake(MINUTE)
		);
	}

	#[test]
	fn invalid_contents_are_ignored() {
		let mut state = WakeState::default();
		assert_eq!(
			decide(&mut state, Some("soon"), false, 0, None),
			WakeDecision::Wait(POLL_INTERVAL)
		);
		assert_eq!(state.invalid.as_deref(), Some("soon"));
	}
}
