/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/

import { Event } from '../../../../base/common/event.js';
import { Disposable } from '../../../../base/common/lifecycle.js';
import { AgentHostServerType } from '../../../../platform/agentHost/common/agentHostEndpointRegistry.js';
import { IRemoteAgentHostService, RemoteAgentHostEntryType } from '../../../../platform/agentHost/common/remoteAgentHostService.js';
import { IRemoteAgentHostLocationPreferenceService, RemoteAgentHostLocationPreference } from '../../../../platform/agentHost/common/remoteAgentHostLocationPreference.js';
import { ISSHRemoteAgentHostService } from '../../../../platform/agentHost/common/sshRemoteAgentHost.js';
import { ITunnelAgentHostService } from '../../../../platform/agentHost/common/tunnelAgentHost.js';
import { ICommandService } from '../../../../platform/commands/common/commands.js';
import { ILogService } from '../../../../platform/log/common/log.js';
import { INotificationService } from '../../../../platform/notification/common/notification.js';
import { isAgentHostProvider } from '../../../../workbench/contrib/sessions/common/agentHostSessionsProvider.js';
import { OPEN_REMOTES_EDITOR_COMMAND_ID } from '../../../../workbench/contrib/sessions/common/sessionCommands.js';
import { ISessionsProvidersService } from '../../../../workbench/contrib/sessions/browser/sessionsProvidersService.js';

/** What the dialog knows about the remote run behavior of a selected provider. */
export interface IRemoteRunBehaviorState {
	/** Only SSH hosts and Dev Tunnels have a run-behavior preference. */
	readonly kind: 'ssh' | 'tunnel';
	/** The saved preference, or `undefined` when none is saved. */
	readonly preference: RemoteAgentHostLocationPreference | undefined;
	/** The agent host that the live connection actually uses, when known. */
	readonly serverType: AgentHostServerType | 'unknown' | undefined;
}

/**
 * Whether an automation created on this remote needs VS Code to stay open there, and the user can change that through the run-behavior preference.
 * The live connection must be known to use the editor's agent host. When Background is saved but the connection still uses the editor
 * (an editor-delegated tunnel, or a connection not yet reconnected), changing the preference cannot help, so this returns `false`.
 */
export function remoteRunRequiresOpenEditor(state: IRemoteRunBehaviorState | undefined): boolean {
	return state?.serverType === 'editor' && state.preference !== 'dedicated';
}

/** The remote run behavior that the automation dialog presents for the selected provider. */
export interface IAutomationRemoteRunBehavior {
	readonly onDidChange: Event<void>;
	requiresOpenEditor(providerId: string | undefined): boolean;
	/** Opens Remote Environments; resolves whether it opened. */
	openManageRemotes(): Promise<boolean>;
}

export class AutomationRemoteRunBehavior extends Disposable implements IAutomationRemoteRunBehavior {

	readonly onDidChange: Event<void>;

	constructor(
		@ISessionsProvidersService private readonly sessionsProvidersService: ISessionsProvidersService,
		@IRemoteAgentHostService private readonly remoteAgentHostService: IRemoteAgentHostService,
		@ISSHRemoteAgentHostService private readonly sshRemoteAgentHostService: ISSHRemoteAgentHostService,
		@ITunnelAgentHostService private readonly tunnelAgentHostService: ITunnelAgentHostService,
		@IRemoteAgentHostLocationPreferenceService private readonly locationPreferenceService: IRemoteAgentHostLocationPreferenceService,
		@ICommandService private readonly commandService: ICommandService,
		@INotificationService private readonly notificationService: INotificationService,
		@ILogService private readonly logService: ILogService,
	) {
		super();
		this.onDidChange = Event.any<unknown>(
			locationPreferenceService.onDidChangePreference,
			remoteAgentHostService.onDidChangeConnections,
			sshRemoteAgentHostService.onDidChangeConnections,
			tunnelAgentHostService.onDidChangeTunnels,
			sessionsProvidersService.onDidChangeProviders,
		) as Event<void>;
	}

	requiresOpenEditor(providerId: string | undefined): boolean {
		return remoteRunRequiresOpenEditor(this.getState(providerId));
	}

	async openManageRemotes(): Promise<boolean> {
		try {
			await this.commandService.executeCommand(OPEN_REMOTES_EDITOR_COMMAND_ID);
			return true;
		} catch (error) {
			this.logService.error('[Automations] Failed to open Remote Environments.', error);
			this.notificationService.error(error);
			return false;
		}
	}

	private getState(providerId: string | undefined): IRemoteRunBehaviorState | undefined {
		const provider = providerId ? this.sessionsProvidersService.getProvider(providerId) : undefined;
		const address = provider && isAgentHostProvider(provider) ? provider.remoteAddress : undefined;
		if (!provider || !isAgentHostProvider(provider) || !address) {
			return undefined;
		}
		const preference = this.locationPreferenceService.getPreference(provider.remoteLocationPreferenceKey ?? address);
		switch (this.remoteAgentHostService.getEntryByAddress(address)?.connection.type) {
			case RemoteAgentHostEntryType.SSH:
				// The configured entry records only the most recent server type; the live connection says which host is in use now.
				return { kind: 'ssh', preference, serverType: this.sshRemoteAgentHostService.connections.find(connection => connection.localAddress === address)?.serverType };
			case RemoteAgentHostEntryType.Tunnel:
				return { kind: 'tunnel', preference, serverType: this.tunnelAgentHostService.getSelectedServerType(address) };
			default:
				return undefined;
		}
	}
}
