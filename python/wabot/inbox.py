"""Owner-scoped DM lookup and one-shot watches on successful named deliveries."""

import hashlib
import re
import time
from datetime import date, datetime, timedelta
from urllib.parse import urlsplit

from .common import BridgeError, authorize, policy
from .contacts import Directory, words

RETENTION = 7 * 86400
LINK = re.compile(
    r"""(?<![\w./@-])(?:https?://|(?:[\w-]+\.)+[a-z]{2,}/)[^\s<>"']+""", re.I
)


def matching_links(text, hosts):
    links = []
    for match in LINK.finditer(text):
        url = match[0].rstrip(".,;!?)")
        if "://" not in url:
            url = "https://" + url
        try:
            host = urlsplit(url).hostname
        except ValueError:
            continue
        if host and any(
            host == domain or host.endswith("." + domain) for domain in hosts
        ):
            links.append(url)
    return links


def initialize(db):
    db.executescript("""
        CREATE TABLE IF NOT EXISTS inbox (
            owner TEXT NOT NULL, peer TEXT NOT NULL, lid TEXT, message_id TEXT NOT NULL,
            stamp INTEGER NOT NULL, observed REAL NOT NULL, kind TEXT NOT NULL, text TEXT NOT NULL,
            PRIMARY KEY(owner,peer,message_id));
        CREATE INDEX IF NOT EXISTS inbox_date ON inbox(owner,stamp DESC);
        CREATE INDEX IF NOT EXISTS inbox_peer ON inbox(owner,peer,stamp DESC);
        CREATE TABLE IF NOT EXISTS reply_watches (
            owner TEXT NOT NULL, peer TEXT NOT NULL, label TEXT NOT NULL,
            since REAL NOT NULL, call_session TEXT, PRIMARY KEY(owner,peer));
    """)


def owner_only(route):
    cfg = authorize(route)
    if route["group_call"] or route["sender"] != cfg["owner"]:
        raise BridgeError("Inbox access requires a private owner conversation.")
    return cfg


def lookup(db, route, query, user_text):
    cfg = owner_only(route)
    if not isinstance(query, dict):
        raise BridgeError("Invalid inbox query.")
    directory = Directory.load(route)
    names = {number: user["name"] for number, user in cfg["users"].items()}
    names.update({e.recipient: e.name for e in directory.saved})
    names.update({number: alias for alias, number in directory.manual.items()})
    sender = query.get("contact")
    period = query.get("period", "recent")
    limit = query.get("limit", 12)
    hosts = query.get("link_hosts", [])
    if (
        period not in ("recent", "today")
        or type(limit) is not int
        or not 1 <= limit <= 12
    ):
        raise BridgeError("Choose recent or today's messages and a limit from 1 to 12.")
    if (
        not isinstance(hosts, list)
        or len(hosts) > 8
        or any(
            not isinstance(h, str) or not re.fullmatch(r"[a-zA-Z0-9.-]{1,253}", h)
            for h in hosts
        )
    ):
        raise BridgeError("Use hostnames to look up links in messages.")
    hosts = [h.casefold() for h in hosts]
    owner = route["sender"]
    cutoff = time.time() - RETENTION
    day = date.today()
    where = ["owner=?", "stamp>=?"]
    args = [owner, cutoff]
    if period == "today":
        where.append("stamp>=? AND stamp<?")
        args.extend(
            datetime.combine(d, datetime.min.time()).timestamp()
            for d in (day, day + timedelta(days=1))
        )
    if sender is not None:
        if not isinstance(sender, str) or not sender.strip():
            raise BridgeError("Which contact do you mean?")
        if re.fullmatch(r"\+[1-9][0-9]{6,14}|[0-9]+@lid", sender):
            peer = sender
        else:
            roster = [
                n for n, u in cfg["users"].items() if words(u["name"]) == words(sender)
            ]
            if (
                len(roster) == 1
                and not directory.matches(sender)
                and sender not in directory.manual
            ):
                peer = roster[0]
            else:
                peer = directory.resolve(sender, user_text)
        where.append("(peer=? OR lid=?)")
        args.extend([peer, peer])
    if hosts:
        db.create_function(
            "inbox_link_matches", 1, lambda text: bool(matching_links(text, hosts))
        )
        where.append("inbox_link_matches(text)")
    condition = " AND ".join(where)
    total = db.execute(
        "SELECT COUNT(*) FROM inbox WHERE " + condition, args
    ).fetchone()[0]
    rows = db.execute(
        "SELECT * FROM inbox WHERE "
        + condition
        + " ORDER BY stamp DESC, observed DESC, rowid DESC LIMIT ?",
        [*args, limit],
    )
    messages = []
    preview_size = 16000 if limit == 1 else 2000
    for row in rows:
        entry = dict(
            sender=names.get(row["peer"]) or names.get(row["lid"]) or row["peer"],
            time=datetime.fromtimestamp(row["stamp"])
            .astimezone()
            .isoformat(timespec="seconds"),
            kind=row["kind"],
            text=row["text"][:preview_size],
        )
        if len(row["text"]) > preview_size:
            entry["truncated"] = True
        if hosts:
            entry["links"] = matching_links(row["text"], hosts)[:8]
        messages.append(entry)
    return dict(period=period, local_date=str(day), total=total, newest_first=messages)


