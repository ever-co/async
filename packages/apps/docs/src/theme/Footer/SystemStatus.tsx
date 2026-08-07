import React from 'react';

interface SystemStatusProps {
	status: 'normal' | 'warning' | 'error';
	message: string;
}

/** Pill + pulsing dot. Status colours come from the design-system accents. */
export function SystemStatus({ status, message }: SystemStatusProps): React.ReactElement {
	const dot = {
		normal: 'bg-[#05df72]',
		warning: 'bg-[#f59e0b]',
		error: 'bg-[#ef4444]'
	} as const;

	return (
		<div className="relative flex w-fit items-center gap-x-2 overflow-hidden rounded-full border border-gray-200 dark:border-[#ffffff17] pl-3 pr-4 py-2 bg-white dark:bg-[#ffffff08]">
			<span
				className={`relative flex items-center justify-center w-2.5 h-2.5 rounded-full ${dot[status]}/40`}
			>
				<span
					className={`absolute animate-pulse-scale w-1.5 h-1.5 rounded-full ${dot[status]} opacity-70`}
				/>
			</span>
			<span className="text-[11px] whitespace-nowrap text-gray-900 dark:text-[#e2e8f0]">
				{message}
			</span>
		</div>
	);
}
