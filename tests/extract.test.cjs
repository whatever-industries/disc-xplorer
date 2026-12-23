const fs = require('node:fs');
const vm = require('node:vm');
const assert = require('node:assert/strict');
const { test } = require('node:test');
const root = require('node:path').resolve(__dirname, '..');
const ts = require(root + '/node_modules/typescript');
const source = ts.createSourceFile('App.tsx', fs.readFileSync(root + '/src/App.tsx', 'utf8'), ts.ScriptTarget.Latest, true, ts.ScriptKind.TSX);
const wanted = new Set(['hostName', 'addReport', 'finishExtraction', 'abortExtraction', 'runExtraction', 'runSelected', 'entryTarget', 'saveEntry', 'dumpContents', 'viewTrack', 'trackFilesystems']);
const parts = [];
(function visit(node) {
  if (ts.isFunctionDeclaration(node) && wanted.has(node.name?.text)) parts.push(node.getText(source));
  ts.forEachChild(node, visit);
})(source);
assert.equal(parts.length, wanted.size);
const js = ts.transpileModule(parts.join('\n'), { compilerOptions: { target: ts.ScriptTarget.ES2022, module: ts.ModuleKind.None } }).outputText;

const names = { exports: {} };
vm.runInNewContext(ts.transpileModule(fs.readFileSync(root + '/src/entryName.ts', 'utf8'), { compilerOptions: { target: ts.ScriptTarget.ES2022, module: ts.ModuleKind.CommonJS } }).outputText, names);
const { shownName } = names.exports;

// The real component functions, with only IPC, dialogs and setters stubbed.
function harness(reply, overrides = {}) {
  const calls = [], state = {};
  const c = {
    imagePath: '/image.iso', defaultDownloadPath: '/out', imageName: 'image.iso', currentPath: '/', sidebarPath: '', activeFilesystem: 'ISO 9660',
    discFilesystems: [], cueTracks: [], tree: [], volumeLabel: null, physicalDiscActive: false, audioCd: {},
    audioFormat: 'wav', gapMode: 'previous', extractCancelRef: { current: false }, forkModeRef: { current: 'off' }, tr: s => s, shownName,
    open: async () => '/out', countXaIn: async () => 0, withXaChoice: (_, run) => { c.done = run(0); },
    distinctFilesystems: () => [{ name: 'ISO 9660', pass: 'ISO 9660' }], ripAudioTracks: async (_, dir) => { state.audioDir = dir; return true; },
    window: { setTimeout: () => { } }, invoke: async (cmd, args) => { calls.push({ cmd, args }); return reply(cmd, args); }, ...overrides };
  for (const k of ['ExtractDone', 'ExtractFailures', 'ExtractCancelling', 'ExtractCancellable', 'ExtractStatus', 'ExtractRunning', 'Error', 'Selected'])
    c['set' + k] = v => { state[k] = v; };
  c.setShowExtractModal = v => { state.Open = v; };
  vm.createContext(c);
  vm.runInContext(js, c);
  return { c, calls, state };
}
const failed = (...paths) => ({ failed: paths.map(path => ({ path, error: 'Read error' })), failed_count: paths.length });
const plain = value => JSON.parse(JSON.stringify(value));

test('a name made of control characters is visible, and saved under a safe name', async () => {
  assert.equal(shownName('\n'), '<LF>');
  assert.equal(shownName('/Folder/Icon\r'), '/Folder/Icon<CR>');
  assert.equal(shownName('\x7f'), '<DEL>');
  assert.equal(shownName('Größe 日本.TXT'), 'Größe 日本.TXT');

  let offered;
  const h = harness(() => null, { defaultDownloadPath: '', skipEmptyFileNotice: true, save: async o => { offered = o.defaultPath; return '/out/_'; } });
  await h.c.saveEntry({ name: '\n', is_dir: false, size_bytes: 5 });
  assert.equal(offered, '_');
  assert.equal(h.calls.find(c => c.cmd === 'save_file').args.filePath, '/\n');
});

