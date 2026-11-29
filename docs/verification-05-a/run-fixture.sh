#!/usr/bin/env bash
# Development-only virtual audio and encrypted desktop profile.
set -euo pipefail

binary=$(realpath "$1")
model=$(realpath "$2")
samples=$(realpath "$3")
test_name=${4:-voice_desktop_fixture}
profile=$(mktemp -d /tmp/agent-voice-fixture.XXXXXX)
mkdir -m 700 "$profile"/{home,data,config,cache,state,runtime}
printf 'Fixture profile %s\n' "$profile"

env -u DISPLAY -u WAYLAND_DISPLAY -u DBUS_SESSION_BUS_ADDRESS -u PIPEWIRE_REMOTE -u PIPEWIRE_RUNTIME_DIR \
    HOME="$profile/home" XDG_DATA_HOME="$profile/data" XDG_CONFIG_HOME="$profile/config" \
    XDG_CACHE_HOME="$profile/cache" XDG_STATE_HOME="$profile/state" XDG_RUNTIME_DIR="$profile/runtime" \
    AGENT_ACCEPTANCE_PROFILE="$profile" AGENT_VOICE_FIXTURE_MODEL="$model" AGENT_VOICE_FIXTURE_SAMPLES="$samples" \
    PIPEWIRE_RUNTIME_DIR="$profile/runtime" GDK_BACKEND=x11 WEBKIT_DISABLE_COMPOSITING_MODE=1 \
    timeout 135s unshare -r -n bash -c '
        set -euo pipefail
        ip link set lo up
        exec dbus-run-session -- xvfb-run -a -s "-screen 0 1280x860x24" bash "$@"
    ' bash "$(dirname "$(realpath "$0")")/virtual-session.sh" "$binary" "$test_name" >"$profile/run.log" 2>&1 || code=$?
tail -30 "$profile/run.log"
if [[ -f "$profile/ipc-result.json" ]]; then
    cat "$profile/ipc-result.json"
    printf '\n'
fi
if find "$profile/data" "$profile/config" "$profile/cache" -type f \
        \( -iname '*.wav' -o -iname '*.pcm' -o -iname '*.flac' -o -iname '*.ogg' \) -print -quit | rg -q .; then
    printf 'Unexpected audio file under the disposable profile.\n' >&2
    exit 1
fi
exit "${code:-0}"
