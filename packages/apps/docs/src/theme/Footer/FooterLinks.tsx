import React from 'react';
import Link from '@docusaurus/Link';

interface FooterLinkItem {
	label: string;
	to?: string;
	href?: string;
	html?: string;
}

export interface FooterLinkColumn {
	title: string;
	items: FooterLinkItem[];
}

interface FooterLinksProps {
	columns: FooterLinkColumn[];
}

/** Link columns, rendered from `themeConfig.footer.links`. */
export function FooterLinks({ columns }: FooterLinksProps): React.ReactElement {
	return (
		<div className="flex flex-wrap gap-6 justify-center lg:justify-start max-w-[70%] grow">
			{columns.map((column, index) => (
				<div key={index} className="flex flex-col gap-3 min-w-fit basis-36 grow w-fit">
					<strong className="ea-label w-full leading-none">{column.title}</strong>
					<ul className="flex flex-col gap-2 items-start w-full leading-snug list-none pl-0 m-0">
						{column.items.map((item, itemIndex) => {
							if (item.html) {
								return <li key={itemIndex} dangerouslySetInnerHTML={{ __html: item.html }} />;
							}

							const isExternal = Boolean(item.href) && !item.to;
							const url = item.to || item.href || '#';

							return (
								<li key={itemIndex}>
									<Link
										to={url}
										target={isExternal ? '_blank' : undefined}
										rel={isExternal ? 'noopener noreferrer' : undefined}
										className="hover:underline hover:underline-offset-2"
									>
										<span className="inline-flex gap-x-2 items-center text-sm group text-gray-600 hover:text-gray-900 dark:text-[#94a3b8] dark:hover:text-[#e2e8f0]">
											<span>{item.label}</span>
											{isExternal && (
												<svg
													className="align-baseline transition-transform duration-300 ease-in-out size-4 group-hover:translate-x-1"
													xmlns="http://www.w3.org/2000/svg"
													viewBox="0 0 18 18"
													fill="currentColor"
													aria-hidden="true"
												>
													<polygon points="9 2 9 3 14.3 3 6.4 10.9 7.1 11.6 15 3.7 15 9 16 9 16 2 9 2" />
													<polygon points="15 13 15 15 3 15 3 3 5 3 5 2 2 2 2 3 2 15 2 16 16 16 16 15 16 13 15 13" />
												</svg>
											)}
										</span>
									</Link>
								</li>
							);
						})}
					</ul>
				</div>
			))}
		</div>
	);
}
