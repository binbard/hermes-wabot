"""Build immutable Wabot releases and switch the macOS user service between them."""

import argparse
import contextlib
import fcntl
import http.client
import json
import os
import plistlib
import re
import shlex
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.request
import uuid
from pathlib import Path
from urllib.parse import urlparse

ROOT = Path.home() / "Library/Application Support/hermes-wabot"
AGENTS = Path.home() / "Library/LaunchAgents"
LISTENER = "local.hermes-wabot.listener"
DEPLOYER = "local.hermes-wabot.deploy"
DOMAIN = f"gui/{os.getuid()}"


def run(*args, **kwargs):
    return subprocess.run(args, check=True, **kwargs)


def output(*args, **kwargs):
    return subprocess.check_output(args, text=True, **kwargs).strip()


def atomic(path, data):
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as f:
        tmp = Path(f.name)
        try:
            f.write(data)
            f.flush()
            os.fsync(f.fileno())
            tmp.replace(path)
        finally:
            tmp.unlink(missing_ok=True)


def save(name, value):
    atomic(ROOT / name, json.dumps(value, indent=2).encode())


def read(name):
    return json.loads((ROOT / name).read_bytes())


@contextlib.contextmanager
def exclusive(name):
    with (ROOT / name).open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        yield


def revision(repo, ref):
    sha = output(
        "git",
        "-C",
        repo,
        "rev-parse",
        "--verify",
        "--end-of-options",
        ref + "^{commit}",
    )
    if not re.fullmatch("[0-9a-f]{40}", sha):
        raise ValueError("unexpected git object ID")
    return sha


def release(sha):
    return ROOT / "releases" / sha


def prepare(repo, mise, sha):
    marker = ROOT / "built" / sha
    target = release(sha)
    with exclusive("build.lock"):
        if marker.exists():
            return
        if target.exists():
            shutil.rmtree(target)  # Incomplete build. No service can select it.
        target.mkdir(parents=True)
        with tempfile.TemporaryFile() as archive:
            run("git", "-C", repo, "archive", "--format=tar", sha, stdout=archive)
            archive.seek(0)
            with tarfile.open(fileobj=archive) as tar:
                tar.extractall(target, filter="data")
        cache = ROOT / "cargo"
        env = dict(
            os.environ,
            CARGO_TARGET_DIR=str(cache),
            UV_PROJECT_ENVIRONMENT=str(target / ".venv"),
        )
        run(mise, "trust", target / "mise.toml", cwd=target, env=env)
        for args in (["install"], ["run", "check"], ["run", "test"], ["run", "build"]):
            run(mise, *args, cwd=target, env=env)
        shutil.copy2(cache / "release/hermes-wabot", target / "hermes-wabot")
        marker.parent.mkdir(exist_ok=True)
        atomic(marker, sha.encode())


def check_ready(settings, sha):
    # Verify that the worker answering belongs to the newly exec'd listener.
    try:
        boot = read("boot.json")
        if boot["release"] != sha:
            return False
        with urllib.request.urlopen(settings["ready"], timeout=2) as response:
            status = json.loads(response.read(4096))
        if not isinstance(status, dict) or not all(
            status.get(key) is True for key in ("alive", "whatsapp")
        ):
            return False
        if "release" in status:
            return (
                status["release"] == sha and status.get("listener_pid") == boot["pid"]
            )
        # Compatibility with the first release, whose /ready predates release IDs.
        port = urlparse(settings["ready"]).port
        workers = output("/usr/sbin/lsof", "-nP", f"-iTCP:{port}", "-sTCP:LISTEN", "-t")
        return any(
            output("/bin/ps", "-o", "ppid=", "-p", p) == str(boot["pid"])
            for p in workers.split()
        )
    except (OSError, ValueError, http.client.HTTPException, subprocess.SubprocessError):
        return False


def wait_ready(settings, sha):
    until = time.monotonic() + 90
    while time.monotonic() < until:
        if check_ready(settings, sha):
            return True
        time.sleep(1)
    return False


def restart():
    service = DOMAIN + "/" + LISTENER
    # KeepAlive starts a new instance after the old process handles the signal.
    result = subprocess.run(
        ["launchctl", "kill", "SIGTERM", service], capture_output=True
    )
    if result.returncode:
        run("launchctl", "kickstart", service)


def restore(settings, state):
    # Persist the fallback selection before asking launchd to replace the trial.
    state.update(trial=None, phase="rolling back")
    save("state.json", state)
    try:
        restart()
        healthy = wait_ready(settings, state["active"])
    except (OSError, subprocess.SubprocessError) as error:
        state["error"] += f"; rollback restart: {error}"
        healthy = False
    state["phase"] = "rolled back" if healthy else "rollback needs attention"
    save("state.json", state)


