"""The voice process holds a lock until its call ends or hands over."""

import fcntl
import re
import uuid
from contextlib import contextmanager

from .common import data_dir


@contextmanager
def live_call():
    directory = data_dir() / "calls"
    directory.mkdir(parents=True, exist_ok=True, mode=0o700)
    token = uuid.uuid4().hex
    path = directory / token
    with path.open("xb") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        try:
            yield token
        finally:
            path.unlink(missing_ok=True)


def call_is_live(token):
    if not isinstance(token, str) or not re.fullmatch(r"[a-f0-9]{32}", token):
        return False
    path = data_dir() / "calls" / token
    try:
        with path.open("rb") as lock:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                return True
            # The process exited before removing this unique session marker.
            path.unlink(missing_ok=True)
    except FileNotFoundError:
        pass
    return False
