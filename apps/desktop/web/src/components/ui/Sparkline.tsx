interface SparklineProps {
  values: number[];
  strokeColor: string;
  fillId: string;
  height?: number;
}

/** 轻量纯 SVG 实时速率波形图（用于传输中心速度仪表卡） */
export function Sparkline({
  values,
  strokeColor,
  fillId,
  height = 36,
}: SparklineProps) {
  const width = 140;
  const pts = values.length >= 2 ? values : [0, 0];
  const maxVal = Math.max(1, ...pts);

  const coords = pts.map((v, idx) => {
    const x = (idx / (pts.length - 1)) * width;
    const y = height - 4 - (v / maxVal) * (height - 8);
    return { x, y };
  });

  const linePath = coords
    .map((p, i) => `${i === 0 ? 'M' : 'L'} ${p.x.toFixed(1)} ${p.y.toFixed(1)}`)
    .join(' ');
  const areaPath = `${linePath} L ${width} ${height} L 0 ${height} Z`;

  return (
    <svg
      viewBox={`0 0 ${width} ${height}`}
      className="h-9 w-28 shrink-0 overflow-visible"
      preserveAspectRatio="none"
    >
      <defs>
        <linearGradient id={fillId} x1="0" y1="0" x2="0" y2="1">
          <stop offset="0%" stopColor={strokeColor} stopOpacity="0.35" />
          <stop offset="100%" stopColor={strokeColor} stopOpacity="0.02" />
        </linearGradient>
      </defs>
      <path d={areaPath} fill={`url(#${fillId})`} />
      <path
        d={linePath}
        fill="none"
        stroke={strokeColor}
        strokeWidth="1.8"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}
