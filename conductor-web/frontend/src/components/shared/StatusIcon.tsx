interface StatusIconProps {
  status: string;
  /** Icon size: `md` is 16px, `sm` is 14px. */
  size?: "md" | "sm";
  /** Show `pending` as the animated running dot instead of an empty circle. */
  pendingAnimated?: boolean;
}

/**
 * Status glyph shared by the run tree, the run detail page and fan-out item lists, so a
 * status (including `stopped`, an amber square) looks the same wherever it appears.
 */
export function StatusIcon({ status, size = "md", pendingAnimated = false }: StatusIconProps) {
  const dim = size === "sm" ? "w-3.5 h-3.5" : "w-4 h-4";
  if (status === "completed") {
    return (
      <svg className={`${dim} text-green-500 shrink-0`} viewBox="0 0 16 16" fill="currentColor">
        <path d="M13.78 4.22a.75.75 0 0 1 0 1.06l-7.25 7.25a.75.75 0 0 1-1.06 0L2.22 9.28a.75.75 0 0 1 1.06-1.06L6 10.94l6.72-6.72a.75.75 0 0 1 1.06 0Z" />
      </svg>
    );
  }
  if (status === "failed" || status === "cancelled") {
    return (
      <svg className={`${dim} text-red-500 shrink-0`} viewBox="0 0 16 16" fill="currentColor">
        <path d="M3.72 3.72a.75.75 0 0 1 1.06 0L8 6.94l3.22-3.22a.75.75 0 1 1 1.06 1.06L9.06 8l3.22 3.22a.75.75 0 1 1-1.06 1.06L8 9.06l-3.22 3.22a.75.75 0 0 1-1.06-1.06L6.94 8 3.72 4.78a.75.75 0 0 1 0-1.06Z" />
      </svg>
    );
  }
  if (status === "stopped") {
    return (
      <svg className={`${dim} text-amber-500 shrink-0`} viewBox="0 0 16 16" fill="currentColor">
        <rect x="4" y="4" width="8" height="8" rx="1" />
      </svg>
    );
  }
  if (status === "running" || status === "waiting" || (pendingAnimated && status === "pending")) {
    return (
      <span className={`relative flex ${dim} shrink-0`}>
        <span className="absolute inset-0.5 rounded-full bg-amber-400/30 animate-ping" style={{ animationDuration: "2s" }} />
        <span className={`relative inline-flex ${dim} items-center justify-center`}>
          <span className="w-2 h-2 rounded-full bg-amber-500" />
        </span>
      </span>
    );
  }
  if (status === "skipped") {
    return (
      <svg className={`${dim} text-gray-400 shrink-0`} viewBox="0 0 16 16" fill="currentColor">
        <path d="M1.5 4.5a.75.75 0 0 1 1.28-.53l4.72 4.72 4.72-4.72a.75.75 0 1 1 1.06 1.06l-5.25 5.25a.75.75 0 0 1-1.06 0L1.72 5.03a.75.75 0 0 1-.22-.53Z" />
      </svg>
    );
  }
  // pending
  return <span className={`${dim} rounded-full border-2 border-gray-300 shrink-0`} />;
}
