import { createTheme, Vela } from "@luxalgo/vela";
import { useTheme } from "next-themes";
import { useEffect, useMemo, useRef } from "react";

import type { Candle } from "../lib/api";
import { epoch } from "../lib/format";
import { useCssVar } from "../lib/cssVar";

/**
 * Candles drawn by Vela (@luxalgo/vela). Its colours are the theme's variables, read at run time,
 * so a deployment's theme restyles it too; --candle-up and --candle-down must be #rrggbb, since
 * the volume bars add an alpha to them. Vela's attribution mark stays on, as its licence asks.
 */
export const INTERVALS = [
  { value: "1m", label: "1m", vela: "1" },
  { value: "5m", label: "5m", vela: "5" },
  { value: "15m", label: "15m", vela: "15" },
  { value: "30m", label: "30m", vela: "30" },
  { value: "1h", label: "1h", vela: "60" },
] as const;

export function CandleChart({ candles, interval }: { candles: Candle[]; interval: string }) {
  const host = useRef<HTMLDivElement>(null);
  const { resolvedTheme } = useTheme();
  const colours = {
    background: useCssVar("--panel"),
    text: useCssVar("--muted"),
    grid: useCssVar("--rule"),
    up: useCssVar("--candle-up"),
    down: useCssVar("--candle-down"),
    accent: useCssVar("--accent"),
    font: useCssVar("--font-ui"),
  };
  const key = JSON.stringify(colours);
  const bars = useMemo(
    () =>
      candles.map((c) => ({ time: epoch(c.t) * 1000, open: c.open, high: c.high, low: c.low, close: c.close, volume: c.volume ?? 0 })),
    [candles],
  );

  useEffect(() => {
    if (!host.current || bars.length === 0) return;
    const theme = createTheme({
      base: resolvedTheme === "dark" ? "dark" : "light",
      colors: { background: colours.background, text: colours.text, grid: colours.grid, border: colours.grid, up: colours.up, down: colours.down, accent: colours.accent },
      font: colours.font,
    });
    const chart = new Vela(host.current, {
      data: bars,
      timeframe: INTERVALS.find((i) => i.value === interval)?.vela ?? "1",
      theme,
      upColor: colours.up,
      downColor: colours.down,
      drawings: false,
      volume: false,
      height: "100%",
      animations: { intro: false },
    });
    // Volume in the candles' own colours, not Vela's default green and red.
    chart.addNativeIndicator("volume", { inputs: { upColor: `${colours.up}66`, downColor: `${colours.down}66` } });
    return () => chart.destroy();
    // `colours` is captured through `key`.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [bars, interval, key, resolvedTheme]);

  if (bars.length === 0) {
    return (
      <div className="flex h-[320px] items-center justify-center rounded-medium border border-dashed border-rule text-xs text-muted">
        No prices for this instrument in this window
      </div>
    );
  }
  return <div ref={host} className="h-[320px] w-full overflow-hidden rounded-medium" />;
}
