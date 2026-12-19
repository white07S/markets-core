import json
import re
import tomllib
import types
import typing
from datetime import date
from pathlib import Path

import pytest
from markdown_it import MarkdownIt
from psycopg.conninfo import conninfo_to_dict

from markets_core.feeds import BY_ID, FEEDS
from markets_core.settings import (
    ROOT,
    ApiSettings,
    ArchiveSettings,
    ConfigFile,
    EvictSettings,
    S3Settings,
    Settings,
    SettingsError,
    load,
)

EXAMPLES = ROOT / "examples"
SECRETS = {
    "MARKETS_DATABASE_PASSWORD": "example-password",
    "MARKETS_ARCHIVE_PASSWORD": "example-archive-password",
    "MARKETS_EVICT_PASSWORD": "example-evict-password",
    "MARKETS_API_PASSWORD": "example-api-password",
    "OPENFIGI_API_KEY": "example-key",
    "S3_ACCESS_KEY_ID": "example-access",
    "S3_SECRET_ACCESS_KEY": "example-secret",
}


def write(tmp_path: Path, text: str) -> Path:
    path = tmp_path / "markets.toml"
    path.write_text(text)
    return path


def schema() -> dict[str, typing.Any]:
    """Every option of the file, as `section.key`, with its pydantic field."""
    return {
        f"{section}.{key}": f
        for section, s in ConfigFile.model_fields.items()
        for model in (typing.get_args(s.annotation) or (s.annotation,))
        if model is not type(None)
        for key, f in model.model_fields.items()
    }


def test_the_minimal_example_loads_with_the_defaults():
    s = load(EXAMPLES / "minimal.toml", SECRETS)
    assert s.database_url == "postgresql://markets@127.0.0.1:5432/markets"
    assert s.feeds == FEEDS and s.retention_days is None and s.openfigi_key == ""
    assert (s.recheck_days, s.rechecks_per_round) == (2, 8)
    assert (s.round_seconds, s.concurrency) == (30, 4)
    assert (s.host, s.port, s.originals_dir) == ("127.0.0.1", 8000, EXAMPLES / "originals")
    assert s.web_dir == ROOT / "web" / "dist" and s.theme_css is None
    assert s.user_agent.startswith("markets-core/")
    assert s.dmd_url == "https://dmd.lseg.com/api/web"
    assert s.s3 is None


def test_the_compose_example_listens_on_every_interface_and_keeps_originals_in_its_volume():
    s = load(EXAMPLES / "compose.toml", {})
    assert conninfo_to_dict(s.database_url)["host"] == "db"
    assert (s.host, s.port) == ("0.0.0.0", 8000)
    # compose.yaml mounts the file at /srv/markets/markets.toml and a volume at /srv/markets/originals.
    assert s.originals_dir == EXAMPLES / "originals"


def test_the_full_example_sets_every_option():
    with (EXAMPLES / "full.toml").open("rb") as f:
        raw = tomllib.load(f)
    assert {f"{section}.{key}" for section, keys in raw.items() for key in keys} == set(schema())
    s = load(EXAMPLES / "full.toml", SECRETS)
    assert s == Settings(
        database_url=s.database_url,
        originals_dir=Path("/srv/markets/originals"),
        s3=S3Settings(
            "example-originals",
            "https://storage.example.com/",
            "us-east-1",
            "example-access",
            "example-secret",
        ),
        feeds=tuple(BY_ID[i] for i in ("lse-pre", "lse-post", "trq-uk-pre", "trq-uk-post")),
        round_seconds=60,
        recheck_days=1,
        rechecks_per_round=4,
        concurrency=2,
        user_agent="example-collector/1.0 (+https://example.com/contact)",
        dmd_url="http://feed.example.com:8080/api/web",
        openfigi_key="example-key",
        openfigi_url="https://openfigi.example.com/v3/mapping",
        retention_days=90,
        host="0.0.0.0",
        port=8080,
        web_dir=Path("/srv/markets/web"),
        theme_css=EXAMPLES / "theme.css",
        archive=ArchiveSettings(
            database_url=s.archive.database_url,
            catalog_schema="archive_catalog",
            work_dir=Path("/srv/markets/archive-work"),
            duckdb_threads=4,
            duckdb_memory_mib=2048,
            process_memory_mib=4096,
            retain_days=3650,
            retention_mode="compliance",
        ),
        evict=EvictSettings(
            database_url=s.evict.database_url,
            keep_days=60,
            lock_timeout_seconds=10,
            overlap_days=14,
        ),
        api=ApiSettings(database_url=s.api.database_url, engine=True, collector_before=date(2026, 1, 5)),
    )
    assert conninfo_to_dict(s.api.database_url)["user"] == "markets_reader"
    assert conninfo_to_dict(s.api.database_url)["password"] == "example-api-password"
    assert conninfo_to_dict(s.evict.database_url)["user"] == "markets_evict"
    assert conninfo_to_dict(s.evict.database_url)["password"] == "example-evict-password"
    assert conninfo_to_dict(s.archive.database_url)["user"] == "markets_archive"
    assert conninfo_to_dict(s.archive.database_url)["password"] == "example-archive-password"
    assert conninfo_to_dict(s.database_url)["password"] == "example-password"
    # database.ca_file: libpq checks the chain against it, and the host name.
    for url in (s.database_url, s.archive.database_url, s.api.database_url):
        assert conninfo_to_dict(url)["sslmode"] == "verify-full"
        assert conninfo_to_dict(url)["sslrootcert"] == str(EXAMPLES / "database-ca.pem")


