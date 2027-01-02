#!/usr/bin/env node
// Render the repository's ADRs and OpenSpec specs into the docs site.
//
// Reads docs/adrs/*.md and docs/openspec/specs/<capability>/{spec,design}.md
// and writes them to docs-site/generated/architecture/, the directory the
// `architecture` docs plugin serves at /architecture. The output is wiped
// and rewritten on every `npm run build` and `npm run start`, so the site
// always shows the committed sources and cannot drift from them. It is
// gitignored; edit the sources under docs/, never the output.
//
// Along the way it:
//   * flattens docs/openspec/specs/<capability>/ to specs/<capability>/ and
//     rewrites relative links between ADRs and specs to match;
//   * rewrites a relative link to any other repository file to its GitHub
//     blob URL, so a link out of docs/ never breaks the build;
//   * adds sidebar labels, positions and a landing page with a status table.
//
// It also writes generated/example-config.json, the text of
// docs/switchman.example.toml, for pages that embed the complete example.
//
// @joestump-agent 01/01/2027 - Added with the docs site.

import fs from 'node:fs';
import path from 'node:path';
import {fileURLToPath} from 'node:url';

const SITE = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const REPO = path.resolve(SITE, '..');
const DOCS = path.join(REPO, 'docs');
const ADR_SRC = path.join(DOCS, 'adrs');
const SPEC_SRC = path.join(DOCS, 'openspec', 'specs');
const OUT_ROOT = path.join(SITE, 'generated');
const OUT = path.join(OUT_ROOT, 'architecture');
const BLOB = 'https://github.com/stump-wtf/switchman/blob/main';

// Source path (absolute) -> output path (absolute), filled before any file
// is written so links can be rewritten against the whole set.
const outputs = new Map();

function frontMatter(text) {
  const m = text.match(/^---\n([\s\S]*?)\n---\n/);
  if (!m) return {fields: {}, body: text};
  const fields = {};
  for (const line of m[1].split('\n')) {
    const kv = line.match(/^([A-Za-z0-9_-]+):\s*(.*)$/);
    if (kv) fields[kv[1]] = kv[2].trim();
  }
  return {fields, raw: m[1], body: text.slice(m[0].length)};
}

function title(body, fallback) {
  const m = body.match(/^#\s+(.+)$/m);
  return m ? m[1].trim() : fallback;
}

function yamlString(s) {
  return JSON.stringify(s);
}

// Keep the source's front matter and add the keys Docusaurus reads.
function withFrontMatter(text, extra) {
  const {raw, body} = frontMatter(text);
  const lines = raw ? raw.split('\n') : [];
  for (const [k, v] of Object.entries(extra)) {
    if (!lines.some((l) => l.startsWith(`${k}:`))) lines.push(`${k}: ${v}`);
  }
  return `---\n${lines.join('\n')}\n---\n${body}`;
}

function rewriteLinks(text, src) {
  const out = outputs.get(src);
  return text.replace(/\]\(([^)\s]+)((?:\s+"[^"]*")?)\)/g, (whole, target, titlePart) => {
    if (/^[a-z][a-z0-9+.-]*:/i.test(target) || target.startsWith('#') || target.startsWith('/')) {
      return whole;
    }
    const [file, anchor] = target.split('#');
    const abs = path.resolve(path.dirname(src), file);
    const hash = anchor ? `#${anchor}` : '';
    if (outputs.has(abs)) {
      let rel = path.relative(path.dirname(out), outputs.get(abs));
      if (!rel.startsWith('.')) rel = `./${rel}`;
      return `](${rel}${hash}${titlePart})`;
    }
    const repoRel = path.relative(REPO, abs);
    if (repoRel.startsWith('..')) {
      throw new Error(`${path.relative(REPO, src)}: link ${target} leaves the repository`);
    }
    return `](${BLOB}/${repoRel.split(path.sep).join('/')}${hash}${titlePart})`;
  });
}

function write(file, text) {
  fs.mkdirSync(path.dirname(file), {recursive: true});
  fs.writeFileSync(file, text);
}

