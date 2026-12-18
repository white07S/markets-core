from pathlib import Path

import pytest

from markets_core.feeds import FEEDS
from markets_core.settings import SettingsError, load


def test_nothing_set_gives_the_neutral_defaults():
    s = load({})
    assert s.database_url == "postgresql:///markets"
    assert s.feeds == FEEDS and s.retention_days is None and s.openfigi_key == ""
    assert (s.host, s.port, s.originals_dir) == ("127.0.0.1", 8000, Path("originals"))
    assert s.user_agent.startswith("markets-core/")


def test_every_variable_is_read(tmp_path):
    theme = tmp_path / "theme.css"
    theme.write_text(":root {}")
    s = load(
        {
            "MARKETS_DATABASE_URL": "postgresql://reader@db.example.com/markets",
            "MARKETS_ORIGINALS_DIR": "/srv/markets/originals",
            "MARKETS_FEEDS": "lse-pre, lse-post",
            "MARKETS_USER_AGENT": "example-agent/1.0",
            "MARKETS_OPENFIGI_KEY": "test-key",
            "MARKETS_RETENTION_DAYS": "30",
            "MARKETS_HOST": "0.0.0.0",
            "MARKETS_PORT": "9000",
            "MARKETS_WEB_DIR": "/srv/markets/web",
            "MARKETS_THEME_CSS": str(theme),
        }
    )
    assert [f.id for f in s.feeds] == ["lse-pre", "lse-post"]
    assert (s.retention_days, s.port, s.openfigi_key, s.theme_css) == (30, 9000, "test-key", theme)
    assert s.originals_dir == Path("/srv/markets/originals")


@pytest.mark.parametrize(
    "name, value",
    [
        ("MARKETS_FEEDS", "lse-pre,no-such-feed"),
        ("MARKETS_FEEDS", "lse-pre,lse-pre"),
        ("MARKETS_RETENTION_DAYS", "0"),
        ("MARKETS_RETENTION_DAYS", "60d"),
        ("MARKETS_PORT", "70000"),
        ("MARKETS_THEME_CSS", "/no/such/theme.css"),
    ],
)
def test_a_value_that_is_not_valid_is_refused_by_name(name, value):
    with pytest.raises(SettingsError, match=name):
        load({name: value})
