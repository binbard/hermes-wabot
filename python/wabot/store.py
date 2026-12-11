"""Durable job admission and WhatsApp outbox. Only the supervisor dispatches."""

import hashlib
import json
import sqlite3
import time

from . import inbox
from .common import BridgeError, authorize, data_dir, policy


class Store:
    def __init__(self):
        root = data_dir()
        root.mkdir(mode=0o700, parents=True, exist_ok=True)
        self.db = sqlite3.connect(root / "work.sqlite", timeout=10)
        self.db.row_factory = sqlite3.Row
        self.db.execute("PRAGMA journal_mode=WAL")
        self.db.executescript("""
            CREATE TABLE IF NOT EXISTS jobs (
                id TEXT PRIMARY KEY, route TEXT NOT NULL, body TEXT NOT NULL,
                session TEXT NOT NULL, state TEXT NOT NULL DEFAULT 'queued',
                run TEXT, result TEXT, created REAL NOT NULL, next_poll REAL NOT NULL DEFAULT 0);
            CREATE TABLE IF NOT EXISTS outbox (
                id TEXT PRIMARY KEY, action TEXT NOT NULL, state TEXT NOT NULL DEFAULT 'queued',
                receipt TEXT, created REAL NOT NULL);
            CREATE TABLE IF NOT EXISTS attachment_claims (
                scope TEXT NOT NULL, message TEXT NOT NULL, job TEXT NOT NULL, PRIMARY KEY(scope, message));
            CREATE TABLE IF NOT EXISTS attachments (
                scope TEXT NOT NULL, message TEXT NOT NULL, payload TEXT NOT NULL, added REAL NOT NULL,
                PRIMARY KEY(scope, message));
        """)

        with self.db:
            self.db.execute("BEGIN IMMEDIATE")
            if "next_poll" not in {
                r[1] for r in self.db.execute("PRAGMA table_info(jobs)")
            }:
                self.db.execute(
                    "ALTER TABLE jobs ADD COLUMN next_poll REAL NOT NULL DEFAULT 0"
                )

    def submit(self, route, body, key):
        authorize(route)
        scope = route["session_key"]
        job = hashlib.sha256((scope + "\0" + key).encode()).hexdigest()
        session = hashlib.sha256(scope.encode()).hexdigest()
        self.db.execute("BEGIN IMMEDIATE")
        try:
            if self.db.execute("SELECT 1 FROM jobs WHERE id=?", (job,)).fetchone():
                self.db.commit()
                return job
            message = body.get("message", {})
            if message.get("attachment"):
                self.db.execute(
                    "INSERT OR REPLACE INTO attachments VALUES(?,?,?,?)",
                    (
                        scope,
                        message["message_id"],
                        json.dumps(message["attachment"]),
                        time.time(),
                    ),
                )
            prior = self.db.execute(
                "SELECT id,state,json_extract(body,'$.message.text') AS text, "
                "substr(result,1,800) AS reply FROM jobs "
                "WHERE json_extract(route,'$.session_key')=? ORDER BY created DESC LIMIT 6",
                (scope,),
            )
            body = dict(
                body,
                recent_requests=[
                    {
                        "job": r["id"][:12],
                        "state": r["state"],
                        "text": (r["text"] or "")[:500],
                        **({"reply": r["reply"]} if r["reply"] else {}),
                    }
                    for r in prior
                ],
            )
            quoted = message.get("quoted", {}).get("message_id")
            recent = self.db.execute(
                "SELECT message,payload FROM attachments WHERE scope=? AND added>? "
                "ORDER BY message=? DESC, added DESC LIMIT 8",
                (scope, time.time() - 86400, quoted),
            )
            body = dict(
                body,
                recent_attachments=[
                    dict(id=r[0], file=json.loads(r[1])) for r in recent
                ],
            )
            if self.db.execute(
                "SELECT 1 FROM jobs WHERE session=? AND state IN ('running','queued','waiting')",
                (session,),
            ).fetchone():
                session = job
            self.db.execute(
                "INSERT INTO jobs(id,route,body,session,created) VALUES(?,?,?,?,?)",
                (job, json.dumps(route), json.dumps(body), session, time.time()),
            )
            self.db.commit()
        except BaseException:
            self.db.rollback()
            raise
        return job

    def advance_media(self, row):
        """Claim one later, unclaimed attachment in the same authorized conversation."""
        route, body = json.loads(row["route"]), json.loads(row["body"])
        with self.db:
            self.db.execute("BEGIN IMMEDIATE")
            current = self.db.execute(
                "SELECT state FROM jobs WHERE id=?", (row["id"],)
            ).fetchone()
            if not current or current["state"] != "waiting_media":
                return False
            match = self.db.execute(
                "SELECT a.message,a.payload FROM attachments a LEFT JOIN attachment_claims c "
                "USING(scope,message) WHERE a.scope=? AND a.added>=? AND c.job IS NULL "
                "AND (?='any' OR json_extract(a.payload,'$.kind')=?) ORDER BY added LIMIT 1",
                (
                    route["session_key"],
                    row["created"],
                    body["await_kind"],
                    body["await_kind"],
                ),
            ).fetchone()
            if match:
                self.db.execute(
                    "INSERT INTO attachment_claims VALUES(?,?,?)",
                    (route["session_key"], match["message"], row["id"]),
                )
                body.pop("request", None)
                body["files"] = [json.loads(match["payload"])]
                body["received_message_id"] = match["message"]
                self.db.execute(
                    "UPDATE jobs SET body=?,run=NULL,next_poll=0,state='queued' WHERE id=?",
                    (json.dumps(body), row["id"]),
                )
                return True
            if time.time() >= body["media_deadline"]:
                note = "The requested attachment did not arrive in time. Reply to the file with the edit you want."
                self.finish(
                    row, note, [dict(kind="send", route=route, text=note, summary=True)]
                )
                return False
            self.db.execute(
                "UPDATE jobs SET next_poll=? WHERE id=?", (time.time() + 1, row["id"])
            )
        return False

    def enqueue(self, key, action):
        state = "queued"
        if action["route"].get("call_session") and (
            action.get("summary") or action.get("notice")
        ):
            state = "awaiting_call"
        encoded = json.dumps(action, sort_keys=True)
        self.db.execute(
            "INSERT OR IGNORE INTO outbox(id,action,state,created) VALUES(?,?,?,?)",
            (key, encoded, state, time.time()),
        )
        row = self.db.execute(
            "SELECT action,state FROM outbox WHERE id=?", (key,)
        ).fetchone()
        if row["action"] != encoded:
            raise BridgeError("This action ID already refers to another payload.")
        return row["state"]

    def take_call_reply(self, job, session):
        """Claim a ready reply for speech before submitting it to the provider."""
        row = self.db.execute(
            "SELECT id,action FROM outbox WHERE id LIKE ? AND state='awaiting_call' "
            "AND json_extract(action,'$.route.call_session')=? ORDER BY created LIMIT 1",
            (job + "-%", session),
        ).fetchone()
        if not row:
            return None
        action = json.loads(row["action"])
        if action.get("owner_inbox") and action["route"]["sender"] != policy()["owner"]:
            return None
        text = self.delivery_summary(action.get("after", []), action["text"])
        if text is None:
            return None
        with self.db:
            claimed = self.db.execute(
                "UPDATE outbox SET state='routed_to_call' WHERE id=? AND state='awaiting_call'",
                (row["id"],),
            ).rowcount
        if claimed:
            return text, bool(action.get("summary"))
        return None

    def finish(self, row, text, actions):
        with self.db:
            self.db.execute(
                "UPDATE outbox SET state='superseded' WHERE id LIKE ? AND "
                "state IN ('queued','awaiting_call') AND json_extract(action,'$.notice')=1",
                (row["id"] + "-%",),
            )
            for index, action in enumerate(actions):
                if action.get("summary"):
                    action["after"] = [f"{row['id']}-{i}" for i in range(index)]

                self.enqueue(f"{row['id']}-{index}", action)
            self.db.execute(
                "UPDATE jobs SET state='finished',result=? WHERE id=?",
                (text, row["id"]),
            )

    def receipt(self, key, state, receipt, since=None):
        with self.db:
            changed = self.db.execute(
                "UPDATE outbox SET state=?,receipt=? WHERE id=? AND state='dispatching'",
                (state, receipt, key),
            ).rowcount
            if changed and state == "sent" and since is not None:
                action = json.loads(
                    self.db.execute(
                        "SELECT action FROM outbox WHERE id=?", (key,)
                    ).fetchone()[0]
                )
                if action.get("watch_reply"):
                    inbox.arm(self, action, since)

    def recover(self):
        # Discard pending blanket alerts left by the retired notification release.
        with self.db:
            self.db.execute(
                "UPDATE outbox SET state='superseded' WHERE id LIKE 'dm-alert-%' AND state='queued'"
            )
        # Delivery across a disconnect has an ambiguous remote outcome. Never resend blindly.
        with self.db:
            self.db.execute(
                "UPDATE outbox SET state='unknown' WHERE state='dispatching'"
            )

    def delivery_summary(self, dependencies, summary):
        receipts = [
            self.db.execute(
                "SELECT state,receipt FROM outbox WHERE id=?", (key,)
            ).fetchone()
            for key in dependencies
        ]
        if any(r is None or r["state"] in ("queued", "dispatching") for r in receipts):
            return None
        if any(r["state"] != "sent" for r in receipts):
            return "Hermes finished the task, but could not confirm every requested action."
        if receipts:
            return summary + "\nReceipt: " + ", ".join(r["receipt"] for r in receipts)
        return summary

    def result(self, key):
        row = self.db.execute("SELECT result FROM jobs WHERE id=?", (key,)).fetchone()
        if not row or row[0] is None:
            return None
        actions = self.db.execute(
            "SELECT id,action FROM outbox WHERE id LIKE ?", (key + "-%",)
        )
        deps = [
            r["id"]
            for r in actions
            if not (action := json.loads(r["action"])).get("summary")
            and not action.get("notice")
        ]
        return self.delivery_summary(deps, row[0])
