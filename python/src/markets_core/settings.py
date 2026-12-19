"""The configuration: one TOML file (`markets.toml`, or the path in MARKETS_CONFIG), read and
validated once, at start. An unknown key, a value of the wrong type or out of range, or a missing
required option stops the program with a message naming the key.

Secrets are never written in the file: it names the environment variable that holds each one
(`database.password_env`, `names.openfigi_key_env`), and that variable must be set.

The README's Configuration table lists every option; a test checks it against the schema below.
"""

import ipaddress
import os
import re
import tomllib
from collections.abc import Mapping, Sequence
from dataclasses import dataclass, field
from datetime import date
from pathlib import Path
from typing import Annotated

import httpx
import psycopg
from psycopg import pq
from psycopg.conninfo import conninfo_to_dict, make_conninfo
from pydantic import (
    AfterValidator,
    BaseModel,
    ConfigDict,
    Field,
    HttpUrl,
    ValidationError,
    field_validator,
    model_validator,
)

from markets_core import __version__
from markets_core.feeds import BY_ID, FEEDS, Feed

ROOT = Path(__file__).resolve().parents[3]  # the repository, when run from a checkout
DEFAULT_USER_AGENT = f"markets-core/{__version__} (+https://github.com/white07S/markets-core)"
DEFAULT_PATH = "markets.toml"
DEFAULT_DMD_URL = "https://dmd.lseg.com/api/web"
DEFAULT_OPENFIGI_URL = "https://api.openfigi.com/v3/mapping"


def _line(value: str) -> str:
    if not value.strip():
        raise ValueError("must not be empty")
    if re.search(r"[\x00-\x1f\x7f]", value):
        raise ValueError("must be one line, without control characters")
    return value


def _ip(value: str) -> str:
    try:
        ipaddress.ip_address(value)
    except ValueError:
        raise ValueError("must be an IP address, such as 127.0.0.1, ::1 or 0.0.0.0") from None
    return value


def _header(value: str) -> str:
    if not re.fullmatch(r"[\x21-\x7e]([\x20-\x7e]*[\x21-\x7e])?", value):
        raise ValueError("must be printable ASCII, without spaces at either end (it is an HTTP header)")
    return value


def _private_channel(url: str) -> bool:
    """Whether a request to `url` keeps its headers private: HTTPS, or plain HTTP to this host."""
    parsed = httpx.URL(url)
    if parsed.scheme == "https":
        return True
    if parsed.host == "localhost":
        return True
    try:
        return ipaddress.ip_address(parsed.host).is_loopback
    except ValueError:
        return False


def _http_url(value: str) -> str:
    try:
        url = httpx.URL(value)
    except httpx.InvalidURL:
        raise ValueError("not a URL") from None
    if url.scheme not in ("http", "https") or not url.host:
        raise ValueError("must be an http:// or https:// URL with a host")
    if url.userinfo or url.query or url.fragment:
        # A user, a password or a token in a query would be a secret written in the file.
        raise ValueError("must not hold a user, a password, a query or a fragment")
    return value.rstrip("/")


# A value that must say something: not empty, not only spaces, one line.
Line = Annotated[str, AfterValidator(_line)]
# A value sent as an HTTP header as it is.
HeaderValue = Annotated[str, AfterValidator(_header)]
# The name of an environment variable, never its value.
EnvName = Annotated[str, Field(pattern=r"^[A-Za-z_][A-Za-z0-9_]*$")]

# The connection options libpq itself treats as secret: shown as "*" (passwords, client
# secrets) or only for debugging ("D", such as SCRAM keys). None of them may be in the file.
_SECRET_OPTIONS = {
    o.keyword.decode() for o in pq.Conninfo.get_defaults() if o.dispchar and o.dispchar in (b"*", b"D")
}


def _conninfo(url: str, password_key: str) -> str:
    try:
        parts = conninfo_to_dict(url)
    except psycopg.ProgrammingError:  # its message quotes the string, which may hold a password
        raise ValueError("not a PostgreSQL connection string (a URL or key=value pairs)") from None
    secret = sorted(_SECRET_OPTIONS & parts.keys())
    if secret:
        raise ValueError(f"holds {', '.join(secret)}, a secret; give the password through {password_key}")
    # Without one, libpq falls back to defaults, and markets-migrate would change whatever
    # database those name.
    if not parts.get("dbname"):
        raise ValueError("names no database; give one, as in postgresql://user@host:5432/markets")
    return url


