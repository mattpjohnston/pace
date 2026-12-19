import type { PaceStatus, WindowKind } from "../generated";

/** Mirrors `pace_core::Ratio::clamped` parts-per-million conversion (`0..=1_000_000`). */
export function ratioToPpm(value: number): number {
  if (!Number.isFinite(value) || value <= 0) {
    return 0;
  }
  if (value >= 1) {
    return 1_000_000;
  }
  return Math.min(999_999, Math.max(1, Math.floor(value * 1_000_000 + 0.5)));
}

/** Mirrors `pace_core::Ratio::percent_rounded` (`0..=100`, capping `< 1.0` at `99`). */
export function ratioToPercentRounded(value: number): number {
  const ppm = ratioToPpm(value);
  if (ppm >= 1_000_000) {
    return 100;
  }
  return Math.min(99, Math.floor((ppm + 5_000) / 10_000));
}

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

export function formatDurationOpt(totalSecs: number | null): string {
  if (totalSecs === null) {
    return "—";
  }
  return formatDurationCompact(totalSecs);
}

export function formatWindowLabel(kind: WindowKind, poolLabel: string | null): string {
  const base = (() => {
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
  })();
  return poolLabel ? `${base}·${poolLabel}` : base;
}

export function formatPaceVerdict(pace: PaceStatus, usedRatio?: number): string {
  switch (pace.kind) {
    case "on_pace":
      return "on pace";
    case "burning_hot":
      return `out in ~${formatDurationCompact(pace.projected_exhaustion_secs)}`;
    case "exhausted":
      return "exhausted";
    case "unknown":
      return usedRatio !== undefined && usedRatio <= 0 ? "idle" : "reset unknown";
  }
}

export function formatFreshness(capturedAtUnix: number, nowUnix: number): string {
  const age = Math.max(0, nowUnix - capturedAtUnix);
  if (age < 15) {
    return "now";
  }
  if (age < 60) {
    return `${age}s ago`;
  }
  return `${formatDurationCompact(age)} ago`;
}
