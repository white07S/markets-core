import { useId, useMemo, useState } from "react";
import { Area, AreaChart, CartesianGrid, ReferenceArea, ResponsiveContainer, Tooltip, XAxis, YAxis } from "recharts";

import { epoch } from "../lib/format";
import { chartDomain, everyMinute, gapAreas, hhmm, missingAt, shownIndex, windowEnd, type GapSpan } from "../lib/view";

/**
 * One measure over the day: trades or quote updates per minute, in the theme's chart colour.
 * Dragging across it picks a window of the day. Minutes with no file (`gaps`) are hatched, so a
 * zero there reads as "not known", not as "nothing happened". `span` is the part of the window
 * inside the feed's session: the chart covers it even where no point falls, so gaps at its edges,
 * or a window that is all gap, show.
 */
export function ActivityChart({
  title,
  points,
  gaps = [],
  span = null,
  onPick,
}: {
  title: string;
  points: { t: string; n: number }[];
  gaps?: GapSpan[];
  span?: GapSpan | null;
  onPick: (start: string, end: string) => void;
}) {
  const id = useId().replace(/[^a-zA-Z0-9]/g, "");
  const gradient = `fill-${id}`;
  const hatch = `hatch-${id}`;
  const data = useMemo(() => everyMinute(points.map((p) => ({ t: epoch(p.t), v: Number(p.n) })), span), [points, span]);
  const [active, setActive] = useState<number | null>(null);
  const [drag, setDrag] = useState<{ from: number; to: number } | null>(null);
  // New data (another window, day, feed or session) invalidates indices into the old.
  const [seen, setSeen] = useState(data);
  if (seen !== data) {
    setSeen(data);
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
  const areas = gapAreas(gaps, data[0].t, data[data.length - 1].t);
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
          {areas.length > 0 && (
            <span className="ml-3 inline-flex items-center gap-1.5 font-normal text-faint">
              <svg width="10" height="10" aria-hidden>
                <rect width="10" height="10" fill={`url(#${hatch})`} stroke="var(--faint)" strokeWidth={1} />
              </svg>
              no file
            </span>
          )}
        </span>
        <span className="font-mono text-xs tabular-nums text-ink">
          {/* A count is kept even with no file: trades may be published in the minute after their file's. */}
          {shown.v.toLocaleString("en-GB")}
          {missingAt(gaps, shown.t) && <span className="text-muted"> · no file</span>}{" "}
          <span className="text-faint">{hhmm(shown.t)} UTC</span>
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
              <pattern id={hatch} width="5" height="5" patternUnits="userSpaceOnUse" patternTransform="rotate(45)">
                <line x1="0" y1="0" x2="0" y2="5" stroke="var(--faint)" strokeWidth={1.5} />
              </pattern>
            </defs>
            <CartesianGrid vertical={false} stroke="var(--rule)" />
            <XAxis dataKey="t" type="number" domain={chartDomain(data[0].t, data[data.length - 1].t)} hide />
            <YAxis hide />
            {areas.map((a) => (
              <ReferenceArea key={a.x1} x1={a.x1} x2={a.x2} fill={`url(#${hatch})`} fillOpacity={0.6} strokeOpacity={0} />
            ))}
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