class SettingsError(ValueError):
    pass


# The file's schema: type, bounds, default, meaning (`description`, Markdown, as the README shows
# it) and an example for every option. Strict: TOML has its own types, so "8000" is not a port
# and true is not 1.
class _Section(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True, frozen=True)


class Database(_Section):
    url: Line = Field(
        description="PostgreSQL with TimescaleDB, as a libpq URL or `key=value` string, without "
        "a password or any other secret",
        examples=["postgresql://markets@db.example.com:5432/markets?sslmode=require"],
    )
    password_env: EnvName | None = Field(
        default=None,
        description="the environment variable that holds the database password; unset, libpq "
        "looks in `PGPASSWORD` and `~/.pgpass`",
        examples=["MARKETS_DATABASE_PASSWORD"],
    )

    ca_file: Line | None = Field(
        default=None,
        description="a PEM file of the certificate authorities the server's certificate must chain "
        "to (for a server whose certificate a private CA signed), checked with its host name, and "
        "TLS is then required (`markets-engine` turns `sslmode=prefer` into `require`); unset, "
        "`markets-engine` trusts the Mozilla roots. The Python programs give it to libpq as "
        "`sslrootcert` with `sslmode=verify-full`, so `database.url` must not name `sslrootcert` "
        "or `sslmode=disable`",
        examples=["database-ca.pem"],
    )

    @field_validator("url")
    @classmethod
    def _no_secret(cls, url: str) -> str:
        return _conninfo(url, "database.password_env")

    @model_validator(mode="after")
    def _one_ca(self) -> "Database":
        if self.ca_file is not None:
            parts = conninfo_to_dict(self.url)
            if "sslrootcert" in parts:
                raise ValueError(
                    "database.ca_file: database.url names sslrootcert too; give the CA once, here"
                )
            if parts.get("sslmode") == "disable":
                raise ValueError(
                    "database.ca_file: needs TLS, which sslmode=disable in database.url turns off"
                )
        return self


class Collector(_Section):
    feeds: list[str] | None = Field(
        default=None,
        min_length=1,
        description="the feeds to collect and show, from "
        + ", ".join(f"`{f.id}`" for f in FEEDS)
        + "; unset, all of them",
        examples=[["lse-pre", "lse-post", "trq-uk-pre", "trq-uk-post"]],
    )
    round_seconds: int = Field(
        default=30,
        ge=1,
        le=3600,
        description="seconds between two rounds; each round asks the feed's catalogue for new files",
        examples=[60],
    )
    recheck_days: int = Field(
        default=2,
        ge=1,
        le=7,
        description="UTC days including today in which to recheck claimed files for corrections",
        examples=[1],
    )
    rechecks_per_round: int = Field(
        default=8,
        ge=1,
        le=100,
        description="maximum number of claimed files to download again per catalogue round across all feeds",
        examples=[4],
    )
    concurrency: int = Field(
        default=4, ge=1, le=16, description="files downloaded at the same time", examples=[2]
    )
    parse_workers: int = Field(
        default=2,
        ge=1,
        le=16,
        description="files parsed and committed at the same time by the Rust collector",
        examples=[1],
    )
    queue_files: int = Field(
        default=64,
        ge=1,
        le=10000,
        description="files the Rust collector holds between download and commit, at most; when "
        "full, downloads wait",
        examples=[32],
    )
    queue_mib: int = Field(
        default=256,
        ge=1,
        le=65536,
        description="MiB of file bytes the Rust collector holds between download and commit, at "
        "most (one larger file passes alone); when full, downloads wait",
        examples=[128],
    )
    waiting_mib: int = Field(
        default=4096,
        ge=1,
        le=1048576,
        description="MiB of kept files the Rust collector lets wait to be committed (while the "
        "database is unavailable, say) before it stops downloading new ones; they stay in the "
        "feed's catalogue until commits make room",
        examples=[1024],
    )
    user_agent: HeaderValue | None = Field(
        default=None,
        description="the User-Agent sent to the feed and to OpenFIGI, naming you and a contact; "
        "unset, `markets-core/<version> (+https://github.com/white07S/markets-core)`",
        examples=["example-collector/1.0 (+https://example.com/contact)"],
    )

    dmd_url: Annotated[str, AfterValidator(_http_url)] = Field(
        default=DEFAULT_DMD_URL,
        description="the DMD site's API, where the collector asks for the catalogue (`/files`) and "
        "each file's download link (`/download`); change it only for a mirror or a test feed",
        examples=["http://feed.example.com:8080/api/web"],
    )

    @field_validator("feeds")
    @classmethod
    def _known_feeds(cls, ids: list[str] | None) -> list[str] | None:
        if ids is None:
            return None
        # Named by position, never quoted: the file is user input, and a value pasted in the
        # wrong place (a secret, a long line) would be echoed into the error and the logs.
        unknown = next((n for n, i in enumerate(ids, 1) if i not in BY_ID), None)
        if unknown is not None:
            raise ValueError(f"item {unknown} is not a known feed; known: {', '.join(BY_ID)}")
        if len(set(ids)) != len(ids):
            raise ValueError("a feed is named twice")
        return ids


