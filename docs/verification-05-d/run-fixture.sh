#!/usr/bin/env bash
# Run the packaged desktop with supplied local assets and network isolation.
set -euo pipefail
export AGENT_TRANSLATION_BINARY=$(realpath "${1:?Pass the packaged desktop test binary}")
export AGENT_TRANSLATION_WHISPER=$(realpath "${2:?Pass the verified Whisper Base model}")
export AGENT_TRANSLATION_LFM=$(realpath "${3:?Pass the verified LFM2.5 GGUF}")
export AGENT_TRANSLATION_QWEN=$(realpath "${4:?Pass the verified Qwen3.5 GGUF}")
export AGENT_TRANSLATION_KOKORO=$(realpath "${5:?Pass the verified Kokoro archive}")
export AGENT_TRANSLATION_SAMPLES=$(realpath "${6:?Pass the synthetic samples directory}")
fixture=$(dirname "$(realpath "$0")")
profile=$(mktemp -d /tmp/agent-translation-fixture.XXXXXXXX)
mkdir -m 700 "$profile"/{home,data,config,cache,state,runtime}
printf 'Fixture profile %s\n' "$profile"
python3 "$fixture/../verification-05-c/monitor.py" "$profile" >"$profile/resources.tsv" &
sampler=$!
cleanup() {
    kill "$sampler" 2>/dev/null || true
    find "$profile/data" -type f \
        \( -name 'whisper-base-multilingual.partial.bin' -o -name 'ggml-base.bin' \
           -o -name 'kokoro-v1.1-zh-int8.partial.tar.bz2' -o -name 'kokoro-int8-multi-lang-v1_1.tar.bz2' \) \
        -delete
}
trap cleanup EXIT
env -u DISPLAY -u WAYLAND_DISPLAY -u DBUS_SESSION_BUS_ADDRESS -u PIPEWIRE_REMOTE -u PIPEWIRE_RUNTIME_DIR     HOME="$profile/home" XDG_DATA_HOME="$profile/data" XDG_CONFIG_HOME="$profile/config"     XDG_CACHE_HOME="$profile/cache" XDG_STATE_HOME="$profile/state" XDG_RUNTIME_DIR="$profile/runtime"     AGENT_ACCEPTANCE_PROFILE="$profile"     PIPEWIRE_RUNTIME_DIR="$profile/runtime" GDK_BACKEND=x11 XDG_SESSION_TYPE=x11 WEBKIT_DISABLE_COMPOSITING_MODE=1     timeout 260s unshare -r -n bash -c '
        set -euo pipefail
        ip link set lo up
        exec dbus-run-session -- xvfb-run -a -s "-screen 0 1280x860x24" bash "$@"
    ' bash "$fixture/../verification-05-a/virtual-session.sh" "$fixture/with-monitor.sh"         translation_acceptance::translated_audio_fixture >"$profile/run.log" 2>&1 || code=$?
tail -35 "$profile/run.log"
if [[ -f "$profile/ipc-result.json" ]]; then
    jq . "$profile/ipc-result.json"
fi
if find "$profile" -type f     \( -iname '*.wav' -o -iname '*.pcm' -o -iname '*.mp3' -o -iname '*.flac' -o -iname '*.ogg' \)     -print -quit | rg -q .; then
    printf 'Unexpected audio file in the disposable profile.\n' >&2
    exit 1
fi
exit "${code:-0}"