@pytest.mark.parametrize(
    "url, message",
    [
        ("postgresql:///m?sslmode=disable", "database.ca_file: needs TLS"),
        ("postgresql:///m?sslrootcert=other.pem", "database.ca_file: database.url names sslrootcert"),
    ],
)
def test_a_ca_file_is_refused_where_it_contradicts_the_url(tmp_path, url, message):
    (tmp_path / "ca.pem").write_text("-----BEGIN CERTIFICATE-----\n")
    with pytest.raises(SettingsError, match=message):
        load(write(tmp_path, f'[database]\nurl = "{url}"\nca_file = "ca.pem"\n'), {})


def test_a_ca_file_that_is_not_there_is_refused(tmp_path):
    with pytest.raises(SettingsError, match="database.ca_file: no file at"):
        load(write(tmp_path, '[database]\nurl = "postgresql:///m"\nca_file = "nowhere.pem"\n'), {})


@pytest.mark.parametrize("name", ["bundled-db.toml", "external-db.toml"])
def test_the_compose_smoke_test_configurations_load(name):
    s = load(ROOT / "ci" / "smoke" / name, {})
    assert s.dmd_url == "http://feed:8080/api/web" and s.host == "0.0.0.0"


def test_the_compose_smoke_test_s3_section_loads(tmp_path):
    """The smoke test appends ci/smoke/s3.toml to bundled-db.toml where the profile s3 runs."""
    smoke = ROOT / "ci" / "smoke"
    path = write(tmp_path, (smoke / "bundled-db.toml").read_text() + (smoke / "s3.toml").read_text())
    s = load(path, {"S3_ACCESS_KEY_ID": "smoke-access", "S3_SECRET_ACCESS_KEY": "smoke-secret"})
    assert s.s3 and s.s3.bucket == "markets" and s.s3.endpoint.startswith("http://s3:7070")


def test_the_path_comes_from_markets_config(tmp_path):
    path = write(tmp_path, '[database]\nurl = "postgresql:///markets"\n')
    assert load(env={"MARKETS_CONFIG": str(path)}).database_url == "postgresql:///markets"


def test_secrets_are_not_in_the_settings_repr():
    s = load(EXAMPLES / "full.toml", SECRETS)
    assert all(value not in repr(s) for value in SECRETS.values())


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
        (
            '[database]\nurl = "postgresql:///m"\n[collector]\nfeeds = ["lse-pre", "x"]\n',
            "item 2 is not a known feed; known: ",
        ),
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
        ('[database]\nurl = "postgresql://markets:hunter2@db.example.com/markets"\n', "database.url: holds password, a secret"),
        ('[database]\nurl = "host=db.example.com password=hunter2"\n', "database.url: holds password, a secret"),
        ('[database]\nurl = "postgresql:///m?password=hunter2"\n', "database.url: holds password, a secret"),
        # a value where the name of a variable belongs
        ('[database]\nurl = "postgresql:///m"\n[names]\nopenfigi_key_env = "ab-12-cd"\n', "names.openfigi_key_env"),
        ('[database]\nurl = "postgresql:///m"\n[names]\nopenfigi_key = "ab12cd"\n', "names.openfigi_key: unknown"),
    ],
)  # fmt: skip
def test_a_secret_written_in_the_file_is_refused(tmp_path, text, message):
    with pytest.raises(SettingsError, match=message) as e:
        load(write(tmp_path, text), {})
    assert "hunter2" not in str(e.value)


