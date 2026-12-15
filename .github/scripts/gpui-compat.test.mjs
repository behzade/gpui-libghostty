import assert from 'node:assert/strict';
import test from 'node:test';
import { consumerManifest, resolveTargets } from './gpui-compat.mjs';

const main = 'a'.repeat(40);
const release = 'b'.repeat(40);
const gpui = 'c'.repeat(40);
const mainManifest = `contents/Cargo.toml?ref=${main}`;
const releaseManifest = `contents/Cargo.toml?ref=${release}`;

function manifest(dependency) {
  const toml = `[workspace.dependencies]
gpui = { ${dependency}, default-features = false }
`;
  return { content: Buffer.from(toml).toString('base64') };
}

function responses(overrides = {}) {
  return {
    'releases/latest': { tag_name: 'v1.2.3', target_commitish: 'main' },
    'commits/main': { sha: main },
    'commits/v1.2.3': { sha: release },
    [releaseManifest]: manifest('path = "crates/gpui"'),
    [mainManifest]: manifest(`git = "https://github.com/zed-industries/gpui", rev = "${gpui}"`),
    'gpui-pre': { versions: [
      { num: '0.3.9', yanked: false },
      { num: '0.3.10', yanked: false },
      { num: '0.4.0', yanked: true },
      { num: '0.5.0-rc.1', yanked: false },
    ] },
    ...overrides,
  };
}

function reader(data) {
  return async url => {
    const key = url.replace(/^.*\/zed\//, '').replace(/^.*\/crates\//, '');
    assert.ok(Object.hasOwn(data, key), `Unexpected request: ${url}`);
    return data[key];
  };
}

test('freezes tag and main independently and selects the newest non-yanked stable crate', async () => {
  const targets = await resolveTargets(reader(responses()));
  assert.deepEqual(targets, [
    { channel: 'zed-release', tag: 'v1.2.3', rev: release },
    { channel: 'zed-main', rev: main, gpuiRev: gpui },
    { channel: 'gpui-pre', version: '0.3.10' },
  ]);
  const [stable, head, registry] = targets.map(consumerManifest);
  assert.ok(stable.includes(`git = "https://github.com/zed-industries/zed", rev = "${release}"`));
  assert.ok(head.includes(`git = "https://github.com/zed-industries/gpui", rev = "${gpui}"`));
  assert.ok(registry.includes('package = "gpui-pre", version = "=0.3.10"'));
});

test('follows the release GPUI pin independently of main', async () => {
  const pin = 'd'.repeat(40);
  const [stable] = await resolveTargets(reader(responses({
    [releaseManifest]: manifest(`rev = "${pin}", git = "https://github.com/zed-industries/gpui"`),
  })));
  assert.equal(stable.rev, release);
  assert.equal(stable.gpuiRev, pin);
});

test('rejects unknown sources and unpinned GPUI instead of testing a different crate', async () => {
  for (const dependency of [
    'path = "tooling/lints/test_fixture/gpui"',
    'path = "crates/gpui", package = "other"',
    `git = "https://example.com/gpui", rev = "${gpui}"`,
    'git = "https://github.com/zed-industries/gpui", rev = "main"',
    'git = "https://github.com/zed-industries/gpui", branch = "main"',
  ]) {
    await assert.rejects(resolveTargets(reader(responses({
      [mainManifest]: manifest(dependency),
    }))), /Unsupported GPUI|SHA/);
  }
});

test('fails closed for invalid revisions or no stable release', async () => {
  await assert.rejects(resolveTargets(reader(responses({ 'commits/main': { sha: 'main' } }))), /SHA/);
  await assert.rejects(resolveTargets(reader(responses({ 'gpui-pre': { versions: [] } }))), /stable/);
  await assert.rejects(resolveTargets(reader(responses({
    'releases/latest': { tag_name: 'preview', prerelease: true },
  }))), /stable/);
});
