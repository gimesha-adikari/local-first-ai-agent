"""Write one synthetic spoken question per entry of an asks.json as WAV files,
using the system's Flite voices. Offline: no network, no microphone.

Usage: speak.py <asks.json> <output directory> [voice]
"""
import ctypes
import json
import pathlib
import sys

voice_name = sys.argv[3] if len(sys.argv) > 3 else "rms"
library = lambda name: ctypes.CDLL(f"lib{name}.so.1", mode=ctypes.RTLD_GLOBAL)
flite = library("flite")
library("flite_usenglish")
library("flite_cmulex")
voice = library(f"flite_cmu_us_{voice_name}")
flite.flite_init()
register = getattr(voice, f"register_cmu_us_{voice_name}")
register.restype = ctypes.c_void_p
register.argtypes = [ctypes.c_char_p]
flite.flite_text_to_speech.restype = ctypes.c_float
flite.flite_text_to_speech.argtypes = [ctypes.c_char_p, ctypes.c_void_p, ctypes.c_char_p]
speaker = register(None)

asks = json.loads(pathlib.Path(sys.argv[1]).read_text())
out = pathlib.Path(sys.argv[2])
out.mkdir(parents=True, exist_ok=True)
for number, ask in enumerate(asks):
    path = out / f"{number:02}.wav"
    seconds = flite.flite_text_to_speech(ask["question"].encode(), speaker, str(path).encode())
    assert seconds > 0 and path.stat().st_size > 44, path
    print(f"{path.name} {seconds:.2f} s")
