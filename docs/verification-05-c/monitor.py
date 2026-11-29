"""Record fixture-process RSS and CPU ticks without reading audio or text."""

import os
from pathlib import Path
import sys
import time

pid_file = Path(sys.argv[1]) / "fixture-pid"
tick_rate = os.sysconf("SC_CLK_TCK")
print("elapsed_s\tpid\trole\tcpu_seconds\trss_kib\tpeak_rss_kib", flush=True)

while not pid_file.exists():
    time.sleep(0.15)
root = int(pid_file.read_text())
started = time.monotonic()
proc = Path("/proc")


def children(pid):
    for child_file in (proc / str(pid) / "task").glob("*/children"):
        try:
            yield from map(int, child_file.read_text().split())
        except OSError:
            continue


while (proc / str(root)).exists():
    elapsed = time.monotonic() - started
    for pid in [root, *sorted(set(children(root)))]:
        path = proc / str(pid)
        try:
            executable = Path(os.readlink(path / "exe")).name
            stat = (path / "stat").read_text().rsplit(") ", 1)[1].split()
            values = dict(line.split(":", 1) for line in (path / "status").read_text().splitlines())
        except (OSError, IndexError, ValueError):
            continue
        role = "desktop" if pid == root else {
            "agent-speech-worker": "whisper", "WebKitWebProcess": "webkit",
        }.get(executable)
        if role:
            cpu = (int(stat[11]) + int(stat[12])) / tick_rate
            rss = values.get("VmRSS", "0").split()[0]
            peak = values.get("VmHWM", "0").split()[0]
            print(f"{elapsed:.3f}\t{pid}\t{role}\t{cpu:.3f}\t{rss}\t{peak}", flush=True)
    time.sleep(0.25)
