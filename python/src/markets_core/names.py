"""ISIN to name, from OpenFIGI (https://www.openfigi.com/api).

Without a key OpenFIGI takes 25 requests a minute of 10 ISINs each; with one
(names.openfigi_key_env), 25 requests in 6 seconds of 100 each. A name found is kept; an ISIN
OpenFIGI does not know (many OTC derivatives) is marked unknown and asked again after a week.
"""

import logging
import time
from datetime import datetime

import httpx
import psycopg
from psycopg.rows import tuple_row
from psycopg.types.json import Jsonb

from markets_core.settings import DEFAULT_OPENFIGI_URL

log = logging.getLogger(__name__)

URL = DEFAULT_OPENFIGI_URL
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


def lookup(http: httpx.Client, isins: list[str], key: str = "", url: str = URL) -> dict[str, dict]:
    """The selected listing or no-match warning for each ISIN. Job errors stay due for retry."""
    headers = {"Content-Type": "application/json"} | ({"X-OPENFIGI-APIKEY": key} if key else {})
    jobs = [{"idType": "ID_ISIN", "idValue": isin} for isin in isins]
    while True:
        r = http.post(url, json=jobs, headers=headers, timeout=30)
        if r.status_code == 429:
            time.sleep(int(r.headers.get("ratelimit-reset", "10")) + 1)
            continue
        r.raise_for_status()
        break
    answers = {}
    for isin, answer in zip(isins, r.json(), strict=True):
        if "error" in answer:
            log.warning("OpenFIGI lookup failed for %s, will retry", isin)
        elif answer.get("data"):
            listing = pick(isin, answer["data"])
            if isinstance(listing.get("name"), str) and listing["name"].strip():
                answers[isin] = listing
            else:
                log.warning("OpenFIGI returned a listing without a name for %s, will retry", isin)
        elif "warning" in answer:
            answers[isin] = {"warning": answer["warning"]}
        elif answer.get("data") == []:
            answers[isin] = {"data": []}
        else:
            log.warning("OpenFIGI returned no usable answer for %s, will retry", isin)
    return answers


def enqueue(conn: psycopg.Connection, isins: set[str]) -> None:
    """Part of the file transaction. Take conflicting keys in the same order across loaders."""
    if isins:
        conn.execute(
            """INSERT INTO name_queue (isin)
               SELECT isin FROM unnest(%s::text[]) AS isin ORDER BY isin
               ON CONFLICT (isin) DO NOTHING""",
            [list(isins)],
        )


def _claim(conn: psycopg.Connection, size: int) -> tuple[list[str], datetime] | None:
    """Reserve one request without holding locks over HTTP. A failure leaves the batch
    available again after a minute. The shared deadline identifies this claim on save."""
    with conn.cursor(row_factory=tuple_row) as cur:
        rows = cur.execute(
            """WITH due AS (
                   SELECT isin FROM name_queue WHERE next_attempt <= now()
                   ORDER BY next_attempt, isin LIMIT %s FOR UPDATE SKIP LOCKED
               )
               UPDATE name_queue q SET next_attempt = statement_timestamp() + INTERVAL '1 minute'
               FROM due WHERE q.isin = due.isin RETURNING q.isin, q.next_attempt""",
            [size],
        ).fetchall()
    if not rows:
        return None
    _, deadline = rows[0]
    return [isin for isin, _ in rows], deadline


def _save(conn: psycopg.Connection, answers: dict[str, dict], deadline: datetime) -> int:
    """Finish only claims we still own. Append the evidence and update the current names
    in the same statement, using one observation time for the response."""
    with conn.cursor(row_factory=tuple_row) as cur:
        cur.execute(
            """WITH finished AS (
                   UPDATE name_queue q SET next_attempt =
                       CASE WHEN a.value->>'name' IS NULL THEN statement_timestamp() + INTERVAL '7 days' END
                   FROM jsonb_each(%s) a
                   WHERE q.isin = a.key AND q.next_attempt = %s
                   RETURNING q.isin, a.value AS evidence, a.value->>'name' IS NOT NULL AS named
               ), recorded AS (
                   INSERT INTO name_lookups (isin, retrieved_at, evidence, method, rule_name, rule_version)
                   SELECT isin, statement_timestamp(), evidence, CASE WHEN named THEN 'rule' END,
                          CASE WHEN named THEN 'openfigi-isin-name' END, CASE WHEN named THEN '1' END
                   FROM finished RETURNING *
               )
               INSERT INTO instruments
                   (isin, status, name, ticker, exch_code, security_type, market_sector, figi, resolved_at)
               SELECT isin, CASE WHEN method IS NULL THEN 'unknown' ELSE 'ok' END,
                      evidence->>'name', evidence->>'ticker', evidence->>'exchCode',
                      evidence->>'securityType2', evidence->>'marketSector', evidence->>'figi', retrieved_at
               FROM recorded
               ON CONFLICT (isin) DO UPDATE SET status = excluded.status, name = excluded.name,
                 ticker = excluded.ticker, exch_code = excluded.exch_code, security_type = excluded.security_type,
                 market_sector = excluded.market_sector, figi = excluded.figi, resolved_at = excluded.resolved_at
               RETURNING status""",
            [Jsonb(answers), deadline],
        )
        return sum(status == "ok" for (status,) in cur)


def resolve_some(
    conn: psycopg.Connection, http: httpx.Client, key: str = "", requests: int = 25, url: str = URL
) -> int:
    """Up to `requests` lookups, paced to OpenFIGI's limit. Returns how many ISINs were named."""
    done = 0
    for _ in range(requests):
        batch = _claim(conn, batch_size(key))
        if not batch:
            break
        isins, deadline = batch
        answers = lookup(http, isins, key, url)
        done += _save(conn, answers, deadline)
        time.sleep(pause(key))
    return done
