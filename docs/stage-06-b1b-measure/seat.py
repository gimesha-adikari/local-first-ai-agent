"""Hold one Mutter RemoteDesktop session so the headless seat has a keyboard,
without which no window can take focus. Runs until killed."""
import sys, time
from gi.repository import Gio, GLib
RD = "org.gnome.Mutter.RemoteDesktop"
bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
def call(path, iface, method, args=None):
    return bus.call_sync(RD, path, iface, method, args, None, Gio.DBusCallFlags.NONE, 5000, None)
session = call("/org/gnome/Mutter/RemoteDesktop", RD, "CreateSession").unpack()[0]
call(session, RD + ".Session", "Start")
for state in (True, False):
    call(session, RD + ".Session", "NotifyKeyboardKeysym", GLib.Variant("(ub)", (0xffe1, state)))
    time.sleep(0.05)
print("seat ready", flush=True)
loop = GLib.MainLoop()
loop.run()
