import type { Config } from '@docusaurus/types';
import { themes as prismThemes } from 'prism-react-renderer';

/* ============================================================================
 * Hosts — ONE place, on purpose.
 *
 * Ever Async currently lives under the `ever.co` zone. The move to
 * `everasync.com` must be a single-line change, so nothing below (and nothing
 * in any other file of this app) writes a hostname literally: everything is
 * derived from BASE_DOMAIN.
 *
 * 🛑 Why the HYPHEN forms (`api-async`, not `api.async`): Cloudflare Universal
 * SSL and the zone's ACM packs cover `ever.co` and `*.ever.co` only — a
 * THIRD-level host like `api.async.ever.co` has no certificate today and fails
 * TLS. The dotted forms are the intended end state and are already valid under
 * `everasync.com`, so wherever hosts are listed in prose BOTH forms are shown.
 * ========================================================================== */
const BASE_DOMAIN = process.env.EVER_ASYNC_BASE_DOMAIN || 'ever.co';

const HOSTS = {
	/** Marketing website — repo `ever-co/ever-async-website`. */
	website: `async.${BASE_DOMAIN}`,
	/** Dashboard (app) — same Rust binary as the API. */
	app: `app-async.${BASE_DOMAIN}`,
	/** API + webhook ingress — same Rust binary as the app. */
	api: `api-async.${BASE_DOMAIN}`,
	/** This site. */
	docs: `docs-async.${BASE_DOMAIN}`
} as const;

const GITHUB_REPO = 'https://github.com/ever-co/ever-async';

/**
 * Repo-root `docs/` relative to THIS app (`packages/apps/docs`).
 *
 * Three levels up, not two — the reference implementation (`cloc-co/zero`)
 * lives at `apps/docs` and therefore uses `../../docs`. Getting this wrong
 * produces a build with zero pages rather than an error, so it is spelled out
 * once here and reused by both the docs plugin and the search indexer.
 */
const ROOT_DOCS_DIR = '../../../docs';

