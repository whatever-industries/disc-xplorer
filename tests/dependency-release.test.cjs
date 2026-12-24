const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const assert = require('node:assert/strict');
const { execFileSync } = require('node:child_process');
const { test } = require('node:test');

const script = import('../scripts/check-redumper.mjs');
const metadata = import('../scripts/release-metadata.mjs');
const repository = 'whatever-industries/disc-xplorer';
const pinned = {
  'flac-bound': '0.5.0',
  'libflac-sys': '0.3.4',
  'mp3lame-encoder': '0.3.0',
  'mp3lame-sys': '0.2.0',
  'unrelated': '1.0.0',
  'tauri-app': '2.1.6',
};

const readLock = versions => Object.entries(versions).map(
  ([name, version]) => `[[package]]\nname = "${name}"\nversion = "${version}"\n`,
).join('\n');

async function checkout(t, automaticRelease = null) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'dx-dependency-update-'));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  fs.mkdirSync(path.join(root, 'src-tauri'));
  fs.mkdirSync(path.join(root, '.redumper'));
  const { targets, manifestFor } = await metadata;
  const release = tag => ({
    tag_name: tag, draft: false, prerelease: false,
    assets: targets.map(target => ({
      name: `redumper-${tag}-${target}.zip`, state: 'uploaded', size: 123, digest: 'sha256:' + 'a'.repeat(64),
    })),
  });
  const manifest = manifestFor(release('b773'), automaticRelease);
  const files = {
    '.redumper/upstream.json': JSON.stringify(manifest),
    'package.json': JSON.stringify({ version: pinned['tauri-app'] }),
    'package-lock.json': JSON.stringify({ packages: { '': {} } }),
    'src-tauri/tauri.conf.json': '{}',
    'src-tauri/Cargo.toml': '[package]\nname = "tauri-app"\nversion = "2.1.6"\n',
    'src-tauri/Cargo.lock': readLock(pinned),
  };
  for (const [name, contents] of Object.entries(files)) fs.writeFileSync(path.join(root, name), contents);
  const git = (...args) => execFileSync('git', ['-c', 'user.name=Test', '-c', 'user.email=test@example.com',
    '-c', 'commit.gpgsign=false', '-c', 'tag.gpgsign=false', ...args], { cwd: root, stdio: 'pipe' });
  const commit = (subject, file) => {
    if (file) {
      fs.mkdirSync(path.dirname(path.join(root, file)), { recursive: true });
      fs.writeFileSync(path.join(root, file), subject);
    }
    git('add', '.');
    git('commit', '-q', '-m', subject);
  };
  git('init', '-q');
  commit('Release Disc Xplorer v2.1.6');
  git('tag', 'v2.1.6');
  const read = name => fs.readFileSync(path.join(root, name), 'utf8');
  const update = versions => () => fs.writeFileSync(path.join(root, 'src-tauri/Cargo.lock'), readLock({ ...pinned, ...versions }));
  const latest = tag => endpoint => {
    assert.equal(endpoint, 'repos/superg/redumper/releases/latest');
    return release(tag);
  };
  return { root, read, update, latest, manifest, git, commit };
}

test('a compatible encoder update preserves the pinned redumper binaries', async t => {
  const { root, read, update, latest, manifest } = await checkout(t);
  const { prepareUpdate } = await script;
  const result = prepareUpdate(root, repository, latest('b773'), update({ 'libflac-sys': '0.3.5' }));
  assert.deepEqual(result, { changed: true, release: true, tag: 'v2.1.7', redumper: false, flac: true, mp3: false });
  assert.deepEqual(JSON.parse(read('.redumper/upstream.json')), { ...manifest, automaticRelease: '2.1.7' });
  assert.match(read('src-tauri/Cargo.lock'), /name = "libflac-sys"\nversion = "0.3.5"/);
  assert.match(read('RELEASE_NOTES.md'), /^Updated the built-in FLAC encoder\./);
});

test('an unrelated lockfile refresh does not create a release', async t => {
  const { root, read, update, latest } = await checkout(t);
  const { prepareUpdate } = await script;
  const result = prepareUpdate(root, repository, latest('b773'), update({ unrelated: '1.2.0' }));
  assert.equal(result.release, false);
  assert.equal(read('src-tauri/Cargo.lock'), readLock(pinned));
  assert.equal(JSON.parse(read('package.json')).version, '2.1.6');
});

