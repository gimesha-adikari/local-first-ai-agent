#!/usr/bin/env bash
set -euo pipefail

ulimit -c 0
profile=$AGENT_ACCEPTANCE_PROFILE
children=()
cleanup() {
    if (( ${#children[@]} )); then
        kill "${children[@]}" 2>/dev/null || true
        wait "${children[@]}" 2>/dev/null || true
    fi
}
trap cleanup EXIT
printf %s fixture-keyring | gnome-keyring-daemon --unlock --components=secrets
if [[ ${AGENT_CAPTION_FIXTURE_MODE:-} == wayland-focus ]]; then
    export WLR_BACKENDS=x11 WLR_RENDERER=pixman WLR_LIBINPUT_NO_DEVICES=1
    cat >"$profile/sway.conf" <<'CONFIG'
xwayland disable
output * resolution 1280x860
focus_follows_mouse no
focus_on_window_activation focus
for_window [title="^Live captions$"] floating enable, move position 80 100, focus
for_window [title="^Caption focus peer$"] floating enable, move position 750 100
CONFIG
    sway -c "$profile/sway.conf" >"$profile/sway.log" 2>&1 &
    children+=("$!")
    for _ in {1..100}; do
        sockets=("$XDG_RUNTIME_DIR"/sway-ipc.*.sock)
        [[ -S "$XDG_RUNTIME_DIR/wayland-1" && -S "${sockets[0]}" ]] && break
        sleep 0.03
    done
    export WAYLAND_DISPLAY=wayland-1 SWAYSOCK="${sockets[0]}"
    unset DISPLAY
    wayland-info >"$profile/wayland-info.log"
else
    wm_args=(--replace)
    if [[ ${AGENT_CAPTION_FIXTURE_MODE:-} == x11-focus ]]; then wm_args+=(--compositor=on); fi
    xfwm4 "${wm_args[@]}" >"$profile/xfwm.log" 2>&1 &
    children+=("$!")
fi
case ${AGENT_CAPTION_FIXTURE_MODE:-} in
    x11-focus|wayland-focus)
        /usr/bin/python3 "$AGENT_CAPTION_FIXTURE_DIR/window_peer.py" serve >"$profile/peer.log" 2>&1 &
        children+=("$!")
        ;;
esac
pipewire >"$profile/pipewire.log" 2>&1 &
children+=("$!")
for _ in {1..100}; do
    [[ -S "$XDG_RUNTIME_DIR/pipewire-0" ]] && break
    sleep 0.03
done
mkdir -p "$XDG_CONFIG_HOME/wireplumber/wireplumber.conf.d"
cat > "$XDG_CONFIG_HOME/wireplumber/wireplumber.conf.d/90-virtual-only.conf" <<'CONFIG'
wireplumber.profiles = {
  main = {
    hardware.audio = disabled
    hardware.bluetooth = disabled
    hardware.video-capture = disabled
  }
}
CONFIG
wireplumber >"$profile/wireplumber.log" 2>&1 &
children+=("$!")

loopback() {
    pw-loopback -n "agent-fixture-$1" -c 1 -m MONO -l 20 \
        -i "media.class=Audio/Sink node.name=fixture-sink-$1 node.description=FixtureSink$1 audio.position=[MONO]" \
        -o "media.class=Audio/Source node.name=fixture-mic-$1 node.description=FixtureMic$1 audio.position=[MONO]" \
        >"$profile/loopback-$1.log" 2>&1 &
    children+=("$!")
    last_child=$!
}
loopback A
export AGENT_VOICE_FIXTURE_MIC_PID=$last_child
loopback B
for _ in {1..100}; do
    if pw-dump 2>/dev/null | jq -e 'any(.[]; .info.props."node.name" == "fixture-mic-B")' >/dev/null; then
        break
    fi
    sleep 0.05
done
pw-dump | jq -e '
  [ .[] | .info.props | select(."media.class" == "Audio/Source") | ."node.name" ] | sort
  | . == ["fixture-mic-A", "fixture-mic-B"]
' >/dev/null
"$1" --ignored --exact "desktop_acceptance::$2" --nocapture
