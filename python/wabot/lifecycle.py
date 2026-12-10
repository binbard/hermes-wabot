"""Conversation endings and inactivity, independent of voice/provider ownership."""

import base64
import os
import random
import re
import struct
import time
import unicodedata
import uuid
from dataclasses import dataclass

from .common import BridgeError


def normalized(text):
    text = unicodedata.normalize("NFKC", text).lower().replace("’", "'")
    text = re.sub(r"(?<=\w)'(?=\w)", "", text)
    return " ".join(
        "".join(
            c if c.isalnum() or unicodedata.category(c).startswith("M") else " "
            for c in text
        ).split()
    )


PREFIX = r"(?:(?:ok|okay|alright|well|then|thanks|thank you|great|चलो|अच्छा|ठीक है|हाँ|हां|जी|शुक्रिया|धन्यवाद|chalo|theek hai|thik hai|achha) )*"
SUFFIX = (
    r"(?: (?:ok|okay|then|thanks|thank you|please|for now|take care|good night|जी|कृपया|शुक्रिया|धन्यवाद|ठीक है"
    r"|(?:अपना )?(?:ध्यान|ख्याल|ख़याल|खयाल) (?:रखना|रखिए|रखें)))*"
)
ENDING = re.compile(
    PREFIX + r"(?:"
    r"bye(?: bye)?|byebye|goodbye|good bye|see you(?: later)?|talk to you later|take care|good night"
    r"|बाय(?: बाय)?|बायबाय|अलविदा|फिर मिलते हैं|फिर बात करेंगे|बाद में बात करते हैं|चलता हूँ|चलती हूँ|रखता हूँ|रखती हूँ"
    r"|(?:मैं |अब मैं )?(?:चलता हूँ|चलती हूँ|फोन रखता हूँ|फोन रखती हूँ)"
    r"|(?:thats|that is) all(?: for (?:now|today))?|(?:we(?:re| are)|im|i am) done|lets (?:stop|end)(?: here| for (?:now|today))?"
    r"|(?:i )?dont want to (?:talk(?: anymore)?|continue)|no (?:more questions|nothing else)|nothing else(?: thanks)?"
    r"|(?:आज के लिए |अभी के लिए )बस|बस इतना ही|और कुछ नहीं|नहीं और कुछ नहीं|सब हो गया|बात खत्म"
    r"|(?:मुझे |अब |मुझे अब )?बात नहीं करनी(?: है)?|आगे बात नहीं करनी(?: है)?"
    r"|(?:(?:can|could|would) you |please )?(?:hang up(?: (?:the )?call)?|end (?:the |this )?call|cut (?:the |this )?call|disconnect (?:the |this )?call)"
    r"|(?:फोन|फ़ोन|फ़ोन|कॉल) (?:काट दो|काटो|बंद करो|बंद कर दो|रख दो|रखो|रख देना|खत्म करो|समाप्त करो)"
    r"|(?:call|phone) (?:kaat do|band kar do|rakh do|khatam karo)|bas itna hi|aur kuch nahi|baad mein baat karte hain"
    r")" + SUFFIX
)
MORE_HELP = re.compile(
    r"(?:anything else(?: i can help(?: you)? with)?|any (?:other|more) questions"
    r"|(?:और कुछ|कुछ और|और कोई|कोई और) (?:चाहिए|पूछना|मदद|सवाल|प्रश्न|बात|जानना)[^।.!?]*|और कुछ|कुछ और)$"
)
HOLD = re.compile(
    PREFIX + r"(?:wait(?: a (?:minute|moment|second))?|hold on(?: a (?:minute|second))?"
    r"|give me (?:a|one) (?:minute|moment|second)|let me think|im thinking|dont hang up|stay on the line"
    r"|(?:एक (?:मिनट|सेकंड) |जरा |ज़रा )?रुको(?: जरा| ज़रा)?|थोड़ा रुको|ek minute ruko"
    r"|एक मिनट|एक सेकंड|मुझे सोचने दो|मैं सोच रहा हूँ|मैं सोच रही हूँ|कॉल मत काटना)" + SUFFIX
)
ACKNOWLEDGMENT = re.compile(
    r"(?:ok|okay|alright|thanks|thank you|great|got it|understood|ठीक है|अच्छा|समझ गया|समझ गई|शुक्रिया|धन्यवाद)(?: (?:thanks|thank you|जी|शुक्रिया|धन्यवाद))*"
)
QUOTED = re.compile(r"""["“”‘`]|(?:^|[^\w])['’]""")
# A negative answer before a farewell ("नहीं, ठीक है, bye") is a departure,
# unlike negating the departure itself. Keep these scopes separate.
KEEP_OPEN = re.compile(
    r"(?:dont|do not|never) (?:hang up|disconnect|end (?:the |this )?call|say (?:bye|goodbye))"
    r"|(?:im|i am) not (?:leaving|done|saying (?:bye|goodbye))|(?:dont|do not) want to (?:stop|end|leave)"
    r"|(?:कॉल|फोन|फ़ोन) (?:मत|नहीं) (?:काट|रख|बंद)|(?:बाय|अलविदा) (?:मत|नहीं)"
    r"|(?:अभी |अब )?नहीं जाना|बात (?:जारी रख|करते रह)|(?:call|phone) mat (?:kaat|rakh)"
)
MENTION = re.compile(
    r"(?:translate|translation|meaning|what (?:is|does|did)|how (?:do|would|can) (?:i|you|we) say)"
    r"|(?:say|saying|said|says|word|phrase) (?:bye|goodbye|good bye|good night|take care)|(?:he|she|they) said"
    r"|(?:tell|write|read|make).*(?:story|poem|dialogue|script|lyrics)"
    r"|(?:मतलब|अनुवाद|अर्थ|कैसे कहते|कैसे बोलते|उसने कहा|उन्होंने कहा|कहानी|डायलॉग|संवाद)"
)
QUESTION = re.compile(
    r"^(?:what|why|how|when|where|who|can|could|would|should|do|does|did|will|is|are|क्या|कैसे|क्यों|कब|कहाँ|कहां|किस|कौन)(?: |$)"
)
FAREWELL = re.compile(
    r"(?:^| )(?:bye(?: bye)?|byebye|goodbye|good bye|see you(?: later)?|catch you later"
    r"|talk to you later|take care|good night|बाय(?: बाय)?|बायबाय|अलविदा"
    r"|(?:फिर|बाद में|कल|जल्द)(?: कभी| जल्दी)? (?:मिलते हैं|मिलेंगे|बात (?:करेंगे|करते हैं|होगी)))"
    + SUFFIX
    + r"$"
)
GROUP_END = re.compile(
    r"(?:hang up|end (?:the |this )?call|cut (?:the |this )?call|disconnect (?:the |this )?call"
    r"|(?:फोन|फ़ोन|फ़ोन|कॉल) (?:काट|बंद|रख|खत्म|समाप्त)|(?:call|phone) (?:kaat|band|rakh|khatam)"
    r"|we(?:re| are) done|lets (?:stop|end))"
)


