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
xfwm4 --replace >"$profile/xfwm.log" 2>&1 &
children+=("$!")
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
