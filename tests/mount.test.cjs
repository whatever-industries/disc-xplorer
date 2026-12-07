const fs = require('node:fs');
const vm = require('node:vm');
const assert = require('node:assert/strict');
const { test } = require('node:test');
const ts = require('typescript');

const source = ts.createSourceFile('App.tsx', fs.readFileSync(require.resolve('../src/App.tsx'), 'utf8'), ts.ScriptTarget.Latest, true, ts.ScriptKind.TSX);
const declarations = [];
function visit(node) {
  if (ts.isFunctionDeclaration(node) && ['mountLabelForImage', 'mountImage', 'unmountImage'].includes(node.name?.text)) {
    declarations.push(node.getText(source));
  }
  ts.forEachChild(node, visit);
}
visit(source);
assert.equal(declarations.length, 3);
const code = ts.transpileModule(declarations.join('\n'), { compilerOptions: { target: ts.ScriptTarget.ES2022 } }).outputText;

test('Mount follows the detected filesystem while preserving ordinary image support', () => {
  const context = {};
  vm.runInNewContext(code, context);
  const mount = context.mountLabelForImage;
  for (const os of ['windows', 'macos', 'linux']) {
    assert.equal(mount('xbox.xiso.iso', os, ['XDVDFS']), null);
    assert.equal(mount('xbox.iso', os, ['XDVDFS', 'Path Table']), null);
    assert.equal(mount('redump.iso', os, ['XDVDFS', 'UDF 1.02', 'ISO 9660', 'Path Table']), 'Mount Video Partition');
    assert.equal(mount('xbox360.ISO', os, ['XDVDFS', 'UDF 1.50']), 'Mount Video Partition');
    assert.equal(mount('xbox.chd', os, ['XDVDFS', 'UDF 1.50']), null);
    for (const fs of ['FATX', 'XTAF', 'GameCube GCM', 'Wii GCM', '3DO OperaFS']) {
      assert.equal(mount('console.img', os, [fs]), null, `${os} ${fs}`);
    }
    assert.equal(mount('ps2.iso', os, ['UDF 1.02', 'ISO 9660']), 'Mount Disc Image');
    assert.equal(mount('hybrid.iso', os, ['HFS', 'ISO 9660']), 'Mount Disc Image');
    assert.equal(mount('disk.img', os, []), 'Mount Disc Image');
  }
  assert.equal(mount('mac.dmg', 'macos', []), 'Mount Disc Image');
  assert.equal(mount('mac.dmg', 'windows', []), null);
  assert.equal(mount('disc.cue', 'linux', ['ISO 9660']), 'Mount Disc Image');
  assert.equal(mount('disc.cue', 'windows', ['ISO 9660']), null);
});

test('mounting keeps the image browser in place and releases a mount after navigation', async () => {
  const calls = [];
  const context = {
    sourceImagePath: '/discs/xbox.iso', mountLabel: 'Mount Video Partition', mounting: false,
    physicalDriveSelection: { current: 1 }, mountedDevice: null,
    setMounting(value) { context.mounting = value; },
    setMountedDevice(value) {
      context.mountedDevice = typeof value === 'function' ? value(context.mountedDevice) : value;
    },
    setError(value) { context.error = value; },
    async invoke(command) {
      calls.push(command);
      if (command === 'mount_disc_image') return { device: 'disc-device' };
      if (command === 'unmount_disc_image') throw Error('Busy');
      assert.fail(command);
    },
  };
  vm.runInNewContext(code, context);
  await context.mountImage();
  assert.deepEqual(calls, ['mount_disc_image']);
  assert.equal(context.mountedDevice, 'disc-device');

  await context.unmountImage();
  assert.equal(context.mountedDevice, 'disc-device');
  assert.match(context.error, /Busy/);

  calls.length = 0;
  context.mountedDevice = null;
  context.invoke = async command => {
    calls.push(command);
    if (command === 'mount_disc_image') {
      context.physicalDriveSelection.current++;
      return { device: 'disc-device' };
    }
  };
  await context.mountImage();
  assert.deepEqual(calls, ['mount_disc_image', 'unmount_disc_image']);
  assert.equal(context.mountedDevice, null);
  assert.equal(context.mounting, false);
});
