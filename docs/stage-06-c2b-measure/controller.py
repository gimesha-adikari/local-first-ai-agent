"""A synthetic screen in a disposable headless GNOME session.

Shows a picture file full screen and, on request, starts and stops a Mutter
ScreenCast of the monitor. One command per line on stdin, one reply per line on
stdout: `show <file>`, `animate 0|1`, `start` (replies `node <id>`), `stop`
and `quit`. No user data and no portal.
"""
import sys
import time

import gi

gi.require_version("Gtk", "3.0")
gi.require_version("GdkPixbuf", "2.0")
from gi.repository import GdkPixbuf, Gio, GLib, Gtk

SC = "org.gnome.Mutter.ScreenCast"
RD = "org.gnome.Mutter.RemoteDesktop"
bus = Gio.bus_get_sync(Gio.BusType.SESSION)
context = GLib.MainContext.default()
state = {"picture": None, "animate": False, "tick": 0, "session": None}


def call(name, path, interface, method, args=None, reply=None):
    return bus.call_sync(name, path, interface, method, args,
                         GLib.VariantType(reply) if reply else None,
                         Gio.DBusCallFlags.NONE, 5000, None)


def spin(seconds, probe=lambda: None):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        while context.pending():
            context.iteration(False)
        value = probe()
        if value is not None:
            return value
        time.sleep(0.001)
    return None


def press_escape():
    """A virtual key press, which leaves the overview GNOME starts in."""
    session = call(RD, "/org/gnome/Mutter/RemoteDesktop", RD, "CreateSession", reply="(o)").unpack()[0]
    call(RD, session, RD + ".Session", "Start")
    for down in (True, False):
        call(RD, session, RD + ".Session", "NotifyKeyboardKeysym", GLib.Variant("(ub)", (0xFF1B, down)))
    spin(0.1)
    call(RD, session, RD + ".Session", "Stop")


def draw(area, cr):
    cr.set_source_rgb(0, 0, 0)
    cr.paint()
    if state["picture"]:
        from gi.repository import Gdk
        Gdk.cairo_set_source_pixbuf(cr, state["picture"], 0, 0)
        cr.paint()
    if state["animate"]:
        shade = (state["tick"] % 10) / 10
        cr.set_source_rgb(shade, 1 - shade, 0.5)
        cr.rectangle(area.get_allocated_width() - 40, area.get_allocated_height() - 40, 32, 32)
        cr.fill()
    return False


def tick():
    if state["animate"]:
        state["tick"] += 1
        area.queue_draw()
    return True


def start():
    session = call(SC, "/org/gnome/Mutter/ScreenCast", SC, "CreateSession",
                   GLib.Variant("(a{sv})", ({},)), "(o)").unpack()[0]
    stream = call(SC, session, SC + ".Session", "RecordMonitor",
                  GLib.Variant("(sa{sv})", ("", {"cursor-mode": GLib.Variant("u", 0)})), "(o)").unpack()[0]
    added = {}
    subscription = bus.signal_subscribe(
        SC, SC + ".Stream", "PipeWireStreamAdded", stream, None, Gio.DBusSignalFlags.NONE,
        lambda *signal: added.setdefault("node", signal[5].unpack()[0]))
    call(SC, session, SC + ".Session", "Start")
    node = spin(5, lambda: added.get("node"))
    bus.signal_unsubscribe(subscription)
    state["session"] = session
    return f"node {node}"


def stop():
    session, state["session"] = state["session"], None
    if session:
        call(SC, session, SC + ".Session", "Stop")
    return "ok"


def command(line):
    name, _, argument = line.partition(" ")
    if name == "show":
        state["picture"] = GdkPixbuf.Pixbuf.new_from_file(argument)
        area.queue_draw()
        spin(0.2)
        return "ok"
    if name == "animate":
        state["animate"] = argument == "1"
        area.queue_draw()
        return "ok"
    if name == "start":
        return start()
    if name == "stop":
        return stop()
    return "error unknown command"


def on_input(channel, _condition):
    line = channel.readline()
    if not line or line.strip() == "quit":
        Gtk.main_quit()
        return False
    try:
        reply = command(line.rstrip("\n"))
    except Exception as error:  # reported to the harness, which fails on it
        reply = f"error {type(error).__name__}: {error}"
    print(reply, flush=True)
    return True


press_escape()
spin(1.0)
window = Gtk.Window(title="synthetic-screen")
area = Gtk.DrawingArea()
area.connect("draw", draw)
window.add(area)
window.fullscreen()
window.show_all()
spin(1.5)
GLib.timeout_add(33, tick)
GLib.io_add_watch(sys.stdin, GLib.PRIORITY_DEFAULT, GLib.IOCondition.IN | GLib.IOCondition.HUP, on_input)
print("ready", flush=True)
Gtk.main()
stop()