class Originals(_Section):
    dir: Line = Field(
        default="originals",
        description="where each file's original bytes are kept, as `<feed>/<date>/<name>`",
        examples=["/srv/markets/originals"],
    )


class S3(_Section):
    bucket: Line = Field(
        pattern=r"^[a-zA-Z0-9._-]{3,63}$",
        description="existing bucket for originals and, under `archive/`, the archive",
        examples=["example-originals"],
    )
    endpoint: Line = Field(
        description="S3 endpoint URL without credentials, query or fragment",
        examples=["https://storage.example.com"],
    )
    region: Line = Field(
        pattern=r"^[a-zA-Z0-9-]+$",
        description="region for signing requests",
        examples=["us-east-1"],
    )
    access_key_id_env: EnvName = Field(
        description="the environment variable holding the access key ID", examples=["S3_ACCESS_KEY_ID"]
    )
    secret_access_key_env: EnvName = Field(
        description="the environment variable holding the secret access key",
        examples=["S3_SECRET_ACCESS_KEY"],
    )

    @field_validator("endpoint")
    @classmethod
    def _endpoint(cls, value: str) -> str:
        url = HttpUrl(value)
        if url.username or url.password or url.query is not None or url.fragment is not None:
            raise ValueError("use an endpoint URL without credentials, query or fragment")
        return str(url)


@dataclass(frozen=True)
class S3Settings:
    bucket: str
    endpoint: str
    region: str
    access_key_id: str = field(repr=False)
    secret_access_key: str = field(repr=False)


class Archive(_Section):
    url: Line | None = Field(
        default=None,
        description="the database login that publishes the archive (the `markets_publish` role, "
        "allowed to create tables in `archive.catalog_schema`), as `database.url` and in the same "
        "database; unset, `database.url`",
        examples=["postgresql://markets_archive@db.example.com:5432/markets?sslmode=require"],
    )
    password_env: EnvName | None = Field(
        default=None,
        description="the environment variable that holds that login's password; unset, libpq "
        "looks in `PGPASSWORD` and `~/.pgpass` (or `database.password_env` when `archive.url` is unset)",
        examples=["MARKETS_ARCHIVE_PASSWORD"],
    )
    catalog_schema: str = Field(
        default="lake",
        pattern=r"^[a-z_][a-z0-9_]{0,62}$",
        description="the PostgreSQL schema that holds the DuckLake catalog of the archive",
        examples=["archive_catalog"],
    )
    work_dir: Line = Field(
        default="archive-work",
        description="where a release's Parquet files are written before they are uploaded; "
        "emptied after each release",
        examples=["/srv/markets/archive-work"],
    )
    duckdb_threads: int = Field(
        default=2, ge=1, le=64, description="threads DuckDB may use for a release", examples=[4]
    )
    duckdb_memory_mib: int = Field(
        default=1024,
        ge=64,
        le=1048576,
        description="MiB of memory DuckDB may use before it spills to `archive.work_dir`",
        examples=[2048],
    )
    process_memory_mib: int = Field(
        default=3072,
        ge=256,
        le=1048576,
        description="MiB of data memory the whole `markets-archive` process may allocate "
        "(`RLIMIT_DATA`), above `archive.duckdb_memory_mib`, since DuckDB's setting does not bound "
        "every allocation",
        examples=[4096],
    )

    retain_days: int | None = Field(
        default=None,
        ge=1,
        le=36500,
        description="days for which `markets-archive` puts the exact object version of each release "
        "file it has verified under S3 Object Lock retention, and records it, and extends that "
        "retention to this many days from the run once less than half of it is left: a release "
        "is kept for as long as the store records it. The bucket must have versioning and Object "
        "Lock enabled. `markets-evict` evicts only days whose files are so retained. Unset, no "
        "retention, and nothing can be evicted",
        examples=[3650],
    )
    retention_mode: str = Field(
        default="governance",
        pattern=r"^(governance|compliance)$",
        description="the Object Lock mode of that retention: `governance` (a user with the bypass "
        "permission can still delete) or `compliance` (nobody can until it ends); an object already "
        "under compliance stays so",
        examples=["compliance"],
    )

    @field_validator("url")
    @classmethod
    def _no_secret(cls, url: str | None) -> str | None:
        return None if url is None else _conninfo(url, "archive.password_env")

    @model_validator(mode="after")
    def _process_above_duckdb(self) -> "Archive":
        if self.process_memory_mib <= self.duckdb_memory_mib:
            raise ValueError("archive.process_memory_mib must be above archive.duckdb_memory_mib")
        return self