def verify_trial(settings, state):
    sha = state["trial"]
    if not wait_ready(settings, sha):
        raise RuntimeError("candidate did not reach WhatsApp readiness")
    state.update(active=sha, previous=state["active"], trial=None, phase="ready")
    save("state.json", state)


def switch(settings, state, sha):
    resuming = state.get("trial") == sha or state["phase"] == "rolling back"
    if not resuming:
        state.update(phase="waiting for calls", requested=sha)
        save("state.json", state)
    with exclusive("calls.lock"):
        if state["phase"] == "rolling back":
            restore(settings, state)
            return
        state.update(phase="starting", trial=sha)
        save("state.json", state)
        try:
            if not (resuming and check_ready(settings, sha)):
                restart()
            verify_trial(settings, state)
        except (OSError, RuntimeError, subprocess.SubprocessError) as error:
            state["error"] = str(error)
            restore(settings, state)


def enqueue(ref):
    settings = read("host.json")
    sha = revision(settings["repo"], ref)
    with exclusive("queue.lock"):
        ticket = ROOT / "queue/request.json"
        state = read("state.json")
        if ticket.exists():
            if read("queue/request.json")["sha"] != sha:
                raise ValueError("another release is queued; see deploy-status")
        elif state["active"] == sha and check_ready(settings, sha):
            print(f"{sha} is already running")
            return
        else:
            save("queue/request.json", {"sha": sha, "id": uuid.uuid4().hex})
    print(f"Queued {sha}. Use mise run deploy-status to see the outcome.")


def work():
    with exclusive("worker.lock"):
        if not (ROOT / "queue/request.json").exists():
            return
        ticket = read("queue/request.json")
        sha = ticket["sha"]
        settings, state = read("host.json"), read("state.json")
        if state.get("ticket") != ticket["id"]:
            state.update(phase="building", requested=sha, ticket=ticket["id"])
            state.pop("error", None)
            save("state.json", state)
        if state["phase"] == "building":
            try:
                prepare(Path(settings["repo"]), settings["mise"], sha)
            except (
                OSError,
                ValueError,
                tarfile.TarError,
                subprocess.SubprocessError,
            ) as error:
                state.update(phase="build failed", error=str(error))
                save("state.json", state)
        if state["phase"] in {
            "building",
            "waiting for calls",
            "starting",
            "rolling back",
        }:
            switch(settings, state, sha)
        with exclusive("queue.lock"):
            (ROOT / "queue/request.json").unlink()


def listen():
    settings, state = read("host.json"), read("state.json")
    sha = state.get("trial") or state["active"]
    target = release(sha)
    os.chdir(settings["repo"])
    os.environ.update(
        WABOT_RELEASE=sha,
        WABOT_CALL_LOCK=str(ROOT / "calls.lock"),
        HERMES_PYTHON=str(target / ".venv/bin/python"),
        WABOT_BRIDGE_DIR=str(target / "python"),
    )
    save("boot.json", {"pid": os.getpid(), "release": sha})
    os.execv(target / "hermes-wabot", ["hermes-wabot", "listen"])


def host_plist(label, command, path):
    spec = dict(
        Label=label,
        ProgramArguments=[sys.executable, str(ROOT / "deploy.py"), command],
        WorkingDirectory=str(ROOT),
        EnvironmentVariables={"PATH": path},
        StandardOutPath=str(ROOT / (command + ".log")),
        StandardErrorPath=str(ROOT / (command + ".log")),
    )
    if label == LISTENER:
        spec.update(KeepAlive=True, RunAtLoad=True, ExitTimeOut=30)
    else:
        spec.update(QueueDirectories=[str(ROOT / "queue")])
    return plistlib.dumps(spec)


