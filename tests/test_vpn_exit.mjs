import { readFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import vm from 'node:vm';
import assert from 'node:assert/strict';
const require = createRequire(new URL('../desktop/package.json', import.meta.url));
const ts = require('typescript');
let stored;
const exports = {};
const compiled = ts.transpileModule(readFileSync(new URL('../desktop/src/vpn.ts', import.meta.url), 'utf8'), {
  compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2020 },
}).outputText;
vm.runInNewContext(compiled, { exports, require: (id) => {
  if (id === './vault') return { vaultGet: async () => JSON.stringify(stored) };
  if (id === './i18n') return { default: { t: (key) => key } };
  if (id === '@tauri-apps/api/core') return { invoke: () => { throw Error('unexpected IPC'); } };
  throw Error(`unexpected module ${id}`);
}});
const first = {tag:'first', uuid:'first-key'};
const selected = {tag:'selected', uuid:'selected-key'};
const auto = {tag:'auto', uuid:'auto-key'};
assert.equal(exports.resolveExit({nodes:[first,selected]}, 'selected'), selected);
assert.equal(exports.resolveExit({nodes:[first,auto]}, 'removed-exit'), undefined);
assert.equal(exports.resolveExit({nodes:[first,auto]}, 'auto'), auto);
assert.equal(exports.resolveExit({nodes:[first]}, null), first);
assert.equal(exports.resolveExit({nodes:[]}, 'auto'), undefined);
assert.equal(await exports.resolveExitWithSecret({id:'p',nodes:[selected]}, 'selected'), selected);
stored = {uuids:{selected:'restored-key'}};
assert.equal((await exports.resolveExitWithSecret({id:'p',nodes:[{tag:'selected',uuid:''}]}, 'selected')).uuid, 'restored-key');
stored = {uuids:{}};
await assert.rejects(exports.resolveExitWithSecret({id:'p',nodes:[{tag:'selected',uuid:''}]}, 'selected'));
console.log('PASS: pinned exits, automatic selection, inline/vault credentials, missing credentials fail closed');
