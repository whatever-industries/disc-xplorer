const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const assert = require('node:assert/strict');
const { test } = require('node:test');
const ts = require('typescript');

const source = ts.createSourceFile('App.tsx', fs.readFileSync(path.join(__dirname, '../src/App.tsx'), 'utf8'), ts.ScriptTarget.Latest, true, ts.ScriptKind.TSX);

// The menu's own JSX, evaluated with the given state.
function menuItems(state) {
  let control;
  (function find(node) {
    if (ts.isVariableDeclaration(node) && node.name.getText(source) === 'toolsControl') control = node.initializer.getText(source);
    ts.forEachChild(node, find);
  })(source);
  assert.ok(control, 'toolsControl not found in App.tsx');
  const code = ts.transpileModule(`globalThis.result = ${control};`, {
    fileName: 'menu.tsx',
    compilerOptions: { jsx: ts.JsxEmit.React, target: ts.ScriptTarget.ES2022 },
  }).outputText;
  const context = {
    React: { Fragment: 'fragment', createElement: (type, props, ...children) => ({ type, props: props ?? {}, children: children.flat() }) },
    tr: text => text, showTools: true, toolsMenuRef: null, cueTracks: [], audioCd: { available: false }, viewMode: 'filesystem', ...state,
  };
  vm.runInNewContext(code, context);
  const text = node => typeof node === 'string' ? node : node?.children?.map(text).join('') ?? '';
  const items = [];
  (function walk(node) {
    if (node?.props?.className === 'tools-menu-item') items.push({ label: text(node.children[0]), disabled: Boolean(node.props.disabled) });
    node?.children?.forEach(walk);
  })(context.result);
  return items;
}

test('the launch page offers only the tools that need no open image', () => {
  assert.deepEqual(menuItems({ showLaunch: true, imagePath: null, sourceImagePath: null }), [
    { label: 'Batch Convert…', disabled: false },
    { label: 'Batch Extract…', disabled: false },
  ]);
});

test('an open image offers every tool', () => {
  const items = menuItems({ showLaunch: false, imagePath: '/disc.iso', sourceImagePath: '/disc.iso' });
  assert.deepEqual(items.map(item => item.label), [
    'Disc Info', 'Sector View', 'Dates & Times', 'Export File List', 'Create Skeleton', 'Batch Convert…', 'Batch Extract…',
  ]);
  assert.ok(items.every(item => !item.disabled));
});
