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


def maintenance_context(route, cfg, *, voice):
    if route["group_call"] or route["sender"] != cfg["owner"]:
        return ""
    if route["agent"] != "ardon":
        for ident in cfg["users"][cfg["owner"]]["allowed"]:
            agent = cfg["personalities"][ident]
            if agent["agent"] == "ardon":
                return (
                    " For a request to change this WhatsApp bot's own software, "
                    f"offer a handover to {agent['name']} (chat command: .as {ident}). "
                )
        return ""

    identity = (
        " You maintain Hermes Wabot, the WhatsApp application the owner is using to talk to you. "
        "When the owner asks you to add a feature to yourself, fix how you behave, or improve this bot, "
        "the project is hermes-wabot. Use the behavior described in the conversation as the requirement. "
        "Use existing settings for ordinary preferences such as switching language or voice. "
        "If the requested behavior is unclear, ask what should change. "
    )
    if voice:
        return identity + (
            "For a concrete change or a question about your implementation, request client delegation "
            "to your private Hermes agent now. It has the source checkout and maintenance tools. "
            "Keep listening and use the actual job result when explaining the change. "
        )

    # Managed releases run from the operator checkout. A manual run can import
    # the adapter directly from a checkout while using another working directory.
    for root in (Path.cwd(), Path(__file__).resolve().parents[2]):
        if (root / ".git").exists() and (root / "src/whatsapp/mod.rs").is_file():
            identity += f"The installed Git checkout on the Wabot host is {json.dumps(str(root))}. "
            break
    return identity + (
        'Load skill_view(name="wabot-maintenance") for the source map and release procedure. '
        "Use your terminal to inspect the active revision and the relevant implementation. "
        "Implement requested changes in a worktree, test, commit and queue the release. "
        "For questions or plan-only requests, inspect the code and answer within that scope. "
        "Use the job output directory only for files the owner wants delivered. "
    )


def contacts(sender):
    path = Path(os.getenv("WABOT_CONTACTS", "config/contacts.json"))
    return json.loads(path.read_text()).get(sender, {}) if path.exists() else {}


def emit(event, **fields):
    print(json.dumps({"type": event, **fields}, ensure_ascii=False), flush=True)
