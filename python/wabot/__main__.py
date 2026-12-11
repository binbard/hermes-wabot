import asyncio
import json
import os
import sys

from aiohttp import ClientSession, ClientTimeout

from .common import BridgeError, authorize, emit, policy, profile_name
from .contacts import Directory
from .runs import api, control
from .store import Store


async def main(mode):
    os.umask(0o077)
    if mode == "worker":
        from .worker import serve

        return await serve()
    if mode == "voice":
        from .voice import call

        return await call()
    body = json.load(sys.stdin)
    if mode == "resolve-contact":
        authorize(body["route"])
        directory = Directory(body["route"], body["records"])
        emit("resolved", recipient=directory.resolve(body["name"]))
        return
    if mode == "provision":
        from .profiles import provision_requested

        ident, persona = provision_requested(body["route"], body["spec"])
        emit("created", id=ident, personality=persona)
        return
    if mode == "submit":
        job = Store().submit(body["route"], body["body"], body["key"])
        emit("queued", job=job)
        return
    async with ClientSession(timeout=ClientTimeout(total=10)) as http:
        if mode == "control":
            emit(
                "result",
                message=await control(Store(), http, body["route"], body["text"]),
            )
        elif mode == "check":
            from .voice import subscription

            cfg = policy()
            checked = set()
            for sender, user in cfg["users"].items():
                for name in user["allowed"]:
                    p = cfg["personalities"][name]
                    subscription(p["voice"])
                    for group in (True, False):
                        route = dict(agent=p["agent"], sender=sender, group_call=group)
                        if profile_name(route) not in checked:
                            await api(http, route, "GET", "/v1/capabilities")
                            checked.add(profile_name(route))
            emit("ready")
        else:
            raise BridgeError("Unknown adapter command.")


if __name__ == "__main__":
    try:
        asyncio.run(main(sys.argv[1]))
    except Exception as exc:
        message = (
            str(exc)
            if isinstance(exc, BridgeError)
            else f"Adapter failed ({type(exc).__name__}). Check profile, subscription and service configuration."
        )
        emit("error", message=message)
        print(message, file=sys.stderr)
        sys.exit(1)