@dataclass(frozen=True)
class ArchiveSettings:
    database_url: str = field(repr=False)  # may hold the password
    catalog_schema: str
    work_dir: Path
    duckdb_threads: int
    duckdb_memory_mib: int
    process_memory_mib: int
    retain_days: int | None = None
    retention_mode: str = "governance"


class Evict(_Section):
    url: Line | None = Field(
        default=None,
        description="the database login that evicts (the `markets_evict` role), as `database.url` and "
        "in the same database; unset, `database.url`",
        examples=["postgresql://markets_evict@db.example.com:5432/markets?sslmode=require"],
    )
    password_env: EnvName | None = Field(
        default=None,
        description="the environment variable that holds that login's password; unset, libpq "
        "looks in `PGPASSWORD` and `~/.pgpass` (or `database.password_env` when `evict.url` is unset)",
        examples=["MARKETS_EVICT_PASSWORD"],
    )
    keep_days: int = Field(
        ge=1,
        le=36500,
        description="whole UTC days of event rows `markets-evict` keeps in the store, today included; "
        "an older day is evicted once verified releases hold every row of it",
        examples=[60],
    )
    overlap_days: int = Field(
        default=7,
        ge=1,
        le=36500,
        description="days for which every release holding rows of a day must have been verified "
        "before `markets-evict` drops the day, so that the store still holds its rows while a fault "
        "of the release can come to light",
        examples=[14],
    )
    lock_timeout_seconds: int = Field(
        default=5,
        ge=1,
        le=600,
        description="how long `markets-evict` waits for readers and writers of the store to let it "
        "drop or restore a day; while it waits, new ones wait behind it",
        examples=[10],
    )

    @field_validator("url")
    @classmethod
    def _no_secret(cls, url: str | None) -> str | None:
        return None if url is None else _conninfo(url, "evict.password_env")


@dataclass(frozen=True)
class EvictSettings:
    database_url: str = field(repr=False)  # may hold the password
    keep_days: int
    lock_timeout_seconds: int
    overlap_days: int = 7


class Retention(_Section):
    days: int | None = Field(
        default=None,
        ge=1,
        le=36500,
        description="drop rows, their day summaries and per-minute aggregates older than this many "
        "whole UTC days, applied by `markets-migrate`; unset, keep everything",
        examples=[90],
    )


