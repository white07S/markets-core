import threading

import pytest

from markets_core import collect
from markets_core.settings import ROOT, load


@pytest.mark.filterwarnings("ignore::pytest.PytestUnhandledThreadExceptionWarning")  # the point of the test
def test_the_collector_exits_with_an_error_when_a_thread_dies(monkeypatch):
    def dies(settings, stop):
        raise RuntimeError("broken")

    def runs(settings, stop: threading.Event):
        stop.wait(30)

    monkeypatch.setattr(collect, "load_or_exit", lambda: load(ROOT / "examples" / "minimal.toml", {}))
    monkeypatch.setattr(collect.logs, "setup", lambda secrets: None)
    monkeypatch.setattr(collect, "files_loop", dies)
    monkeypatch.setattr(collect, "names_loop", runs)
    with pytest.raises(SystemExit) as e:
        collect.main()
    assert e.value.code not in (0, None)
