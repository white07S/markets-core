"""The eight LSEG Delayed Market Data (DMD) feeds, and what their codes mean.

Source: https://dmd.lseg.com/dmd (the page's own API, `api/web/files`), the notes at
https://dmd.lseg.com/assets/delayed-market-data-notes.pdf, and MiFID II RTS 1 for the flags.
"""

from dataclasses import dataclass
from typing import Literal

Kind = Literal["pre", "post"]


@dataclass(frozen=True)
class Feed:
    id: str
    title: str  # the market title the DMD API uses, verbatim
    kind: Kind  # pre-trade quotes or post-trade trades
    venue: str
    region: str


FEEDS: tuple[Feed, ...] = (
    Feed("trq-uk-pre", "Turquoise UK Pre-Trade Documents", "pre", "Turquoise", "UK"),
    Feed("trq-uk-post", "Turquoise UK Post-Trade Documents", "post", "Turquoise", "UK"),
    Feed("trq-eu-pre", "Turquoise Europe Pre-Trade Documents", "pre", "Turquoise", "Europe"),
    Feed("trq-eu-post", "Turquoise Europe Post-Trade Documents", "post", "Turquoise", "Europe"),
    Feed("lse-pre", "LSE Pre-Trade Documents", "pre", "LSE", "UK"),
    Feed("lse-post", "LSE Post-Trade Documents", "post", "LSE", "UK"),
    Feed("echo-uk-post", "TRADEcho UK Post-Trade Documents", "post", "TRADEcho", "UK"),
    Feed("echo-eu-post", "TRADEcho EU Post-Trade Documents", "post", "TRADEcho", "EU"),
)

BY_ID = {f.id: f for f in FEEDS}

# MiFID II post-trade flags (RTS 1, Annex I, Table 4) that appear in these files. The files carry
# them as a comma-separated list with a fixed position per flag; empty positions are unset.
FLAGS = {
    "BENC": "Benchmark trade",
    "ACTX": "Agency cross trade",
    "NPFT": "Non-price-forming trade",
    "TNCP": "Not contributing to price discovery",
    "SDIV": "Special dividend",
    "LRGS": "Post-trade large-in-scale deferral",
    "RFPT": "Reference price waiver (e.g. midpoint book)",
    "NLIQ": "Negotiated trade, liquid instrument",
    "OILQ": "Negotiated trade, illiquid instrument",
    "PRIC": "Negotiated trade, conditions other than market price",
    "ALGO": "Algorithmic trade",
    "CANC": "Cancellation",
    "AMND": "Amendment",
    "DUPL": "Duplicate",
}

# Market identifier codes seen in the files (ISO 10383).
MICS = {
    "XLON": "London Stock Exchange",
    "XLOM": "LSE, off-book (reported)",
    "AIMX": "LSE AIM",
    "TRQX": "Turquoise (UK)",
    "TRQM": "Turquoise Plato midpoint (UK)",
    "TRQA": "Turquoise auctions (UK)",
    "TQEX": "Turquoise Europe",
    "TQEM": "Turquoise Europe Plato midpoint",
    "TQEA": "Turquoise Europe auctions",
    "SINT": "Systematic internaliser",
    "XOFF": "Off-exchange (OTC)",
    "ECHO": "TRADEcho UK (publication)",
    "ECEU": "TRADEcho EU (publication)",
}

NOTES = [
    "Every time, in file names and in rows, is UTC.",
    "Files appear 15 minutes after the fact; the site keeps about two days.",
    (
        "Pre-trade files hold top of book only: the best bid and offer and the size at each,"
        " one row per change. A price of 0 means no order on that side."
    ),
    (
        "Post-trade files hold one row per published trade. Prices are in the row's own currency;"
        " notional here is price × quantity."
    ),
    (
        "LSE pre-trade starts at 05:00 UK time with orders carried from the day before;"
        " Turquoise starts at 07:59, when order entry opens."
    ),
    (
        'TRADEcho EU rows may have no price and "Missing Price" set: PNDG means the price was'
        " pending when the trade was published, NOAP that no price applies (MiFID II RTS 1)."
    ),
    (
        "A whole-day archive also holds late reports of trades from earlier days, so its time range"
        " can start well before the day itself."
    ),
    "Field meanings in full: LSEG's Group Ticker Plant (GTP) technical specifications.",
]