class Api(_Section):
    host: Annotated[str, AfterValidator(_ip)] = Field(
        default="127.0.0.1",
        description="the IP address the API listens on; `0.0.0.0` or `::` for every interface",
        examples=["0.0.0.0"],
    )
    port: int = Field(
        default=8000, ge=1, le=65535, description="the port the API listens on", examples=[8080]
    )
    web_dir: Line | None = Field(
        default=None,
        description="the built explorer (`npm run build` in `web/`); unset, `web/dist` in the checkout",
        examples=["/srv/markets/web"],
    )
    theme_css: Line | None = Field(
        default=None,
        description="a CSS file served as `/theme.css` after the built-in theme, to restyle the "
        "explorer without rebuilding",
        examples=["theme.css"],
    )
    store: str = Field(
        default="collector",
        pattern=r"^(collector|engine)$",
        description="what the API reads: `collector`, the tables `markets-collect` fills, or "
        "`engine`, the store `markets-engine` fills (its serving, event and ledger tables), with "
        "every answer naming the revision it is as of",
        examples=["engine"],
    )
    collector_before: str | None = Field(
        default=None,
        pattern=r"^\d{4}-\d{2}-\d{2}$",
        description='with `api.store = "engine"`, a UTC day (`YYYY-MM-DD`): days before it are '
        "read from the tables `markets-collect` filled, read-only, and this day and later from "
        "the engine's store; unset, every day from the engine's store",
        examples=["2026-01-05"],
    )
    url: Line | None = Field(
        default=None,
        description="the database login the API reads with, as `database.url` and in the same "
        'database; with `api.store = "engine"` a login granted the `markets_read` role and '
        "nothing else; unset, `database.url`",
        examples=["postgresql://markets_reader@db.example.com:5432/markets?sslmode=require"],
    )
    password_env: EnvName | None = Field(
        default=None,
        description="the environment variable that holds that login's password; unset, libpq "
        "looks in `PGPASSWORD` and `~/.pgpass` (or `database.password_env` when `api.url` is unset)",
        examples=["MARKETS_API_PASSWORD"],
    )

    @field_validator("url")
    @classmethod
    def _no_secret(cls, url: str | None) -> str | None:
        return None if url is None else _conninfo(url, "api.password_env")

    @field_validator("collector_before")
    @classmethod
    def _a_day(cls, day: str | None) -> str | None:
        if day is not None:
            date.fromisoformat(day)  # raises ValueError for a day the calendar does not have
        return day

    @model_validator(mode="after")
    def _boundary_needs_the_engine(self) -> "Api":
        if self.collector_before is not None and self.store != "engine":
            raise ValueError('api.collector_before: needs api.store = "engine"')
        return self


class Names(_Section):
    openfigi_key_env: EnvName | None = Field(
        default=None,
        description="the environment variable that holds an [OpenFIGI API key](https://www.openfigi.com/api), "
        "for larger and faster lookups; unset, no key",
        examples=["OPENFIGI_API_KEY"],
    )
    openfigi_url: Annotated[str, AfterValidator(_http_url)] = Field(
        default=DEFAULT_OPENFIGI_URL,
        description="OpenFIGI's mapping API, which `markets-collect` and `markets-engine` ask for "
        "instrument names; change it only for a proxy or a test service. With "
        "`names.openfigi_key_env`, an `https://` URL (plain `http://` only to this host)",
        examples=["https://openfigi.example.com/v3/mapping"],
    )


class Engine(_Section):
    host: Annotated[str, AfterValidator(_ip)] = Field(
        default="127.0.0.1",
        description="the IP address `markets-engine` serves its health (`/livez`, `/readyz`) and "
        "Prometheus metrics (`/metrics`) on; `0.0.0.0` or `::` for every interface",
        examples=["0.0.0.0"],
    )
    port: int = Field(
        default=8100,
        ge=1,
        le=65535,
        description="the port of `markets-engine`'s health and metrics endpoints",
        examples=[9100],
    )


class ConfigFile(_Section):
    database: Database
    collector: Collector = Collector()
    originals: Originals = Originals()
    s3: S3 | None = None
    archive: Archive | None = None
    evict: Evict | None = None
    retention: Retention = Retention()
    api: Api = Api()
    names: Names = Names()
    engine: Engine = Engine()


@dataclass(frozen=True)
class ApiSettings:
    """Where the API reads (`api.store`, `api.collector_before`) and with which login."""

    database_url: str = field(repr=False)  # may hold the password
    engine: bool = False
    collector_before: date | None = None

    def reads_engine(self, day: date) -> bool:
        """Whether `day` is read from the engine's store, else from the collector's tables."""
        return self.engine and (self.collector_before is None or day >= self.collector_before)