def test_a_missing_file_is_refused_naming_the_path(tmp_path):
    with pytest.raises(SettingsError, match="nothing.toml: cannot read"):
        load(tmp_path / "nothing.toml", {})


def readme_rows() -> list[list[str]]:
    """The rows of the README's Configuration table, as written (Markdown inside cells kept)."""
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
    (table,) = [t for t in tables if t[0][0] == "Option"]
    return table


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


def type_text(f) -> str:
    ge = next((m.ge for m in f.metadata if hasattr(m, "ge")), None)
    le = next((m.le for m in f.metadata if hasattr(m, "le")), None)
    bounds = f", {ge} to {le}" if le is not None else f", {ge} or more" if ge is not None else ""
    return type_word(f.annotation) + bounds


def expected_row(key: str, f) -> list[str]:
    default = (
        "required" if f.is_required() else "unset" if f.default is None else f"`{json.dumps(f.default)}`"
    )
    return [f"`{key}`", type_text(f), default, f.description, f"`{json.dumps(f.examples[0])}`"]


def test_the_readme_table_is_the_schema_row_for_row():
    """Type with its bounds, default, meaning and example, once per option, in the schema's order.
    On a difference, the expected table is printed to paste into the README."""
    expected = [["Option", "Type", "Default", "Meaning", "Example"]]
    expected += [expected_row(key, f) for key, f in schema().items()]
    table = "\n".join("| " + " | ".join(row) + " |" for row in expected)
    assert readme_rows() == expected, table


def test_the_full_example_uses_the_schema_examples():
    with (EXAMPLES / "full.toml").open("rb") as f:
        raw = tomllib.load(f)
    for key, f in schema().items():
        section, name = key.split(".")
        assert raw[section][name] == f.examples[0], key


# Review of the first version: each case below was accepted before.

DB = '[database]\nurl = "postgresql:///m"\n'


@pytest.mark.parametrize(
    "url",
    [
        "host=db.example.com sslpassword=hunter2",
        "postgresql://db.example.com/m?oauth_client_secret=hunter2",
        "host=db.example.com scram_client_key=hunter2",
    ],
)
def test_every_secret_connection_option_is_refused_without_echoing_it(tmp_path, url):
    with pytest.raises(SettingsError, match="database.url") as e:
        load(write(tmp_path, f'[database]\nurl = "{url}"\n'), {})
    assert "hunter2" not in str(e.value)


@pytest.mark.parametrize("option", ["database.password_env", "names.openfigi_key_env"])
def test_an_unset_secret_variable_is_reported_without_its_name(tmp_path, option):
    # Someone pasted the secret itself where the variable's name belongs; it fits the pattern.
    section, key = option.split(".")
    text = f'[database]\nurl = "postgresql:///m"\n{key} = "Hunter2Secret"\n'
    if section == "names":
        text = DB + f'[names]\n{key} = "Hunter2Secret"\n'
    with pytest.raises(SettingsError, match=option) as e:
        load(write(tmp_path, text), {})
    assert "Hunter2Secret" not in str(e.value)


@pytest.mark.parametrize("value", ["", "   ", "\t"])
@pytest.mark.parametrize(
    "text, key",
    [
        (DB + "password_env = \"PW\"\n", "database.password_env"),
        (DB + "[names]\nopenfigi_key_env = \"PW\"\n", "names.openfigi_key_env"),
    ],
)  # fmt: skip
def test_a_blank_secret_is_refused(tmp_path, text, key, value):
    with pytest.raises(SettingsError, match=f"{key}: the environment variable it names is not set"):
        load(write(tmp_path, text), {"PW": value})


@pytest.mark.parametrize("value", ["key-with-newline\n", "key with space", "kéy"])
def test_an_openfigi_key_that_cannot_be_sent_as_a_header_is_refused_without_echoing_it(tmp_path, value):
    with pytest.raises(SettingsError, match="names.openfigi_key_env") as e:
        load(write(tmp_path, DB + '[names]\nopenfigi_key_env = "KEY"\n'), {"KEY": value})
    assert value.strip() not in str(e.value)


