// Post-build guards for the docs site. Exits 1 on the first failed rule.
import { existsSync, readdirSync, readFileSync, statSync } from 'node:fs';
import { join, relative } from 'node:path';

const DIST = new URL('../dist/', import.meta.url).pathname;
const BASE = '/agent_gc/';

function walk(dir, out = new Map()) {
	for (const name of readdirSync(dir)) {
		const p = join(dir, name);
		if (statSync(p).isDirectory()) walk(p, out);
		else if (p.endsWith('.html')) out.set(relative(DIST, p), readFileSync(p, 'utf8'));
	}
	return out;
}

/** @type {{ name: string, test: (files: Map<string, string>) => string | null }[]} */
const rules = [
	{
		name: 'no-third-party',
		test(files) {
			const banned = /googletagmanager|google-analytics|plausible|fonts\.googleapis|fonts\.gstatic/;
			const remoteScript = /<script[^>]*\ssrc="https?:/;
			const remoteStyle = /<link[^>]*rel="stylesheet"[^>]*href="https?:/;
			for (const [path, html] of files) {
				if (banned.test(html)) return `${path}: analytics or remote font host`;
				if (remoteScript.test(html)) return `${path}: remote <script src>`;
				if (remoteStyle.test(html)) return `${path}: remote stylesheet`;
			}
			return null;
		},
	},
	{
		name: 'base-path',
		test(files) {
			const rootRef = /\s(?:href|src)="(\/[^"]*)"/g;
			for (const [path, html] of files) {
				for (const [, url] of html.matchAll(rootRef)) {
					if (!url.startsWith(BASE) && !url.startsWith('//')) return `${path}: ${url} is outside ${BASE}`;
				}
			}
			return null;
		},
	},
	{
		name: 'landing-numbers',
		test(files) {
			const html = files.get('index.html') ?? '';
			for (const needle of ['npx agent-gc-cli', 'agc audit', '68k', '31k', '−55%', 'agc scan']) {
				if (!html.includes(needle)) return `index.html: missing "${needle}"`;
			}
			return null;
		},
	},
	{
		name: 'newcomer-path',
		test(files) {
			const home = files.get('index.html') ?? '';
			const qs = files.get('quick-start/index.html') ?? '';
			// Permanent install must be offered alongside zero-install npx.
			if (!home.includes('npm i -g agent-gc-cli')) return 'index.html: npm tab must be "npm i -g agent-gc-cli"';
			if (!home.includes('npx agent-gc-cli')) return 'index.html: missing zero-install "npx agent-gc-cli"';
			if (!qs.includes('npx agent-gc-cli')) return 'quick-start: missing zero-install "npx agent-gc-cli"';
			if (!qs.includes('agc tui')) return 'quick-start: terminal screen command must be "agc tui"';
			// A source switched off by hand comes back with toggle, not restore.
			const back = qs.indexOf('Let it run on its own');
			if (back < 0 || qs.indexOf('agc restore') < back) return 'quick-start: agc restore must only appear under automatic mode';
			if (!/agc toggle \S+ \S+ on/.test(qs.replace(/<[^>]+>/g, ''))) return 'quick-start: missing how to switch a source back on (agc toggle … on)';
			// Removed items expire (README: a day / a week).
			if (!home.includes('can be brought back for a while')) return 'index.html: restore promise must say "for a while"';
			return null;
		},
	},
	{
		name: 'diagrams-render',
		test(files) {
			// Mermaid fences must become diagrams, not code blocks.
			for (const [path, html] of files) {
				if (html.includes('data-language="mermaid"')) return `${path}: mermaid shown as a code block`;
			}
			const html = files.get('how-it-works/index.html') ?? '';
			const n = (html.match(/<pre class="mermaid"/g) ?? []).length;
			if (n !== 4) return `how-it-works: expected 4 diagrams, found ${n}`;
			return null;
		},
	},
	{
		name: 'narrow-tables',
		test(files) {
			// The content column is ~640px; tables wider than 6 columns squeeze into tall, unreadable rows.
			for (const [path, html] of files) {
				for (const [head] of html.matchAll(/<thead>[\s\S]*?<\/thead>/g)) {
					const cols = (head.match(/<th[\s>]/g) ?? []).length;
					if (cols > 6) return `${path}: table with ${cols} columns (max 6) — move long text out of the table`;
				}
			}
			return null;
		},
	},
	{
		name: 'cli-complete',
		test(files) {
			// Every command in USAGE (crates/cli/src/main.rs) must be documented.
			const html = files.get('cli/index.html') ?? '';
			const commands = ['audit', 'tui', 'scan', 'scan --probe', 'run', 'hooks on', 'clean', 'top', 'heap', 'restore', 'log', 'auto on', 'auto switch-off on', 'toggle', 'budget', 'budget repo', 'notify', 'limits on', 'sched on', 'sched release'];
			for (const c of commands) {
				if (!html.includes(`agc ${c}`)) return `cli/index.html: missing "agc ${c}"`;
			}
			return null;
		},
	},
];

const files = existsSync(DIST) ? walk(DIST) : new Map();
if (files.size === 0) {
	console.error('check-dist: dist/ is empty — run npm run build first');
	process.exit(1);
}
for (const rule of rules) {
	const err = rule.test(files);
	if (err) {
		console.error(`check-dist [${rule.name}] ${err}`);
		process.exit(1);
	}
}
console.log(`check-dist: ${rules.length} rules passed on ${files.size} pages`);
