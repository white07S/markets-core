import tomllib
import types
import typing
from pathlib import Path

import pytest
from markdown_it import MarkdownIt
from psycopg.conninfo import conninfo_to_dict

from markets_core.feeds import BY_ID, FEEDS
from markets_core.settings import ROOT, ConfigFile, Settings, SettingsError, load

EXAMPLES = ROOT / "examples"
SECRETS = {"MARKETS_DATABASE_PASSWORD": "example-password", "OPENFIGI_API_KEY": "example-key"}


def write(tmp_path: Path, text: str) -> Path:
    path = tmp_path / "markets.toml"
    path.write_text(text)
    return path


def schema() -> dict[str, typing.Any]:
    """Every option of the file, as `section.key`, with its pydantic field."""
    return {
        f"{section}.{key}": f
        for section, s in ConfigFile.model_fields.items()
        for key, f in s.annotation.model_fields.items()
    }


def test_the_minimal_example_loads_with_the_defaults():
    s = load(EXAMPLES / "minimal.toml", SECRETS)
    assert conninfo_to_dict(s.database_url) == {
        "user": "markets", "host": "127.0.0.1", "port": "5432", "dbname": "markets", "password": "example-password",
    }  # fmt: skip
    assert s.feeds == FEEDS and s.retention_days is None and s.openfigi_key == ""
    assert (s.round_seconds, s.concurrency) == (30, 4)
    assert (s.host, s.port, s.originals_dir) == ("127.0.0.1", 8000, EXAMPLES / "originals")
    assert s.web_dir == ROOT / "web" / "dist" and s.theme_css is None
    assert s.user_agent.startswith("markets-core/")


def test_the_full_example_sets_every_option():
    with (EXAMPLES / "full.toml").open("rb") as f:
        raw = tomllib.load(f)
    assert {f"{section}.{key}" for section, keys in raw.items() for key in keys} == set(schema())
    s = load(EXAMPLES / "full.toml", SECRETS)
    assert s == Settings(
        database_url=s.database_url,
        originals_dir=Path("/srv/markets/originals"),
        feeds=tuple(BY_ID[i] for i in ("lse-pre", "lse-post", "trq-uk-pre", "trq-uk-post")),
        round_seconds=60,
        concurrency=2,
        user_agent="example-collector/1.0 (+https://example.com/contact)",
        openfigi_key="example-key",
        retention_days=90,
        host="0.0.0.0",
        port=8080,
        web_dir=Path("/srv/markets/web"),
        theme_css=EXAMPLES / "theme.css",
    )
    assert conninfo_to_dict(s.database_url)["password"] == "example-password"
    assert conninfo_to_dict(s.database_url)["sslmode"] == "require"


def test_the_path_comes_from_markets_config(tmp_path):
    path = write(tmp_path, '[database]\nurl = "postgresql:///markets"\n')
    assert load(env={"MARKETS_CONFIG": str(path)}).database_url == "postgresql:///markets"


def test_secrets_are_not_in_the_settings_repr():
    s = load(EXAMPLES / "full.toml", SECRETS)
    assert "example-password" not in repr(s) and "example-key" not in repr(s)


@pytest.mark.parametrize(
    "text, message",
    [
        # unknown keys, at the top and in a section
        ('[database]\nurl = "postgresql:///m"\n[cache]\nsize = 1\n', "cache: unknown option"),
        ('[database]\nurl = "postgresql:///m"\n[api]\nprot = 8000\n', "api.prot: unknown option"),
        # wrong types: no coercion from strings or booleans
        ('[database]\nurl = "postgresql:///m"\n[api]\nport = "8000"\n', "api.port: Input should be"),
        (
            '[database]\nurl = "postgresql:///m"\n[retention]\ndays = true\n',
            "retention.days: Input should be",
        ),
        ('[database]\nurl = "postgresql:///m"\n[collector]\nfeeds = "lse-pre"\n', "collector.feeds"),
        # missing required
        ("[api]\nport = 8000\n", "database: required"),
        ("[database]\n", "database.url: required"),
        # out of range or not a known value
        ('[database]\nurl = "postgresql:///m"\n[api]\nport = 70000\n', "api.port"),
        ('[database]\nurl = "postgresql:///m"\n[retention]\ndays = 0\n', "retention.days"),
        ('[database]\nurl = "postgresql:///m"\n[collector]\nconcurrency = 0\n', "collector.concurrency"),
        ('[database]\nurl = "postgresql:///m"\n[collector]\nfeeds = ["lse-pre", "x"]\n', "unknown feed x"),
        ('[database]\nurl = "postgresql:///m"\n[collector]\nfeeds = ["lse-pre", "lse-pre"]\n', "twice"),
        ('[database]\nurl = "postgresql:///m"\n[collector]\nfeeds = []\n', "collector.feeds"),
        ('[database]\nurl = "postgresql:///m"\n[api]\ntheme_css = "none.css"\n', "api.theme_css: no file"),
        ('[database]\nurl = "postgres://["\n', "database.url: not a PostgreSQL connection string"),
        # not TOML at all
        ("[database\n", "not valid TOML"),
    ],
)
def test_a_bad_file_is_refused_naming_the_key(tmp_path, text, message):
    with pytest.raises(SettingsError, match=message.replace("[", r"\[")):
        load(write(tmp_path, text), {})


