#!/usr/bin/env bash
# Run the packaged desktop against a private PipeWire graph and compositor.
set -euo pipefail

binary=$(realpath "${1:?Pass the packaged desktop test binary}")
model=$(realpath "${2:?Pass the verified Whisper Base file}")
chat=$(realpath "${3:?Pass a local Chat GGUF}")
samples=$(realpath "${4:?Pass the synthetic samples directory}")
mode=${5:-lifecycle}
case "$mode" in lifecycle|overload|x11-focus|wayland-focus) ;; *) exit 2 ;; esac
fixture=$(dirname "$(realpath "$0")")
profile=$(mktemp -d /tmp/agent-caption-fixture.XXXXXXXX)
mkdir -m 700 "$profile"/{home,data,config,cache,state,runtime}
printf 'Fixture profile %s\n' "$profile"

python3 "$fixture/monitor.py" "$profile" >"$profile/resources.tsv" &
monitor=$!
trap 'kill "$monitor" 2>/dev/null || true' EXIT
display=(xvfb-run -a -s '-screen 0 1280x860x24')
namespace=(-r)
backend=x11
if [[ $mode == wayland-focus ]]; then
    display=(xvfb-run -a -s '-screen 0 1440x960x24')
    namespace=(--map-current-user)
    backend=wayland
fi
env -u DISPLAY -u WAYLAND_DISPLAY -u DBUS_SESSION_BUS_ADDRESS -u PIPEWIRE_REMOTE -u PIPEWIRE_RUNTIME_DIR \
    HOME="$profile/home" XDG_DATA_HOME="$profile/data" XDG_CONFIG_HOME="$profile/config" \
    XDG_CACHE_HOME="$profile/cache" XDG_STATE_HOME="$profile/state" XDG_RUNTIME_DIR="$profile/runtime" \
    AGENT_ACCEPTANCE_PROFILE="$profile" AGENT_CAPTION_FIXTURE_MODEL="$model" AGENT_CAPTION_FIXTURE_CHAT="$chat" \
    AGENT_CAPTION_FIXTURE_SAMPLES="$samples" AGENT_CAPTION_FIXTURE_MODE="$mode" AGENT_CAPTION_FIXTURE_METRICS=1 \
    AGENT_CAPTION_FIXTURE_DIR="$fixture" PIPEWIRE_RUNTIME_DIR="$profile/runtime" \
    GDK_BACKEND="$backend" XDG_SESSION_TYPE="$backend" WEBKIT_DISABLE_COMPOSITING_MODE=1 \
    timeout 200s unshare "${namespace[@]}" -n bash -c '
        set -euo pipefail
        if [[ $GDK_BACKEND == x11 ]]; then ip link set lo up; fi
        exec dbus-run-session -- "$@"
    ' bash "${display[@]}" bash "$fixture/../verification-05-a/virtual-session.sh" "$binary" captions_desktop_fixture >"$profile/run.log" 2>&1 || code=$?
tail -40 "$profile/run.log"
if [[ -f "$profile/ipc-result.json" ]]; then
    jq . "$profile/ipc-result.json"
fi
if find "$profile" -type f \
        \( -iname '*.wav' -o -iname '*.pcm' -o -iname '*.mp3' -o -iname '*.flac' -o -iname '*.ogg' \) \
        -print -quit | rg -q .; then
    printf 'Unexpected audio file in the disposable app profile.\n' >&2
    exit 1
fi
exit "${code:-0}"