@pytest.mark.parametrize(
    "text, key",
    [
        ('[database]\nurl = ""\n', "database.url"),
        ('[database]\nurl = "   "\n', "database.url"),
        (DB + '[collector]\nuser_agent = ""\n', "collector.user_agent"),
        (DB + '[collector]\nuser_agent = "agent/1.0\\nX-Injected: 1"\n', "collector.user_agent"),
        (DB + '[originals]\ndir = ""\n', "originals.dir"),
        (DB + '[originals]\ndir = " "\n', "originals.dir"),
        (DB + '[api]\nweb_dir = ""\n', "api.web_dir"),
        (DB + '[api]\ntheme_css = ""\n', "api.theme_css"),
        (DB + '[api]\nhost = ""\n', "api.host"),
        (DB + '[api]\nhost = " "\n', "api.host"),
        (DB + '[api]\nhost = "not an address"\n', "api.host"),
        (DB + '[api]\nhost = "127.0.0.1 "\n', "api.host"),
        (DB + "[collector]\nrecheck_days = 0\n", "collector.recheck_days"),
        (DB + "[collector]\nrecheck_days = 8\n", "collector.recheck_days"),
        (DB + "[collector]\nrechecks_per_round = 0\n", "collector.rechecks_per_round"),
        (DB + "[collector]\nrechecks_per_round = 101\n", "collector.rechecks_per_round"),
        (DB + "[collector]\nround_seconds = 10000000000\n", "collector.round_seconds"),
        (DB + "[retention]\ndays = 2147483648\n", "retention.days"),
        (DB + '[collector]\ndmd_url = ""\n', "collector.dmd_url"),
        (DB + '[collector]\ndmd_url = "feed.example.com/api"\n', "collector.dmd_url"),
        (DB + '[collector]\ndmd_url = "ftp://feed.example.com/api"\n', "collector.dmd_url"),
        (DB + '[collector]\ndmd_url = "https://user:hunter2@feed.example.com/api"\n', "collector.dmd_url"),
        (DB + '[collector]\ndmd_url = "https://feed.example.com/api?token=hunter2"\n', "collector.dmd_url"),
    ],
)
def test_a_blank_unsafe_or_out_of_range_value_is_refused(tmp_path, text, key):
    with pytest.raises(SettingsError, match=key):
        load(write(tmp_path, text), {})


def test_the_dmd_url_is_kept_without_a_trailing_slash(tmp_path):
    text = DB + '[collector]\ndmd_url = "http://127.0.0.1:8080/api/web/"\n'
    assert load(write(tmp_path, text), {}).dmd_url == "http://127.0.0.1:8080/api/web"


@pytest.mark.parametrize("host", ["127.0.0.1", "::1", "0.0.0.0", "10.0.0.5"])
def test_an_ip_address_is_a_valid_host(tmp_path, host):
    assert load(write(tmp_path, DB + f'[api]\nhost = "{host}"\n'), {}).host == host


def test_the_settings_name_their_secrets_for_the_logs_to_hide():
    assert load(EXAMPLES / "full.toml", SECRETS).secrets() == list(SECRETS.values())
    assert load(EXAMPLES / "minimal.toml", {}).secrets() == []


@pytest.mark.parametrize("name", ["S3_ACCESS_KEY_ID", "S3_SECRET_ACCESS_KEY"])
def test_s3_requires_both_credentials_in_the_environment(name):
    with pytest.raises(SettingsError, match="s3.*not set") as error:
        load(EXAMPLES / "full.toml", {**SECRETS, name: " "})
    assert name not in str(error.value)


@pytest.mark.parametrize(
    "option, key",
    [
        ("", "bucket"),
        ('bucket = "bucket/path"', "bucket"),
        ('region = "bad region"', "region"),
        ('access_key_id_env = "not-a-name"', "access_key_id_env"),
        ('secret_access_key = "hunter2"', "secret_access_key"),
        ('endpoint = "ftp://example.com"', "endpoint"),
        ('endpoint = "https://user:hunter2@example.com"', "endpoint"),
        ('endpoint = "https://example.com?token=hunter2"', "endpoint"),
    ],
)
def test_incomplete_or_invalid_s3_configuration_is_refused(tmp_path, option, key):
    with pytest.raises(
        SettingsError, match=f"s3.{key}: (?!required)" if option else "s3.bucket: required"
    ) as error:
        load(write(tmp_path, DB + "[s3]\n" + option), {})
    assert "hunter2" not in str(error.value)


# Second review: each case below was accepted before.


@pytest.mark.parametrize(
    "url",
    ["postgresql://", "postgresql:///", "postgresql://db.example.com", "host=db.example.com", "user=markets"],
)
def test_a_url_that_names_no_database_is_refused(tmp_path, url):
    with pytest.raises(SettingsError, match="database.url: names no database"):
        load(write(tmp_path, f'[database]\nurl = "{url}"\n'), {})


