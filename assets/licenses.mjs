// Collects the licences of all libraries that end up in the programs:  node assets/licenses.mjs
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';

const metadata = JSON.parse(execFileSync('cargo', ['metadata', '--offline', '--format-version', '1'], { maxBuffer: 1 << 28 }));
const tree = ['app', 'service', 'setup'].flatMap((name) =>
  execFileSync('cargo', ['tree', '--offline', '-e', 'normal,no-proc-macro', '--prefix', 'none', '-p', `rustyseek-${name}`]).toString().split('\n'));
const used = new Set(tree.map((line) => line.split(' ').slice(0, 2).join(' ')));
const text = (file) => fs.readFileSync(file, 'utf8').replaceAll('\r', '').trim();
// Many share the same text.
const texts = new Map();
const add = (library, licence) => texts.set(licence, [...(texts.get(licence) ?? []), library]);
for (const { name, version, manifest_path, source } of metadata.packages) {
  if (!source || !used.has(`${name} v${version}`)) continue;
  const folder = path.dirname(manifest_path);
  const file = fs.readdirSync(folder).find((file) => /^license-mit$/i.test(file));
  if (!file) throw new Error(`${name} has no MIT licence`);
  add(`${name} ${version}`, text(path.join(folder, file)));
}
const mit = text('LICENSE');
const conditions = mit.slice(mit.indexOf('Permission is hereby granted'));
add('the Rust standard library', `MIT License\n\nCopyright (c) The Rust Project Contributors\n\n${conditions}`);
const parts = [`RustySeek\n\n${mit}`, 'RustySeek contains parts of these libraries. Thank you to everybody who has written them.'];
for (const [licence, libraries] of texts) parts.push(`${libraries.join(', ')}\n\n${licence}`);
fs.writeFileSync('assets/LICENSES.txt', `${parts.join(`\n\n${'-'.repeat(80)}\n\n`)}\n`.replaceAll('\n', '\r\n'));
console.log(`${[...texts.values()].flat().length} libraries, ${texts.size} different texts`);
