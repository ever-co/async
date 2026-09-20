/** Each hosted environment has its own website, dashboard, API, and docs. */
export function resolveHosts(baseDomain = 'ever.co', environment = 'prod') {
	if (!['dev', 'stage', 'prod'].includes(environment)) {
		throw new Error(`Unknown Async environment: ${environment}. Use dev, stage, or prod.`);
	}
	const suffix = environment === 'prod' ? '' : `-${environment}`;
	const ownsApex = baseDomain !== 'ever.co';
	const sub = (name: string) => ownsApex
		? `${name}${suffix}.${baseDomain}`
		: `${name}-async${suffix}.${baseDomain}`;
	return {
		website: ownsApex ? (suffix ? `${environment}.${baseDomain}` : baseDomain) : `async${suffix}.${baseDomain}`,
		app: sub('app'),
		api: sub('api'),
		docs: sub('docs')
	};
}

type LinkNode = { type: string; url?: string; children?: LinkNode[] };

/** Adapt navigation links, leaving literal production examples in code intact. */
export function environmentLinks(hosts: ReturnType<typeof resolveHosts>) {
	const production = resolveHosts();
	const replacements = new Map(Object.keys(production).map((key) => {
		const role = key as keyof typeof production;
		return [production[role], hosts[role]];
	}));
	return (tree: LinkNode) => {
		function visit(node: LinkNode) {
			if ((node.type === 'link' || node.type === 'definition') && node.url) {
				try {
					const url = new URL(node.url);
					const hostname = replacements.get(url.hostname);
					if (url.protocol === 'https:' && hostname) {
						url.hostname = hostname;
						node.url = url.toString();
					}
				} catch { /* Relative docs links keep Docusaurus's normal resolution. */ }
			}
			node.children?.forEach(visit);
		}
		visit(tree);
	};
}
