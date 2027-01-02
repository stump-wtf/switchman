import {themes as prismThemes} from 'prism-react-renderer';
import type {Config} from '@docusaurus/types';
import type * as Preset from '@docusaurus/preset-classic';

// The site is served at the same path from two hosts: GitHub Pages
// (https://stump-wtf.github.io/switchman/) and Gitea Pages. Each deploy sets
// DOCS_URL to its own host. Read it with ||, not ??: the Gitea workflow
// exports an empty string when no host is given, and that must fall back.
const SITE_URL = process.env.DOCS_URL || 'https://stump-wtf.github.io';
const BASE_URL = '/switchman/';
const GITHUB_URL = 'https://github.com/stump-wtf/switchman';

const config: Config = {
  title: 'switchman',
  tagline: 'A lightweight LLM router for local, open-source models.',
  favicon: 'img/favicon.svg',

  future: {
    v4: true,
    // Held off, as in the other stump.wtf sites: the faster bundler's
    // stricter HTML minifier is its own change.
    faster: false,
  },

  url: SITE_URL,
  baseUrl: BASE_URL,

  organizationName: 'stump-wtf',
  projectName: 'switchman',

  onBrokenLinks: 'throw',
  onBrokenAnchors: 'throw',

  markdown: {
    // .md is CommonMark and .mdx is MDX, so the rendered ADRs and specs need
    // no escaping of the braces and angle brackets they contain.
    format: 'detect',
    mermaid: true,
    hooks: {
      onBrokenMarkdownLinks: 'throw',
    },
  },

  themes: ['@docusaurus/theme-mermaid'],

  i18n: {
    defaultLocale: 'en',
    locales: ['en'],
  },

  presets: [
    [
      'classic',
      {
        docs: {
          path: 'docs',
          routeBasePath: '/',
          sidebarPath: './sidebars.ts',
        },
        blog: false,
        theme: {
          customCss: './src/css/custom.css',
        },
      } satisfies Preset.Options,
    ],
  ],

  plugins: [
    [
      '@docusaurus/plugin-content-docs',
      {
        id: 'architecture',
        path: 'generated/architecture',
        routeBasePath: 'architecture',
        sidebarPath: './sidebars-architecture.ts',
      },
    ],
  ],

  themeConfig: {
    colorMode: {
      defaultMode: 'dark',
      respectPrefersColorScheme: true,
    },
    navbar: {
      title: 'switchman',
      items: [
        {
          type: 'docSidebar',
          sidebarId: 'docsSidebar',
          position: 'left',
          label: 'Docs',
        },
        {
          type: 'docSidebar',
          sidebarId: 'architectureSidebar',
          docsPluginId: 'architecture',
          position: 'left',
          label: 'ADRs & specs',
        },
        {
          href: GITHUB_URL,
          label: 'GitHub',
          position: 'right',
        },
      ],
    },
    footer: {
      style: 'dark',
      links: [
        {
          title: 'Documentation',
          items: [
            {label: 'Introduction', to: '/'},
            {label: 'Reference', to: '/reference'},
            {label: 'Operations', to: '/ops'},
          ],
        },
        {
          title: 'Architecture',
          items: [{label: 'ADRs and specifications', to: '/architecture'}],
        },
        {
          title: 'Project',
          items: [{label: 'GitHub', href: GITHUB_URL}],
        },
      ],
      copyright: `Copyright ${new Date().getFullYear()} switchman contributors. Built with Docusaurus.`,
    },
    prism: {
      theme: prismThemes.github,
      darkTheme: prismThemes.dracula,
      additionalLanguages: ['rust', 'toml', 'bash', 'json', 'yaml', 'docker'],
    },
  } satisfies Preset.ThemeConfig,
};

export default config;
