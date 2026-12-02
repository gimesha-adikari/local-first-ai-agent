#!/usr/bin/env bash
# Run the voice screen measurement on real models with no network and no
# microphone. Model files are only read: they are bind-mounted read-only into a
# temporary profile, inside a mount namespace that ends with the run.
#
# Usage: run.sh <test binary> <evidence directory>
#   <evidence directory> holds asks.json and screens/ (see the 06-C2b README).
# Required environment:
#   AGENT_MEASURE_VISION_PROFILE  directory with profile.sqlite and
#                                 profile.sqlite.models holding the screen model
#   AGENT_MEASURE_WHISPER         the Whisper Base model file
#   AGENT_MEASURE_CHAT_MODEL      a local chat model (GGUF)
#   AGENT_MEASURE_KOKORO          directory with the Kokoro model files
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)

if [[ "${1:-}" != --inside ]]; then
    binary=$(realpath -- "$1") evidence=$(realpath -- "$2")
    : "${AGENT_MEASURE_VISION_PROFILE:?}" "${AGENT_MEASURE_WHISPER:?}" "${AGENT_MEASURE_CHAT_MODEL:?}" "${AGENT_MEASURE_KOKORO:?}"
    profile=$(mktemp -d /tmp/agent-06e-profile.XXXXXX)
    # The mounts exist only inside the namespace below, which has ended here.
    trap 'rm -rf -- "$profile"' EXIT
    mkdir -m 700 "$profile/profile.sqlite.models" "$profile/questions" "$profile/questions/chat"
    install -m 600 "$AGENT_MEASURE_VISION_PROFILE/profile.sqlite" "$profile/profile.sqlite"
    python3 -I "$here/speak.py" "$evidence/asks.json" "$profile/questions" >/dev/null
    printf '[{"question": "What is the capital of France?"}]\n' >"$profile/chat.json"
    python3 -I "$here/speak.py" "$profile/chat.json" "$profile/questions/chat" >/dev/null
    unshare --user --map-root-user --net --mount "$here/run.sh" --inside "$binary" "$evidence" "$profile"
    exit
fi

binary=$2 evidence=$3 profile=$4
models=$profile/profile.sqlite.models
read_only() {
    : >"$2"
    mount --bind "$1" "$2"
    mount -o remount,bind,ro "$2"
}
for file in "$AGENT_MEASURE_VISION_PROFILE"/profile.sqlite.models/*; do
    read_only "$file" "$models/$(basename -- "$file")"
done
read_only "$AGENT_MEASURE_WHISPER" "$models/ggml-base.bin"
export AGENT_MEASURE_PROFILE="$profile"
export AGENT_MEASURE_QUESTIONS="$profile/questions"
export AGENT_MEASURE_CONTROLLER="$here/../stage-06-c2b-measure/controller.py"
export AGENT_MEASURE_SCREENS="$evidence/screens"
export AGENT_MEASURE_ASKS="$evidence/asks.json"
exec "$here/session.sh" timeout 900 "$binary" --ignored --exact \
    live_voice::measure::measure_voice_screen_turns --nocapture --test-threads=1
