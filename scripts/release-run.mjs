import { spawn } from 'node:child_process';
import { recoverLocks } from './release-sync-lock.mjs';

const args = process.argv.slice(2);
if (args[0] !== 'run' && args[0] !== 'resume') throw Error('Usage: effigy release:run -- run [--to certify] | resume <run>');
const root = process.cwd();
recoverLocks(root);
const child = spawn('effigy', ['release', ...args], { stdio: 'inherit', env: { ...process.env, NUCLEUS_RELEASE_WRAPPER: '1' } });
for (const signal of ['SIGINT', 'SIGTERM']) process.on(signal, () => child.kill(signal));
const result = await new Promise((resolve, reject) => { child.on('error', reject); child.on('exit', (code, signal) => resolve({ code, signal })); }).finally(() => recoverLocks(root));
process.exitCode = result.signal === 'SIGINT' ? 130 : result.signal ? 143 : (result.code ?? 1);
