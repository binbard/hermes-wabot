from fractions import Fraction
from math import pi, sin
from struct import pack

import av


def handover_chime():
    """Two 60 ms mono PCM16 frames for the moment the new voice is ready."""
    for hz in (660, 880):
        samples = (
            round(2400 * sin(pi * n / 959) * sin(2 * pi * hz * n / 16000))
            for n in range(960)
        )
        yield pack("<960h", *samples)


class PCMFrames:
    """Collect arbitrary decoder chunks into complete 60 ms PCM16 frames.

    Preserve leftover samples across input packets without padding or loss.
    """

    def __init__(self, samples=960):
        self.frame_bytes = samples * 2
        self.pending = bytearray()

    def append(self, data):
        self.pending.extend(data)
        complete = len(self.pending) // self.frame_bytes * self.frame_bytes
        frames = [
            bytes(self.pending[i : i + self.frame_bytes])
            for i in range(0, complete, self.frame_bytes)
        ]
        del self.pending[:complete]
        return frames

    def clear(self):
        self.pending.clear()


class PCMConverter:
    """Stateful mono s16 conversion; retain filter state across network chunks."""

    def __init__(self, source_rate, target_rate):
        self.source_rate = source_rate
        self.resampler = av.AudioResampler(
            format="s16", layout="mono", rate=target_rate
        )
        self.pts = 0
        self.pending = b""

    def convert(self, data):
        data = self.pending + data
        self.pending = data[len(data) // 2 * 2 :]
        data = data[: len(data) // 2 * 2]
        if not data:
            return b""
        frame = av.AudioFrame(format="s16", layout="mono", samples=len(data) // 2)
        frame.planes[0].update(data)
        frame.sample_rate = self.source_rate
        frame.time_base = Fraction(1, self.source_rate)
        frame.pts = self.pts
        self.pts += frame.samples
        return self._bytes(self.resampler.resample(frame))

    def flush(self):
        return self._bytes(self.resampler.resample(None))

    @staticmethod
    def _bytes(frames):
        return b"".join(bytes(frame.planes[0])[: frame.samples * 2] for frame in frames)
