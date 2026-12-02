/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/

import assert from 'assert';
import { timeout } from '../../../../base/common/async.js';
import { URI } from '../../../../base/common/uri.js';
import { ensureNoDisposablesAreLeakedInTestSuite } from '../../../../base/test/common/utils.js';
import { runWithFakedTimers } from '../../../../base/test/common/timeTravelScheduler.js';
import { NullLogService } from '../../../log/common/log.js';
import { AgentHostNextWakeFile } from '../../node/agentHostNextWake.js';
import type { IAgentHostStorageWriter } from '../../node/agentHostStorageService.js';

class RecordingLogService extends NullLogService {
	readonly errors: string[] = [];
	override error(message: string | Error): void {
		this.errors.push(String(message));
	}
}

suite('AgentHostNextWakeFile', () => {

	const disposables = ensureNoDisposablesAreLeakedInTestSuite();
	const resource = URI.file('/data/User/globalStorage/agent-host-next-wake');
	let operations: string[];
	let failures: number;
	let writer: IAgentHostStorageWriter;

	setup(() => {
		operations = [];
		failures = 0;
		const normalize = (path: string) => path.replace(/\\/g, '/').replace(/\.[0-9a-f-]{36}\.tmp$/, '.tmp');
		writer = {
			mkdir: async path => { operations.push(`mkdir ${normalize(path)}`); },
			writeFile: async (path, contents) => {
				if (failures > 0) {
					failures--;
					operations.push(`fail ${normalize(path)}`);
					throw new Error('disk full');
				}
				operations.push(`write ${normalize(path)} ${JSON.stringify(contents)}`);
			},
			rename: async (from, to) => { operations.push(`rename ${normalize(from)} -> ${normalize(to)}`); },
			rm: async path => { operations.push(`rm ${normalize(path)}`); },
		};
	});

	test('atomically replaces the file only when the wake changes, and removes it when cleared', async () => {
		const file = disposables.add(new AgentHostNextWakeFile(resource, new NullLogService(), writer));
		const wake = Date.UTC(2026, 0, 1, 1);
		file.publish(wake);
		await file.whenIdle();
		file.publish(wake);
		await file.whenIdle();
		file.publish(undefined);
		await file.whenIdle();
		const path = resource.fsPath.replace(/\\/g, '/');
		assert.deepStrictEqual(operations, [
			`mkdir ${path.slice(0, path.lastIndexOf('/'))}`,
			`write ${path}.tmp "${wake} 2026-01-01T01:00:00.000Z\\n"`,
			`rename ${path}.tmp -> ${path}`,
			`rm ${path}.tmp`,
			`rm ${path}`,
		]);
	});

	test('surfaces a failed publish and retries the latest wake', () => runWithFakedTimers({ useFakeTimers: true }, async () => {
		const log = new RecordingLogService();
		const file = disposables.add(new AgentHostNextWakeFile(resource, log, writer));
		failures = 1;
		file.publish(Date.UTC(2026, 0, 1, 1));
		await file.whenIdle();
		file.publish(Date.UTC(2026, 0, 1, 2));
		failures = 1;
		await file.whenIdle();
		await timeout(60_000);
		await file.whenIdle();
		assert.deepStrictEqual({
			errors: log.errors.length,
			writes: operations.filter(operation => operation.startsWith('write') || operation.startsWith('fail')).map(operation => operation.split(' ')[0] + (operation.includes('2026-01-01T02') ? ' 02:00' : '')),
		}, {
			errors: 2,
			writes: ['fail', 'fail', 'write 02:00'],
		});
	}));
});
