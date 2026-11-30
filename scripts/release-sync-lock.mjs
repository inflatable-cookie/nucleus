import { execFileSync } from 'node:child_process';
import { readFileSync, writeFileSync } from 'node:fs';

// Effigy's prepare commits the index along with its own version mutations.
// Stage only this lockfile; validate has already required a clean tree.
const plan = JSON.parse(execFileSync('effigy', ['--json', 'release', '--plan'], { encoding: 'utf8' }));
const version = plan.result.identities.find(identity => identity.name === 'nucleus')?.next_version;
if (!/^\d+\.\d+\.\d+$/.test(version ?? '')) throw Error('Release plan has no Nucleus version');
const path = 'package-lock.json';
const lock = JSON.parse(readFileSync(path, 'utf8'));
if (!lock.packages?.[''] || lock.name !== 'nucleus') throw Error('Unexpected npm lockfile');
lock.version = version;
lock.packages[''].version = version;
writeFileSync(path, `${JSON.stringify(lock, null, 2)}\n`);
execFileSync('git', ['add', '--', path], { stdio: 'inherit' });