@dataclass(frozen=True)
class Settings:
    """What the programs use: the file's values with secrets read and paths resolved."""

    database_url: str = field(repr=False)  # may hold the password
    originals_dir: Path
    feeds: tuple[Feed, ...]
    round_seconds: int
    recheck_days: int
    rechecks_per_round: int
    concurrency: int
    user_agent: str
    dmd_url: str
    openfigi_key: str = field(repr=False)
    openfigi_url: str
    retention_days: int | None
    host: str
    port: int
    web_dir: Path
    theme_css: Path | None
    s3: S3Settings | None = None
    api: "ApiSettings | None" = None
    archive: ArchiveSettings | None = None
    evict: EvictSettings | None = None

    def secrets(self) -> Sequence[str]:
        """The secret values held, for the logs to hide."""
        urls = (
            self.database_url,
            self.archive.database_url if self.archive else "",
            self.evict.database_url if self.evict else "",
            self.api.database_url if self.api else "",
        )
        passwords = [conninfo_to_dict(url).get("password") or "" for url in urls if url]
        values = [s for s in (*passwords, self.openfigi_key) if s]
        if self.s3:
            values.extend((self.s3.access_key_id, self.s3.secret_access_key))
        return values


def load(path: Path | None = None, env: Mapping[str, str] | None = None) -> Settings:
    """The settings from the file at `path` (default: MARKETS_CONFIG, else ./markets.toml), with
    secrets from `env` (default: the process environment). Relative paths in the file are taken
    from the file's directory."""
    env = os.environ if env is None else env
    path = Path(path or env.get("MARKETS_CONFIG") or DEFAULT_PATH)
    try:
        with path.open("rb") as f:
            raw = tomllib.load(f)
    except OSError as e:
        raise SettingsError(
            f"{path}: cannot read the configuration file ({e.strerror}); MARKETS_CONFIG names its path"
        ) from None
    except tomllib.TOMLDecodeError as e:
        raise SettingsError(f"{path}: not valid TOML: {e}") from None
    try:
        config = ConfigFile.model_validate(raw)
    except ValidationError as e:
        raise SettingsError("".join(f"\n  {path}: {_describe(err)}" for err in e.errors())) from None
    return _resolve(config, path.parent, env)


def _describe(err) -> str:
    key = ".".join(str(part) for part in err["loc"])
    if err["type"] == "extra_forbidden":
        return f"{key}: unknown option"
    if err["type"] == "missing":
        return f"{key}: required"
    return f"{key}: {err['msg'].removeprefix('Value error, ')}"


