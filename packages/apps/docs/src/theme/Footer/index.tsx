import React, { type ReactNode } from 'react';
import useDocusaurusContext from '@docusaurus/useDocusaurusContext';
import { useThemeConfig } from '@docusaurus/theme-common';

import { SocialLinks } from './SocialLinks';
import { SystemStatus } from './SystemStatus';
import { ThemeSelector } from './ThemeSelector';
import { FooterLinks, type FooterLinkColumn } from './FooterLinks';
import EverAsyncMark from './EverAsyncMark';

/**
 * Swizzled footer — the Ever house chrome, ported from `ever-works/apps/docs`.
 *
 * Shape: description + socials + status on the left, link columns on the
 * right, then a lower band with the mark, the legal line and the System /
 * Light / Dark theme selector. Content comes from `customFields.footerData`
 * and `themeConfig.footer` in `docusaurus.config.ts`, so no hostname or
 * copyright string is written here.
 */
interface FooterData {
	description: string;
	socialLinks: Array<{ title: string; href: string; icon: string }>;
	systemStatus: { status: 'normal' | 'warning' | 'error'; message: string };
	companyInfo: {
		copyright: string;
		disclaimer: string;
		legalLinks: Array<{ text: string; href: string }>;
	};
}

function Footer(): ReactNode {
	const { siteConfig } = useDocusaurusContext();
	const { footer } = useThemeConfig();

	if (!footer) {
		return null;
	}

	const footerData = siteConfig.customFields?.footerData as FooterData | undefined;
	const links = footer.links || [];

	return (
		<footer className="footer footer--dark border-t border-gray-200 dark:border-[#ffffff17] flex relative z-50 flex-col items-center pt-5 mt-auto">
			<div className="flex flex-col w-full">
				<div className="w-full mx-auto px-4 sm:px-6 max-w-[1400px] flex flex-col mt-12">
					<div className="flex flex-wrap gap-10 justify-center items-start w-full lg:flex-nowrap lg:justify-between">
						{/* Left column: description, socials, status */}
						<div className="flex flex-col gap-y-5 w-full max-w-56">
							{footerData?.description && (
								<p className="text-sm text-gray-600 dark:text-[#94a3b8]">
									{footerData.description}
								</p>
							)}
							{footerData?.socialLinks && <SocialLinks links={footerData.socialLinks} />}
							{footerData?.systemStatus && <SystemStatus {...footerData.systemStatus} />}
						</div>

						<FooterLinks columns={links as FooterLinkColumn[]} />
					</div>
				</div>
			</div>

			{/* Lower band */}
			<div className="py-6 mt-12 w-full">
				<div className="mx-auto px-4 sm:px-6 grid grid-cols-1 gap-6 items-center w-full sm:grid-cols-2 md:grid-cols-4 max-w-[1400px]">
					<div className="flex items-center gap-4 col-span-1 md:col-start-1">
						<EverAsyncMark className="text-gray-300 dark:text-[#ffffff30] dark:hover:text-[#ffffff50] transition-colors duration-300" />
					</div>

					{footerData?.companyInfo && (
						<div className="flex flex-col col-span-2 md:col-start-2 md:row-start-1">
							<div className="flex flex-wrap gap-4 justify-center md:items-center xl:flex-nowrap md:justify-between">
								<span className="text-[11px] sm:text-xs text-[#231645]/50 dark:text-[#94a3b8]">
									{footerData.companyInfo.copyright}
								</span>
								<div className="flex flex-wrap gap-2 items-center lg:flex-nowrap sm:gap-3 md:gap-4">
									{footerData.companyInfo.legalLinks?.map((link, index) => (
										<a
											key={index}
											href={link.href}
											target="_blank"
											rel="noopener noreferrer"
											className="text-[#231645]/50 hover:underline dark:text-[#94a3b8] duration-300 ease-in-out hover:text-gray-900 dark:hover:text-[#e2e8f0] text-[11px] sm:text-xs lg:whitespace-nowrap transition-colors"
										>
											{link.text}
										</a>
									))}
								</div>
							</div>
							<p className="mt-3 text-[10px] text-[#231645]/50 dark:text-[#94a3b8]/60">
								{footerData.companyInfo.disclaimer}
							</p>
						</div>
					)}

					<div className="flex col-span-1 col-start-2 gap-1 items-end md:gap-4 sm:items-center sm:justify-center md:col-start-4 md:row-start-1">
						<ThemeSelector />
					</div>
				</div>
			</div>
		</footer>
	);
}

export default React.memo(Footer);
