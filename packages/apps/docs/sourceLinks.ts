type LinkNode = {
	type: string;
	url?: string;
	identifier?: string;
	children?: LinkNode[];
};

/** Keep source references readable without advertising an inaccessible target. */
export function sourceLinks(options: { publicSource: boolean; repository: string }) {
	const repository = new URL(options.repository);
	const isSourceLink = (value?: string) => {
		try {
			const url = new URL(value ?? '');
			return url.origin === repository.origin && (
				url.pathname === repository.pathname ||
				url.pathname.startsWith(`${repository.pathname}/`)
			);
		} catch { return false; }
	};
	return (tree: LinkNode) => {
		if (options.publicSource) return;
		const sourceDefinitions = new Set<string>();
		function collect(node: LinkNode) {
			if (node.type === 'definition' && node.identifier && isSourceLink(node.url)) {
				sourceDefinitions.add(node.identifier);
			}
			node.children?.forEach(collect);
		}
		function visit(node: LinkNode) {
			if (!node.children) return;
			node.children = node.children.flatMap((child) => {
				visit(child);
				const source = (child.type === 'link' && isSourceLink(child.url)) ||
					(child.type === 'linkReference' && sourceDefinitions.has(child.identifier ?? ''));
				return source ? (child.children ?? []) : [child];
			});
		}
		collect(tree);
		visit(tree);
	};
}
