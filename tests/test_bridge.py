import asyncio
import base64
import json
import os
import tempfile
import time
import unittest
from contextlib import redirect_stdout
from io import StringIO
from pathlib import Path
from unittest.mock import AsyncMock, patch

import talk_realtime as rt
from aiohttp import ClientSession, web
from aiohttp.test_utils import TestClient, TestServer
from wabot import inbox
from wabot.call_session import live_call
from wabot.common import BridgeError, profile_name
from wabot.contacts import Directory
from wabot.lifecycle import CallLifecycle, wants_to_end
from wabot.rules import validate
from wabot.runs import instructions, parse_output, run_job, workspace
from wabot.store import Store
from wabot.voice import Voice
from wabot.worker import Supervisor


class BridgeTests(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        root = Path(self.tmp.name)
        self.cfg = json.loads(Path("config/bot.example.json").read_text())
        self.cfg_path = root / "bot.json"
        self.cfg_path.write_text(json.dumps(self.cfg))
        sender = self.cfg["owner"]
        directory = root / "contacts.json"
        directory.write_text(json.dumps({sender: {"Priya": "+12025550102"}}))
        env = patch.dict(
            os.environ,
            {
                "WABOT_CONFIG": str(self.cfg_path),
                "WABOT_DATA_DIR": str(root / "data"),
                "WABOT_CONTACTS": str(directory),
                "WABOT_ARDON_KEY": "local-fixture",
            },
        )
        env.start()
        self.addCleanup(env.stop)
        self.store = Store()
        self.addCleanup(self.store.db.close)
        self.route = dict(
            sender=sender,
            personality="ardon",
            agent="ardon",
            group_call=False,
            voice="ember",
            session_key="agent:ardon:private-test",
            name="Ardon",
            language="en",
            instructions="Test agent",
            available_personalities=["Ardon"],
        )
        self.daemon = Supervisor(self.store)

    def submit(self, text, key):
        return self.store.submit(self.route, dict(message=dict(text=text)), key)

    def row(self, job):
        return self.store.db.execute("SELECT * FROM jobs WHERE id=?", (job,)).fetchone()

    async def http_fixture(self, app):
        server = TestServer(app)
        client = TestClient(server)
        await client.start_server()
        self.addAsyncCleanup(client.close)
        return client

    async def test_real_http_runs_and_durable_outbox(self):
        file = workspace(self.route) / "inputs" / "sample.mp4"
        file.parent.mkdir(parents=True)
        file.write_bytes(b"fixture")
        payload = dict(
            message=dict(
                message_id="m1", text="Edit this clip", attachment={"path": str(file)}
            )
        )
        job = self.store.submit(self.route, payload, "m1")
        self.assertEqual(job, self.store.submit(self.route, payload, "m1"))
        second = self.submit("Read my last task aloud", "m2")
        self.assertNotEqual(self.row(job)["session"], self.row(second)["session"])
        self.assertEqual(
            json.loads(self.row(second)["body"])["recent_attachments"][0]["id"], "m1"
        )
        requests = []

        async def create(req):
            self.assertEqual(req.headers["Authorization"], "Bearer local-fixture")
            self.assertEqual(req.headers["Idempotency-Key"], job)
            self.assertEqual(
                req.headers["X-Hermes-Session-Key"], self.route["session_key"]
            )
            data = await req.json()
            self.assertIn("available input files", data["instructions"].lower())
            self.assertIn("wabot-maintenance", data["instructions"])
            requests.append(data)
            return web.json_response({"run_id": "run-1"}, status=202)

        async def status(req):
            return web.json_response(
                dict(
                    status="completed",
                    output=json.dumps(
                        dict(
                            summary="Clip ready",
                            deliveries=[dict(contact="Priya", file="cut.mp4")],
                        )
                    ),
                )
            )

        service = web.Application()
        service.router.add_post("/p/ardon/v1/runs", create)
        service.router.add_get("/p/ardon/v1/runs/run-1", status)
        client = await self.http_fixture(service)
        with patch.dict(
            os.environ, {"WABOT_HERMES_URL": str(client.make_url("/")).rstrip("/")}
        ):
            async with ClientSession() as http:
                await run_job(self.store, http, self.row(job))
        self.assertEqual(len(requests), 1)
        self.assertIsNone(self.store.result(job))
        self.daemon.event({"type": "health", "connected": True})
        with redirect_stdout(StringIO()) as out:
            self.daemon.dispatch()
        sent = json.loads(out.getvalue())
        self.assertEqual(sent["action"]["recipient"], "+12025550102")
        self.daemon.event(
            dict(type="receipt", id=sent["id"], state="sent", receipt="WA-test-receipt")
        )
        self.assertIn("WA-test-receipt", self.store.result(job))
        with redirect_stdout(StringIO()) as out:
            self.daemon.dispatch()
        self.assertEqual(
            json.loads(out.getvalue())["action"]["text"],
            "Clip ready\nReceipt: WA-test-receipt",
        )
        self.store.recover()
        with redirect_stdout(StringIO()) as out:
            self.daemon.dispatch()
        self.assertEqual(out.getvalue(), "")

    def test_scope_revocation_and_output_paths(self):
        friend = dict(
            self.route, sender="+12025550101", personality="dumo", agent="dumo"
        )
        self.assertNotEqual(
            profile_name(friend), profile_name(dict(friend, sender=self.cfg["owner"]))
        )
        self.assertEqual(profile_name(dict(friend, group_call=True)), "dumo-group")
        with self.assertRaises(BridgeError):
            self.store.submit(dict(friend, personality="adria"), {}, "one")
        with self.assertRaises(BridgeError):
            parse_output(
                self.route, "a" * 64, '{"deliveries":[{"file":"../unrelated.txt"}]}'
            )
        with self.assertRaises(BridgeError):
            parse_output(
                self.route,
                "a" * 64,
                '{"deliveries":[{"contact":"unknown","text":"hello"}]}',
            )
        self.assertEqual(
            parse_output(dict(self.route, group_call=True), "test", "Group answer"),
            ("Group answer", []),
        )

    async def test_spoken_named_send_uses_saved_contact_for_text_and_media(self):
        records = [
            dict(name="Alex Rao", first_name="एलेक्स", jid="12025550103@s.whatsapp.net"),
            dict(name="Someone Else", first_name="Someone", jid="9012@lid"),
        ]
        path = Path(os.environ["WABOT_DATA_DIR"]) / "whatsapp-contacts.json"
        path.write_text(json.dumps(records))
        answer = json.dumps(
            dict(
                summary="Done",
                deliveries=[
                    dict(contact="एलेक्स", text="Hello"),
                    dict(contact="Alex", file="clip.mp4"),
                ],
            )
        )
        with live_call() as session:
            route = dict(self.route, call_session=session)
            job = self.store.submit(
                route,
                {
                    "source": "voice",
                    "message": {"text": "Message एलेक्स Hello and send him the clip."},
                },
                "named-call",
            )
            with patch(
                "wabot.runs.api",
                side_effect=[
                    {"run_id": "r"},
                    {"status": "completed", "output": answer},
                ],
            ) as api:
                await run_job(self.store, None, self.row(job))
            request = api.await_args_list[0].args
            body = next(
                value
                for value in request
                if isinstance(value, dict) and "input" in value
            )
            hints = json.loads(body["input"])["recipient_names"]
            self.assertEqual(hints["saved"], ["Alex Rao"])
            self.assertNotIn("12025550103", body["input"])
            self.daemon.event(dict(type="health", connected=True))
            with redirect_stdout(StringIO()) as out:
                self.daemon.dispatch()
            actions = [
                json.loads(line)["action"] for line in out.getvalue().splitlines()
            ]
            self.assertEqual([a["recipient"] for a in actions], ["+12025550103"] * 2)
            self.assertEqual(actions[0]["text"], "Hello")
            self.assertEqual(actions[1]["file"], "clip.mp4")

    def incoming(self, peer, text, ident, stamp=None, **extra):
        now = time.time() if stamp is None else stamp
        event = dict(
            type="inbox",
            owner=self.cfg["owner"],
            peer=peer,
            kind="text",
            text=text,
            message_id=ident,
            timestamp=int(now),
            observed=now,
        )
        self.daemon.event(event | extra)

    async def test_private_call_looks_up_an_earlier_link_and_resumes_original_job(self):
        from datetime import date, datetime

        alex = "+12025550199"
        Path(os.environ["WABOT_CONTACTS"]).write_text(
            json.dumps({self.cfg["owner"]: {"Alex": alex}})
        )
        last_night = datetime.combine(date.today(), datetime.min.time()).timestamp() - 1
        now = time.time()
        link = "https://youtu.be/demo"
        self.incoming(alex, link, "earlier", last_night, lid="1234@lid")
        self.incoming(alex, link, "earlier", last_night, lid="1234@lid")
        self.incoming(alex, "OK", "latest", now)
        self.incoming("+12025550198", "secret unrelated content", "other", now)
        self.incoming(self.cfg["owner"], "own request", "owner", now)
        self.incoming(alex, "expired", "expired", now - 9 * 86400)

        def query(**q):
            return inbox.lookup(self.store.db, self.route, q, "Alex")

        self.assertEqual(query(period="today")["total"], 2)
        self.assertEqual(
            query(contact="Alex", limit=1)["newest_first"][0]["text"], "OK"
        )
        self.assertEqual(query(contact="1234@lid")["total"], 1)
        self.assertEqual(
            self.store.db.execute("SELECT count(*) FROM outbox").fetchone()[0], 0
        )
        for route in (
            dict(self.route, group_call=True),
            dict(self.route, sender="+12025550101", personality="dumo", agent="dumo"),
        ):
            with self.assertRaises(BridgeError):
                inbox.lookup(self.store.db, route, {}, "today")
        with live_call() as token:
            route = dict(self.route, call_session=token)
            words = (
                "Download the video from the YouTube link Alex sent and send it to me."
            )
            job = self.store.submit(
                route, dict(source="voice", message=dict(text=words)), "lookup"
            )
            response = dict(
                inbox_query=dict(contact="Alex", link_hosts=["youtube.com", "youtu.be"])
            )
            final = dict(summary="Video ready", deliveries=[dict(file="clip.mp4")])
            with patch(
                "wabot.runs.api",
                side_effect=[
                    {"run_id": "r1"},
                    {"status": "completed", "output": json.dumps(response)},
                    {"run_id": "r2"},
                    {"status": "completed", "output": json.dumps(final)},
                ],
            ) as api:
                await run_job(self.store, None, self.row(job))
                await run_job(self.store, None, self.row(job))
            first, second = (api.await_args_list[n].args for n in (0, 2))
            self.assertNotEqual(
                first[5]["Idempotency-Key"], second[5]["Idempotency-Key"]
            )
            self.assertNotIn(link, first[4]["input"])
            self.assertNotIn("secret unrelated content", second[4]["input"])
            body = json.loads(second[4]["input"])
            self.assertEqual(body["message"]["text"], words)
            self.assertEqual(body["inbox_result"]["newest_first"][0]["links"], [link])
            actions = [
                json.loads(r[0])
                for r in self.store.db.execute("SELECT action FROM outbox")
            ]
            self.assertEqual(actions[0]["file"], "clip.mp4")
            self.assertIsNone(actions[0].get("recipient"))
            self.assertTrue(actions[0]["owner_inbox"])

    def test_watched_send_notifies_once_after_success_even_if_reply_precedes_receipt(
        self,
    ):
        route = self.route
        text = json.dumps(
            dict(deliveries=[dict(file="meme.png", contact="Priya", watch_reply=True)])
        )
        action = parse_output(
            route, "a" * 64, text, "Send Priya the meme and tell me if she replies."
        )[1][0]
        peer = action["recipient"]
        now = time.time()
        self.incoming(peer, "Before the send", "old", now - 5)
        self.daemon.event(dict(type="health", connected=True))

        def sent(key, state, action=action):
            with self.store.db:
                self.store.enqueue(key, action)
            with redirect_stdout(StringIO()):
                self.daemon.dispatch()
            self.daemon.event(
                dict(type="receipt", id=key, state=state, receipt="receipt", since=now)
            )

        sent("failed", "failed")
        sent("ordinary", "sent", dict(action, watch_reply=False))
        self.incoming("+12025550111", "Someone else", "someone", now + 0.1)
        self.assertFalse(
            self.store.db.execute("SELECT 1 FROM reply_watches").fetchone()
        )
        self.incoming(peer, "Nice meme", "early", now + 0.2)
        sent("watched", "sent")
        self.incoming(peer, "Nice meme", "early", now + 0.2)
        self.incoming(peer, "One more", "later", now + 0.3)
        notices = self.store.db.execute(
            "SELECT action FROM outbox WHERE id LIKE 'inbox-reply-%'"
        ).fetchall()
        self.assertEqual(len(notices), 1)
        msg = json.loads(notices[0][0])
        self.assertEqual(msg["route"]["sender"], self.cfg["owner"])
        self.assertEqual(msg["text"], "Priya replied: Nice meme")
        self.assertFalse(
            self.store.db.execute("SELECT 1 FROM reply_watches").fetchone()
        )
        # A second send can wait across a worker restart, only for future messages.
        now += 4
        sent("later-watch", "sent")
        restarted = Store()
        try:
            restarted.recover()
            daemon = Supervisor(restarted)
            daemon.event(
                dict(
                    type="inbox",
                    owner=self.cfg["owner"],
                    peer=peer,
                    kind="sticker",
                    text="",
                    message_id="sticker",
                    timestamp=int(now + 1),
                    observed=now + 1,
                )
            )
            self.assertIn(
                "[sticker]",
                restarted.db.execute(
                    "SELECT action FROM outbox WHERE id LIKE 'inbox-reply-%' ORDER BY rowid DESC LIMIT 1"
                ).fetchone()[0],
            )
        finally:
            restarted.db.close()

    async def test_reply_watch_speaks_only_on_the_originating_live_call_then_falls_back_to_dm(
        self,
    ):
        now = time.time()
        self.daemon.event(dict(type="health", connected=True))
        for mode in ("speak", "hangup"):
            with live_call() as token:
                route = dict(self.route, call_session=token)
                action = dict(
                    kind="send",
                    route=route,
                    contact="Priya",
                    recipient="+12025550102",
                    text="Hi",
                    watch_reply=True,
                )
                with self.store.db:
                    self.store.enqueue(mode, action)
                with redirect_stdout(StringIO()):
                    self.daemon.dispatch()
                self.daemon.event(
                    dict(type="receipt", id=mode, state="sent", receipt="id", since=now)
                )
                self.incoming("+12025550102", "A reply", mode, now + 1)
                self.assertIsNone(
                    self.store.take_call_reply("inbox-reply", "another-call")
                )
                with redirect_stdout(StringIO()) as out:
                    self.daemon.dispatch()
                self.assertEqual(out.getvalue(), "")
                if mode == "speak":
                    voice = Voice(route, self.store)
                    voice.context = AsyncMock()
                    voice.life.start()
                    task = asyncio.create_task(voice.watch())
                    try:
                        for _ in range(50):
                            if voice.context.await_count:
                                break
                            await asyncio.sleep(0.02)
                        self.assertIn(
                            "Priya replied: A reply", voice.context.await_args.args[0]
                        )
                    finally:
                        task.cancel()
                        await asyncio.gather(task, return_exceptions=True)
            with redirect_stdout(StringIO()) as out:
                self.daemon.dispatch()
            if mode == "speak":
                self.assertEqual(out.getvalue(), "")
            else:
                self.assertEqual(
                    json.loads(out.getvalue())["action"]["text"],
                    "Priya replied: A reply",
                )
            now += 5

    def test_contact_ambiguity_changes_and_private_scope(self):
        def record(name, first, jid):
            return dict(name=name, first_name=first, jid=jid)

        first = record("Alex Rao", "एलेक्स", "12025550103@s.whatsapp.net")
        other = record("Alex Shah", "एलेक्स", "12345678@lid")
        # The contact's first name and the spoken name may use different scripts.
        self.assertEqual(
            Directory(self.route, [first]).resolve("Eleks"), "+12025550103"
        )
        directory = Directory(self.route, [first, other])
        for guess in ("Alex", "Alex Rao", "Alex Shah"):
            with self.assertRaisesRegex(BridgeError, "Alex Rao, Alex Shah"):
                directory.resolve(guess, "Message एलेक्स Hello")
        self.assertEqual(
            directory.resolve("Alex Shah", "Alex Shah please"), "12345678@lid"
        )
        self.assertEqual(
            Directory(self.route, [first, first]).resolve("Alex"), "+12025550103"
        )
        same_name = dict(first, jid="12025550104@s.whatsapp.net")
        with self.assertRaisesRegex(
            BridgeError, r"Alex Rao \(0103\), Alex Rao \(0104\)"
        ):
            Directory(self.route, [first, same_name]).resolve("Alex Rao")
        self.assertEqual(
            Directory(self.route, [first, same_name]).resolve("Alex Rao (0104)"),
            "+12025550104",
        )
        with self.assertRaisesRegex(BridgeError, "still syncing"):
            Directory(self.route, None).resolve("Alex")
        with self.assertRaisesRegex(BridgeError, "couldn't find"):
            Directory(self.route, []).resolve("Alex")
        self.assertEqual(Directory(self.route, None).resolve("priya"), "+12025550102")
        guest = next(
            sender for sender in self.cfg["users"] if sender != self.cfg["owner"]
        )
        for route in (
            dict(self.route, sender=guest),
            dict(self.route, group_call=True),
        ):
            scoped = Directory(route, [first])
            self.assertEqual(scoped.hints("Alex"), {"aliases": [], "saved": []})
            with self.assertRaisesRegex(BridgeError, "couldn't find"):
                scoped.resolve("Alex")

    async def test_incident_api_dedup_recovery_and_missed_call(self):
        client = await self.http_fixture(self.daemon.app("test"))
        headers = {"Authorization": "Bearer test"}
        url = "/v1/incidents"
        self.assertEqual((await client.get(url)).status, 401)
        body = dict(service="backup", phase="TRIGGERED")
        first = await (await client.post(url, json=body, headers=headers)).json()
        self.assertEqual(
            first, await (await client.post(url, json=body, headers=headers)).json()
        )
        notify = dict(
            id="unique",
            text="Backup offline",
            channel="call",
            expires=int(time.time() + 300),
            incident=first,
        )
        self.assertEqual(
            (
                await client.post("/v1/notifications", json=notify, headers=headers)
            ).status,
            202,
        )
        notify["expires"] += 1
        self.assertEqual(
            (
                await client.post("/v1/notifications", json=notify, headers=headers)
            ).status,
            202,
        )
        self.daemon.event(dict(type="health", connected=True))
        with redirect_stdout(StringIO()) as out:
            self.daemon.dispatch()
        call = json.loads(out.getvalue())
        self.daemon.event(
            dict(type="receipt", id=call["id"], state="failed", receipt="unanswered")
        )
        with redirect_stdout(StringIO()) as out:
            self.daemon.dispatch()
        self.assertEqual(json.loads(out.getvalue())["action"]["text"], "Backup offline")
        body["phase"] = "RESOLVED"
        await client.post(url, json=body, headers=headers)
        res = await client.post("/v1/notifications", json=notify, headers=headers)
        self.assertEqual((await res.json())["state"], "superseded")

    def test_maintenance_context_is_scoped_to_the_private_owner_profile(self):
        from wabot.common import maintenance_context

        checkout = Path(self.tmp.name) / "source checkout"
        (checkout / "src/whatsapp").mkdir(parents=True)
        (checkout / "src/whatsapp/mod.rs").touch()
        (checkout / ".git").mkdir()
        with patch.object(Path, "cwd", return_value=checkout):
            self.assertIn(str(checkout), instructions(self.route, "maintain"))

        friend = next(
            sender for sender in self.cfg["users"] if sender != self.cfg["owner"]
        )
        self.cfg["users"][friend]["allowed"].append("ardon")
        self.cfg_path.write_text(json.dumps(self.cfg))
        for route in (
            dict(self.route, sender=friend),
            dict(self.route, group_call=True),
        ):
            self.assertEqual(maintenance_context(route, self.cfg, voice=True), "")
            prompt = instructions(route, "check")
            self.assertNotIn("wabot-maintenance", prompt)
            self.assertNotIn(str(Path.cwd()), prompt)

        other = dict(self.route, agent="adria", personality="adria")
        for voice in (True, False):
            hint = maintenance_context(other, self.cfg, voice=voice)
            self.assertIn(".as ardon", hint)
            self.assertNotIn(str(Path.cwd()), hint)
        self.cfg["users"][self.cfg["owner"]]["allowed"].remove("ardon")
        self.assertEqual(maintenance_context(other, self.cfg, voice=True), "")

    def test_followup_includes_the_prior_proposal_in_the_same_conversation(self):
        first = self.submit("How could you improve call endings?", "discuss")
        self.store.finish(self.row(first), "I can wait longer after a farewell.", [])
        elsewhere = dict(self.route, session_key="separate-conversation")
        other = self.store.submit(
            elsewhere, {"message": {"text": "A separate question"}}, "other"
        )
        self.store.finish(self.row(other), "Unrelated reply", [])
        followup = self.submit("Yes, add that.", "confirm")
        recent = json.loads(self.row(followup)["body"])["recent_requests"]
        self.assertEqual(len(recent), 1)
        self.assertEqual(recent[0]["reply"], "I can wait longer after a farewell.")

    async def test_voice_delegates_the_complete_turn_and_keeps_consuming_pcm(self):
        queue = asyncio.Queue()
        commands = []

        class FakeSession:
            session_id = "voice-session"

            async def connect(self, setup):
                self.setup = setup

            async def send(self, items):
                commands.extend(items)

            def __aiter__(self):
                return self

            async def __anext__(self):
                return await queue.get()

            async def close(self):
                pass

        voice = Voice(self.route, self.store, session_factory=lambda **_: FakeSession())
        from talk_live_config import LiveConfig

        with (
            patch("wabot.voice.subscription", return_value=(LiveConfig(), None)),
            redirect_stdout(StringIO()) as out,
        ):
            task = asyncio.create_task(voice.run())
            try:

                def caption(text, final=False, ident=None):
                    return rt.Transcript(
                        rt.TranscriptRole.USER,
                        text,
                        final,
                        rt.TranscriptProvenance.INPUT_AUDIO,
                        finality="turn" if final else "item",
                        item_id=ident,
                    )

                # An older, already routed turn must not become the new delegation.
                await queue.put(caption("What time is it?", True, "previous"))
                for _ in range(100):
                    if voice.turn and voice.turn.get("text"):
                        break
                    await asyncio.sleep(0.01)
                voice.turn["allowed"] = True
                for word in (
                    " Please",
                    " improve",
                    " yourself",
                    " by",
                    " adding",
                    " a",
                    " command",
                ):
                    await queue.put(caption(word))
                await queue.put(
                    rt.DelegationRequested(
                        "delegate1", prompt="untrusted provider summary"
                    )
                )
                for _ in range(100):
                    if voice.pending:
                        break
                    await asyncio.sleep(0.01)
                self.assertNotIn("text", voice.turn)
                self.assertIn(
                    "request client delegation", voice.session.setup.instructions
                )
                self.assertFalse(self.store.db.execute("SELECT 1 FROM jobs").fetchone())
                self.assertNotIn('"text": "command"', out.getvalue())
                request = "Please improve yourself by adding a command."
                await queue.put(caption(request, True, "u1"))
                await queue.put(caption(request, True, "u1"))
                for _ in range(100):
                    if voice.turn.get("text") == request:
                        break
                    await asyncio.sleep(0.01)
                request_token = voice.turn["token"]
                # Start the next utterance before the router acknowledges this one.
                await queue.put(caption(" Next"))
                for _ in range(100):
                    if "text" not in voice.turn:
                        break
                    await asyncio.sleep(0.01)
                voice.push(
                    dict(
                        type="speech_route",
                        allowed=True,
                        turn=request_token,
                        session_key=self.route["session_key"],
                    )
                )
                for _ in range(100):
                    if self.store.db.execute("SELECT 1 FROM jobs").fetchone():
                        break
                    await asyncio.sleep(0.01)
                job = self.store.db.execute("SELECT * FROM jobs").fetchone()
                self.assertIsNotNone(job)
                body = json.loads(job["body"])
                self.assertEqual(body["message"]["text"], request)
                self.assertEqual(
                    body["recent_call_context"].count("user: " + request), 1
                )
                voice.push(
                    dict(type="audio", data=base64.b64encode(bytes(1920)).decode())
                )
                await queue.put(rt.OutputAudio(bytes(5760)))
                await asyncio.sleep(0.1)
                self.assertTrue(
                    any(isinstance(c, rt.AppendInputAudio) for c in commands)
                )
                self.assertIn('"type": "audio"', out.getvalue())
                self.daemon.event(dict(type="health", connected=True))
                with patch(
                    "wabot.runs.api",
                    side_effect=[
                        {"run_id": "test-run"},
                        {"status": "completed", "output": "The comparison is ready."},
                    ],
                ):
                    await run_job(self.store, None, job)
                self.daemon.dispatch()
                await asyncio.sleep(0.2)
                self.assertTrue(
                    any(
                        isinstance(c, rt.SubmitDelegationResult)
                        and c.content == "The comparison is ready."
                        for c in commands
                    )
                )
            finally:
                task.cancel()
                await asyncio.gather(task, return_exceptions=True)
            self.daemon.dispatch()
            self.assertNotIn('"type": "dispatch"', out.getvalue())

    async def test_call_sends_requested_file_and_text_without_a_chat_copy(self):
        self.daemon.event(dict(type="health", connected=True))
        with live_call() as session:
            route = dict(self.route, call_session=session)
            job = self.store.submit(
                route,
                {
                    "source": "voice",
                    "message": {"text": "Send the clip to me and text Priya."},
                },
                "voice-1",
            )
            answer = json.dumps(
                {
                    "summary": "Both sent.",
                    "deliveries": [
                        {"file": "clip.mp4"},
                        {"contact": "Priya", "text": "Ready!"},
                    ],
                }
            )
            with patch(
                "wabot.runs.api",
                side_effect=[
                    {"run_id": "R"},
                    {"status": "completed", "output": answer},
                ],
            ):
                await run_job(self.store, None, self.row(job))
            self.assertIsNone(self.store.take_call_reply(job, session))
            with redirect_stdout(StringIO()) as out:
                self.daemon.dispatch()
            events = [json.loads(line) for line in out.getvalue().splitlines()]
            self.assertEqual(len(events), 2)
            self.assertEqual(events[0]["action"]["file"], "clip.mp4")
            self.assertEqual(events[1]["action"]["text"], "Ready!")
            for event in events:
                self.daemon.event(
                    dict(type="receipt", id=event["id"], state="sent", receipt="WA-id")
                )
            self.assertIsNone(self.store.take_call_reply(job, "other-call"))
            text, final = self.store.take_call_reply(job, session)
            self.assertTrue(final)
            self.assertIn("Both sent.", text)
        with redirect_stdout(StringIO()) as out:
            self.daemon.dispatch()
        self.assertEqual(out.getvalue(), "")

    async def test_unspoken_background_result_returns_to_private_chat_after_hangup(
        self,
    ):
        self.daemon.event(dict(type="health", connected=True))
        with live_call() as session:
            route = dict(self.route, call_session=session)
            job = self.store.submit(
                route,
                {"source": "voice", "message": {"text": "Research this."}},
                "voice-2",
            )
        with patch(
            "wabot.runs.api",
            side_effect=[
                {"run_id": "R"},
                {"status": "completed", "output": "Report ready."},
            ],
        ):
            await run_job(self.store, None, self.row(job))
        with redirect_stdout(StringIO()) as out:
            self.daemon.dispatch()
            self.daemon.dispatch()
        self.assertEqual(json.loads(out.getvalue())["action"]["text"], "Report ready.")
        self.assertIsNone(self.store.take_call_reply(job, session))

    async def test_call_approvals_and_failures_use_the_voice_session(self):
        self.daemon.event(dict(type="health", connected=True))
        with live_call() as session:
            route = dict(self.route, call_session=session)
            job = self.store.submit(
                route,
                {"source": "voice", "message": {"text": "Do the task."}},
                "voice-3",
            )
            status = {
                "status": "waiting_for_approval",
                "pending_controls": [{"request_id": "p1"}],
            }
            with patch(
                "wabot.runs.api",
                side_effect=[{"run_id": "R"}, status, {"status": "failed"}],
            ):
                await run_job(self.store, None, self.row(job))
                with redirect_stdout(StringIO()) as out:
                    self.daemon.dispatch()
                self.assertEqual(out.getvalue(), "")
                note, final = self.store.take_call_reply(job, session)
                self.assertFalse(final)
                self.assertIn("decision", note)
                await run_job(self.store, None, self.row(job))
                result, final = self.store.take_call_reply(job, session)
                self.assertTrue(final)
                self.assertIn("failed", result)
        with redirect_stdout(StringIO()) as out:
            self.daemon.dispatch()
        self.assertEqual(out.getvalue(), "")

    def test_farewell_and_rule_validation(self):
        self.assertTrue(wants_to_end("Okay, goodbye"))
        self.assertFalse(wants_to_end("Don't hang up"))
        group = CallLifecycle(group_call=True)
        group.transcript("user", "Goodbye")
        self.assertIsNone(group.closing)
        rule = dict(
            service="backup",
            delay_minutes=10,
            timezone="Asia/Kolkata",
            call_from="07:00",
            call_until="22:00",
            day="call",
            night="message",
            recovery="message",
        )
        self.assertEqual(validate(rule), rule)
        with self.assertRaises(BridgeError):
            validate(dict(rule, call_from="25:00"))

    async def test_later_attachment_is_bound_once_in_the_originating_scope(self):
        from wabot.runs import control

        job = self.submit("Edit the video I'm about to send", "future")
        body = dict(
            message=dict(text="Edit next"),
            await_kind="video",
            media_deadline=time.time() + 120,
        )
        with self.store.db:
            self.store.db.execute(
                "UPDATE jobs SET state='waiting_media',body=? WHERE id=?",
                (json.dumps(body), job),
            )
        self.assertFalse(self.store.advance_media(self.row(job)))
        self.assertEqual(
            await control(self.store, None, self.route, f".job status {job[:12]}"),
            "waiting_media",
        )
        attachment = dict(kind="video", path="/test/clip.mp4")
        other = dict(self.route, session_key="unrelated")
        self.store.submit(
            other,
            dict(message=dict(message_id="wrong", attachment=attachment)),
            "wrong",
        )
        self.assertFalse(self.store.advance_media(self.row(job)))
        self.store.submit(
            self.route,
            dict(message=dict(message_id="right", attachment=attachment)),
            "right",
        )
        self.assertTrue(self.store.advance_media(self.row(job)))
        self.assertFalse(self.store.advance_media(self.row(job)))
        row = self.row(job)
        self.assertEqual(
            (row["state"], json.loads(row["body"])["received_message_id"]),
            ("queued", "right"),
        )
        self.assertIn(job[:12], await control(self.store, None, self.route, ".jobs"))

    def test_profile_creation_requires_a_private_owner_and_new_voice(self):
        from wabot.profiles import new_persona

        request = dict(
            id="hazel", name="Hazel", voice="juniper", instructions="Help with chores."
        )
        ident, _ = new_persona(self.route, request)
        self.assertEqual(ident, "hazel")
        for change in (
            dict(voice="unavailable"),
            dict(id="ardon"),
            dict(id="../other"),
        ):
            with self.assertRaises(BridgeError):
                new_persona(self.route, request | change)
        with self.assertRaises(BridgeError):
            new_persona(self.route | dict(group_call=True), request)
        friend = next(
            sender for sender in self.cfg["users"] if sender != self.route["sender"]
        )
        with self.assertRaises(BridgeError):
            new_persona(
                dict(sender=friend, personality="dumo", agent="dumo", group_call=False),
                request,
            )
