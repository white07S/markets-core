import { renderToString } from "react-dom/server";
import { describe, expect, it } from "vitest";

import { gapSpans } from "../lib/view";
import { ActivityChart } from "./ActivityChart";

const at = (iso: string) => Date.parse(iso) / 1000;
const minute = (hhmm: string) => at(`2026-01-05T${hhmm}:00Z`);

/** The chart's text as a reader sees it (the plot itself is not drawn without a browser). */
function text(props: Parameters<typeof ActivityChart>[0]) {
  return renderToString(<ActivityChart {...props} />)
    .replace(/<[^>]+>/g, " ")
    .replace(/\s+/g, " ");
}

const pick = () => {};

describe("ActivityChart", () => {
  it("keeps a minute's count when it has no file, and says so beside it", () => {
    // Trades published in the minute after their file's are counted in a minute that may have no file.
    const shown = text({
      title: "Trades per minute",
      points: [{ t: "2026-01-05T10:00:00Z", n: 3 }],
      gaps: gapSpans("2026-01-05", [{ from: "10:00:00", to: "10:00:00" }]),
      span: { from: minute("10:00"), to: minute("10:00") },
      onPick: pick,
    });
    expect(shown).toMatch(/(^|\D)3(\D|$)/);
    expect(shown).toContain("no file");
  });

  it("marks gaps before the first and after the last minute with data", () => {
    const shown = text({
      title: "Trades per minute",
      points: [
        { t: "2026-01-05T10:02:00Z", n: 5 },
        { t: "2026-01-05T10:03:00Z", n: 4 },
      ],
      gaps: gapSpans("2026-01-05", [
        { from: "10:00:00", to: "10:01:00" },
        { from: "10:04:00", to: "10:05:00" },
      ]),
      span: { from: minute("10:00"), to: minute("10:05") },
      onPick: pick,
    });
    expect(shown).toContain("no file");
    expect(shown).toContain("10:05 UTC");
  });

  it("shows a window that lies wholly in a gap as a gap, not as nothing taken in", () => {
    const shown = text({
      title: "Trades per minute",
      points: [],
      gaps: gapSpans("2026-01-05", [{ from: "10:00:00", to: "10:05:00" }]),
      span: { from: minute("10:01"), to: minute("10:03") },
      onPick: pick,
    });
    expect(shown).not.toContain("Nothing taken in");
    expect(shown).toContain("no file");
  });

  it("labels each minute of a short window once", () => {
    const shown = text({
      title: "Trades per minute",
      points: [
        { t: "2026-01-05T10:00:00Z", n: 1 },
        { t: "2026-01-05T10:01:00Z", n: 2 },
      ],
      gaps: [],
      span: { from: minute("10:00"), to: minute("10:01") },
      onPick: pick,
    });
    expect(shown.match(/10:00/g)).toHaveLength(1);
  });
});