const config: Config = {
	themes: [
		[
			// Local, offline search — no Algolia account, no external request at
			// runtime (the whole site must stay self-contained behind nginx).
			'@easyops-cn/docusaurus-search-local',
			{
				hashed: true,
				language: ['en'],
				highlightSearchTermsOnTargetPage: true,
				explicitSearchResultPath: true,
				// Docs are mounted at the site root, so the indexer needs the
				// same base path the docs plugin uses.
				docsRouteBasePath: '/',
				docsDir: ROOT_DOCS_DIR,
				// The blog is disabled; without this the indexer still looks for
				// a `blog/` directory and warns on every build.
				indexBlog: false
			}
		],
		'@docusaurus/theme-mermaid'
	],

	title: 'Ever Async',
	tagline: 'The context layer for async work',
	favicon: 'img/favicon.svg',

	url: `https://${HOSTS.docs}`,
	baseUrl: '/',

	organizationName: 'ever-co',
	projectName: 'ever-async',

	// Fail the build on a broken internal link, so a bad cross-reference is
	// caught in CI (the build smoke) instead of shipping. `throw` is the hard
	// error level of the ignore|log|warn|throw enum. Markdown-link checking
	// stays a warning (below) — it fires on link *syntax*, not resolution.
	onBrokenLinks: 'throw',
	onBrokenAnchors: 'warn',

	markdown: {
		format: 'detect',
		mermaid: true,
		hooks: {
			onBrokenMarkdownLinks: 'warn'
		}
	},

	staticDirectories: ['static'],

	i18n: {
		path: 'i18n',
		defaultLocale: 'en',
		locales: ['en']
	},

	presets: [
		[
			'classic',
			{
				// This is a docs site: no blog, docs served at the root.
				blog: false,
				docs: {
					sidebarPath: './sidebarsPlatform.ts',
					// Markdown is the repo's own `docs/` folder — the same files
					// contributors read on GitHub. One source, two renderings.
					path: `${ROOT_DOCS_DIR}/`,
					routeBasePath: '/',
					editUrl: `${GITHUB_REPO}/tree/develop/`,
					showLastUpdateTime: true
				},
				theme: {
					customCss: './src/css/custom.css'
				}
			}
		]
	],

	themeConfig: {
		image: 'img/ever-async-social.svg',

		colorMode: {
			defaultMode: 'dark',
			respectPrefersColorScheme: true
		},

		docs: {
			sidebar: { hideable: true, autoCollapseCategories: false }
		},

		navbar: {
			style: 'dark',
			title: '',
			logo: {
				alt: 'Ever Async',
				src: 'img/ever-async.svg',
				srcDark: 'img/ever-async-dark.svg'
			},
			items: [
				{ to: '/getting-started', label: 'Get started', position: 'left' },
				{ to: '/configuration', label: 'Configuration', position: 'left' },
				{ to: '/ai/', label: 'AI providers', position: 'left' },
				{ to: '/architecture', label: 'Architecture', position: 'left' },
				{
					href: GITHUB_REPO,
					label: 'GitHub',
					position: 'right',
					className: 'header-github-link'
				}
			]
		},

		footer: {
			style: 'dark',
			links: [
				{
					title: 'Docs',
					items: [
						{ label: 'What is Ever Async', to: '/' },
						{ label: 'Getting started', to: '/getting-started' },
						{ label: 'Configuration', to: '/configuration' },
						{ label: 'Self-hosting', to: '/self-hosting' },
						{ label: 'Operations', to: '/operations' }
					]
				},
				{
					title: 'Build on it',
					items: [
						{ label: 'Architecture', to: '/architecture' },
						{ label: 'AI providers', to: '/ai/' },
						{ label: 'Channels', to: '/channels/slack' },
						{ label: 'Connectors', to: '/connectors/github' }
					]
				},
				{
					title: 'Project',
					items: [
						{ label: 'GitHub', href: GITHUB_REPO },
						{ label: 'Website', href: `https://${HOSTS.website}` },
						{ label: 'Ever Co.', href: 'https://ever.co' },
						{ label: 'License', href: `${GITHUB_REPO}/blob/develop/LICENSE` }
					]
				}
			],
			copyright: `Copyright © ${new Date().getFullYear()} Ever Co. LTD. Released under the Apache License 2.0.`
		},

		prism: {
			theme: prismThemes.github,
			darkTheme: prismThemes.dracula,
			additionalLanguages: ['toml', 'bash', 'json', 'yaml', 'rust', 'docker', 'ini']
		}
	},

	/**
	 * Consumed by the swizzled Footer (`src/theme/Footer`). Hosts come from the
	 * HOSTS map above so the base-domain switch stays a one-liner.
	 */
	customFields: {
		hosts: HOSTS,
		footerData: {
			description:
				'Ever Async — the open-source context layer for async work. Source → Ever Async → Target.',
			socialLinks: [
				{ title: 'GitHub', href: GITHUB_REPO, icon: 'github' },
				{ title: 'Ever Co.', href: 'https://ever.co', icon: 'globe' }
			],
			systemStatus: { status: 'normal', message: 'All systems normal' },
			companyInfo: {
				copyright: `© ${new Date().getFullYear()} Ever Co. LTD. All rights reserved.`,
				disclaimer:
					'Ever®, Ever Async™, Ever Gauzy™, Ever Teams™ and Ever Works™ are trademarks of Ever Co. LTD.',
				legalLinks: [
					{ text: 'Apache License 2.0', href: `${GITHUB_REPO}/blob/develop/LICENSE` },
					{ text: 'Security', href: `${GITHUB_REPO}/blob/develop/SECURITY.md` },
					{ text: 'Contributing', href: `${GITHUB_REPO}/blob/develop/CONTRIBUTING.md` }
				]
			}
		}
	}
};

export default config;
