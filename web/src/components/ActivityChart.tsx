import { useId, useMemo, useState } from "react";
import { Area, AreaChart, CartesianGrid, ReferenceArea, ResponsiveContainer, Tooltip, XAxis, YAxis } from "recharts";

import { epoch } from "../lib/format";
import { hhmm, shownIndex, windowEnd } from "../lib/view";

/**
 * One measure over the day: trades or quote updates per minute, in the theme's chart colour.
 * Dragging across it picks a window of the day.
 */
export function ActivityChart({
  title,
  points,
  onPick,
}: {
  title: string;
  points: { t: string; n: number }[];
  onPick: (start: string, end: string) => void;
}) {
  const gradient = `fill-${useId().replace(/[^a-zA-Z0-9]/g, "")}`;
  const data = useMemo(() => points.map((p) => ({ t: epoch(p.t), v: Number(p.n) })), [points]);
  const [active, setActive] = useState<number | null>(null);
  const [drag, setDrag] = useState<{ from: number; to: number } | null>(null);
  // New points (another window, day or feed) invalidate indices into the old ones.
  const [seen, setSeen] = useState(points);
  if (seen !== points) {
    setSeen(points);
    setActive(null);
    setDrag(null);
  }

  if (data.length === 0) {
    return (
      <div className="flex h-[150px] items-center justify-center rounded-medium border border-dashed border-rule text-xs text-muted">
        Nothing taken in for this window yet
      </div>
    );
  }

  const shown = data[shownIndex(active, data.length)];
  const ticks = [0, 1 / 3, 2 / 3, 1].map((part) => data[Math.round(part * (data.length - 1))].t);
  const indexAt = (state: { activeTooltipIndex?: unknown }) => {
    const i = Number(state.activeTooltipIndex);
    return Number.isInteger(i) ? i : null;
  };

  return (
    <div className="min-w-0 select-none">
      <div className="mb-1.5 flex items-baseline justify-between gap-2">
        <span className="text-xs font-medium text-muted">
          {title} <span className="font-normal text-faint">· drag to pick a window</span>
        </span>
        <span className="font-mono text-xs tabular-nums text-ink">
          {shown.v.toLocaleString("en-GB")} <span className="text-faint">{hhmm(shown.t)} UTC</span>
        </span>
      </div>
      <div className="h-[120px] cursor-crosshair">
        <ResponsiveContainer width="100%" height="100%">
          <AreaChart
            data={data}
            margin={{ top: 4, right: 0, bottom: 0, left: 0 }}
            accessibilityLayer
            onMouseDown={(state) => {
              const i = indexAt(state);
              if (i !== null) setDrag({ from: i, to: i });
            }}
            onMouseMove={(state) => {
              const i = indexAt(state);
              setActive(state.isTooltipActive ? i : null);
              if (drag && i !== null) setDrag({ ...drag, to: i });
            }}
            onMouseUp={() => {
              if (drag && drag.from !== drag.to) {
                const [a, b] = [Math.min(drag.from, drag.to), Math.max(drag.from, drag.to)];
                onPick(hhmm(data[a].t), windowEnd(data[b].t));
              }
              setDrag(null);
            }}
            onMouseLeave={() => {
              setActive(null);
              setDrag(null);
            }}
          >
            <defs>
              <linearGradient id={gradient} x1="0" x2="0" y1="0" y2="1">
                <stop offset="0%" stopColor="var(--chart-line)" stopOpacity="var(--chart-fill)" />
                <stop offset="100%" stopColor="var(--chart-line)" stopOpacity={0} />
              </linearGradient>
            </defs>
            <CartesianGrid vertical={false} stroke="var(--rule)" />
            <XAxis dataKey="t" type="number" domain={["dataMin", "dataMax"]} hide />
            <YAxis hide />
            <Tooltip cursor={{ stroke: "var(--faint)", strokeWidth: 1 }} content={() => null} isAnimationActive={false} />
            {drag && drag.from !== drag.to && drag.from < data.length && drag.to < data.length && (
              <ReferenceArea x1={data[drag.from].t} x2={data[drag.to].t} fill="var(--faint)" fillOpacity={0.12} strokeOpacity={0} />
            )}
            <Area
              type="linear"
              dataKey="v"
              stroke="var(--chart-line)"
              strokeWidth={1.5}
              fill={`url(#${gradient})`}
              dot={false}
              activeDot={{ r: 4, fill: "var(--chart-line)", stroke: "var(--panel)", strokeWidth: 2 }}
              isAnimationActive={false}
            />
          </AreaChart>
        </ResponsiveContainer>
      </div>
      <div className="mt-1.5 flex justify-between font-mono text-[11px] text-faint">
        {ticks.map((t, index) => (
          <span key={`${t}-${index}`}>{hhmm(t)}</span>
        ))}
      </div>
    </div>
  );
}
