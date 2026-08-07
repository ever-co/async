import React from 'react';
import { useColorMode } from '@docusaurus/theme-common';

/**
 * Two-slot light/dark switch — the same control the Ever Works footer uses.
 *
 * Docusaurus already owns theme state (it writes the `data-theme` attribute and
 * persists the choice), so this component only reads and sets it. The
 * `<html class="dark">` bootstrap script the design system describes is what
 * Docusaurus's own inline head script does; re-adding one here would race it.
 */
export function ThemeToggle(): React.ReactElement {
	const { colorMode, setColorMode } = useColorMode();
	const isDark = colorMode === 'dark';

	return (
		<button
			onClick={() => setColorMode(isDark ? 'light' : 'dark')}
			className="flex gap-2 items-center p-1 rounded-full bg-[#e2e8f0] dark:bg-[#ffffff08] border border-transparent dark:border-[#ffffff17] max-h-fit"
			aria-label={`Switch to ${isDark ? 'light' : 'dark'} mode`}
			type="button"
		>
			<span
				className={`w-7 h-7 rounded-full flex items-center justify-center transition-colors ${
					!isDark ? 'bg-white text-[#0f172a]' : 'bg-transparent text-[#94a3b8]'
				}`}
			>
				<svg
					className="w-[18px] h-[18px]"
					viewBox="0 0 24 24"
					fill="none"
					stroke="currentColor"
					strokeWidth={1.5}
					aria-hidden="true"
				>
					<circle cx="12" cy="12" r="4.5" />
					<path
						strokeLinecap="round"
						d="M12 2.5v2M12 19.5v2M2.5 12h2M19.5 12h2M5.2 5.2l1.4 1.4M17.4 17.4l1.4 1.4M18.8 5.2l-1.4 1.4M6.6 17.4l-1.4 1.4"
					/>
				</svg>
			</span>

			<span
				className={`w-7 h-7 rounded-full flex items-center justify-center transition-colors ${
					isDark ? 'bg-[#1e293b] text-[#e2e8f0]' : 'bg-transparent text-[#475569]'
				}`}
			>
				<svg
					className="w-[18px] h-[18px]"
					viewBox="0 0 24 24"
					fill="none"
					stroke="currentColor"
					strokeWidth={1.5}
					aria-hidden="true"
				>
					<path
						strokeLinecap="round"
						strokeLinejoin="round"
						d="M21 12.8A9 9 0 1111.2 3a7 7 0 009.8 9.8z"
					/>
				</svg>
			</span>
		</button>
	);
}
