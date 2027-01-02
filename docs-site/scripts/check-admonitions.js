#!/usr/bin/env node
// Fail the build on an admonition written with the legacy space-separated
// title (`:::note Title`). With markdown.format 'detect', .md pages are
// parsed as CommonMark, which does not read that form, so the whole block
// renders as raw text and the build still passes. Use `:::note[Title]`.
const fs = require('fs');
const path = require('path');

const roots = process.argv.slice(2).length ? process.argv.slice(2) : ['docs', 'src'];
const legacy = /^:::(\w+)[ \t]+\S/;
const bad = [];

function walk(p) {
  if (!fs.existsSync(p)) return;
  const st = fs.statSync(p);
  if (st.isDirectory()) {
    for (const e of fs.readdirSync(p)) if (e !== 'node_modules') walk(path.join(p, e));
  } else if (/\.mdx?$/.test(p)) {
    let fence = false;
    fs.readFileSync(p, 'utf8').split('\n').forEach((line, i) => {
      if (/^\s*(```|~~~)/.test(line)) fence = !fence;
      if (!fence && legacy.test(line)) bad.push(`${p}:${i + 1}: ${line.trim()}`);
    });
  }
}

roots.forEach(walk);
if (bad.length) {
  console.error('Admonition titles must use brackets, e.g. :::note[Title]:\n' + bad.join('\n'));
  process.exit(1);
}
