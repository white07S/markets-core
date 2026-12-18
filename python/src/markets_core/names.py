"""ISIN to name, from OpenFIGI (https://www.openfigi.com/api).

Without a key OpenFIGI takes 25 requests a minute of 10 ISINs each; with one
(names.openfigi_key_env), 25 requests in 6 seconds of 100 each. A name found is kept; an ISIN
OpenFIGI does not know (many OTC derivatives) is marked unknown and asked again after a week.
"""

import time

import httpx
import psycopg

URL = "https://api.openfigi.com/v3/mapping"
# Where several listings come back, prefer the instrument's home market (the ISIN's country),
# then London, then the first. OpenFIGI's exchange codes, by ISIN country.
HOME = {
    "US": "US", "GB": "LN", "IE": "LN", "JE": "LN", "GG": "LN", "IM": "LN", "DE": "GY", "FR": "FP",
    "NL": "NA", "ES": "SM", "IT": "IM", "CH": "SW", "SE": "SS", "DK": "DC", "NO": "NO", "FI": "FH",
    "BE": "BB", "AT": "AV", "PT": "PL", "PL": "PW", "JP": "JT", "CA": "CN", "AU": "AT", "LU": "LN",
}  # fmt: skip


def batch_size(key: str) -> int:
    return 100 if key else 10


def pause(key: str) -> float:
    """Seconds between requests that keep within OpenFIGI's limit."""
    return 6 / 25 if key else 60 / 25


def pick(isin: str, listings: list[dict]) -> dict:
    by_code = {item.get("exchCode"): item for item in listings}
    for code in (HOME.get(isin[:2]), "LN"):
        if code in by_code:
            return by_code[code]
    return listings[0]


def lookup(http: httpx.Client, isins: list[str], key: str = "") -> list[tuple]:
    headers = {"Content-Type": "application/json"} | ({"X-OPENFIGI-APIKEY": key} if key else {})
    jobs = [{"idType": "ID_ISIN", "idValue": isin} for isin in isins]
    while True:
        r = http.post(URL, json=jobs, headers=headers, timeout=30)
        if r.status_code == 429:
            time.sleep(int(r.headers.get("ratelimit-reset", "10")) + 1)
            continue
        r.raise_for_status()
        break
    rows = []
    for isin, answer in zip(isins, r.json(), strict=True):
        data = answer.get("data") or []
        if data:
            d = pick(isin, data)
            rows.append(
                (isin, "ok", d.get("name"), d.get("ticker"), d.get("exchCode"), d.get("securityType2"),
                 d.get("marketSector"), d.get("figi"))
            )  # fmt: skip
        else:
            rows.append((isin, "unknown", None, None, None, None, None, None))
    return rows


def wanted(conn: psycopg.Connection, limit: int) -> list[str]:
    """ISINs seen in the last three days without a name, the most traded first, then the most quoted."""
    return [
        r[0]
        for r in conn.execute(
            """
            WITH seen AS (
                SELECT isin, sum(trades)::float8 * 1000 AS weight FROM trades_1m
                 WHERE bucket > now() - INTERVAL '3 days' GROUP BY isin
                UNION ALL
                SELECT isin, sum(updates)::float8 FROM quotes_1m
                 WHERE bucket > now() - INTERVAL '3 days' GROUP BY isin
            )
            SELECT s.isin FROM seen s LEFT JOIN instruments i USING (isin)
             WHERE i.isin IS NULL OR (i.status = 'unknown' AND i.resolved_at < now() - INTERVAL '7 days')
             GROUP BY s.isin ORDER BY sum(s.weight) DESC LIMIT %s
            """,
            [limit],
        ).fetchall()
    ]


def save(conn: psycopg.Connection, rows: list[tuple]) -> None:
    with conn.transaction():
        conn.cursor().executemany(
            """INSERT INTO instruments (isin, status, name, ticker, exch_code, security_type, market_sector, figi)
               VALUES (%s, %s, %s, %s, %s, %s, %s, %s)
               ON CONFLICT (isin) DO UPDATE SET status = excluded.status, name = excluded.name,
                 ticker = excluded.ticker, exch_code = excluded.exch_code, security_type = excluded.security_type,
                 market_sector = excluded.market_sector, figi = excluded.figi, resolved_at = now()""",
            rows,
        )


def resolve_some(conn: psycopg.Connection, http: httpx.Client, key: str = "", requests: int = 25) -> int:
    """Up to `requests` lookups, paced to OpenFIGI's limit. Returns how many ISINs were named."""
    size = batch_size(key)
    isins = wanted(conn, requests * size)
    done = 0
    for i in range(0, len(isins), size):
        rows = lookup(http, isins[i : i + size], key)
        save(conn, rows)
        done += sum(1 for r in rows if r[1] == "ok")
        time.sleep(pause(key))
    return done
