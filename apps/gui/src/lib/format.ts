import type { PaceStatus, WindowKind } from "../generated";

export function formatDurationCompact(totalSecs: number): string {
  if (totalSecs < 60) {
    return "<1m";
  }
  const days = Math.floor(totalSecs / 86_400);
  const hours = Math.floor((totalSecs % 86_400) / 3_600);
  const mins = Math.floor((totalSecs % 3_600) / 60);

  if (days > 0) {
    return `${days}d ${hours}h`;
  }
  if (hours > 0) {
    return `${hours}h ${String(mins).padStart(2, "0")}m`;
  }
  return `${mins}m`;
}

export function formatWindowLabel(kind: WindowKind): string {
  switch (kind) {
    case "rolling_5h":
      return "5h";
    case "weekly_7d":
      return "7d";
    case "monthly":
      return "30d";
    case "daily_api":
      return "Day";
  }
}

export function formatPaceVerdict(pace: PaceStatus): string {
  switch (pace.kind) {
    case "on_pace":
      return "on pace";
    case "burning_hot":
      return `out in ~${formatDurationCompact(pace.projected_exhaustion_secs)}`;
    case "exhausted":
      return "exhausted";
    case "unknown":
      return "unknown";
  }
}
