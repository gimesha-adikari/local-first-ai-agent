#!/usr/bin/env bash
# Disposable headless GNOME Shell (1920x1080, for Mutter ScreenCast) with a
# private PipeWire graph and D-Bus, no audio hardware and only virtual audio
# routes. Combines the 06-C2b screen session and the 06-B1b audio session.
# Run under `unshare --user --map-root-user --net` so nothing can reach the
# network. Usage: session.sh <command...>
set -eu
session=$(mktemp -d /tmp/agent-06e-session.XXXXXX)
children=()
cleanup() {
    if (( ${#children[@]} )); then
        kill "${children[@]}" 2>/dev/null || true
        wait "${children[@]}" 2>/dev/null || true
    fi
    rm -rf -- "$session"
}
trap cleanup EXIT
ulimit -c 0
export HOME="$session/home"
export XDG_DATA_HOME="$session/data" XDG_CONFIG_HOME="$session/config" XDG_STATE_HOME="$session/state" XDG_CACHE_HOME="$session/cache"
export XDG_RUNTIME_DIR="$session/runtime" PIPEWIRE_RUNTIME_DIR="$session/runtime"
mkdir -p "$HOME" "$XDG_DATA_HOME" "$XDG_STATE_HOME" "$XDG_CACHE_HOME" "$XDG_RUNTIME_DIR" \
    "$XDG_CONFIG_HOME/wireplumber/wireplumber.conf.d" "$XDG_CONFIG_HOME/glib-2.0/settings"
chmod 700 "$XDG_RUNTIME_DIR"
unset DISPLAY WAYLAND_DISPLAY SWAYSOCK DBUS_SESSION_BUS_ADDRESS GNOME_KEYRING_CONTROL PULSE_SERVER
export XDG_CURRENT_DESKTOP=GNOME XDG_SESSION_TYPE=wayland XDG_SESSION_DESKTOP=gnome NO_AT_BRIDGE=1 GSETTINGS_BACKEND=keyfile
cat >"$XDG_CONFIG_HOME/wireplumber/wireplumber.conf.d/90-virtual.conf" <<'CONFIG'
wireplumber.profiles = {
  main = {
    hardware.audio = disabled
    hardware.bluetooth = disabled
    hardware.video-capture = disabled
  }
}
CONFIG
printf '[org/gnome/desktop/interface]\nenable-hot-corners=false\n' >"$XDG_CONFIG_HOME/glib-2.0/settings/keyfile"
cat >"$session/bus.conf" <<'CONF'
<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN" "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig><type>session</type><listen>unix:tmpdir=/tmp</listen><auth>EXTERNAL</auth>
<policy context="default"><allow send_destination="*"/><allow receive_sender="*"/><allow own="*"/></policy></busconfig>
CONF
mapfile -t bus < <(dbus-daemon --config-file="$session/bus.conf" --fork --print-address=1 --print-pid=1)
export DBUS_SESSION_BUS_ADDRESS="${bus[0]}"
children+=("${bus[1]}")
pipewire >"$session/pipewire.log" 2>&1 &
children+=("$!")
for _ in {1..120}; do
    [[ -S "$PIPEWIRE_RUNTIME_DIR/pipewire-0" ]] && break
    sleep 0.03
done
wireplumber >"$session/wireplumber.log" 2>&1 &
children+=("$!")
socket=wayland-measure
gnome-shell --headless --wayland --no-x11 --virtual-monitor 1920x1080 --wayland-display="$socket" >"$session/shell.log" 2>&1 &
children+=("$!")
for _ in {1..100}; do
    gdbus introspect --session --dest org.gnome.Mutter.ScreenCast --object-path /org/gnome/Mutter/ScreenCast >/dev/null 2>&1 && break
    sleep 0.2
done
test -S "$XDG_RUNTIME_DIR/$socket"
# A synthetic microphone fed through `live-voice-fixture-input`, and a default
# sink whose monitor is `live-voice-fixture-monitor`.
loopback() {
    pw-loopback -n "$1" -c 1 -m MONO -l 20 \
        -i "media.class=Audio/Sink node.name=$2 node.description=$3 audio.position=[MONO]" \
        -o "media.class=Audio/Source node.name=$4 node.description=$5 audio.position=[MONO]" >"$session/$1.log" 2>&1 &
    children+=("$!")
}
loopback live-voice-fixture-mic-loop live-voice-fixture-input LiveVoiceFixtureInput live-voice-fixture-mic LiveVoiceFixtureMic
loopback live-voice-fixture-out-loop live-voice-fixture-playback LiveVoiceFixturePlayback live-voice-fixture-monitor LiveVoiceFixtureMonitor
output=
for _ in {1..100}; do
    output=$(pw-dump 2>/dev/null | jq -r '.[] | select(.info.props."node.name" == "live-voice-fixture-playback") | .id') || true
    if [[ -n "$output" ]] && wpctl set-default "$output" >/dev/null 2>&1; then break; fi
    sleep 0.05
done
test -n "$output"
wpctl set-default "$output"
# Nothing but the four virtual routes may exist.
pw-dump | jq -e '
    [.[] | .info.props | select(."media.class" == "Audio/Source" or ."media.class" == "Audio/Sink") | ."node.name"] | sort
    | . == ["live-voice-fixture-input","live-voice-fixture-mic","live-voice-fixture-monitor","live-voice-fixture-playback"]
' >/dev/null
export WAYLAND_DISPLAY="$socket" GDK_BACKEND=wayland
"$@"
