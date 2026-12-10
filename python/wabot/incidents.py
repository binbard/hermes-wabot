"""Durable Gatus transitions. n8n owns notification timing and editable rules."""

import re
import time
import uuid

from .common import BridgeError


def initialize(db):
    db.execute("""CREATE TABLE IF NOT EXISTS incidents (
        service TEXT PRIMARY KEY, episode TEXT NOT NULL, phase TEXT NOT NULL,
        opened INTEGER NOT NULL, changed INTEGER NOT NULL)""")


def transition(db, service, phase, now=None):
    if (
        not isinstance(service, str)
        or not re.fullmatch(r"[\w .:/-]{1,120}", service)
        or phase not in ("TRIGGERED", "RESOLVED")
    ):
        raise BridgeError("Invalid service or incident phase.")
    now = int(time.time()) if now is None else now
    with db:
        old = db.execute(
            "SELECT * FROM incidents WHERE service=?", (service,)
        ).fetchone()
        if old is not None and old["phase"] == phase:
            return dict(old)
        if phase == "RESOLVED" and not old:
            return {}
        episode = old["episode"] if phase == "RESOLVED" else uuid.uuid4().hex
        opened = old["opened"] if phase == "RESOLVED" else now
        db.execute(
            "INSERT OR REPLACE INTO incidents VALUES(?,?,?,?,?)",
            (service, episode, phase, opened, now),
        )
    return dict(
        service=service, episode=episode, phase=phase, opened=opened, changed=now
    )


def current(db, ref):
    return (
        db.execute(
            "SELECT 1 FROM incidents WHERE episode=? AND phase=?",
            (ref["episode"], ref["phase"]),
        ).fetchone()
        is not None
    )
