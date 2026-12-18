import logging
import sys
import threading

from markets_core.logs import redacting_handler, setup


def test_secrets_are_redacted_from_messages_and_tracebacks(capsys):
    log = logging.getLogger("test_logs")
    log.addHandler(redacting_handler(["s3cr3t-key", ""]))
    try:
        log.error("sent s3cr3t-key")
        try:
            raise ValueError("Illegal header value b's3cr3t-key\\n'")
        except ValueError:
            log.exception("naming failed")
    finally:
        log.handlers.clear()
    err = capsys.readouterr().err
    assert "s3cr3t-key" not in err
    assert "sent [redacted]" in err and "Illegal header value b'[redacted]" in err


def test_an_uncaught_exception_is_written_redacted(capsys, monkeypatch):
    monkeypatch.setattr(sys, "excepthook", sys.excepthook)
    root = logging.getLogger()
    handlers, level = root.handlers[:], root.level
    try:
        setup(["s3cr3t-key"])
        try:
            raise RuntimeError("failed with s3cr3t-key")
        except RuntimeError as e:
            sys.excepthook(type(e), e, e.__traceback__)
    finally:
        root.handlers[:] = handlers
        root.setLevel(level)
    err = capsys.readouterr().err
    assert "s3cr3t-key" not in err and "failed with [redacted]" in err


def test_an_exception_that_ends_a_thread_is_written_redacted(capsys, monkeypatch):
    monkeypatch.setattr(sys, "excepthook", sys.excepthook)
    monkeypatch.setattr(threading, "excepthook", threading.excepthook)
    root = logging.getLogger()
    handlers, level = root.handlers[:], root.level
    try:
        setup(["s3cr3t-key"])

        def fails():
            raise RuntimeError("failed with s3cr3t-key")

        t = threading.Thread(target=fails)
        t.start()
        t.join()
    finally:
        root.handlers[:] = handlers
        root.setLevel(level)
    err = capsys.readouterr().err
    assert "s3cr3t-key" not in err and "failed with [redacted]" in err
