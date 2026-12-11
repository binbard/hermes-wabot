"""Resolve recipient names within one caller's private WhatsApp directory."""

import json
import re
import unicodedata
from collections import Counter
from dataclasses import dataclass

from anyascii import anyascii

from .common import BridgeError, contacts, data_dir, policy


def words(text):
    text = unicodedata.normalize("NFKC", text).casefold()
    return " ".join(
        "".join(
            c if c.isalnum() or unicodedata.category(c).startswith("M") else " "
            for c in text
        ).split()
    )


def forms(text):
    return set(filter(None, (words(text), words(anyascii(text)))))


def contains(text, name):
    return f" {name} " in f" {text} "


@dataclass(frozen=True)
class Entry:
    name: str
    first: str
    recipient: str


class Directory:
    def __init__(self, route, records):
        self.sync_pending = False
        self.manual = {}
        self.saved = []
        if route["group_call"]:
            return
        self.manual = contacts(route["sender"])
        if route["sender"] != policy()["owner"]:
            return
        self.sync_pending = records is None
        for row in records or []:
            jid = row["jid"]
            if m := re.fullmatch(r"([1-9][0-9]{6,14})@s\.whatsapp\.net", jid):
                recipient = "+" + m[1]
            elif re.fullmatch(r"[0-9]+@lid", jid):
                recipient = jid
            else:
                continue
            self.saved.append(Entry(row["name"], row["first_name"], recipient))

    @classmethod
    def load(cls, route):
        records = None
        if not route["group_call"] and route["sender"] == policy()["owner"]:
            try:
                records = json.loads(
                    (data_dir() / "whatsapp-contacts.json").read_bytes()
                )
            except FileNotFoundError:
                pass
        return cls(route, records)

    def matches(self, query):
        keys = forms(query)
        exact = [e for e in self.saved if keys & forms(e.name)]
        partial = [
            e
            for e in self.saved
            if any(contains(f, k) for f in forms(e.name) | forms(e.first) for k in keys)
        ]
        return (exact or partial) if len(words(query).split()) > 1 else partial

    @staticmethod
    def labels(entries):
        names = {(e.name, e.recipient) for e in entries}
        counts = Counter(name.casefold() for name, _ in names)
        return sorted(
            {
                f"{name} ({recipient[-4:]})"
                if counts[name.casefold()] > 1 and recipient.startswith("+")
                else name
                for name, recipient in names
            }
        )

    def hints(self, text):
        text_forms = forms(text)
        matches = [
            e
            for e in self.saved
            if any(
                contains(t, word)
                for t in text_forms
                for f in forms(e.name) | forms(e.first)
                for word in f.split()
                if len(word) > 1
            )
        ]
        return {"aliases": sorted(self.manual), "saved": self.labels(matches)[:12]}

    def resolve(self, query, user_text=""):
        if not isinstance(query, str) or not words(query):
            raise BridgeError("Which saved WhatsApp contact should receive it?")
        manual = {
            number
            for alias, number in self.manual.items()
            if words(alias) == words(query)
        }
        if len(manual) == 1:
            number = manual.pop()
            if isinstance(number, str) and re.fullmatch(r"\+?[1-9][0-9]{6,14}", number):
                return "+" + number.lstrip("+")
            raise BridgeError("The configured contact has an invalid phone number.")
        if manual:
            raise BridgeError(
                "Several configured contact aliases match. Use a distinct alias."
            )

        suffix = re.fullmatch(r"(.+?)\s*\(([0-9]{4})\)\s*", query)
        matches = self.matches(suffix[1] if suffix else query)
        if suffix:
            matches = [
                e
                for e in matches
                if e.recipient.startswith("+") and e.recipient.endswith(suffix[2])
            ]
        targets = {e.recipient for e in matches}
        if not targets:
            if self.sync_pending:
                raise BridgeError(
                    "The linked WhatsApp contact list is still syncing. Please try the name again shortly."
                )
            raise BridgeError(
                f"I couldn't find “{query[:100]}” in the WhatsApp contacts available to you."
            )
        # A model expanding “Alex” to one of several saved full names must not
        # choose a recipient on the caller's behalf.
        if len(targets) == 1 and user_text:
            text_keys = forms(user_text)
            explicitly_named = any(
                contains(t, k) for t in text_keys for k in forms(query)
            )
            if suffix and suffix[2] in words(user_text).split():
                explicitly_named = True
            if not explicitly_named:
                for entry in matches:
                    first = entry.first or entry.name.split()[0]
                    if any(contains(t, k) for t in text_keys for k in forms(first)):
                        alternatives = self.matches(first)
                        if len({e.recipient for e in alternatives}) > 1:
                            matches, targets = (
                                alternatives,
                                {e.recipient for e in alternatives},
                            )
                            break
        if len(targets) != 1:
            choices = ", ".join(self.labels(matches)[:8])
            raise BridgeError(f"Which WhatsApp contact did you mean? {choices}.")
        return targets.pop()
