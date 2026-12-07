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
				'Your coding agent pays for everything it loads before you type a word. Agent GC measures it, shows where it goes, and switches off what you do not use.',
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
						{ label: 'agent-gc run', slug: 'features/run' },
						{ label: 'Session hooks', slug: 'features/session-hooks' },
						{ label: 'Start cost & context sources', slug: 'features/start-cost' },
						{ label: 'Automatic cleaning', slug: 'features/cleaning' },
						{ label: 'Repository budget', slug: 'features/repo-budget' },
						{ label: 'agent-gc top', slug: 'features/top' },
						{ label: 'agent-gc heap', slug: 'features/heap' },
						{ label: 'agent-gc sched', slug: 'features/sched' },
						{ label: 'Supported agents', slug: 'features/agents' },
					],
				},
				{ label: 'How it works', slug: 'how-it-works' },
				{ label: 'CLI reference', slug: 'cli' },
			],
		}),
	],
});
