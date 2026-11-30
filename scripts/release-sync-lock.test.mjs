import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { test } from 'node:test';
import { prepareLocks, recoverLocks } from './release-sync-lock.mjs';

const cargo = 'version = 4\n\n[[package]]\nname = "nucleus-cli"\nversion = "0.1.0"\n';
const npm = '{"name":"nucleus","version":"0.1.0","packages":{"":{"version":"0.1.0"}}}\n';
function fixture(t) {
  const root = mkdtempSync(join(process.env.NUCLEUS_SCRATCH_ROOT, 'release-lock-test-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  mkdirSync(join(root, 'engine'));
  writeFileSync(join(root, 'engine/Cargo.lock'), cargo);
  writeFileSync(join(root, 'package-lock.json'), npm);
  const git = (...args) => execFileSync('git', args, { cwd: root, encoding: 'utf8' });
  git('init', '-q'); git('config', 'user.name', 'Synthetic'); git('config', 'user.email', 'synthetic@example.invalid');
  git('add', '.'); git('commit', '-qm', 'fixture');
  return { root, git };
}
const members = [{ name: 'nucleus-cli', version: '0.1.0' }];

test('lock preparation restores both files and index after a failure', t => {
  for (const failingStep of ['engine/Cargo.lock', 'package-lock.json', 'staged']) {
    const { root, git } = fixture(t);
    assert.throws(() => prepareLocks(root, '0.2.0', members, step => { if (step === failingStep) throw Error('injected failure'); }), /injected failure/);
    assert.equal(readFileSync(join(root, 'engine/Cargo.lock'), 'utf8'), cargo);
    assert.equal(readFileSync(join(root, 'package-lock.json'), 'utf8'), npm);
    assert.equal(git('status', '--porcelain'), '');
  }
});

test('recovery restores an interrupted preparation and refuses unexpected edits', t => {
  const { root, git } = fixture(t);
  prepareLocks(root, '0.2.0', members);
  assert.match(readFileSync(join(root, 'engine/Cargo.lock'), 'utf8'), /version = "0.2.0"/);
  assert.equal(JSON.parse(readFileSync(join(root, 'package-lock.json'))).version, '0.2.0');
  writeFileSync(join(root, 'package-lock.json'), 'other work\n');
  assert.throws(() => recoverLocks(root), /unexpected edits/);
  git('restore', '--worktree', '--', 'package-lock.json');
  recoverLocks(root);
  assert.equal(git('status', '--porcelain'), '');
  assert.equal(readFileSync(join(root, 'engine/Cargo.lock'), 'utf8'), cargo);
  assert.equal(readFileSync(join(root, 'package-lock.json'), 'utf8'), npm);
});
