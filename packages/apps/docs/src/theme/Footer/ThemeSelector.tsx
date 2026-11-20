import React, { type ComponentProps } from 'react';
import { useColorMode } from '@docusaurus/theme-common';
import useIsBrowser from '@docusaurus/useIsBrowser';
import IconSystemColorMode from '@theme/Icon/SystemColorMode';
import IconLightMode from '@theme/Icon/LightMode';
import IconDarkMode from '@theme/Icon/DarkMode';

/** `null` is "System": no stored choice, so the page follows the OS theme (prefers-color-scheme). */
type Choice = 'light' | 'dark' | null;

const OPTIONS: ReadonlyArray<{
	choice: Choice;
	label: string;
	Icon: (props: ComponentProps<'svg'>) => React.ReactNode;
}> = [
	{ choice: null, label: 'System theme', Icon: IconSystemColorMode },
	{ choice: 'light', label: 'Light theme', Icon: IconLightMode },
	{ choice: 'dark', label: 'Dark theme', Icon: IconDarkMode }
];

/**
 * System / Light / Dark selector — the three choices the Ever marketing sites
 * offer in their footer, in the track the old two-slot toggle used.
 *
 * Docusaurus already owns theme state (it writes the `data-theme` attribute and
 * persists the choice), so this component only reads and sets it.
 * `setColorMode(null)` forgets the stored choice and goes back to the OS theme.
 *
 * The server can't know the visitor's choice, so nothing is pressed until
 * hydration: the server and the first client render produce the same markup,
 * and the pressed button appears right after.
 */
export function ThemeSelector(): React.ReactElement {
	const isBrowser = useIsBrowser();
	const { colorModeChoice, setColorMode } = useColorMode();

	return (
		<div
			role="group"
			aria-label="Theme"
			className="flex gap-1 items-center p-1 rounded-full bg-[#e2e8f0] dark:bg-[#ffffff08] border border-transparent dark:border-[#ffffff17] max-h-fit"
		>
			{OPTIONS.map(({ choice, label, Icon }) => {
				const pressed = isBrowser && colorModeChoice === choice;
				return (
					<button
						key={choice ?? 'system'}
						type="button"
						aria-label={label}
						title={label}
						aria-pressed={pressed}
						onClick={() => setColorMode(choice)}
						className={`w-7 h-7 p-0 border-0 rounded-full flex items-center justify-center cursor-pointer transition-colors ${
							pressed
								? 'bg-white text-[#0f172a] dark:bg-[#1e293b] dark:text-[#e2e8f0]'
								: 'bg-transparent text-[#475569] hover:text-[#0f172a] dark:text-[#94a3b8] dark:hover:text-[#e2e8f0]'
						}`}
					>
						<Icon className="w-4 h-4" aria-hidden="true" />
					</button>
				);
			})}
		</div>
	);
}
