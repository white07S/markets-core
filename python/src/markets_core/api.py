"""The server: the explorer's API under /api, and the built web client at /.

It reads only the database; the collector (markets_core.collect) fills it. Run with `markets-api`.
"""

from contextlib import asynccontextmanager
from datetime import date, datetime
from typing import Annotated, Any

from fastapi import Depends, FastAPI, HTTPException, Query
from fastapi.responses import FileResponse, PlainTextResponse, Response
from fastapi.staticfiles import StaticFiles

from markets_core import db, logs, queries
from markets_core.feeds import FLAGS, MICS, NOTES, Feed
from markets_core.settings import Settings, load_or_exit

# "HH:MM" UTC, a bound of the window in a day. One Annotated type, so each parameter gets its own
# Query: FastAPI changes a Query object it is handed, and one shared by two parameters mixes them up.
HHMM = Annotated[str | None, Query(pattern=r"^([01]\d|2[0-3]):[0-5]\d$|^24:00$")]


def create_app(settings: Settings, pool: Any = None) -> FastAPI:
    """The application. `pool` is anything with a `connection()` context manager; by default a
    connection pool to the settings' database, opened when the server starts."""
    own_pool = pool is None
    pool = db.pool(settings.database_url) if own_pool else pool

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

    @app.get("/healthz", response_class=PlainTextResponse)
    def healthz() -> str:
        return "ok\n"

    @app.get("/api/feeds")
    def feeds() -> list[dict]:
        with pool.connection() as conn:
            by_feed = queries.days(conn)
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
    def summary(f: FeedDep, w: Window) -> dict:
        with pool.connection() as conn:
            return queries.summary(conn, f, *w)

    @app.get("/api/feeds/{feed_id}/coverage")
    def coverage(f: FeedDep, day: date) -> dict:
        """One UTC day of the feed: the minutes expected (its first to its last file), seen,
        confirmed empty and missing, and the runs of missing minutes."""
        with pool.connection() as conn:
            try:
                return queries.coverage(conn, f, day)
            except ValueError as e:
                raise HTTPException(422, str(e)) from None

    @app.get("/api/feeds/{feed_id}/day")
    def whole_day(f: FeedDep, day: date, limit: Annotated[int, Query(ge=1, le=500)] = 100) -> dict:
        """A whole UTC day as the explorer first shows it, in one call: what /summary, /coverage
        and the first page of /instruments (default order, `sort` says which) answer for it."""
        with pool.connection() as conn:
            try:
                return queries.day(conn, f, day, limit)
            except ValueError as e:
                raise HTTPException(422, str(e)) from None

    @app.get("/api/feeds/{feed_id}/instruments")
    def instruments(
        f: FeedDep,
        w: Window,
        q: str = "",
        sort: str = "",
        desc: bool = True,
        limit: Annotated[int, Query(ge=1, le=500)] = 100,
        offset: Annotated[int, Query(ge=0)] = 0,
    ) -> dict:
        with pool.connection() as conn:
            return queries.instruments(conn, f, *w, q.strip(), sort, desc, limit, offset)

    @app.get("/api/feeds/{feed_id}/candles")
    def candles(
        f: FeedDep, w: Window, isin: str, interval: str = "1m", currency: str | None = None
    ) -> list[dict]:
        """`currency` is required for trades ("" for trades that state none): prices in
        different currencies never share a candle."""
        if interval not in queries.INTERVALS:
            raise HTTPException(400, f"interval is one of {', '.join(queries.INTERVALS)}")
        if f.kind == "post" and currency is None:
            raise HTTPException(400, "currency is required for trades")
        with pool.connection() as conn:
            return queries.candles(conn, f, isin, currency, *w, interval)

    @app.get("/api/feeds/{feed_id}/rows")
    def rows(
        f: FeedDep,
        w: Window,
        isin: str | None = None,
        currency: str | None = None,
        limit: Annotated[int, Query(ge=1, le=1000)] = 200,
        cursor: Annotated[str | None, Query(max_length=1024)] = None,
    ) -> dict:
        """One page of rows; `cursor` is a `next`, `prev` or `last` token of an earlier answer,
        none for the first page."""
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
