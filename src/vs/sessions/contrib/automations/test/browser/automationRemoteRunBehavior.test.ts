/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/

import assert from 'assert';
import { Emitter, Event } from '../../../../../base/common/event.js';
import { upcastPartial } from '../../../../../base/test/common/mock.js';
import { ensureNoDisposablesAreLeakedInTestSuite } from '../../../../../base/test/common/utils.js';
import { AgentHostServerType } from '../../../../../platform/agentHost/common/agentHostEndpointRegistry.js';
import { IRemoteAgentHostEntry, IRemoteAgentHostService, RemoteAgentHostEntryType } from '../../../../../platform/agentHost/common/remoteAgentHostService.js';
import { IRemoteAgentHostLocationPreferenceService, RemoteAgentHostLocationPreference } from '../../../../../platform/agentHost/common/remoteAgentHostLocationPreference.js';
import { ISSHAgentHostConnection, ISSHRemoteAgentHostService } from '../../../../../platform/agentHost/common/sshRemoteAgentHost.js';
import { ITunnelAgentHostService } from '../../../../../platform/agentHost/common/tunnelAgentHost.js';
import { ICommandService } from '../../../../../platform/commands/common/commands.js';
import { TestInstantiationService } from '../../../../../platform/instantiation/test/common/instantiationServiceMock.js';
import { ILogService, NullLogService } from '../../../../../platform/log/common/log.js';
import { INotificationService } from '../../../../../platform/notification/common/notification.js';
import { ISessionsProvidersService } from '../../../../../workbench/contrib/sessions/browser/sessionsProvidersService.js';
import { ISessionsProvider } from '../../../../../workbench/contrib/sessions/common/sessionsProvider.js';
import { AutomationRemoteRunBehavior, IRemoteRunBehaviorState, remoteRunRequiresOpenEditor } from '../../browser/automationRemoteRunBehavior.js';