def install(repo, mise, sha, fallback):
    if sys.platform != "darwin":
        raise ValueError("the deployment service requires macOS launchd")
    profile = Path(os.getenv("HERMES_HOME", Path.home() / ".hermes")) / "profiles/ardon"
    if not profile.is_dir():
        raise ValueError("create the owner's private ardon profile first")
    port = int(os.environ.get("WABOT_PORT", "8791"))
    bind = os.environ.get("WABOT_BIND", "127.0.0.1")
    if bind == "0.0.0.0":
        bind = "127.0.0.1"
    if bind == "::":
        bind = "::1"
    if ":" in bind:
        bind = "[" + bind + "]"
    settings = dict(repo=str(repo), mise=mise, ready=f"http://{bind}:{port}/ready")
    existing = (ROOT / "host.json").exists()
    if existing:
        if read("host.json") != settings:
            raise ValueError(
                "the installed service belongs to another checkout or endpoint"
            )
        installed = read("state.json")
        if (installed.get("trial") or installed["active"]) != sha:
            raise ValueError("a release is already configured; use deploy")
    prepare(repo, mise, sha)
    if fallback and not existing:
        prepare(repo, mise, fallback)
    if not existing and (
        subprocess.run(
            ["/usr/sbin/lsof", "-nP", f"-iTCP:{port}", "-sTCP:LISTEN", "-t"],
            capture_output=True,
        ).returncode
        == 0
    ):
        raise ValueError(
            "stop the current listener when idle, then repeat deploy-install"
        )
    for label in (LISTENER, DEPLOYER):
        if not existing and (AGENTS / (label + ".plist")).exists():
            raise ValueError(
                f"existing LaunchAgent {label} needs review before installation"
            )
    # Use stable host tools, outside either release's virtual environment.
    path = os.pathsep.join(
        dict.fromkeys(
            [
                str(Path(mise).parent),
                str(Path.home() / ".local/bin"),
                *(
                    str(Path(b).parent)
                    for tool in ("codex", "ffmpeg", "hermes", "gh")
                    if (b := shutil.which(tool))
                ),
                "/opt/homebrew/bin",
                "/usr/local/bin",
                "/usr/bin",
                "/bin",
                "/usr/sbin",
                "/sbin",
            ]
        )
    )
    (ROOT / "queue").mkdir(exist_ok=True)
    AGENTS.mkdir(exist_ok=True, parents=True)
    atomic(ROOT / "deploy.py", Path(__file__).read_bytes())
    if existing:
        state = read("state.json")
    else:
        save("host.json", settings)
        state = dict(
            active=fallback or sha,
            previous=None,
            trial=sha if fallback else None,
            requested=sha,
            phase="starting",
        )
        save("state.json", state)
    for label, command in ((LISTENER, "listen"), (DEPLOYER, "work")):
        path_plist = AGENTS / (label + ".plist")
        atomic(path_plist, host_plist(label, command, path))
        if subprocess.run(
            ["launchctl", "print", DOMAIN + "/" + label], capture_output=True
        ).returncode:
            run("launchctl", "bootstrap", DOMAIN, path_plist)
    if state["trial"]:
        try:
            verify_trial(settings, state)
        except RuntimeError as error:
            state["error"] = str(error)
            with exclusive("calls.lock"):
                restore(settings, state)
            raise RuntimeError(
                f"installation {state['phase']}; inspect deploy-status"
            ) from error
    elif not wait_ready(settings, sha):
        raise RuntimeError(
            "installed listener has not reached readiness; inspect deploy-status and listen.log"
        )
    else:
        state.update(phase="ready")
        save("state.json", state)
    source = repo / "integrations/hermes/wabot-maintenance/SKILL.md"
    skill = profile / "skills/wabot-maintenance/SKILL.md"
    skill.parent.mkdir(parents=True, exist_ok=True)
    atomic(
        skill,
        source.read_text().replace("__WABOT_REPO__", shlex.quote(str(repo))).encode(),
    )
    print(f"Installed {sha} and the private Ardon maintenance skill")


def main():
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "command", choices=["install", "prepare", "enqueue", "status", "listen", "work"]
    )
    parser.add_argument("ref", nargs="?", default="HEAD")
    parser.add_argument(
        "--fallback",
        help="previous known-good commit for the initial service migration",
    )
    args = parser.parse_args()
    ROOT.mkdir(mode=0o700, parents=True, exist_ok=True)
    if args.command == "listen":
        listen()
    elif args.command == "work":
        work()
    elif args.command == "enqueue":
        enqueue(args.ref)
    elif args.command == "status":
        with exclusive("queue.lock"):
            state = read("state.json")
            ticket = ROOT / "queue/request.json"
            queued = read("queue/request.json")["sha"] if ticket.exists() else None
        selected = state.get("trial") or state["active"]
        print(
            json.dumps(
                {
                    **state,
                    "whatsapp_ready": check_ready(read("host.json"), selected),
                    "queued": queued,
                },
                indent=2,
            )
        )
    else:
        repo = Path(output("git", "rev-parse", "--show-toplevel"))
        mise = shutil.which("mise")
        if not mise:
            raise ValueError("mise must be installed on PATH")
        sha = revision(repo, args.ref)
        if args.command == "install":
            with exclusive("worker.lock"):
                install(
                    repo,
                    mise,
                    sha,
                    revision(repo, args.fallback) if args.fallback else None,
                )
        else:
            prepare(repo, mise, sha)


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError, ValueError, subprocess.SubprocessError) as exc:
        sys.exit(str(exc))
