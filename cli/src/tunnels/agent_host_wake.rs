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
//!
//! Supervisors started with `--new-instance` can share a server data
//! directory; a sibling `agent-host-next-wake.lock` lets only one of them
//! wake the backend, and it doesn't while any of their backends runs, which
//! each marks with a locked `agent-host-backend-*.lock` there. A supervisor
//! with `--idle-timeout` stays up past its timeout only while the file holds
//! a deadline it hasn't yet woken the backend for.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::watch;

use crate::log;
use crate::tunnels::agent_host::AgentHostManager;
use crate::tunnels::idle_timeout::IdleSleeper;
use crate::util::file_lock::{FileLock, Lock};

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

	/// Whether the file holds a valid deadline the backend hasn't yet been
	/// started for at or after it. An idle-timeout supervisor stays up only
	/// while this is true, so a missing, invalid or already-served overdue
	/// deadline never keeps it alive.
	pub fn has_pending_work(&self, contents: Option<&str>) -> bool {
		contents
			.and_then(parse_next_wake)
			.is_some_and(|deadline| self.woken_for != Some(deadline))
	}
}

/// Claims the right to wake the backend for `file`. Supervisors started with
/// `--new-instance` can share a server data directory, and so a next-wake
/// file; only the holder of this lock starts the backend for it, so a
/// deadline never gets more than one waker. Returns `None` if another
/// supervisor holds it or it can't be opened.
pub fn try_acquire_observer(file: &Path) -> Option<FileLock> {
	let parent = file.parent()?;
	std::fs::create_dir_all(parent).ok()?;
	let lock = std::fs::OpenOptions::new()
		.read(true)
		.write(true)
		.create(true)
		.truncate(false)
		.open(parent.join(format!("{NEXT_WAKE_FILE_NAME}.lock")))
		.ok()?;
	match FileLock::acquire(lock).ok()? {
		Lock::Acquired(lock) => Some(lock),
		Lock::AlreadyLocked(_) => None,
	}
}

/// Prefix of the markers that backends hold next to the next-wake file.
const BACKEND_MARKER_PREFIX: &str = "agent-host-backend-";

/// Held by a supervisor while its backend runs, so supervisors that share
/// the server data directory can see it; see [`any_backend_running`].
/// Removes its marker when dropped.
pub struct BackendMarker {
	lock: Option<FileLock>,
	path: PathBuf,
}

impl Drop for BackendMarker {
	fn drop(&mut self) {
		drop(self.lock.take());
		let _ = std::fs::remove_file(&self.path);
	}
}

/// Marks a backend as running in `dir`, the directory of the next-wake file.
/// The marker is an exclusively locked file, so the operating system releases
/// it if the supervisor dies without removing it.
pub fn mark_backend_running(dir: &Path) -> Option<BackendMarker> {
	static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
	std::fs::create_dir_all(dir).ok()?;
	let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
	let path = dir.join(format!(
		"{BACKEND_MARKER_PREFIX}{}-{id}.lock",
		std::process::id()
	));
	// The name is unique to this call, so the only other holder can be a
	// sibling's `any_backend_running` briefly checking the new file.
	for _ in 0..5 {
		let file = std::fs::OpenOptions::new()
			.read(true)
			.write(true)
			.create(true)
			.truncate(false)
			.open(&path)
			.ok()?;
		match FileLock::acquire(file).ok()? {
			Lock::Acquired(lock) => {
				return Some(BackendMarker {
					lock: Some(lock),
					path,
				})
			}
			Lock::AlreadyLocked(_) => std::thread::sleep(Duration::from_millis(10)),
		}
	}
	None
}

/// Whether any supervisor's backend, including this supervisor's, is running
/// in `dir`. Supervisors started with `--new-instance` can share a server
/// data directory, and the backend that holds the wake lock must not start a
/// second scheduler on the same storage while a sibling's backend runs.
/// Markers left by a supervisor that died are unlocked and so don't count;
/// they are left for their owner's process id to reuse rather than deleted
/// here, which could race with a supervisor that is just taking its lock.
pub fn any_backend_running(dir: &Path) -> bool {
	let Ok(entries) = std::fs::read_dir(dir) else {
		return false;
	};
	entries.flatten().any(|entry| {
		let name = entry.file_name();
		let name = name.to_string_lossy();
		if !name.starts_with(BACKEND_MARKER_PREFIX) || !name.ends_with(".lock") {
			return false;
		}
		let Ok(file) = std::fs::OpenOptions::new()
			.read(true)
			.write(true)
			.open(entry.path())
		else {
			return false;
		};
		matches!(FileLock::acquire(file), Ok(Lock::AlreadyLocked(_)))
	})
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
///
/// When `pending` is set, it is updated after every read with
/// [`WakeState::has_pending_work`], so an idle-timeout supervisor can stay up
/// for the deadline. A supervisor that can't claim the file (see
/// [`try_acquire_observer`]) neither wakes the backend nor reports pending
/// work, and retries the claim every [`POLL_INTERVAL`].
pub async fn run_wake_loop(
	log: log::Logger,
	manager: Arc<AgentHostManager>,
	file: PathBuf,
	pending: Option<watch::Sender<bool>>,
	sleeper: &dyn IdleSleeper,
) {
	let mut observer = None;
	let mut reported_unclaimed = false;
	let mut state = WakeState::default();
	loop {
		if observer.is_none() {
			observer = try_acquire_observer(&file);
			if observer.is_none() {
				if !reported_unclaimed {
					reported_unclaimed = true;
					info!(
						log,
						"Agent host scheduled wake for {} is handled by another supervisor",
						file.display()
					);
				}
				if let Some(pending) = &pending {
					pending.send_replace(false);
				}
				sleeper.sleep(POLL_INTERVAL).await;
				continue;
			}
			info!(log, "Agent host scheduled wake watching {}", file.display());
		}
		let contents = tokio::fs::read_to_string(&file).await.ok();
		if let Some(pending) = &pending {
			let held = state.has_pending_work(contents.as_deref());
			if pending.send_replace(held) != held {
				info!(
					log,
					"Agent host scheduled wake {} an idle timeout",
					if held { "holds" } else { "no longer holds" }
				);
			}
		}
		let running =
			manager.is_server_running().await || file.parent().is_some_and(any_backend_running);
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

	#[test]
	fn only_work_not_yet_woken_for_is_pending() {
		let mut state = WakeState::default();
		let contents = format!("{} x", 10 * MINUTE);
		assert!(!state.has_pending_work(None));
		assert!(!state.has_pending_work(Some("soon")));
		assert!(state.has_pending_work(Some(&contents)));
		state.mark_woken(10 * MINUTE, 11 * MINUTE);
		assert!(!state.has_pending_work(Some(&contents)));
	}

	#[test]
	fn only_one_supervisor_observes_a_wake_file() {
		let dir = tempfile::tempdir().unwrap();
		let file = next_wake_file(dir.path());
		let first = try_acquire_observer(&file);
		assert!(first.is_some());
		assert!(try_acquire_observer(&file).is_none());
		drop(first);
		assert!(try_acquire_observer(&file).is_some());
	}

	#[test]
	fn a_sibling_supervisors_backend_is_seen_while_it_runs() {
		let dir = tempfile::tempdir().unwrap();
		assert!(!any_backend_running(dir.path()));
		let first = mark_backend_running(dir.path()).unwrap();
		let second = mark_backend_running(dir.path()).unwrap();
		assert!(any_backend_running(dir.path()));
		drop(first);
		assert!(any_backend_running(dir.path()));
		drop(second);
		assert!(!any_backend_running(dir.path()));
		assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
	}
}