@pytest.mark.parametrize("agent", ["Café/1.0", " agent/1.0", "agent/1.0 ", "agent/1.0\u00a0x"])
def test_a_user_agent_that_cannot_be_sent_as_a_header_is_refused(tmp_path, agent):
    with pytest.raises(SettingsError, match="collector.user_agent"):
        load(write(tmp_path, DB + f'[collector]\nuser_agent = "{agent}"\n'), {})


def test_a_path_under_an_unknown_user_is_refused_naming_the_key(tmp_path):
    with pytest.raises(SettingsError, match="originals.dir"):
        load(write(tmp_path, DB + '[originals]\ndir = "~no-such-user-here/originals"\n'), {})


S3_SECTION = (
    "[s3]\nbucket = 'example-archive'\nendpoint = 'https://storage.example.com'\nregion = 'us-east-1'\n"
    "access_key_id_env = 'S3_ACCESS_KEY_ID'\nsecret_access_key_env = 'S3_SECRET_ACCESS_KEY'\n"
)


def test_the_archive_uses_the_database_login_unless_it_names_its_own(tmp_path):
    text = '[database]\nurl = "postgresql:///m"\npassword_env = "MARKETS_DATABASE_PASSWORD"\n' + S3_SECTION
    s = load(write(tmp_path, text + "[archive]\n"), SECRETS)
    assert s.archive.database_url == s.database_url
    assert (s.archive.catalog_schema, s.archive.work_dir) == ("lake", tmp_path / "archive-work")
    assert (s.archive.duckdb_threads, s.archive.duckdb_memory_mib, s.archive.process_memory_mib) == (
        2,
        1024,
        3072,
    )
    s = load(write(tmp_path, text + "[archive]\npassword_env = 'MARKETS_ARCHIVE_PASSWORD'\n"), SECRETS)
    assert conninfo_to_dict(s.archive.database_url) == {"dbname": "m", "password": "example-archive-password"}
    assert "example-archive-password" in s.secrets()


@pytest.mark.parametrize(
    "text, message",
    [
        ("[archive]\n", "archive: needs the [s3] section"),
        (S3_SECTION + "[archive]\nduckdb_memory_mib = 4096\n", "must be above archive.duckdb_memory_mib"),
        (
            S3_SECTION + "[archive]\nurl = 'postgresql://a:hunter2@h/m'\n",
            "give the password through archive.password_env",
        ),
        (S3_SECTION + "[archive]\ncatalog_schema = 'Lake; DROP'\n", "archive.catalog_schema"),
        (S3_SECTION + "[archive]\nduckdb_threads = 0\n", "archive.duckdb_threads"),
    ],
)
def test_a_bad_archive_section_is_refused(tmp_path, text, message):
    with pytest.raises(SettingsError, match=re.escape(message)) as refused:
        load(write(tmp_path, DB + text), SECRETS)
    assert "hunter2" not in str(refused.value)


def test_eviction_uses_the_database_login_unless_it_names_its_own(tmp_path):
    text = '[database]\nurl = "postgresql:///m"\npassword_env = "MARKETS_DATABASE_PASSWORD"\n' + S3_SECTION
    s = load(write(tmp_path, text + "[archive]\n[evict]\nkeep_days = 30\n"), SECRETS)
    assert s.evict == EvictSettings(s.database_url, keep_days=30, lock_timeout_seconds=5, overlap_days=7)
    assert (s.archive.retain_days, s.archive.retention_mode) == (None, "governance")
    s = load(
        write(
            tmp_path,
            text + "[archive]\n[evict]\nkeep_days = 30\npassword_env = 'MARKETS_EVICT_PASSWORD'\n",
        ),
        SECRETS,
    )
    assert conninfo_to_dict(s.evict.database_url) == {"dbname": "m", "password": "example-evict-password"}
    assert "example-evict-password" in s.secrets()