test("a data track's button takes only that track's volume", async () => {
  // The label shown is the browsed volume's, which need not be this track's.
  const label = (cmd, args) => cmd === 'disc_volume_label' ? (args.filesystem === 'ISO 9660' ? 'NEW' : 'OLD') : null;
  const setup = () => harness(label, { volumeLabel: 'SHOWN', cueTracks: [{ number: 1, is_data: false }],
    discFilesystems: ['ISO 9660', 'Path Table', 'ISO 9660 (Track 2)'],
    distinctFilesystems: list => list.filter(f => f !== 'Path Table').map(f => ({ name: f, pass: f })) });
  const taken = async opts => { const h = setup(); await h.c.dumpContents(opts); await h.c.done;
    assert.equal(h.state.audioDir === undefined, opts !== undefined);
    return plain(h.calls.filter(c => c.cmd === 'save_directory').map(c => [c.args.filesystem, c.args.destPath])); };
  assert.deepEqual(await taken({ track: 2 }), [['ISO 9660 (Track 2)', '/out/OLD/ISO 9660 (Track 2)']]);
  assert.deepEqual(await taken({ track: 3 }), [['ISO 9660', '/out/NEW/ISO 9660']]);
  assert.deepEqual(await taken(), [['ISO 9660', '/out/SHOWN/ISO 9660'], ['ISO 9660 (Track 2)', '/out/SHOWN/ISO 9660 (Track 2)']]);
  const h = harness(label, { discFilesystems: ['ISO 9660'] });
  await h.c.dumpContents({ track: 1 }); await h.c.done;
  assert.equal(h.calls.find(c => c.cmd === 'save_directory').args.destPath, '/out/NEW');
});

test('disc labels become one safe folder name', async () => {
  const { hostName } = harness(() => null).c;
  assert.equal(hostName('Naked Gun  2 1/2 Disc1'), 'Naked Gun  2 1_2 Disc1');
  assert.equal(hostName('Atlantis:The Last Resort'), 'Atlantis_The Last Resort');
  assert.equal(hostName('a\\b. '), 'a_b');
  assert.equal(hostName('con.old'), '_con.old');
  assert.equal(hostName('..'), '');

  const h = harness(() => null, { volumeLabel: 'Atlantis:1/2', cueTracks: [{ number: 2, is_data: false }],
    distinctFilesystems: () => [{ name: 'ISO 9660', pass: 'ISO 9660' }, { name: 'HFS', pass: 'HFS' }] });
  await h.c.dumpContents(); await h.c.done;
  assert.deepEqual(h.calls.map(x => x.args.destPath), ['/out/Atlantis_1_2/ISO 9660', '/out/Atlantis_1_2/HFS']);
  assert.equal(h.state.audioDir, '/out/Atlantis_1_2/Audio Tracks');
  const dots = harness(() => null, { volumeLabel: '..' });
  await dots.c.dumpContents(); await dots.c.done;
  assert.equal(dots.calls[0].args.destPath, '/out/image');
});

test('files that failed stay on screen instead of flashing Finished', async () => {
  const h = harness(() => failed('/b.bin'));
  assert.equal(await h.c.runExtraction('save_directory', {}, true), true);
  assert.equal(h.state.ExtractFailures.failed_count, 1);
  assert.deepEqual([h.state.Open, h.state.ExtractDone, h.state.ExtractRunning], [true, false, false]);
  const clean = harness(() => failed());
  await clean.c.runExtraction('save_directory', {}, true);
  assert.deepEqual([clean.state.ExtractFailures, clean.state.ExtractDone], [null, true]);
});

test('a whole-disc extraction adds up failures from every filesystem', async () => {
  const h = harness((_, args) => failed(`/${args.filesystem}.bin`), {
    distinctFilesystems: () => [{ name: 'ISO 9660', pass: 'ISO 9660' }, { name: 'HFS', pass: 'HFS' }] });
  await h.c.dumpContents(); await h.c.done;
  assert.deepEqual(plain(h.state.ExtractFailures.failed.map(f => f.path)), ['/ISO 9660.bin', '/HFS.bin']);
});

test('a selection continues past a bad file but stops when the destination fails', async () => {
  const items = ['a', 'b', 'dir'].map(name => ({ name, is_dir: name === 'dir' }));
  const h = harness((cmd, args) => {
    if (args.filePath === '/a') throw 'Read error: bad sector';
    return cmd === 'save_directory' ? failed('/dir/x') : null;
  });
  await h.c.runSelected(items, '/out', 0);
  assert.equal(h.calls.length, 3);
  assert.deepEqual(plain(h.state.ExtractFailures.failed.map(f => f.path)), ['/a', '/dir/x']);
  const full = harness(() => { throw 'Cannot write output: No space left on device'; });
  await full.c.runSelected(items, '/out', 0);
  assert.equal(full.calls.length, 1);
  assert.match(full.state.Error, /No space left/);
});

test('a folder saved from the Path Table comes from the ISO 9660 view', async () => {
  const items = ['/A/DATA', '/B/DATA'].map(name => ({ name, is_dir: true }));
  const h = harness(() => failed(), { activeFilesystem: 'Path Table' });
  await h.c.saveEntry(items[0]);
  await h.c.runSelected(items, '/out', 0);
  assert.deepEqual(h.calls.map(x => [x.args.dirPath, x.args.filesystem, x.args.destPath]), [
    ['/A/DATA', 'ISO 9660', '/out/DATA'],
    ['/A/DATA', 'ISO 9660', '/out/_A_DATA'],
    ['/B/DATA', 'ISO 9660', '/out/_B_DATA'],
  ]);
});
