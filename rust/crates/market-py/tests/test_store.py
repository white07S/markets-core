"""What needs no database: the module's surface and the refusals of a connection."""

import pytest

import market_py


def test_the_functions_and_errors_are_there():
    for name in ["latest", "bars", "events", "snapshot", "replay", "Store", "MarketError"]:
        assert hasattr(market_py, name)
    assert market_py.DECIMAL_SCALE == 18


def test_a_store_refuses_a_bad_url_without_showing_it():
    with pytest.raises(ValueError, match="url") as refused:
        market_py.Store("postgresql://user:s3cret@db.example.com:notaport/markets")
    assert "s3cret" not in str(refused.value)


def test_a_store_refuses_an_unset_password_variable(monkeypatch):
    monkeypatch.delenv("EXAMPLE_UNSET_PASSWORD", raising=False)
    with pytest.raises(ValueError, match="EXAMPLE_UNSET_PASSWORD"):
        market_py.Store("postgresql://user@db.example.com/markets", password_env="EXAMPLE_UNSET_PASSWORD")