def record(store, event):
    owner, peer, lid = event["owner"], event["peer"], event.get("lid")
    if (
        owner != policy()["owner"]
        or peer == owner
        or not event["message_id"]
        or event["timestamp"] < time.time() - RETENTION
    ):
        return
    db = store.db
    with db:
        db.execute("BEGIN IMMEDIATE")
        inserted = db.execute(
            """INSERT OR IGNORE INTO inbox
            SELECT ?,?,?,?,?,?,?,? WHERE NOT EXISTS (
                SELECT 1 FROM inbox WHERE owner=? AND message_id=? AND (peer IN (?,?) OR lid IN (?,?)))""",
            (
                owner,
                peer,
                lid,
                event["message_id"],
                event["timestamp"],
                event["observed"],
                event["kind"],
                event["text"],
                owner,
                event["message_id"],
                peer,
                lid,
                peer,
                lid,
            ),
        ).rowcount
        if inserted:
            for watch in db.execute(
                "SELECT * FROM reply_watches WHERE owner=? AND peer IN (?,?)",
                (owner, peer, lid),
            ).fetchall():
                notify_if_replied(store, watch)


def arm(store, action, since):
    """Called in the same transaction that records the WhatsApp send receipt."""
    route = action["route"]
    if route["group_call"] or route["sender"] != policy()["owner"]:
        return
    db = store.db
    db.execute(
        """INSERT OR IGNORE INTO reply_watches(owner,peer,label,since,call_session)
                  VALUES(?,?,?,?,?)""",
        (
            route["sender"],
            action["recipient"],
            action["contact"],
            since,
            route.get("call_session"),
        ),
    )
    watch = db.execute(
        "SELECT * FROM reply_watches WHERE owner=? AND peer=?",
        (route["sender"], action["recipient"]),
    ).fetchone()
    notify_if_replied(store, watch)


def notify_if_replied(store, watch):
    db = store.db
    owner, peer = watch["owner"], watch["peer"]
    message = db.execute(
        """SELECT peer,message_id,kind,text FROM inbox WHERE owner=? AND (peer=? OR lid=?)
          AND observed>=? AND stamp>=? ORDER BY observed,rowid LIMIT 1""",
        (owner, peer, peer, watch["since"], int(watch["since"])),
    ).fetchone()
    if message is None:
        return
    cfg = policy()
    if owner != cfg["owner"]:
        return
    ident = cfg["users"][owner]["default"]
    route = dict(
        sender=owner,
        personality=ident,
        agent=cfg["personalities"][ident]["agent"],
        group_call=False,
    )
    if watch["call_session"]:
        route["call_session"] = watch["call_session"]
    preview = message["text"][:1000] or f"[{message['kind']}]"
    key = (
        "inbox-reply-"
        + hashlib.sha256(
            ("\0".join([owner, message["peer"], message["message_id"]])).encode()
        ).hexdigest()
    )
    if not db.execute("SELECT 1 FROM outbox WHERE id=?", (key,)).fetchone():
        store.enqueue(
            key,
            dict(
                kind="send",
                route=route,
                owner_inbox=True,
                notice=True,
                text=f"{watch['label']} replied: {preview}",
            ),
        )
    db.execute("DELETE FROM reply_watches WHERE owner=? AND peer=?", (owner, peer))
