"""The server: the explorer's API under /api, and the built web client at /.

It reads only the database: the tables the collector (markets_core.collect) fills
(markets_core.queries), or with `api.store = "engine"` the store markets-engine fills
(markets_core.engine_queries), each day before `api.collector_before` still from the collector's.
An answer read from the engine's store names its revision, in its body (`revision`) when it is
an object and in the `Markets-Revision` header (`<batch>.<reviews>`). Run with `markets-api`.
"""

from contextlib import asynccontextmanager
from datetime import date, datetime
from typing import Annotated, Any

from fastapi import Depends, FastAPI, HTTPException, Query
from fastapi.responses import FileResponse, PlainTextResponse, Response
from fastapi.staticfiles import StaticFiles

from markets_core import db, engine_queries, logs, queries
from markets_core.feeds import FLAGS, MICS, NOTES, Feed
from markets_core.settings import ApiSettings, Settings, load_or_exit

# "HH:MM" UTC, a bound of the window in a day. One Annotated type, so each parameter gets its own
# Query: FastAPI changes a Query object it is handed, and one shared by two parameters mixes them up.
HHMM = Annotated[str | None, Query(pattern=r"^([01]\d|2[0-3]):[0-5]\d$|^24:00$")]


def create_app(settings: Settings, pool: Any = None) -> FastAPI:
    """The application. `pool` is anything with a `connection()` context manager; by default a
    connection pool to the settings' database, opened when the server starts."""
    api = settings.api or ApiSettings(database_url=settings.database_url)
    own_pool = pool is None
    pool = db.pool(api.database_url) if own_pool else pool

    @asynccontextmanager
    async def lifespan(_: FastAPI):
        if own_pool:
            pool.open()
        try:
            yield
        finally:
            if own_pool:
                pool.close()

    app = FastAPI(title="markets-core", lifespan=lifespan)
    by_id = {f.id: f for f in settings.feeds}

    def feed(feed_id: str) -> Feed:
        if feed_id not in by_id:
            raise HTTPException(404, f"no feed {feed_id}")
        return by_id[feed_id]

    FeedDep = Annotated[Feed, Depends(feed)]

    def window(day: date, start: HHMM = None, end: HHMM = None) -> tuple[datetime, datetime]:
        try:
            return queries.window(day, start, end)
        except ValueError as e:
            raise HTTPException(422, str(e)) from None

    Window = Annotated[tuple[datetime, datetime], Depends(window)]
    # Whether the collector's `instruments` table (names by ISIN) can be read: asked once.
    names: list[bool] = []

    def engine(response: Response, read):
        """`read(r)` in one transaction of the engine's store, its revision in the header."""
        with pool.connection() as conn:
            if not names:
                names.append(
                    conn.execute(
                        # CASE: an AND may evaluate the privilege of a table that is not there.
                        "SELECT CASE WHEN to_regclass('public.instruments') IS NULL THEN false"
                        " ELSE has_table_privilege('public.instruments', 'SELECT') END AS ok"
                    ).fetchone()["ok"]
                )
            with conn.transaction():
                r = engine_queries.begin(conn)
                try:
                    out = read(r)
                except engine_queries.Evicted as e:
                    raise HTTPException(409, str(e)) from None
                except ValueError as e:
                    raise HTTPException(422, str(e)) from None
        response.headers["Markets-Revision"] = f"{r.batch}.{r.reviews}"
        return out

    @app.get("/healthz", response_class=PlainTextResponse)
    def healthz() -> str:
        return "ok\n"

    @app.get("/api/feeds")
    def feeds(response: Response) -> list[dict]:
        """Each feed with its days, newest first: from the engine's store from
        `api.collector_before` on, from the collector's tables before it."""
        by_feed: dict[str, list[dict]] = {}
        if api.engine:
            for feed_id, ds in engine(response, engine_queries.days).items():
                by_feed[feed_id] = [d for d in ds if api.reads_engine(d["day"])]
        if not api.engine or api.collector_before is not None:
            with pool.connection() as conn:
                for feed_id, ds in queries.days(conn).items():
                    by_feed.setdefault(feed_id, []).extend(d for d in ds if not api.reads_engine(d["day"]))
        return [
            {
                "id": f.id,
                "title": f.title,
                "kind": f.kind,
                "venue": f.venue,
                "region": f.region,
                "days": by_feed.get(f.id, []),
            }
            for f in settings.feeds
        ]

    @app.get("/api/feeds/{feed_id}/summary")
    def summary(f: FeedDep, w: Window, response: Response) -> dict:
        if api.reads_engine(w[0].date()):
            return engine(response, lambda r: engine_queries.summary(r, f, *w))
        with pool.connection() as conn:
            return queries.summary(conn, f, *w)

    @app.get("/api/feeds/{feed_id}/coverage")
    def coverage(f: FeedDep, day: date, response: Response) -> dict:
        """One UTC day of the feed: the minutes expected (its first to its last file), seen,
        confirmed empty and missing, and the runs of missing minutes."""
        if api.reads_engine(day):
            return engine(response, lambda r: engine_queries.coverage(r, f, day))
        with pool.connection() as conn:
            try:
                return queries.coverage(conn, f, day)
            except ValueError as e:
                raise HTTPException(422, str(e)) from None

    @app.get("/api/feeds/{feed_id}/day")
    def whole_day(
        f: FeedDep, day: date, response: Response, limit: Annotated[int, Query(ge=1, le=500)] = 100
    ) -> dict:
        """A whole UTC day as the explorer first shows it, in one call: what /summary, /coverage
        and the first page of /instruments (default order, `sort` says which) answer for it."""
        if api.reads_engine(day):
            return engine(response, lambda r: engine_queries.day(r, f, day, limit, names[0]))
        with pool.connection() as conn:
            try:
                return queries.day(conn, f, day, limit)
            except ValueError as e:
                raise HTTPException(422, str(e)) from None

    @app.get("/api/feeds/{feed_id}/instruments")
    def instruments(
        f: FeedDep,
        w: Window,
        response: Response,
        q: str = "",
        sort: str = "",
        desc: bool = True,
        limit: Annotated[int, Query(ge=1, le=500)] = 100,
        offset: Annotated[int, Query(ge=0)] = 0,
    ) -> dict:
        """One page of the window's instruments, ranked: per ISIN from the collector's tables, per
        series (`series`, with its instrument code as `isin`) from the engine's store."""
        if api.reads_engine(w[0].date()):
            return engine(
                response,
                lambda r: engine_queries.instruments(
                    r, f, *w, q.strip(), sort, desc, limit, offset, names[0]
                ),
            )
        with pool.connection() as conn:
            return queries.instruments(conn, f, *w, q.strip(), sort, desc, limit, offset)

    @app.get("/api/feeds/{feed_id}/candles")
    def candles(
        f: FeedDep,
        w: Window,
        response: Response,
        isin: str | None = None,
        series: Annotated[int | None, Query(ge=1)] = None,
        interval: str = "1m",
        currency: str | None = None,
    ) -> list[dict]:
        """Bars of one instrument: `isin` on a day read from the collector's tables, `series` on
        one read from the engine's store. `currency` is required for trades ("" for trades that
        state none): prices in different currencies never share a candle."""
        if interval not in queries.INTERVALS:
            raise HTTPException(400, f"interval is one of {', '.join(queries.INTERVALS)}")
        if f.kind == "post" and currency is None:
            raise HTTPException(400, "currency is required for trades")
        if api.reads_engine(w[0].date()):
            if series is None:
                raise HTTPException(400, "series is required: this day is read from the engine's store")
            return engine(response, lambda r: engine_queries.candles(r, f, series, currency, *w, interval))
        if isin is None:
            raise HTTPException(400, "isin is required: this day is read from the collector's tables")
        with pool.connection() as conn:
            return queries.candles(conn, f, isin, currency, *w, interval)

    @app.get("/api/feeds/{feed_id}/rows")
    def rows(
        f: FeedDep,
        w: Window,
        response: Response,
        isin: str | None = None,
        series: Annotated[int | None, Query(ge=1)] = None,
        currency: str | None = None,
        limit: Annotated[int, Query(ge=1, le=1000)] = 200,
        cursor: Annotated[str | None, Query(max_length=1024)] = None,
    ) -> dict:
        """One page of rows; `cursor` is a `next`, `prev` or `last` token of an earlier answer,
        none for the first page. One instrument's: `isin` on a day read from the collector's
        tables, `series` on one read from the engine's store."""
        if api.reads_engine(w[0].date()):
            try:
                at = None if cursor is None else engine_queries.parse_cursor(cursor)
            except ValueError as e:
                raise HTTPException(422, str(e)) from None
            return engine(response, lambda r: engine_queries.rows(r, f, *w, series, limit, at, currency))
        try:
            at = None if cursor is None else queries.parse_cursor(cursor)
        except ValueError as e:
            raise HTTPException(422, str(e)) from None
        with pool.connection() as conn:
            return queries.rows(conn, f, *w, isin, limit, at, currency)

    @app.get("/api/glossary")
    def glossary() -> dict:
        return {"flags": FLAGS, "mics": MICS, "notes": NOTES}

    _mount_web(app, settings)
    return app


def _mount_web(app: FastAPI, settings: Settings) -> None:
    """The built explorer, when there is one. /theme.css is the deployment's theme
    (api.theme_css), loaded after the built-in one so that its variables win."""

    @app.get("/theme.css", include_in_schema=False)
    def theme() -> Response:
        if settings.theme_css:
            return FileResponse(settings.theme_css, media_type="text/css")
        built = settings.web_dir / "theme.css"
        if built.is_file():
            return FileResponse(built, media_type="text/css")
        return Response("", media_type="text/css")

    if not (settings.web_dir / "index.html").is_file():
        return
    if (settings.web_dir / "assets").is_dir():
        app.mount("/assets", StaticFiles(directory=settings.web_dir / "assets"), name="assets")

    @app.get("/{path:path}", include_in_schema=False)
    def web(path: str) -> FileResponse:
        return FileResponse(settings.web_dir / "index.html")


def main() -> None:
    import uvicorn

    settings = load_or_exit()
    logs.setup(settings.secrets())
    # log_config=None: uvicorn's loggers go through the redacting root handler, not their own.
    uvicorn.run(create_app(settings), host=settings.host, port=settings.port, log_config=None)


if __name__ == "__main__":
    main()
