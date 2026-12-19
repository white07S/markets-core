"""Logging for the programs, with the configuration's secrets hidden: a secret that ends up in a
message or an exception's text (a key quoted by an HTTP library, say) is written as [redacted]."""

import logging
import sys
import threading
from collections.abc import Iterable

FORMAT = "%(asctime)s %(name)s %(message)s"


class _Redacting(logging.Formatter):
    def __init__(self, secrets: Iterable[str]):
        super().__init__(FORMAT)
        self._secrets = [s for s in secrets if s]

    def format(self, record: logging.LogRecord) -> str:
        return redact(super().format(record), self._secrets)


def redact(text: str, secrets: Iterable[str]) -> str:
    """`text` with every non-empty secret in it written as [redacted]: for what a program writes
    other than through its logs (a report on standard output)."""
    for secret in secrets:
        if secret:
            text = text.replace(secret, "[redacted]")
    return text


def redacting_handler(secrets: Iterable[str]) -> logging.Handler:
    """A handler to standard error that hides `secrets` in everything it writes."""
    handler = logging.StreamHandler()
    handler.setFormatter(_Redacting(secrets))
    return handler


def setup(secrets: Iterable[str]) -> None:
    """The root logger at INFO, through a redacting handler; an exception nothing caught is
    written through it too (in the main thread or another), rather than straight to standard
    error."""
    logging.basicConfig(level=logging.INFO, handlers=[redacting_handler(secrets)], force=True)

    def uncaught(kind, value, traceback) -> None:
        logging.getLogger("markets_core").critical("stopped", exc_info=(kind, value, traceback))

    def thread_ended(args: threading.ExceptHookArgs) -> None:
        uncaught(args.exc_type, args.exc_value, args.exc_traceback)

    sys.excepthook = uncaught
    threading.excepthook = thread_ended
