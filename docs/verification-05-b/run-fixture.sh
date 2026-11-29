#!/usr/bin/env bash
# Test the packaged WebView and native audio in a private desktop session.
set -euo pipefail

binary=$(realpath "${1:?Pass the packaged desktop test binary}")
archive=$(realpath "${2:?Pass the verified Kokoro archive}")
fixture=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
profile=$(mktemp -d /tmp/agent-kokoro-fixture.XXXXXXXX)
mkdir -m 700 "$profile"/{home,data,config,cache,state,runtime}
printf 'Fixture profile %s\n' "$profile"

env -u DISPLAY -u WAYLAND_DISPLAY -u DBUS_SESSION_BUS_ADDRESS -u PIPEWIRE_REMOTE \
    HOME="$profile/home" XDG_DATA_HOME="$profile/data" XDG_CONFIG_HOME="$profile/config" \
    XDG_CACHE_HOME="$profile/cache" XDG_STATE_HOME="$profile/state" XDG_RUNTIME_DIR="$profile/runtime" \
    AGENT_ACCEPTANCE_PROFILE="$profile" AGENT_KOKORO_FIXTURE_ARCHIVE="$archive" \
    PIPEWIRE_RUNTIME_DIR="$profile/runtime" GDK_BACKEND=x11 WEBKIT_DISABLE_COMPOSITING_MODE=1 \
    timeout 200s unshare -r -n bash -c '
        set -euo pipefail
        ip link set lo up
        exec dbus-run-session -- xvfb-run -a -s "-screen 0 1280x860x24" bash "$@"
    ' bash "$fixture/virtual-session.sh" "$binary" >"$profile/run.log" 2>&1 || code=$?
tail -45 "$profile/run.log"
if [[ -f "$profile/ipc-result.json" ]]; then
    jq . "$profile/ipc-result.json"
fi
if find "$profile/data" "$profile/config" "$profile/cache" "$profile/state" -type f \
    \( -iname '*.wav' -o -iname '*.pcm' -o -iname '*.mp3' -o -iname '*.flac' -o -iname '*.ogg' \) \
    -print -quit | grep -q .; then
    printf 'Unexpected audio file in the disposable app profile.\n' >&2
    exit 1
fi
if [[ ${code:-0} -eq 0 ]]; then
    python3 "$fixture/monitor.py" verify "$profile"
fi
exit "${code:-0}"