test('a redumper update ships alone so an encoder cannot hold it back', async t => {
  const { root, read, latest } = await checkout(t);
  const { prepareUpdate } = await script;
  const result = prepareUpdate(root, repository, latest('b774'), () => assert.fail('encoders updated alongside redumper'));
  assert.deepEqual(result, { changed: true, release: true, tag: 'v2.1.7', redumper: true, flac: false, mp3: false });
  assert.equal(JSON.parse(read('.redumper/upstream.json')).tag, 'b774');
  assert.equal(read('src-tauri/Cargo.lock'), readLock({ ...pinned, 'tauri-app': '2.1.7' }));
  assert.match(read('RELEASE_NOTES.md'), /^Updated the bundled redumper/);
});

test('the notes name the app changes that ship with an update', async t => {
  const { root, read, latest, commit } = await checkout(t);
  const { prepareUpdate } = await script;
  commit('Open cue sheets with accented titles', 'src-tauri/src/cue.rs');
  commit('Tidy the test run', 'tests/run.cjs');
  commit('Test damaged archives', 'src-tauri/src/extraction_integrity_tests.rs');
  commit('Show nameless files', 'src/App.tsx');
  commit('Read longer folders', 'src-tauri/crates/iso9660/src/lib.rs');
  commit('Close the app before updating', 'src-tauri/installer-hooks.nsh');
  prepareUpdate(root, repository, latest('b774'));
  assert.match(read('RELEASE_NOTES.md'), /^- Open cue sheets with accented titles\n- Show nameless files\n- Read longer folders\n- Close the app before updating\n- Updated the bundled redumper to \[b774\]\S+\n\n---\n/);
});

test('an update waits for a version that is still being released by hand', async t => {
  const { root, read, latest, git } = await checkout(t);
  const { prepareUpdate } = await script;
  git('tag', '-d', 'v2.1.6');
  assert.throws(() => prepareUpdate(root, repository, latest('b774')), /v2\.1\.6 has not been tagged yet/);
  assert.equal(JSON.parse(read('package.json')).version, '2.1.6');
  assert.equal(JSON.parse(read('.redumper/upstream.json')).tag, 'b773');
});

test('FLAC and MP3 encoder updates share one app version and release', async t => {
  const { root, read, update, latest } = await checkout(t);
  const { prepareUpdate } = await script;
  const result = prepareUpdate(root, repository, latest('b773'), update({ 'mp3lame-encoder': '0.3.1', 'libflac-sys': '0.3.5' }));
  assert.deepEqual(result, { changed: true, release: true, tag: 'v2.1.7', redumper: false, flac: true, mp3: true });
  assert.match(read('RELEASE_NOTES.md'), /^Updated the built-in FLAC and MP3 encoders\./);
});

test('a failed encoder check restores the pinned encoders', async t => {
  const { root, read, update, latest } = await checkout(t);
  const { prepareUpdate } = await script;
  assert.throws(() => prepareUpdate(root, repository, latest('b773'), () => {
    update({ 'libflac-sys': '0.3.5' })();
    throw new Error('Cargo registry unavailable');
  }), /registry unavailable/);
  assert.equal(read('src-tauri/Cargo.lock'), readLock(pinned));
});

test('a missing or draft automatic release retries the verified version before looking for updates', async t => {
  const { root, read } = await checkout(t, '2.1.6');
  const { prepareUpdate } = await script;
  for (const release of [null, { draft: true }]) {
    const result = prepareUpdate(root, repository, endpoint => {
      assert.equal(endpoint, `repos/${repository}/releases/tags/v2.1.6`);
      if (release) return release;
      throw Object.assign(new Error('Release not found'), { stderr: 'gh: Not Found (HTTP 404)' });
    }, () => assert.fail('Cargo ran before pending release retried'));
    assert.deepEqual(result, { changed: false, release: true, tag: 'v2.1.6', redumper: false, flac: false, mp3: false });
    assert.equal(read('src-tauri/Cargo.lock'), readLock(pinned));
  }
});

test('an encoder downgrade fails the update without advancing the app version', async t => {
  const { root, read, update, latest } = await checkout(t);
  const { prepareUpdate } = await script;
  assert.throws(() => prepareUpdate(root, repository, latest('b773'), update({ 'libflac-sys': '0.3.3' })), /downgrade libflac-sys/);
  assert.equal(JSON.parse(read('package.json')).version, '2.1.6');
});
