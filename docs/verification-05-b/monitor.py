#!/usr/bin/env python3
"""Analyze the isolated PipeWire monitor in memory, logging level metadata only."""

import array
import json
import pathlib
import sys
import time

if sys.argv[1] == "record":
    while bucket := sys.stdin.buffer.read(960):
        signed = array.array("h", bucket)
        peak = max(map(abs, signed), default=0)
        rms = (sum(sample * sample for sample in signed) / len(signed)) ** 0.5
        print(f"{time.time_ns() // 1_000_000}\t{peak}\t{rms:.1f}")
else:
    profile = pathlib.Path(sys.argv[2])
    result = json.loads((profile / "ipc-result.json").read_text())
    rows = []
    for line in (profile / "monitor.tsv").read_text().splitlines():
        stamp, peak, rms = line.split()
        rows.append((int(stamp), int(peak), float(rms)))

    def voiced(start, end):
        return [
            stamp for stamp, peak, rms in rows
            if start <= stamp < end and peak > 750 and rms > 120
        ]

    click = result["firstClickEpochMs"]
    pause = result["pauseEpochMs"]
    resume = result["resumeEpochMs"]
    stop = result["stopEpochMs"]
    first = voiced(max(click, result["firstPlayingEpochMs"] - 80), pause)
    assert len(first) >= 4, "Virtual output did not contain initial synthesized speech"
    assert not voiced(pause + 250, resume - 80), "Virtual output continued while paused"
    assert len(voiced(resume, resume + 650)) >= 4, "Virtual output did not resume"
    assert not voiced(stop + 200, stop + 550), "Virtual output continued after Stop"
    cold_click = result["coldClickEpochMs"]
    assert not voiced(cold_click - 350, cold_click), "The virtual output activated before the preview gesture"
    cold = voiced(max(cold_click, result["coldPlayingEpochMs"] - 80), result["coldPlayingEpochMs"] + 550)
    assert len(cold) >= 4, "Cold preview did not put speech in the virtual sink"
    print(json.dumps({
        "cold_first_non_silent_monitor_ms": cold[0] - cold_click,
        "warm_first_non_silent_monitor_ms": first[0] - click,
        "first_playing_event_ms": result["firstPlayingEpochMs"] - click,
        "pause_monitor_quiet": True,
        "resumed_monitor_voice": True,
        "stop_monitor_quiet": True,
    }))