function main() {
  fs.rmSync(OUT_ROOT, {recursive: true, force: true});

  const adrs = fs
    .readdirSync(ADR_SRC)
    .filter((f) => /^ADR-\d+.*\.md$/.test(f))
    .sort()
    .map((f) => ({src: path.join(ADR_SRC, f), out: path.join(OUT, 'adrs', f), file: f}));

  const specs = fs
    .readdirSync(SPEC_SRC, {withFileTypes: true})
    .filter((d) => d.isDirectory())
    .map((d) => d.name)
    .sort()
    .map((name) => {
      const dir = path.join(SPEC_SRC, name);
      const files = ['spec.md', 'design.md'].filter((f) => fs.existsSync(path.join(dir, f)));
      return {name, dir, files};
    });

  for (const a of adrs) outputs.set(a.src, a.out);
  for (const s of specs) {
    for (const f of s.files) outputs.set(path.join(s.dir, f), path.join(OUT, 'specs', s.name, f));
  }

  const adrRows = [];
  adrs.forEach((a, i) => {
    const text = fs.readFileSync(a.src, 'utf8');
    const {fields, body} = frontMatter(text);
    const t = title(body, a.file);
    adrRows.push({t, status: fields.status || '', date: fields.date || '', out: a.out});
    write(
      a.out,
      withFrontMatter(rewriteLinks(text, a.src), {
        sidebar_position: i + 1,
        sidebar_label: yamlString(t),
        custom_edit_url: yamlString(`${BLOB}/docs/adrs/${a.file}`),
      }),
    );
  });

  const specRows = [];
  for (const s of specs) {
    const specText = s.files.includes('spec.md') ? fs.readFileSync(path.join(s.dir, 'spec.md'), 'utf8') : '';
    const {fields, body} = frontMatter(specText);
    const label = title(body, s.name);
    const num = Number((label.match(/SPEC-(\d+)/) || [])[1] || 999);
    specRows.push({label, num, status: fields.status || '', name: s.name, files: s.files});
    write(
      path.join(OUT, 'specs', s.name, '_category_.json'),
      JSON.stringify({label, position: num, collapsed: true}, null, 2) + '\n',
    );
    s.files.forEach((f, i) => {
      const src = path.join(s.dir, f);
      write(
        path.join(OUT, 'specs', s.name, f),
        withFrontMatter(rewriteLinks(fs.readFileSync(src, 'utf8'), src), {
          sidebar_position: i + 1,
          sidebar_label: f === 'spec.md' ? 'Specification' : 'Design',
          custom_edit_url: yamlString(`${BLOB}/docs/openspec/specs/${s.name}/${f}`),
        }),
      );
    });
  }
  specRows.sort((a, b) => a.num - b.num);

  write(
    path.join(OUT, 'adrs', '_category_.json'),
    JSON.stringify({label: 'Decisions (ADRs)', position: 2, collapsed: false}, null, 2) + '\n',
  );
  write(
    path.join(OUT, 'specs', '_category_.json'),
    JSON.stringify({label: 'Specifications', position: 3, collapsed: false}, null, 2) + '\n',
  );

  const cell = (s) => s.replace(/\|/g, '\\|');
  const index = [
    '---',
    'slug: /',
    'sidebar_position: 1',
    'sidebar_label: Overview',
    `custom_edit_url: null`,
    '---',
    '',
    '# Architecture decisions and specifications',
    '',
    'These pages are rendered from the Markdown sources in the repository on every build:',
    `the decision records from [\`docs/adrs\`](${BLOB.replace('/blob/', '/tree/')}/docs/adrs)`,
    `and the specifications from [\`docs/openspec/specs\`](${BLOB.replace('/blob/', '/tree/')}/docs/openspec/specs).`,
    'A decision record says why switchman is built the way it is; a specification says what',
    'it must do, in RFC 2119 language, with a design document beside it. Both may describe',
    'behaviour that is not built yet: a status of `proposed` or `draft` means exactly that.',
    '',
    '## Decisions',
    '',
    '| Decision | Status | Date |',
    '|---|---|---|',
    ...adrRows.map(
      (r) => `| [${cell(r.t)}](./${path.relative(OUT, r.out).split(path.sep).join('/')}) | ${r.status} | ${r.date} |`,
    ),
    '',
    '## Specifications',
    '',
    '| Specification | Status | Documents |',
    '|---|---|---|',
    ...specRows.map((r) => {
      const docs = r.files
        .map((f) => `[${f === 'spec.md' ? 'spec' : 'design'}](./specs/${r.name}/${f})`)
        .join(' · ');
      const first = r.files[0];
      return `| [${cell(r.label)}](./specs/${r.name}/${first}) | ${r.status} | ${docs} |`;
    }),
    '',
  ].join('\n');
  write(path.join(OUT, 'index.md'), index);

  write(
    path.join(OUT_ROOT, 'example-config.json'),
    JSON.stringify({content: fs.readFileSync(path.join(DOCS, 'switchman.example.toml'), 'utf8')}) + '\n',
  );

  console.log(`sync-architecture: ${adrs.length} ADRs, ${specs.length} specs -> ${path.relative(SITE, OUT)}`);
}

main();