def can_confirm_ending(text):
    """Do not interpret an example, a hold request or a negation as consent."""
    value = normalized(text)
    return bool(value) and not (
        QUOTED.search(text)
        or KEEP_OPEN.search(value)
        or MENTION.search(value)
        or HOLD.fullmatch(value)
    )


def has_energy(pcm, threshold):
    samples = [value[0] for value in struct.iter_unpack("<h", pcm[: len(pcm) // 2 * 2])]
    return (
        bool(samples)
        and sum(value * value for value in samples) / len(samples) >= threshold**2
    )


def wants_to_end(text, offered_more=False):
    # A final farewell can follow an ordinary answer in the same utterance.
    # A trailing new question, quotation or negation must not become a hangup.
    if not can_confirm_ending(text):
        return False
    value = normalized(text)
    if ENDING.fullmatch(value):
        return True
    if FAREWELL.search(value) and not QUESTION.search(value):
        return True
    return offered_more and value in (
        "no",
        "nope",
        "nah",
        "नहीं",
        "नही",
        "नहीं बस",
        "nahi",
        "nahin",
    )


@dataclass(frozen=True)
class Timeouts:
    idle: float = 45
    grace: float = 20
    hold: float = 180
    work: float = 180

    @classmethod
    def from_env(cls):
        values = {}
        for field, default in (
            ("idle", 45),
            ("grace", 20),
            ("hold", 180),
            ("work", 180),
        ):
            key = f"WABOT_CALL_{field.upper()}_SECONDS"
            try:
                value = float(os.environ.get(key, default))
                if not 1 <= value <= 3600:
                    raise ValueError()
            except ValueError:
                raise BridgeError(
                    f"{key} must be between 1 and 3600 seconds."
                ) from None
            values[field] = value
        return cls(**values)


class CallLifecycle:
    def __init__(
        self,
        timeouts=None,
        clock=time.monotonic,
        choose=random.uniform,
        group_call=False,
    ):
        self.timeouts = timeouts or Timeouts.from_env()
        self.clock = clock
        self.choose = choose
        self.group_call = group_call
        self.quiet_mode = "regular"
        self.idle_delay = self._pause(0.65, 1, self.timeouts.idle)
        self.grace_delay = self.timeouts.grace
        self.user_turns = 0
        self.answered = False
        self.active = False
        self.activity = self.last_output = clock()
        self.output_busy = False
        self.final_text_at = None
        self.finish_audio = False
        self.wait_until = self.hold_until = 0
        self.tools = {}
        self.offered_more = False
        self.last_user = None
        self.checkin_started = self.checkin_finished = None
        self.closing = None
        self.voiced = 0
        self.voice_started = None
        self.last_voice_at = None
        self.new_utterance = False
        self.speech_until = 0

    def _pause(self, low, high, ceiling):
        return self.choose(low, high) * ceiling

    def _pace(self):
        # Context chooses the waiting window; jitter keeps repeated pauses from
        # behaving like a metronome. The model chooses all spoken wording.
        low, high = {
            "regular": (0.65, 1),
            "question": (0.25, 0.5),
            "wrap_up": (0.12, 0.25),
        }[self.quiet_mode]
        self.idle_delay = self._pause(low, high, self.timeouts.idle)

    def start(self):
        self.active = True
        self.activity = self.clock()

    def _resume(self):
        self.activity = self.clock()
        self.checkin_started = self.checkin_finished = None
        self.closing = None

    def transcript(self, role, text):
        now = self.clock()
        if role == "user":
            self.last_user = text
            ending = wants_to_end(
                text,
                self.offered_more
                or (self.checkin_started is not None and self.quiet_mode == "wrap_up"),
            )
            if self.group_call:
                ending = ending and bool(GROUP_END.search(normalized(text)))
            acknowledgment = bool(ACKNOWLEDGMENT.fullmatch(normalized(text)))
            self.quiet_mode = (
                "wrap_up" if acknowledgment and self.answered else "regular"
            )
            self._pace()
            self.user_turns += 1
            self._resume()
            self.offered_more = False
            self.hold_until = 0
            self.wait_until = 0 if acknowledgment else now + self.timeouts.work
            self.final_text_at = None
            if ending:
                self._close("caller_finished")
            elif HOLD.fullmatch(normalized(text)):
                self.hold_until = now + self.timeouts.hold
                self.wait_until = 0
        elif role == "assistant":
            self.activity = now
            self.final_text_at = now
            self.offered_more = bool(MORE_HELP.search(normalized(text)))
            question = "?" in text or "？" in text or self.offered_more
            # The live model can understand departures outside the local grammar.
            # Its final farewell confirms that intent, without another model call
            # or waiting for inactivity. Never use quoted/negated caller examples.
            farewell = wants_to_end(text) and not self.offered_more
            if (
                not self.group_call
                and not self.closing
                and self.last_user
                and can_confirm_ending(self.last_user)
                and farewell
            ):
                self._close("caller_finished")
            # Once the caller has explicitly ended the exchange, any final
            # non-question reply completes that exchange. Its wording is free;
            # a generated sign-off need not contain one of our farewell words.
            final_reply = (
                self.closing
                and self.closing["reason"] == "caller_finished"
                and not question
            )
            if self.closing and (farewell or final_reply):
                self.closing["confirmed"] = True
            self.answered = (
                self.user_turns > 0
                and not question
                and len(normalized(text).split()) >= 3
            )
            if self.offered_more:
                self.quiet_mode = "wrap_up"
            elif question:
                self.quiet_mode = "question"
            self._pace()
            self.wait_until = 0

    def _close(self, reason):
        # Subscription captions may arrive after the voice has already begun
        # answering. Keep that recent reply instead of asking for a second bye.
        now = self.clock()
        self.closing = {
            "reason": reason,
            "started": now,
            "heard": self.output_busy and now - self.last_output < 3,
            "confirmed": False,
            "done": False,
            "prompted": False,
            "drain": None,
        }

    def caller_audio(self, pcm):
        # Speech-like energy delays the watchdog while transcription catches up.
        # A click does not count; constant non-transcribed noise gets at most 15s.
        now = self.clock()
        voiced = has_energy(pcm, 650)
        if voiced:
            if self.last_voice_at is None or now - self.last_voice_at > 0.7:
                self.voice_started = now
                self.voiced = 0
                self.new_utterance = True
            self.last_voice_at = now
            self.voiced += len(pcm) / 32000
            if self.voiced >= 0.18 and now - self.voice_started < 15:
                self.speech_until = now + 1.5
                if self.checkin_started is not None or (
                    self.closing and self.closing["reason"] == "idle_timeout"
                ):
                    self._resume()
                elif (
                    self.closing
                    and self.new_utterance
                    and self.voice_started > self.closing["started"] + 0.3
                ):
                    # Reopening speech must win before a delayed ASR caption
                    # arrives; trailing audio from the original bye must not.
                    self._resume()
                    self.final_text_at = None
                    self.wait_until = now + self.timeouts.work
                self.new_utterance = False
        else:
            if self.last_voice_at is not None and now - self.last_voice_at > 0.4:
                self.voiced = 0

    def observe(self, event):
        now = self.clock()
        legacy = event.get("type")
        kind = event.get("talkEvent", {}).get("type", legacy)
        if kind == "output.audio.delta" or legacy == "audio":
            # Subscription WebRTC relays also send PCM silence continuously.
            # Empty output packets are transport activity, not conversation.
            if "audioBase64" in event and not has_energy(
                base64.b64decode(event["audioBase64"], validate=True), 200
            ):
                return
            self.activity = self.last_output = now
            self.output_busy = True
            if self.closing:
                self.closing.update(heard=True, done=False, drain=None)
        elif legacy == "audioDone":
            self.activity = self.last_output = now
            self.output_busy = False
            self.wait_until = 0
            if self.closing and self.closing["heard"]:
                self.closing["done"] = True
            if self.checkin_started is not None:
                self.checkin_finished = now
        elif legacy == "clear" or kind in (
            "output.audio.clear",
            "output.audio.cleared",
            "output_audio_buffer.cleared",
        ):
            self.output_busy = False
            self.last_output = now
            if self.closing:
                self.closing.update(heard=False, done=False, drain=None)
        elif kind in ("tool.call", "tool.progress") or legacy in (
            "toolCall",
            "toolProgress",
        ):
            self.tools[event.get("callId", "native")] = now
            self.activity = now
        elif kind == "tool.result" or legacy in ("toolResult", "toolCallCancelled"):
            self.tools.pop(event.get("callId", "native"), None)
            self.activity = now

    def message_activity(self):
        self._resume()
        self.last_user = None
        self.final_text_at = None
        self.wait_until = self.clock() + self.timeouts.work

    def prompting(self):
        self.final_text_at = None

    def poll(self):
        if not self.active:
            return None
        now = self.clock()
        # Fallback turn accounting when subscription Talk omits audioDone.
        # Confirmed farewells below bypass this quiet-tail inference entirely.
        if (
            self.output_busy
            and self.final_text_at is not None
            and now - max(self.last_output, self.final_text_at) >= 1.2
        ):
            self.output_busy = False
            self.finish_audio = True
            if self.closing and self.closing["heard"]:
                self.closing["done"] = True
            if self.checkin_started is not None:
                self.checkin_finished = now
        if self.closing:
            closing = self.closing
            age = now - closing["started"]
            if closing["drain"] is not None:
                return None
            confirmed = closing["confirmed"] and closing["heard"]
            if not confirmed and now < self.speech_until:
                return None
            if (
                confirmed
                or closing["done"]
                or (age >= 25 and now - self.last_output >= 2)
            ):
                closing["drain"] = uuid.uuid4().hex
                return {
                    "type": "drain",
                    "id": closing["drain"],
                    "reason": closing["reason"],
                }
            if not closing["prompted"] and (
                closing["reason"] == "idle_timeout" or age >= 8
            ):
                closing["prompted"] = True
                return {"type": "goodbye", "reason": closing["reason"]}
            return None
        # Never mistake ordinary thinking, speaking, hold requests, or work with
        # recent progress for an abandoned conversation. Stalls remain bounded.
        self.tools = {
            key: updated
            for key, updated in self.tools.items()
            if now - updated < self.timeouts.work
        }
        if now < max(self.wait_until, self.hold_until, self.speech_until) or self.tools:
            return None
        if self.output_busy and now - self.last_output < self.timeouts.work:
            return None
        if self.checkin_started is not None:
            completed = (
                self.checkin_finished
                if self.checkin_finished is not None
                else self.checkin_started + 12
            )
            if now >= completed + self.grace_delay:
                self._close("idle_timeout")
                return self.poll()
        elif now - self.activity >= self.idle_delay:
            self.checkin_started = now
            low, high = (0.35, 0.65) if self.quiet_mode == "wrap_up" else (0.5, 1)
            self.grace_delay = self._pause(low, high, self.timeouts.grace)
            return {"type": "check_in", "mode": self.quiet_mode}
        return None

    def played(self, identifier, completed):
        closing = self.closing
        if not closing or identifier != closing["drain"]:
            return False
        # The original goodbye's trailing microphone audio must not add a silence
        # timeout. A new utterance revokes closing in caller_audio, before ASR.
        if not completed or (
            not closing["confirmed"] and self.clock() < self.speech_until
        ):
            closing["drain"] = None
            return False
        return True
