"""Everything that differs between deployments, read from environment variables and checked once,
at start. A value that is set but not valid stops the program with a message naming the variable.

The README's Configuration table lists the same variables; a configuration file replaces them later.
"""

import os
from collections.abc import Mapping
from dataclasses import dataclass
from pathlib import Path

from markets_core import __version__
from markets_core.feeds import BY_ID, FEEDS, Feed

ROOT = Path(__file__).resolve().parents[3]  # the repository, when run from a checkout
DEFAULT_USER_AGENT = f"markets-core/{__version__} (+https://github.com/white07S/markets-core)"


class SettingsError(ValueError):
    pass


@dataclass(frozen=True)
class Settings:
    database_url: str = "postgresql:///markets"
    originals_dir: Path = Path("originals")
    feeds: tuple[Feed, ...] = FEEDS
    user_agent: str = DEFAULT_USER_AGENT
    openfigi_key: str = ""
    retention_days: int | None = None
    host: str = "127.0.0.1"
    port: int = 8000
    web_dir: Path = ROOT / "web" / "dist"
    theme_css: Path | None = None


def load(env: Mapping[str, str] | None = None) -> Settings:
    """The settings from `env` (default: the process environment). Unset or empty means the default."""
    env = os.environ if env is None else env

    def get(name: str) -> str | None:
        value = env.get(name, "").strip()
        return value or None

    defaults = Settings()
    theme = get("MARKETS_THEME_CSS")
    if theme and not Path(theme).is_file():
        raise SettingsError(f"MARKETS_THEME_CSS: no file at {theme}")
    return Settings(
        database_url=get("MARKETS_DATABASE_URL") or defaults.database_url,
        originals_dir=Path(get("MARKETS_ORIGINALS_DIR") or defaults.originals_dir),
        feeds=_feeds(get("MARKETS_FEEDS")),
        user_agent=get("MARKETS_USER_AGENT") or defaults.user_agent,
        openfigi_key=get("MARKETS_OPENFIGI_KEY") or "",
        retention_days=_positive("MARKETS_RETENTION_DAYS", get("MARKETS_RETENTION_DAYS")),
        host=get("MARKETS_HOST") or defaults.host,
        port=_port(get("MARKETS_PORT")) or defaults.port,
        web_dir=Path(get("MARKETS_WEB_DIR") or defaults.web_dir),
        theme_css=Path(theme) if theme else None,
    )


def _feeds(value: str | None) -> tuple[Feed, ...]:
    if value is None:
        return FEEDS
    ids = [v.strip() for v in value.split(",") if v.strip()]
    unknown = [i for i in ids if i not in BY_ID]
    if unknown or not ids:
        raise SettingsError(f"MARKETS_FEEDS: unknown feed {', '.join(unknown)}; known: {', '.join(BY_ID)}")
    if len(set(ids)) != len(ids):
        raise SettingsError("MARKETS_FEEDS: a feed is named twice")
    return tuple(BY_ID[i] for i in ids)


def _positive(name: str, value: str | None) -> int | None:
    if value is None:
        return None
    if not value.isdigit() or int(value) < 1:
        raise SettingsError(f"{name}: a whole number of days, 1 or more, not {value!r}")
    return int(value)


def _port(value: str | None) -> int | None:
    if value is None:
        return None
    if not value.isdigit() or not 1 <= int(value) <= 65535:
        raise SettingsError(f"MARKETS_PORT: a port number from 1 to 65535, not {value!r}")
    return int(value)


def load_or_exit() -> Settings:
    """For a program's start: the settings, or exit with the message that names what is wrong."""
    try:
        return load()
    except SettingsError as e:
        raise SystemExit(f"configuration: {e}") from None
