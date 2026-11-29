#!/usr/bin/env bash
set -euo pipefail

ulimit -c 0
profile=$AGENT_ACCEPTANCE_PROFILE
fixture=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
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
pw-loopback -n agent-playback-fixture -c 1 -m MONO -l 20 \
    -i "media.class=Audio/Sink node.name=fixture-playback-sink node.description=FixtureSink audio.position=[MONO]" \
    -o "media.class=Audio/Source node.name=fixture-playback-monitor node.description=FixtureMonitor audio.position=[MONO]" \
    >"$profile/loopback.log" 2>&1 &
export AGENT_KOKORO_FIXTURE_SINK_PID=$!
children+=("$AGENT_KOKORO_FIXTURE_SINK_PID")
for _ in {1..100}; do
    if pw-dump 2>/dev/null | jq -e 'any(.[]; .info.props."node.name" == "fixture-playback-monitor")' >/dev/null; then break; fi
    sleep 0.05
done
pw-dump | jq -e '
  [.[] | .info.props | select(."media.class" == "Audio/Source" or ."media.class" == "Audio/Sink") | ."node.name"] | sort
  | . == ["fixture-playback-monitor", "fixture-playback-sink"]
' >/dev/null

mkfifo "$profile/monitor"
pw-cat -r --raw --target fixture-playback-monitor --format s16 --rate 24000 --channels 1 --latency 20ms - \
    >"$profile/monitor" 2>"$profile/monitor.log" &
children+=("$!")
python3 -u "$fixture/monitor.py" record <"$profile/monitor" >"$profile/monitor.tsv" &
children+=("$!")
"$1" --ignored --exact desktop_acceptance::speech_output_desktop_fixture --nocapture
