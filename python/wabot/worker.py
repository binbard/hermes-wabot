"""Owns Runs polling and dispatch claims, independently of phone-call lifetime."""

import asyncio
import hmac
import json
import os
import re
import shutil
import sys
import time

from aiohttp import ClientSession, ClientTimeout, web

from . import inbox, incidents
from .call_session import call_is_live
from .common import BridgeError, data_dir, emit, policy
from .runs import run_job
from .store import Store


async def input_lines():
    reader = asyncio.StreamReader(limit=1 << 20)
    transport, _ = await asyncio.get_running_loop().connect_read_pipe(
        lambda: asyncio.StreamReaderProtocol(reader), sys.stdin.buffer
    )
    try:
        while line := await reader.readline():
            yield json.loads(line)
    finally:
        transport.close()


class Supervisor:
    def __init__(self, store):
        self.store = store
        self.connected = False
        self.last_heartbeat = 0
        self.jobs = {}
        incidents.initialize(store.db)
        inbox.initialize(store.db)

    def ready(self):
        return self.connected and time.monotonic() - self.last_heartbeat < 10

    def event(self, event):
        if event["type"] == "health":
            self.connected = event["connected"] is True
            self.last_heartbeat = time.monotonic()
        elif event["type"] == "inbox":
            inbox.record(self.store, event)
        elif event["type"] == "receipt":
            self.store.receipt(
                event["id"], event["state"], event["receipt"], event.get("since")
            )
            if event["state"] in (
                "failed",
                "busy",
                "no_answer",
                "rejected",
                "ended_before_answer",
            ):
                row = self.store.db.execute(
                    "SELECT action FROM outbox WHERE id=?", (event["id"],)
                ).fetchone()
                if row:
                    action = json.loads(row[0])
                    if action["kind"] == "call":
                        reason = action["text"]
                        with self.store.db:
                            self.store.enqueue(
                                event["id"] + "-fallback",
                                dict(action, kind="send", text=reason),
                            )

    def dispatch(self):
        if not self.ready():
            return
        db = self.store.db
        capacity = (
            8
            - db.execute(
                "SELECT COUNT(*) FROM outbox WHERE state='dispatching'"
            ).fetchone()[0]
        )
        rows = db.execute(
            "SELECT id,action,state FROM outbox WHERE state IN ('queued','awaiting_call') ORDER BY created"
        ).fetchall()
        for row in rows:
            if capacity <= 0:
                break
            action = json.loads(row["action"])
            if row["state"] == "awaiting_call" and call_is_live(
                action["route"]["call_session"]
            ):
                continue
            if action.get("after"):
                summary = self.store.delivery_summary(action["after"], action["text"])
                if summary is None:
                    continue
                action["text"] = summary
            if action.get("expires", float("inf")) <= time.time() or (
                action.get("incident") and not incidents.current(db, action["incident"])
            ):
                with db:
                    db.execute(
                        "UPDATE outbox SET state='expired' WHERE id=?", (row["id"],)
                    )
                continue
            with db:
                claimed = db.execute(
                    "UPDATE outbox SET state='dispatching' WHERE id=? AND state=?",
                    (row["id"], row["state"]),
                ).rowcount
            if not claimed:
                continue
            emit("dispatch", id=row["id"], action=action)
            capacity -= 1

    async def work(self, http):
        cleanup_at = 0
        try:
            while True:
                for job, task in list(self.jobs.items()):
                    if task.done():
                        del self.jobs[job]
                        task.result()
                # Paginate past in-flight requests so a slow job cannot block other contacts.
                rows = self.store.db.execute(
                    "SELECT * FROM jobs WHERE state IN ('queued','running','waiting_media') AND next_poll <= ? ORDER BY next_poll,created LIMIT 16",
                    (time.time(),),
                )
                for row in rows.fetchall():
                    if len(self.jobs) >= 8:
                        break
                    if row["id"] not in self.jobs:
                        self.jobs[row["id"]] = asyncio.create_task(
                            run_job(self.store, http, row)
                        )
                self.dispatch()
                if time.monotonic() >= cleanup_at:
                    self.prune()
                    cleanup_at = time.monotonic() + 3600
                await asyncio.sleep(0.25)
        finally:
            for task in self.jobs.values():
                task.cancel()
            await asyncio.gather(*self.jobs.values(), return_exceptions=True)

    def prune(self):
        cutoff = time.time() - 7 * 86400
        db = self.store.db
        with db:
            db.execute(
                "DELETE FROM inbox WHERE stamp<?", (time.time() - inbox.RETENTION,)
            )
        # Retain files while work or outbound delivery can still use them.
        if (
            db.execute("SELECT 1 FROM jobs WHERE state!='finished' LIMIT 1").fetchone()
            or db.execute(
                "SELECT 1 FROM outbox WHERE state IN ('queued','dispatching','awaiting_call') LIMIT 1"
            ).fetchone()
        ):
            return
        with db:
            db.execute(
                "DELETE FROM attachment_claims WHERE job IN (SELECT id FROM jobs WHERE created<?)",
                (cutoff,),
            )
            db.execute("DELETE FROM attachments WHERE added<?", (cutoff,))
            db.execute("DELETE FROM jobs WHERE created<?", (cutoff,))
            db.execute("DELETE FROM outbox WHERE created<?", (cutoff,))
        for directory in (data_dir() / "workspaces").glob("*/outputs/*"):
            if (
                directory.is_dir()
                and not directory.is_symlink()
                and directory.stat().st_mtime < cutoff
            ):
                shutil.rmtree(directory)
        for path in (data_dir() / "workspaces").glob("*/inputs/*"):
            if path.is_file() and path.stat().st_mtime < cutoff:
                path.unlink(missing_ok=True)

    def app(self, token):
        app = web.Application(client_max_size=32768)

        async def health(request):
            status = {"alive": True, "whatsapp": self.ready()}
            if release := os.getenv("WABOT_RELEASE"):
                status.update(release=release, listener_pid=os.getppid())
            return web.json_response(
                status,
                status=503 if request.path == "/ready" and not self.ready() else 200,
            )

        def check_token(request):
            if not token or not hmac.compare_digest(
                request.headers.get("Authorization", ""), "Bearer " + token
            ):
                raise web.HTTPUnauthorized()

        async def incident(request):
            check_token(request)
            if request.method == "GET":
                rows = self.store.db.execute(
                    "SELECT * FROM incidents WHERE phase='TRIGGERED' OR changed>?",
                    (int(time.time()) - 86400,),
                )
                return web.json_response({"incidents": [dict(r) for r in rows]})
            try:
                data = await request.json()
                return web.json_response(
                    incidents.transition(self.store.db, data["service"], data["phase"])
                )
            except (KeyError, TypeError, ValueError, BridgeError):
                raise web.HTTPBadRequest(text="Invalid incident transition.")

        async def notification(request):
            check_token(request)
            if request.method == "GET":
                row = self.store.db.execute(
                    "SELECT state,receipt FROM outbox WHERE id=?",
                    ("alert-" + request.match_info["id"],),
                ).fetchone()
                if not row:
                    raise web.HTTPNotFound()
                return web.json_response(dict(row))
            try:
                body = await request.json()
                ident, kind, text = body["id"], body["channel"], body["text"]
                if (
                    not re.fullmatch(r"[A-Za-z0-9_.:-]{1,140}", ident)
                    or kind not in ("call", "message")
                    or not isinstance(text, str)
                    or not 0 < len(text) <= 3000
                ):
                    raise ValueError
                expires = int(body["expires"])
                cfg = policy()
                sender = cfg["owner"]
                name = cfg["users"][sender]["default"]
                route = dict(
                    sender=sender,
                    personality=name,
                    agent=cfg["personalities"][name]["agent"],
                    group_call=False,
                )
                action = dict(
                    route=route,
                    kind="call" if kind == "call" else "send",
                    text=text,
                    expires=expires,
                )
                if "incident" in body:
                    ref = body["incident"]
                    if not incidents.current(self.store.db, ref):
                        return web.json_response({"state": "superseded"})
                    action["incident"] = dict(
                        episode=ref["episode"], phase=ref["phase"]
                    )
                with self.store.db:
                    key = "alert-" + ident
                    old = self.store.db.execute(
                        "SELECT action,state FROM outbox WHERE id=?", (key,)
                    ).fetchone()
                    if (
                        old
                        and action.get("incident")
                        and json.loads(old["action"]).get("incident")
                        == action["incident"]
                    ):
                        state = old["state"]
                        if state in ("queued", "expired"):
                            self.store.db.execute(
                                "UPDATE outbox SET state='queued',action=? WHERE id=?",
                                (json.dumps(action, sort_keys=True), key),
                            )
                            state = "queued"
                    else:
                        state = self.store.enqueue(key, action)
            except (ValueError, KeyError, TypeError):
                raise web.HTTPBadRequest(text="Invalid notification fields.")
            except BridgeError as exc:
                raise web.HTTPConflict(text=str(exc))
            return web.json_response({"id": ident, "state": state}, status=202)

        app.router.add_get("/health", health)
        app.router.add_get("/ready", health)
        app.router.add_get("/v1/incidents", incident)
        app.router.add_post("/v1/incidents", incident)
        app.router.add_post("/v1/notifications", notification)
        app.router.add_get("/v1/notifications/{id}", notification)
        return app


async def serve():
    store = Store()
    store.recover()
    daemon = Supervisor(store)
    runner = web.AppRunner(daemon.app(os.getenv("WABOT_NOTIFY_TOKEN")), access_log=None)
    await runner.setup()
    await web.TCPSite(
        runner,
        os.getenv("WABOT_BIND", "127.0.0.1"),
        int(os.getenv("WABOT_PORT", "8791")),
    ).start()

    async def receive():
        async for event in input_lines():
            daemon.event(event)

    try:
        async with ClientSession(
            timeout=ClientTimeout(total=25), trust_env=False
        ) as http:
            tasks = [
                asyncio.create_task(receive()),
                asyncio.create_task(daemon.work(http)),
            ]
            try:
                done, _ = await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
                for task in done:
                    task.result()
            finally:
                for task in tasks:
                    task.cancel()
                await asyncio.gather(*tasks, return_exceptions=True)
    finally:
        await runner.cleanup()
        store.db.close()
