"""Local, trusted configuration shared by the call and job processes."""

import hashlib
import json
import os
from pathlib import Path


class BridgeError(Exception):
    pass


def data_dir():
    return Path(os.getenv("WABOT_DATA_DIR", "data")).resolve()


def policy():
    return json.loads(Path(os.getenv("WABOT_CONFIG", "config/bot.json")).read_text())


def authorize(route):
    cfg = policy()
    user = cfg["users"].get(route["sender"], {})
    profile = cfg["personalities"].get(route["personality"], {})
    if (
        route["personality"] not in user.get("allowed", [])
        or profile.get("agent") != route["agent"]
    ):
        raise BridgeError("This agent is no longer available for this contact.")
    return cfg


def profile_name(route):
    # Separate group profiles cannot inherit the inviter's private tools or memory.
    if route["group_call"]:
        return route["agent"] + "-group"
    if route["sender"] == policy()["owner"]:
        return route["agent"]
    suffix = hashlib.sha256(route["sender"].encode()).hexdigest()[:10]
    return route["agent"] + "-" + suffix


def contacts(sender):
    path = Path(os.getenv("WABOT_CONTACTS", "config/contacts.json"))
    return json.loads(path.read_text()).get(sender, {}) if path.exists() else {}


def emit(event, **fields):
    print(json.dumps({"type": event, **fields}, ensure_ascii=False), flush=True)
