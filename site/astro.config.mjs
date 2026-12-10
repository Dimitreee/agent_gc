// @ts-check
import { defineConfig } from 'astro/config';
import starlight from '@astrojs/starlight';
import starlightLinksValidator from 'starlight-links-validator';
import mermaid from 'astro-mermaid';

export default defineConfig({
	site: 'https://dimitreee.github.io',
	base: '/agent_gc',
	integrations: [
		// Must come before Starlight so ```mermaid fences become diagrams.
		mermaid({ theme: 'neutral', autoTheme: true }),
		starlight({
			title: 'Agent GC',
			description:
				'Find where your coding agents waste tokens across Claude Code, Antigravity (agy), and Hermes — switch off unused sources, and clean up what agents leave behind.',
			social: [{ icon: 'github', label: 'GitHub', href: 'https://github.com/Dimitreee/agent_gc' }],
			customCss: ['./src/styles/custom.css'],
			head: [
				{ tag: 'meta', attrs: { property: 'og:image', content: 'https://dimitreee.github.io/agent_gc/og.png' } },
				{ tag: 'meta', attrs: { name: 'twitter:image', content: 'https://dimitreee.github.io/agent_gc/og.png' } },
				{ tag: 'meta', attrs: { name: 'twitter:card', content: 'summary_large_image' } },
			],
			plugins: [starlightLinksValidator()],
			sidebar: [
				{ label: 'Quick start', slug: 'quick-start' },
				{ label: 'Install', slug: 'install' },
				{
					label: 'Features',
					items: [
						{ label: 'agc audit', slug: 'features/audit' },
						{ label: 'Start cost & context sources', slug: 'features/start-cost' },
						{ label: 'agc run', slug: 'features/run' },
						{ label: 'Session hooks', slug: 'features/session-hooks' },
						{ label: 'Automatic cleaning', slug: 'features/cleaning' },
						{ label: 'Repository budget', slug: 'features/repo-budget' },
						{ label: 'agc top', slug: 'features/top' },
						{ label: 'agc heap', slug: 'features/heap' },
						{ label: 'agc sched', slug: 'features/sched' },
						{ label: 'Supported agents', slug: 'features/agents' },
					],
				},
				{ label: 'How it works', slug: 'how-it-works' },
				{ label: 'CLI reference', slug: 'cli' },
			],
		}),
	],
});
