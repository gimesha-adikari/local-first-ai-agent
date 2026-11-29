"""Independent native window and input probe for the caption focus fixture."""

import ctypes as c
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time

TITLE = "Caption focus peer"
PROOF = Path(os.environ["AGENT_ACCEPTANCE_PROFILE"]) / "peer-input"


def command(*args):
    return subprocess.check_output(args, text=True)


def serve():
    import gi

    gi.require_version("Gtk", "3.0")
    from gi.repository import Gtk

    pane = Gtk.Window(title=TITLE)
    pane.set_default_size(430, 410)
    if os.environ["GDK_BACKEND"] == "x11":
        pane.move(750, 105)
    entry = Gtk.Entry()
    entry.set_margin_top(16)
    entry.set_margin_start(16)
    entry.set_margin_end(16)
    entry.connect("changed", lambda field: PROOF.write_text(field.get_text()))
    box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
    box.pack_start(entry, False, False, 0)
    pane.add(box)
    pane.connect("destroy", Gtk.main_quit)
    pane.show_all()
    Gtk.main()


def sway_state():
    def nodes(node):
        yield node
        for child in node["nodes"] + node["floating_nodes"]:
            yield from nodes(child)

    tree = list(nodes(json.loads(command("swaymsg", "-t", "get_tree"))))
    peer = next(node for node in tree if node["name"] == TITLE)
    caption = next((node for node in tree if node["name"] == "Live captions"), {})
    return {
        "focused": peer["focused"],
        "captionFocused": caption.get("focused", False),
        "captionVisible": caption.get("visible", False),
    }


def x11_probe(action):
    info = command("xwininfo", "-name", TITLE)
    window_id = re.search(r"Window id: (0x[0-9a-f]+)", info)[1]
    if action == "focus-peer":
        x, y = map(int, re.findall(r"Absolute upper-left [XY]:\s+(-?\d+)", info))
        x11 = c.CDLL("libX11.so.6")
        xtst = c.CDLL("libXtst.so.6")
        x11.XOpenDisplay.argtypes = [c.c_char_p]
        x11.XOpenDisplay.restype = c.c_void_p
        x11.XKeysymToKeycode.argtypes = [c.c_void_p, c.c_ulong]
        x11.XSync.argtypes = [c.c_void_p, c.c_int]
        x11.XCloseDisplay.argtypes = [c.c_void_p]
        xtst.XTestFakeMotionEvent.argtypes = [c.c_void_p, c.c_int, c.c_int, c.c_int, c.c_ulong]
        for send in (xtst.XTestFakeButtonEvent, xtst.XTestFakeKeyEvent):
            send.argtypes = [c.c_void_p, c.c_uint, c.c_int, c.c_ulong]

        display = x11.XOpenDisplay(None)
        if not display:
            raise RuntimeError("Cannot open the isolated X11 display")
        # Keep the click outside the area overlapped by the pinned window.
        xtst.XTestFakeMotionEvent(display, -1, x + 390, y + 33, 0)
        for down in (1, 0):
            xtst.XTestFakeButtonEvent(display, 1, down, 0)
        for down in (1, 0):
            xtst.XTestFakeKeyEvent(display, x11.XKeysymToKeycode(display, ord("x")), down, 80)
        x11.XSync(display, 0)
        x11.XCloseDisplay(display)

    active = re.search(r"0x[0-9a-f]+", command("xprop", "-root", "_NET_ACTIVE_WINDOW"))
    stack = re.findall(r"0x[0-9a-f]+", command("xprop", "-root", "_NET_CLIENT_LIST_STACKING"))
    info = command("xwininfo", "-name", "Live captions")
    caption_id = re.search(r"Window id: (0x[0-9a-f]+)", info)[1]
    return {
        "focused": active is not None and active[0] == window_id,
        "typed": PROOF.read_text() if PROOF.exists() else "",
        "abovePeer": stack.index(caption_id) > stack.index(window_id),
    }


action = sys.argv[1]
if action == "serve":
    serve()
elif os.environ["GDK_BACKEND"] == "wayland":
    if action == "focus-caption":
        for _ in range(30):
            if sway_state()["captionVisible"]:
                break
            time.sleep(0.04)
    if action in ("focus-peer", "focus-caption"):
        title = TITLE if action == "focus-peer" else "Live captions"
        command("swaymsg", f'[title="^{title}$"]', "focus")
    print(json.dumps(sway_state()))
else:
    print(json.dumps(x11_probe(action)))
