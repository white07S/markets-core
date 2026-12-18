# market-query

Answers a request without the caller knowing where the data lives.

## What it will hold

- **The request**: series or universe, half-open UTC range, columns, resolution, time basis,
  knowledge cutoff, adjustment policy, rule and calendar versions, completeness requirement.
- **Routing** (§8): recent store only, a pinned release only, or a release plus the tail
  B+1 … Q, with a lease that protects the release during the scan.
- **The archive side**: DuckLake releases, verification and the release pointer (§9).

## Rules

- A strict request fails on a gap or a missing file; it never fills one silently.
- An older release is never mixed with an arbitrary newer tail.
