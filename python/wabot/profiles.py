"""Provision Hermes-native profiles and their audience-specific workspaces."""

import fcntl
import hashlib
import json
import os
import re
import secrets
import subprocess
from pathlib import Path

from .common import BridgeError, authorize, data_dir, profile_name


def private_workspace(sender, ident, agent):
    digest = hashlib.sha256(f"hermes-wabot:v1\0{sender}\0{ident}".encode()).hexdigest()
    scope = f"agent:{agent}:wabot-{digest}"
    return data_dir() / "workspaces" / hashlib.sha256(scope.encode()).hexdigest()


def key_path(name):
    if not re.fullmatch(r"[a-z0-9_-]+", name):
        raise BridgeError("Invalid profile ID.")
    return data_dir() / "profile-keys" / name


def hermes(*args):
    result = subprocess.run(
        ["hermes", *args],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        timeout=180,
    )
    if result.returncode:
        raise BridgeError(
            f"Hermes could not finish configuring {args[2]}. Check the profile on the gateway host."
        )


def provision(name, persona, mount, existing_ok):
    home = Path(os.getenv("HERMES_HOME", Path.home() / ".hermes"))
    folder = home / "profiles" / name
    key = key_path(name)
    key.parent.mkdir(exist_ok=True, parents=True, mode=0o700)
    # All callers serialize native profile creation and configuration on this host.
    with (key.parent / ".lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        marker = folder / ".wabot-provision"
        fingerprint = hashlib.sha256(
            json.dumps([persona, str(mount)], sort_keys=True).encode()
        ).hexdigest()
        if folder.exists():
            if not marker.is_file() or marker.read_text().splitlines()[:1] != [
                fingerprint
            ]:
                if existing_ok:
                    return False
                raise BridgeError(f"The native profile name {name} is already in use.")
            if marker.read_text().splitlines()[1:] == ["ready"]:
                return False
        else:
            if key.exists():
                raise BridgeError(
                    f"A saved gateway key already exists for {name}. Review it before provisioning."
                )
            hermes(
                "profile",
                "create",
                name,
                "--no-alias",
                "--no-credentials",
                "--isolated-auth",
                "--description",
                persona.get("description") or persona["name"],
            )
            if not folder.is_dir():
                raise BridgeError(
                    "Use the same Hermes home for the CLI and the bridge."
                )
            marker.write_text(fingerprint)
        (folder / "SOUL.md").write_text(
            f"# {persona['name']}\n\n{persona['instructions']}\n"
        )

        def setting(key, value):
            hermes("-p", name, "config", "set", key, value)

        setting("terminal.backend", "docker")
        setting(
            "terminal.docker_image",
            os.getenv("WABOT_WORKER_IMAGE", "hermes-wabot-worker:local"),
        )
        if mount is None:
            setting("memory.memory_enabled", "false")
            setting("memory.user_profile_enabled", "false")
            setting("platform_toolsets.api_server", "[]")
        else:
            for child in ("inputs", "outputs"):
                (mount / child).mkdir(parents=True, mode=0o700, exist_ok=True)
            setting(
                "terminal.docker_volumes",
                json.dumps(
                    [
                        f"{mount}/inputs:{mount}/inputs:ro",
                        f"{mount}/outputs:{mount}/outputs",
                    ]
                ),
            )
            setting("terminal.docker_run_as_host_user", "true")
        for env, field in (
            ("WABOT_MODEL", "model.default"),
            ("WABOT_MODEL_PROVIDER", "model.provider"),
            ("WABOT_MODEL_BASE_URL", "model.base_url"),
        ):
            if os.getenv(env):
                setting(field, os.environ[env])
        if not key.exists():
            with key.open("x") as f:
                f.write(secrets.token_urlsafe(32))
            key.chmod(0o600)
        token = key.read_text().strip()
        settings = (
            f"API_SERVER_ENABLED=true\nAPI_SERVER_KEY={token}\n"
            f"TALK_LIVE_AUTH=subscription\nTALK_LIVE_SUBSCRIPTION_VOICE={persona['voice']}\n"
        )
        env = folder / ".env"
        if not env.exists() or settings not in env.read_text():
            with env.open("a") as f:
                f.write("\n" + settings)
        marker.write_text(fingerprint + "\nready\n")
        return True


def new_persona(route, spec):
    cfg = authorize(route)
    if (
        route["sender"] != cfg["owner"]
        or route["group_call"]
        or not isinstance(spec, dict)
    ):
        raise BridgeError(
            "Creating an agent requires a private request from the owner."
        )
    from talk_live_config import LiveConfig

    ident = spec.get("id")
    if (
        not isinstance(ident, str)
        or not re.fullmatch(r"[a-z][a-z0-9-]{0,23}", ident)
        or ident in ("default", "profiles")
        or ident.endswith("-group")
        or re.search(r"-[0-9a-f]{10}$", ident)
    ):
        raise BridgeError("Use a short lowercase name for the new profile.")
    if (
        any(
            p["agent"] in (ident, ident + "-group")
            for p in cfg["personalities"].values()
        )
        or ident in cfg["personalities"]
    ):
        raise BridgeError("This agent already exists.")
    if any(
        not isinstance(spec.get(k), str) or not 0 < len(spec[k].strip()) <= size
        for k, size in (("name", 64), ("voice", 20), ("instructions", 1600))
    ):
        raise BridgeError(
            "Supply a name, supported subscription voice and short instructions."
        )
    aliases = {
        word.strip().casefold()
        for key, p in cfg["personalities"].items()
        for word in (key, p["name"], *p.get("aliases", []))
    }
    if ident in aliases or spec["name"].strip().casefold() in aliases:
        raise BridgeError(
            "Choose an agent name distinct from existing names and aliases."
        )
    try:
        LiveConfig(auth_mode="subscription", voice=spec["voice"])
    except ValueError as exc:
        raise BridgeError("Choose a supported subscription voice.") from exc
    return ident, dict(
        name=spec["name"],
        agent=ident,
        voice=spec["voice"],
        instructions=spec["instructions"],
    )


def provision_requested(route, spec):
    ident, persona = new_persona(route, spec)
    # Check both names before creating either home. An unrelated existing profile is never adopted.
    home = Path(os.getenv("HERMES_HOME", Path.home() / ".hermes"))
    if any(
        (home / "profiles" / name).exists()
        and not (home / "profiles" / name / ".wabot-provision").is_file()
        for name in (ident, ident + "-group")
    ):
        raise BridgeError("A native Hermes profile already uses this name.")
    for group in (True, False):
        name = profile_name(dict(sender=route["sender"], agent=ident, group_call=group))
        provision(
            name,
            persona,
            None if group else private_workspace(route["sender"], ident, ident),
            existing_ok=False,
        )
    return ident, persona