suite('Automation remote run behavior', () => {
	const disposables = ensureNoDisposablesAreLeakedInTestSuite();

	test('requires VS Code to be open only when the live connection is known to use the editor host and Background is not saved', () => {
		const cases: readonly (IRemoteRunBehaviorState | undefined)[] = [
			{ kind: 'ssh', preference: 'editor', serverType: 'editor' },
			{ kind: 'ssh', preference: undefined, serverType: 'editor' },
			{ kind: 'tunnel', preference: 'editor', serverType: 'editor' },
			{ kind: 'ssh', preference: 'dedicated', serverType: 'standalone' },
			{ kind: 'ssh', preference: 'editor', serverType: 'standalone' },
			{ kind: 'ssh', preference: 'editor', serverType: undefined },
			{ kind: 'tunnel', preference: 'editor', serverType: 'unknown' },
			{ kind: 'tunnel', preference: undefined, serverType: undefined },
			// Background is saved, yet an editor-delegated tunnel (or a connection not yet reconnected) still uses the editor host.
			{ kind: 'tunnel', preference: 'dedicated', serverType: 'editor' },
			undefined,
		];
		assert.deepStrictEqual(cases.map(remoteRunRequiresOpenEditor), [true, true, true, false, false, false, false, false, false, false]);
	});

	function create(options: { readonly entryType?: RemoteAgentHostEntryType; readonly providerId?: string; readonly remoteLocationPreferenceKey?: string; readonly executeCommand?: ICommandService['executeCommand'] } = {}) {
		const address = 'localhost:4321';
		const preferences = new Map<string, RemoteAgentHostLocationPreference>();
		const preferenceChanged = disposables.add(new Emitter<string>());
		const sshConnectionsChanged = disposables.add(new Emitter<void>());
		let sshServerType: AgentHostServerType | undefined;
		let tunnelServerType: AgentHostServerType | 'unknown' | undefined;
		const commands: string[] = [];
		const errors: unknown[] = [];
		const logged: unknown[][] = [];
		const providerId = options.providerId ?? 'agenthost-remote';
		const instantiationService = disposables.add(new TestInstantiationService());
		instantiationService.stub(ISessionsProvidersService, upcastPartial<ISessionsProvidersService>({
			onDidChangeProviders: Event.None,
			getProvider: <T extends ISessionsProvider>(id: string) => (id === providerId ? { id, remoteAddress: address, remoteLocationPreferenceKey: options.remoteLocationPreferenceKey } : undefined) as T | undefined,
		}));
		instantiationService.stub(IRemoteAgentHostService, upcastPartial<IRemoteAgentHostService>({
			onDidChangeConnections: Event.None,
			getEntryByAddress: requested => requested === address && options.entryType ? upcastPartial<IRemoteAgentHostEntry>({ connection: upcastPartial<IRemoteAgentHostEntry['connection']>({ type: options.entryType }) }) : undefined,
		}));
		instantiationService.stub(ISSHRemoteAgentHostService, upcastPartial<ISSHRemoteAgentHostService>({
			onDidChangeConnections: sshConnectionsChanged.event,
			get connections() { return sshServerType ? [upcastPartial<ISSHAgentHostConnection>({ localAddress: address, serverType: sshServerType })] : []; },
		}));
		instantiationService.stub(ITunnelAgentHostService, upcastPartial<ITunnelAgentHostService>({
			onDidChangeTunnels: Event.None,
			getSelectedServerType: requested => requested === address ? tunnelServerType : undefined,
		}));
		instantiationService.stub(IRemoteAgentHostLocationPreferenceService, upcastPartial<IRemoteAgentHostLocationPreferenceService>({
			onDidChangePreference: preferenceChanged.event,
			getPreference: key => preferences.get(key),
		}));
		instantiationService.stub(ICommandService, upcastPartial<ICommandService>({
			executeCommand: options.executeCommand ?? (async <T>(id: string) => { commands.push(id); return undefined as T; }),
		}));
		instantiationService.stub(INotificationService, upcastPartial<INotificationService>({ error: error => { errors.push(error); } }));
		instantiationService.stub(ILogService, new class extends NullLogService { override error(...args: unknown[]) { logged.push(args); } });
		const behavior = disposables.add(instantiationService.createInstance(AutomationRemoteRunBehavior));
		let changes = 0;
		disposables.add(behavior.onDidChange(() => changes++));
		return {
			behavior, providerId, commands, errors, logged,
			get changes() { return changes; },
			setPreference: (key: string, preference: RemoteAgentHostLocationPreference) => { preferences.set(key, preference); preferenceChanged.fire(key); },
			setSshServerType: (type: AgentHostServerType | undefined) => { sshServerType = type; sshConnectionsChanged.fire(); },
			setTunnelServerType: (type: AgentHostServerType | 'unknown' | undefined) => { tunnelServerType = type; },
		};
	}

	test('follows the saved SSH preference and the live SSH connection', () => {
		const remote = create({ entryType: RemoteAgentHostEntryType.SSH, remoteLocationPreferenceKey: 'ssh:box' });
		const actual: boolean[] = [remote.behavior.requiresOpenEditor(remote.providerId)];
		remote.setSshServerType('editor');
		actual.push(remote.behavior.requiresOpenEditor(remote.providerId));
		remote.setPreference('ssh:box', 'dedicated');
		actual.push(remote.behavior.requiresOpenEditor(remote.providerId));
		remote.setSshServerType('standalone');
		actual.push(remote.behavior.requiresOpenEditor(remote.providerId));
		remote.setPreference('ssh:box', 'editor');
		remote.setSshServerType('editor');
		actual.push(remote.behavior.requiresOpenEditor(remote.providerId));
		assert.deepStrictEqual({ actual, changes: remote.changes }, { actual: [false, true, false, false, true], changes: 5 });
	});

	test('reads a tunnel preference by its address when the provider has no separate key', () => {
		const remote = create({ entryType: RemoteAgentHostEntryType.Tunnel });
		remote.setTunnelServerType('editor');
		const actual = [remote.behavior.requiresOpenEditor(remote.providerId)];
		remote.setPreference('localhost:4321', 'dedicated');
		actual.push(remote.behavior.requiresOpenEditor(remote.providerId));
		assert.deepStrictEqual(actual, [true, false]);
	});

	test('does not claim an app-open requirement for other targets', () => {
		const wsl = create({ entryType: RemoteAgentHostEntryType.WSL });
		const cloudSandbox = create({ entryType: RemoteAgentHostEntryType.CloudSandbox });
		const notAgentHost = create({ entryType: RemoteAgentHostEntryType.SSH, providerId: 'default-copilot' });
		for (const remote of [wsl, cloudSandbox, notAgentHost]) {
			remote.setSshServerType('editor');
			remote.setTunnelServerType('editor');
		}
		assert.deepStrictEqual([
			wsl.behavior.requiresOpenEditor(wsl.providerId),
			cloudSandbox.behavior.requiresOpenEditor(cloudSandbox.providerId),
			notAgentHost.behavior.requiresOpenEditor(notAgentHost.providerId),
			wsl.behavior.requiresOpenEditor(undefined),
		], [false, false, false, false]);
	});

	test('Manage Remotes opens Remote Environments and reports a failure', async () => {
		const opened = create();
		const failure = new Error('Remote agent hosts are disabled.');
		const failed = create({ executeCommand: () => Promise.reject(failure) });
		const openedResult = await opened.behavior.openManageRemotes();
		const failedResult = await failed.behavior.openManageRemotes();
		assert.deepStrictEqual({ openedResult, failedResult, commands: opened.commands, errors: failed.errors, logged: failed.logged }, {
			openedResult: true,
			failedResult: false,
			commands: ['sessions.openRemotes'],
			errors: [failure],
			logged: [['[Automations] Failed to open Remote Environments.', failure]],
		});
	});
});