@pytest.mark.parametrize(
    "text, message",
    [
        (S3_SECTION + "[evict]\nkeep_days = 30\n", "evict: needs the [archive] section"),
        (S3_SECTION + "[archive]\n[evict]\n", "evict.keep_days: required"),
        (S3_SECTION + "[archive]\nretention_mode = 'legal'\n", "archive.retention_mode"),
        (S3_SECTION + "[archive]\nretain_days = 0\n", "archive.retain_days"),
        (S3_SECTION + "[archive]\n[evict]\nkeep_days = 0\n", "evict.keep_days"),
        (
            S3_SECTION + "[archive]\n[evict]\nkeep_days = 30\nlock_timeout_seconds = 0\n",
            "evict.lock_timeout",
        ),
        # The overlap period can be shortened to a day, never switched off.
        (S3_SECTION + "[archive]\n[evict]\nkeep_days = 30\noverlap_days = 0\n", "evict.overlap_days"),
        (
            S3_SECTION + "[archive]\n[evict]\nkeep_days = 30\nurl = 'postgresql://a:hunter2@h/m'\n",
            "give the password through evict.password_env",
        ),
    ],
)
def test_a_bad_evict_section_is_refused(tmp_path, text, message):
    with pytest.raises(SettingsError, match=re.escape(message)) as refused:
        load(write(tmp_path, DB + text), SECRETS)
    assert "hunter2" not in str(refused.value)


def test_an_unknown_feed_is_named_by_position_not_quoted(tmp_path):
    # A value pasted in the wrong place (a secret, say) is never echoed into the error.
    text = '[database]\nurl = "postgresql:///m"\n[collector]\nfeeds = ["lse-pre", "hunter2"]\n'
    with pytest.raises(SettingsError) as e:
        load(write(tmp_path, text), {})
    assert "collector.feeds" in str(e.value)
    assert "hunter2" not in str(e.value)


def test_the_api_reads_the_collector_tables_with_the_database_login_by_default(tmp_path):
    s = load(write(tmp_path, '[database]\nurl = "postgresql:///m"\npassword_env = "P"\n'), {"P": "pw"})
    assert s.api == ApiSettings(database_url=s.database_url)
    assert not s.api.reads_engine(date(2026, 1, 5))


def test_the_api_reads_the_engine_from_its_boundary_on(tmp_path):
    text = DB + '[api]\nstore = "engine"\ncollector_before = "2026-01-05"\nurl = "postgresql:///m?user=r"\n'
    s = load(write(tmp_path, text), {})
    assert conninfo_to_dict(s.api.database_url)["user"] == "r"
    assert not s.api.reads_engine(date(2026, 1, 4))
    assert s.api.reads_engine(date(2026, 1, 5)) and s.api.reads_engine(date(2026, 1, 6))
    s = load(write(tmp_path, DB + '[api]\nstore = "engine"\n'), {})
    assert s.api.reads_engine(date(1970, 1, 1))


@pytest.mark.parametrize(
    "api, message",
    [
        ('collector_before = "2026-01-05"', 'api.collector_before: needs api.store = "engine"'),
        ('store = "engine"\ncollector_before = "2026-02-30"', "api.collector_before"),
        ('store = "engine"\ncollector_before = "5 Jan 2026"', "api.collector_before"),
        ('store = "both"', "api.store"),
        ('url = "postgresql://r:hunter2@db.example.com/m"', "api.url: holds password, a secret"),
        ('url = "postgresql:///m"\npassword_env = "UNSET"', "api.password_env"),
    ],
)
def test_api_options_are_refused_naming_the_key(tmp_path, api, message):
    with pytest.raises(SettingsError, match=message) as e:
        load(write(tmp_path, DB + f"[api]\n{api}\n"), {})
    assert "hunter2" not in str(e.value)


@pytest.mark.parametrize(
    ("url", "refused"),
    [
        ("http://openfigi.example.com/v3/mapping", True),
        ("http://10.0.0.5:8080/v3/mapping", True),
        ("https://openfigi.example.com/v3/mapping", False),
        ("http://127.0.0.1:8080/v3/mapping", False),
        ("http://[::1]:8080/v3/mapping", False),
        ("http://localhost:8080/v3/mapping", False),
    ],
)
def test_an_openfigi_key_is_never_sent_in_clear_text_to_another_host(tmp_path, url, refused):
    text = DB + f'[names]\nopenfigi_key_env = "KEY"\nopenfigi_url = "{url}"\n'
    if refused:
        with pytest.raises(SettingsError, match="names.openfigi_url: would send the key") as e:
            load(write(tmp_path, text), {"KEY": "example-key"})
        assert "example-key" not in str(e.value)
    else:
        assert load(write(tmp_path, text), {"KEY": "example-key"}).openfigi_key == "example-key"
    # Without a key nothing secret is sent: any http(s) URL will do.
    assert load(write(tmp_path, DB + f'[names]\nopenfigi_url = "{url}"\n'), {}).openfigi_url == url
