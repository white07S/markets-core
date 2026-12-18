import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";

import { RawTable } from "./Tables";

describe("RawTable", () => {
  it("puts each file's lines under that file's own header", () => {
    const html = renderToStaticMarkup(
      <RawTable
        data={{
          total: 2,
          parts: [
            { columns: ["time", "price", "isin"], rows: [["10:00", "1.5", "ZZ0000000001"]] },
            { columns: ["isin", "time", "price"], rows: [["ZZ0000000001", "10:01", "1.6"]] },
          ],
          next: null,
          prev: null,
          last: "end",
        }}
      />,
    );
    const sections = [...html.matchAll(/<tbody>(.*?)<\/tbody>/g)].map((m) =>
      [...m[1].matchAll(/<t[hd][^>]*>(.*?)<\/t[hd]>/g)].map((c) => c[1]),
    );
    expect(sections).toEqual([
      ["time", "price", "isin", "10:00", "1.5", "ZZ0000000001"],
      ["isin", "time", "price", "ZZ0000000001", "10:01", "1.6"],
    ]);
  });
});
