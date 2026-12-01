# Styrman's read-aloud voice: Kokoro-82M (Apache 2.0) through MLX, on this Mac.
#
# styrd starts this with the Python of the environment `styr voice setup` made and
# keeps it running while the phone reads replies. Protocol, one request at a time:
#   stdin:  one JSON line  {"text": "...", "voice": "af_heart", "speed": 1.0}
#   stdout: one JSON line  {"ok": true, "bytes": N}  then N bytes of WAV (24 kHz, 16-bit mono)
#           or             {"ok": false, "error": "..."}
# On start it prints {"ready": true} once the model is loaded.
# `--check` reads one sentence and prints how long it took (for `styr voice setup`).

import io
import json
import os
import select
import sys
import time

MODEL = "prince-canuma/Kokoro-82M"
RATE = 24000
# Unused for this long, the worker exits to give its memory back; styrd starts it again.
IDLE_SECONDS = 15 * 60

# Libraries print to stdout; keep the real stdout for the protocol only.
_out = os.fdopen(os.dup(1), "wb", buffering=0)
os.dup2(2, 1)
sys.stdout = sys.stderr


def send(obj, data=b""):
    _out.write(json.dumps(obj).encode() + b"\n" + data)


def main():
    started = time.time()
    import numpy as np
    import soundfile as sf
    from mlx_audio.tts.utils import load_model

    model = load_model(MODEL)

    def speak(text, voice, speed):
        # The voice's first letter is its language: a = American, b = British English.
        lang = voice[0] if voice[:1] in ("a", "b") else "a"
        parts = [np.asarray(r.audio, dtype=np.float32).reshape(-1)
                 for r in model.generate(text=text, voice=voice, speed=speed, lang_code=lang)]
        # A short breath between paragraphs (the model reads each line on its own).
        pause = np.zeros(int(0.3 * RATE), dtype=np.float32)
        joined = []
        for i, p in enumerate(parts):
            joined += [pause, p] if i else [p]
        audio = np.concatenate(joined) if joined else np.zeros(0, dtype=np.float32)
        buf = io.BytesIO()
        sf.write(buf, audio, RATE, format="WAV", subtype="PCM_16")
        return buf.getvalue(), len(audio) / RATE

    # Warm up: the first sentence pays for loading the phonemizer.
    speak("Ready.", "af_heart", 1.0)

    if "--check" in sys.argv:
        t = time.time()
        _, seconds = speak("Hi, this is Styrman. I'll read your agents' replies to you like this.", "af_heart", 1.0)
        print(f"loaded in {t - started:.1f} s; {seconds:.1f} s of speech in {time.time() - t:.1f} s")
        return

    send({"ready": True})
    while True:
        if not select.select([sys.stdin], [], [], IDLE_SECONDS)[0]:
            return
        line = sys.stdin.readline()
        if not line:
            return
        line = line.strip()
        if not line:
            continue
        try:
            req = json.loads(line)
            text = str(req.get("text", "")).strip()
            voice = os.path.basename(str(req.get("voice") or "af_heart"))
            speed = min(max(float(req.get("speed") or 1.0), 0.5), 2.0)
            if not text:
                raise ValueError("no text")
            wav, _ = speak(text, voice, speed)
            send({"ok": True, "bytes": len(wav)}, wav)
        except Exception as e:  # noqa: BLE001 - every failure goes back to styrd
            send({"ok": False, "error": f"{type(e).__name__}: {e}"})


if __name__ == "__main__":
    main()
