"""The configuration: one TOML file (`markets.toml`, or the path in MARKETS_CONFIG), read and
validated once, at start. An unknown key, a value of the wrong type or out of range, or a missing
required option stops the program with a message naming the key.

Secrets are never written in the file: it names the environment variable that holds each one
(`database.password_env`, `names.openfigi_key_env`), and that variable must be set.

The README's Configuration table lists every option; a test checks it against the schema below.
"""

import os
import tomllib
from collections.abc import Mapping
from dataclasses import dataclass, field
from pathlib import Path
from typing import Annotated

import psycopg
from psycopg.conninfo import conninfo_to_dict, make_conninfo
from pydantic import BaseModel, ConfigDict, Field, ValidationError, field_validator

from markets_core import __version__
from markets_core.feeds import BY_ID, FEEDS, Feed

ROOT = Path(__file__).resolve().parents[3]  # the repository, when run from a checkout
DEFAULT_USER_AGENT = f"markets-core/{__version__} (+https://github.com/white07S/markets-core)"
DEFAULT_PATH = "markets.toml"

# The name of an environment variable, never its value.
EnvName = Annotated[str, Field(pattern=r"^[A-Za-z_][A-Za-z0-9_]*$")]


class SettingsError(ValueError):
    pass


# The file's schema. Strict: TOML has its own types, so "8000" is not a port and true is not 1.
class _Section(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True, frozen=True)


class Database(_Section):
    url: str
    password_env: EnvName | None = None

    @field_validator("url")
    @classmethod
    def _no_password(cls, url: str) -> str:
        try:
            parts = conninfo_to_dict(url)
        except psycopg.ProgrammingError:  # its message quotes the string, which may hold a password
            raise ValueError("not a PostgreSQL connection string (a URL or key=value pairs)") from None
        if "password" in parts:
            raise ValueError("holds a password; name the variable that holds it in database.password_env")
        return url


class Collector(_Section):
    feeds: list[str] = Field(default_factory=lambda: [f.id for f in FEEDS], min_length=1)
    round_seconds: int = Field(default=30, ge=1)
    concurrency: int = Field(default=4, ge=1, le=16)
    user_agent: str = Field(default=DEFAULT_USER_AGENT, min_length=1)

    @field_validator("feeds")
    @classmethod
    def _known_feeds(cls, ids: list[str]) -> list[str]:
        unknown = [i for i in ids if i not in BY_ID]
        if unknown:
            raise ValueError(f"unknown feed {', '.join(unknown)}; known: {', '.join(BY_ID)}")
        if len(set(ids)) != len(ids):
            raise ValueError("a feed is named twice")
        return ids


class Originals(_Section):
    dir: str = "originals"


class Retention(_Section):
    days: int | None = Field(default=None, ge=1)


class Api(_Section):
    host: str = "127.0.0.1"
    port: int = Field(default=8000, ge=1, le=65535)
    web_dir: str | None = None
    theme_css: str | None = None


class Names(_Section):
    openfigi_key_env: EnvName | None = None


class ConfigFile(_Section):
    database: Database
    collector: Collector = Collector()
    originals: Originals = Originals()
    retention: Retention = Retention()
    api: Api = Api()
    names: Names = Names()


@dataclass(frozen=True)
class Settings:
    """What the programs use: the file's values with secrets read and paths resolved."""

    database_url: str = field(repr=False)  # may hold the password
    originals_dir: Path
    feeds: tuple[Feed, ...]
    round_seconds: int
    concurrency: int
    user_agent: str
    openfigi_key: str = field(repr=False)
    retention_days: int | None
    host: str
    port: int
    web_dir: Path
    theme_css: Path | None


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
        if name is None:
            return ""
        value = env.get(name, "")
        if not value:
            raise SettingsError(f"{key}: the environment variable {name} is not set")
        return value

    def local(p: str) -> Path:
        return base / Path(p).expanduser()

    password = secret("database.password_env", config.database.password_env)
    theme = local(config.api.theme_css) if config.api.theme_css else None
    if theme and not theme.is_file():
        raise SettingsError(f"api.theme_css: no file at {theme}")
    return Settings(
        database_url=make_conninfo(config.database.url, password=password)
        if password
        else config.database.url,
        originals_dir=local(config.originals.dir),
        feeds=tuple(BY_ID[i] for i in config.collector.feeds),
        round_seconds=config.collector.round_seconds,
        concurrency=config.collector.concurrency,
        user_agent=config.collector.user_agent,
        openfigi_key=secret("names.openfigi_key_env", config.names.openfigi_key_env),
        retention_days=config.retention.days,
        host=config.api.host,
        port=config.api.port,
        web_dir=local(config.api.web_dir) if config.api.web_dir else ROOT / "web" / "dist",
        theme_css=theme,
    )


def load_or_exit() -> Settings:
    """For a program's start: the settings, or exit with the message that names what is wrong."""
    try:
        return load()
    except SettingsError as e:
        raise SystemExit(f"configuration: {e}") from None
