"""Update the same n8n Data Table used by the incident workflow."""

import os
import re
from zoneinfo import ZoneInfo, ZoneInfoNotFoundError

from .common import BridgeError, authorize


def validate(value):
    try:
        service = value["service"]
        minutes = value["delay_minutes"]
        timezone = value["timezone"]
        ZoneInfo(timezone)
        if (
            not re.fullmatch(r"[\w .:/-]{1,120}", service)
            or type(minutes) is not int
            or not 0 <= minutes <= 10080
            or any(
                not re.fullmatch(r"([01]\d|2[0-3]):[0-5]\d", value[k])
                for k in ("call_from", "call_until")
            )
            or any(
                value[k] not in ("call", "message", "off")
                for k in ("day", "night", "recovery")
            )
        ):
            raise ValueError
        return {
            k: value[k]
            for k in (
                "service",
                "delay_minutes",
                "timezone",
                "call_from",
                "call_until",
                "day",
                "night",
                "recovery",
            )
        }
    except (TypeError, ValueError, KeyError, ZoneInfoNotFoundError) as exc:
        raise BridgeError(
            "The alert rule needs a service, delay, timezone, call window and valid channels."
        ) from exc


async def save(http, route, rule):
    cfg = authorize(route)
    if route["group_call"] or route["sender"] != cfg["owner"]:
        raise BridgeError(
            "Only the owner can change notification rules in a private conversation."
        )
    rule = validate(rule)
    url, token = os.getenv("WABOT_N8N_RULE_URL"), os.getenv("WABOT_N8N_RULE_TOKEN")
    if not url or not token:
        raise BridgeError(
            "Configure the n8n rule workflow before editing notification rules."
        )
    async with http.post(
        url,
        json=rule,
        headers={"Authorization": "Bearer " + token},
        allow_redirects=False,
    ) as response:
        if not 200 <= response.status < 300:
            raise BridgeError(f"n8n rule update returned HTTP {response.status}.")
        saved = await response.json()
    if not isinstance(saved, dict) or any(
        str(saved.get(k)) != str(v) for k, v in rule.items()
    ):
        raise BridgeError("n8n did not confirm the saved rule. Check its Data Table.")
    return (
        f"{rule['service']}: after {rule['delay_minutes']} minutes, use {rule['day']} between "
        f"{rule['call_from']} and {rule['call_until']} ({rule['timezone']}), {rule['night']} outside "
        f"that window, and {rule['recovery']} on recovery."
    )
