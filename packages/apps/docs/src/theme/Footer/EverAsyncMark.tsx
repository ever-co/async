import React from 'react';

interface Props {
	className?: string;
}

/**
 * The Ever Async mark for the footer's lower band.
 *
 * Two arcs offset in time around a still centre — "Source → Ever Async →
 * Target", where the two ends never have to be online together. Drawn in
 * `currentColor` so the footer controls its own weight.
 */
export default function EverAsyncMark({ className = '' }: Props): React.ReactElement {
	return (
		<span className={`inline-flex items-center gap-2 ${className}`}>
			<svg
				width={28}
				height={28}
				viewBox="0 0 32 32"
				fill="none"
				stroke="currentColor"
				strokeWidth={1.5}
				strokeLinecap="round"
				aria-hidden="true"
			>
				<path d="M16 4a12 12 0 0 1 11.3 8" />
				<path d="M16 28A12 12 0 0 1 4.7 20" />
				<path d="M27.3 12h-5.1M4.7 20h5.1" />
				<circle cx="16" cy="16" r="3" />
			</svg>
			<span className="text-[13px] font-semibold tracking-tight">Ever Async</span>
		</span>
	);
}
