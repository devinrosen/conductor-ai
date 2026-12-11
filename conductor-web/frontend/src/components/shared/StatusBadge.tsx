const colors: Record<string, string> = {
  active: "bg-green-100 text-green-700",
  merged: "bg-blue-100 text-blue-700",
  abandoned: "bg-gray-100 text-gray-600",
  open: "bg-green-100 text-green-700",
  closed: "bg-red-100 text-red-700",
  completed: "bg-green-100 text-green-800",
  failed: "bg-red-100 text-red-800",
  cancelled: "bg-gray-100 text-gray-800",
  running: "bg-yellow-100 text-yellow-800",
  waiting_for_feedback: "bg-yellow-100 text-yellow-800",
  idle: "bg-sky-100 text-sky-800",
  stopped: "bg-amber-100 text-amber-800",
};

/**
 * A `stopped` workflow run, or a legacy failed run that stopped on purpose (`stopReason`
 * set), shows as "stopped", with the reason as a tooltip, so it doesn't look like a crash.
 */
export function StatusBadge({ status, stopReason }: { status: string; stopReason?: string | null }) {
  const stopped = status === "stopped" || (status === "failed" && !!stopReason);
  const label = stopped ? "stopped" : status;
  const color = colors[label] ?? "bg-gray-100 text-gray-600";
  return (
    <span
      className={`inline-block px-2 py-0.5 text-xs font-medium rounded-full ${color}`}
      title={stopped ? (stopReason ?? undefined) : undefined}
    >
      {label}
    </span>
  );
}
