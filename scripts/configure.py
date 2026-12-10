"""Prepare a new roster or provision its isolated Hermes profiles."""

import argparse
import json
import os
import re
import secrets
from pathlib import Path

from wabot.common import policy, profile_name
from wabot.profiles import private_workspace, provision


def phone(value):
    if not re.fullmatch(r"\+[1-9][0-9]{6,14}", value):
        raise argparse.ArgumentTypeError(
            "Use an international number beginning with +."
        )
    return value


def write_new(path, text):
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("x") as f:
        f.write(text)


def init(args):
    if args.owner == args.friend:
        raise SystemExit("Choose distinct owner and friend numbers.")
    target = Path(os.getenv("WABOT_CONFIG", "config/bot.json"))
    config = json.loads(
        (Path(__file__).resolve().parents[1] / "config/bot.example.json").read_text()
    )
    owner = config["users"][config["owner"]]
    friend = config["users"]["+12025550101"]
    config["owner"], config["users"] = args.owner, {args.owner: owner}
    if args.friend:
        config["users"][args.friend] = friend
    write_new(target, json.dumps(config, indent=2, ensure_ascii=False) + "\n")
    env = Path(".env")
    token_line = "WABOT_NOTIFY_TOKEN=" + secrets.token_urlsafe(32)
    if not env.exists():
        write_new(env, token_line + "\n")
    else:
        original = env.read_text()
        entry = re.search(
            r"(?m)^(?:export[ \t]+)?WABOT_NOTIFY_TOKEN[ \t]*=([^\n]*)$", original
        )
        if entry is None:
            with env.open("a") as stream:
                stream.write("\n" + token_line + "\n")
        elif entry[1].strip() in ("", "''", '""'):
            env.write_text(
                original[: entry.start()] + token_line + original[entry.end() :]
            )
    print(f"Created {target}. Run mise run profiles for the required profile names.")


def profiles(args):
    cfg = policy()
    seen = set()
    for sender, user in cfg["users"].items():
        for ident in user["allowed"]:
            p = cfg["personalities"][ident]
            root = private_workspace(sender, ident, p["agent"])
            for group in (False, True):
                route = dict(sender=sender, agent=p["agent"], group_call=group)
                name = profile_name(route)
                if name in seen:
                    continue
                seen.add(name)
                var = "WABOT_" + name.upper().replace("-", "_")
                print(f"{name}  {var}_KEY  " + ("group" if group else str(root)))
                if not args.create:
                    continue
                if provision(name, p, None if group else root, existing_ok=True):
                    print(
                        "  Created. Configure its Hermes reasoning model and start the gateway."
                    )
                else:
                    print(
                        "  Existing profile preserved. Supply its gateway key if managed separately."
                    )


if __name__ == "__main__":
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="action", required=True)
    setup = sub.add_parser("init")
    setup.add_argument("--owner", required=True, type=phone)
    setup.add_argument("--friend", type=phone)
    profiles_parser = sub.add_parser("profiles")
    profiles_parser.add_argument("--create", action="store_true")
    args = parser.parse_args()
    (init if args.action == "init" else profiles)(args)