@pytest.mark.parametrize(
    "text, message",
    [
        ('[database]\nurl = "postgresql://markets:hunter2@db.example.com/markets"\n', "database.url: holds a password"),
        ('[database]\nurl = "host=db.example.com password=hunter2"\n', "database.url: holds a password"),
        ('[database]\nurl = "postgresql:///m?password=hunter2"\n', "database.url: holds a password"),
        # a value where the name of a variable belongs
        ('[database]\nurl = "postgresql:///m"\n[names]\nopenfigi_key_env = "ab-12-cd"\n', "names.openfigi_key_env"),
        ('[database]\nurl = "postgresql:///m"\n[names]\nopenfigi_key = "ab12cd"\n', "names.openfigi_key: unknown"),
    ],
)  # fmt: skip
def test_a_secret_written_in_the_file_is_refused(tmp_path, text, message):
    with pytest.raises(SettingsError, match=message) as e:
        load(write(tmp_path, text), {})
    assert "hunter2" not in str(e.value)


@pytest.mark.parametrize(
    "text, message",
    [
        ('[database]\nurl = "postgresql:///m"\npassword_env = "DB_PASSWORD"\n', "database.password_env"),
        ('[database]\nurl = "postgresql:///m"\n[names]\nopenfigi_key_env = "FIGI_KEY"\n', "names.openfigi_key_env"),
    ],
)  # fmt: skip
def test_a_named_secret_must_be_set(tmp_path, text, message):
    with pytest.raises(SettingsError, match=f"{message}: the environment variable [A-Z_]+ is not set"):
        load(write(tmp_path, text), {"DB_PASSWORD": "", "OTHER": "x"})


def test_a_missing_file_is_refused_naming_the_path(tmp_path):
    with pytest.raises(SettingsError, match="nothing.toml: cannot read"):
        load(tmp_path / "nothing.toml", {})


def readme_options() -> dict[str, list[str]]:
    """The README's Configuration table, by option: [type, default, meaning]."""
    tokens = MarkdownIt("commonmark").enable("table").parse((ROOT / "README.md").read_text())
    tables: list[list[list[str]]] = []
    in_table = False
    for t in tokens:
        if t.type in ("table_open", "table_close"):
            in_table = t.type == "table_open"
            tables += [[]] if in_table else []
        elif in_table and t.type == "tr_open":
            tables[-1].append([])
        elif in_table and t.type == "inline":
            tables[-1][-1].append(t.content)
    (table,) = [t for t in tables if t[0] == ["Option", "Type", "Default", "Meaning"]]
    return {row[0].strip("`"): row[1:] for row in table[1:]}


def type_word(annotation) -> str:
    """The README's word for a field's type: optional and constraints aside."""
    origin, args = typing.get_origin(annotation), typing.get_args(annotation)
    if origin is typing.Annotated:
        return type_word(args[0])
    if origin in (typing.Union, types.UnionType):
        (kind,) = [a for a in args if a is not type(None)]
        return type_word(kind)
    if origin is list:
        return f"list of {type_word(args[0])}s"
    return {str: "string", int: "integer"}[annotation]


def test_the_readme_lists_every_option_with_its_type_and_whether_it_is_required():
    documented = readme_options()
    assert set(documented) == set(schema())
    for key, f in schema().items():
        kind, default, meaning = documented[key]
        assert kind == type_word(f.annotation), key
        assert (default == "required") == f.is_required(), key
        assert meaning, key
