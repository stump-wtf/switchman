# switchman docs site

The Docusaurus 3 site published at https://stump-wtf.github.io/switchman/.

```sh
cd docs-site
npm ci
npm run start       # live preview at http://localhost:3000/switchman/
npm run typecheck   # tsc over the config and sidebars
npm run build       # what CI runs after typecheck; fails on a broken link
```

## Layout

| Path | Holds |
|---|---|
| `docs/intro/` | Introduction, quickstart, concepts |
| `docs/reference/` | Configuration keys, CLI, HTTP routes |
| `docs/ops/` | Deploying, health, telemetry, upgrading, troubleshooting |
| `docs/ops/architecture/` | How the core, the shell and the proofs fit together |
| `scripts/sync-architecture.mjs` | Renders `../docs/adrs` and `../docs/openspec` into `generated/` |
| `generated/` | Build output of the sync script, gitignored. Never edit it |

The sidebars are generated from the directory tree. Add a page by adding a
file to its section's directory; order it with `sidebar_position` in its
front matter. Each directory's `_category_.json` sets the section label.

## The ADRs and specs

`npm run build` and `npm run start` first run `npm run sync`, which copies
the ADRs and specs from `../docs/` into `generated/architecture/`, served at
`/architecture`. Edit them in `../docs/`; the site follows on the next build.

Link to them by route, not by file path, since they live in a second docs
plugin:

```md
[ADR-0002](/architecture/adrs/ADR-0002-fail-over-only-before-commit)
[the configuration spec](/architecture/specs/configuration/spec)
```

The sync script also writes `generated/example-config.json`, the text of
`docs/switchman.example.toml`. An `.mdx` page embeds it with:

```mdx
import CodeBlock from '@theme/CodeBlock';
import example from '@site/generated/example-config.json';

<CodeBlock language="toml" title="switchman.example.toml">{example.content}</CodeBlock>
```

## Rules for content

The site is public. Link only public URLs, cite source as
`https://github.com/stump-wtf/switchman/blob/main/<path>`, and make every
command work for a reader with nothing but a clone of the GitHub repository.
A `.md` page is CommonMark; use `.mdx` only when a page needs a component.