def _resolve(config: ConfigFile, base: Path, env: Mapping[str, str]) -> Settings:
    def secret(key: str, name: str | None) -> str:
        # Never quote the name: a secret pasted in its place would be shown.
        if name is None:
            return ""
        value = env.get(name, "")
        if not value.strip():
            raise SettingsError(f"{key}: the environment variable it names is not set, or blank")
        return value

    def local(key: str, p: str) -> Path:
        try:
            return base / Path(p).expanduser()
        except RuntimeError:  # ~user for a user this machine does not know
            raise SettingsError(f"{key}: the home directory of {p.split('/')[0]} is not known") from None

    def header_secret(key: str, name: str | None) -> str:
        value = secret(key, name)
        if value and not re.fullmatch(r"[\x21-\x7e]+", value):
            raise SettingsError(f"{key}: the key it names holds a space or another character a header cannot")
        return value

    password = secret("database.password_env", config.database.password_env)
    # The CA reaches libpq as `sslrootcert`, with `sslmode=verify-full`: the chain and the host
    # name are checked, as the engine checks them.
    ca = None
    if config.database.ca_file is not None:
        ca = local("database.ca_file", config.database.ca_file)
        if not ca.is_file():
            raise SettingsError(f"database.ca_file: no file at {ca}")
    openfigi_key = header_secret("names.openfigi_key_env", config.names.openfigi_key_env)
    if openfigi_key and not _private_channel(config.names.openfigi_url):
        raise SettingsError(
            "names.openfigi_url: would send the key of names.openfigi_key_env in clear text; "
            "use an https:// URL (http:// only to this host)"
        )
    s3 = None
    if store := config.s3:
        s3 = S3Settings(
            store.bucket,
            store.endpoint,
            store.region,
            header_secret("s3.access_key_id_env", store.access_key_id_env),
            secret("s3.secret_access_key_env", store.secret_access_key_env),
        )
    archive = None
    if config.archive:
        if s3 is None:
            raise SettingsError("archive: needs the [s3] section, the bucket it publishes to")
        archive = _archive(config.archive, config.database.url, password, secret, local, ca)
    evict = None
    if config.evict:
        if archive is None:
            raise SettingsError("evict: needs the [archive] section, whose releases it checks")
        url, evict_password = _login(
            config.evict.url,
            config.evict.password_env,
            "evict.password_env",
            config.database.url,
            password,
            secret,
        )
        _check_own_url("evict.url", config.evict.url, ca)
        evict = EvictSettings(
            database_url=_with(url, evict_password, ca),
            keep_days=config.evict.keep_days,
            lock_timeout_seconds=config.evict.lock_timeout_seconds,
            overlap_days=config.evict.overlap_days,
        )
    url, api_password = _login(
        config.api.url, config.api.password_env, "api.password_env", config.database.url, password, secret
    )
    _check_own_url("api.url", config.api.url, ca)
    api = ApiSettings(
        database_url=_with(url, api_password, ca),
        engine=config.api.store == "engine",
        collector_before=(
            date.fromisoformat(config.api.collector_before) if config.api.collector_before else None
        ),
    )
    theme = local("api.theme_css", config.api.theme_css) if config.api.theme_css else None
    if theme and not theme.is_file():
        raise SettingsError(f"api.theme_css: no file at {theme}")
    return Settings(
        database_url=_with(config.database.url, password, ca),
        originals_dir=local("originals.dir", config.originals.dir),
        s3=s3,
        archive=archive,
        evict=evict,
        api=api,
        feeds=tuple(BY_ID[i] for i in config.collector.feeds) if config.collector.feeds else FEEDS,
        round_seconds=config.collector.round_seconds,
        recheck_days=config.collector.recheck_days,
        rechecks_per_round=config.collector.rechecks_per_round,
        concurrency=config.collector.concurrency,
        user_agent=config.collector.user_agent or DEFAULT_USER_AGENT,
        dmd_url=config.collector.dmd_url,
        openfigi_key=openfigi_key,
        openfigi_url=config.names.openfigi_url,
        retention_days=config.retention.days,
        host=config.api.host,
        port=config.api.port,
        web_dir=local("api.web_dir", config.api.web_dir) if config.api.web_dir else ROOT / "web" / "dist",
        theme_css=theme,
    )


def _login(
    url: str | None, password_env: str | None, key: str, database_url: str, password: str, secret
) -> tuple[str, str]:
    """A program's own login: without a URL, the database's, and its password unless it names one."""
    if url is None:
        return database_url, password if password_env is None else secret(key, password_env)
    return url, secret(key, password_env)


def _with(url: str, password: str, ca: Path | None) -> str:
    """`url` with the password and the CA (`database.ca_file`), when there are any."""
    extra = {"password": password} if password else {}
    if ca is not None:
        extra.update(sslrootcert=str(ca), sslmode="verify-full")
    return make_conninfo(url, **extra) if extra else url


def _check_own_url(key: str, url: str | None, ca: Path | None) -> None:
    """A login of its own is in the same database, so `database.ca_file` applies to it too."""
    if ca is None or url is None:
        return
    parts = conninfo_to_dict(url)
    if "sslrootcert" in parts:
        raise SettingsError(f"{key}: names sslrootcert; database.ca_file gives the CA")
    if parts.get("sslmode") == "disable":
        raise SettingsError(f"{key}: sslmode=disable, but database.ca_file asks for TLS")


def _archive(archive: Archive, database_url: str, password: str, secret, local, ca) -> ArchiveSettings:
    url, password = _login(
        archive.url, archive.password_env, "archive.password_env", database_url, password, secret
    )
    _check_own_url("archive.url", archive.url, ca)
    return ArchiveSettings(
        database_url=_with(url, password, ca),
        catalog_schema=archive.catalog_schema,
        work_dir=local("archive.work_dir", archive.work_dir),
        duckdb_threads=archive.duckdb_threads,
        duckdb_memory_mib=archive.duckdb_memory_mib,
        process_memory_mib=archive.process_memory_mib,
        retain_days=archive.retain_days,
        retention_mode=archive.retention_mode,
    )


def load_or_exit() -> Settings:
    """For a program's start: the settings, or exit with the message that names what is wrong."""
    try:
        return load()
    except SettingsError as e:
        raise SystemExit(f"configuration: {e}") from None
