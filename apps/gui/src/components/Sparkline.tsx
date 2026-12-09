export interface SparklineProps {
  samples: readonly number[];
  label: string;
}

export function Sparkline(props: SparklineProps) {
  const width = 96;
  const height = 18;

  const points = () => {
    const vals = props.samples;
    if (vals.length === 0) return "";
    if (vals.length === 1) {
      const y =
        height -
        (Math.min(Math.max(vals[0] ?? 0, 0), 100) / 100) * (height - 4) -
        2;
      return `0,${y.toFixed(1)} ${width},${y.toFixed(1)}`;
    }
    return vals
      .map((raw, idx) => {
        const x = (idx / (vals.length - 1)) * width;
        const clamped = Math.min(Math.max(raw, 0), 100);
        const y = height - (clamped / 100) * (height - 4) - 2;
        return `${x.toFixed(1)},${y.toFixed(1)}`;
      })
      .join(" ");
  };

  return (
    <svg
      role="img"
      aria-label={props.label}
      viewBox={`0 0 ${width} ${height}`}
      class="h-4.5 w-24 shrink-0 overflow-visible"
    >
      <polyline
        fill="none"
        stroke="var(--muted)"
        stroke-width="1.5"
        stroke-linecap="round"
        stroke-linejoin="round"
        points={points()}
      />
    </svg>
  );
}
