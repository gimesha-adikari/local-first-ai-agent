#!/usr/bin/env bash
# The Stage 05-C runner has already created the isolated PipeWire graph.
set -euo pipefail
fixture=$(dirname "$(realpath "$0")")
sink=$(pw-dump | jq -er '.[] | select(.info.props."node.name" == "fixture-sink-A") | .id')
wpctl set-default "$sink"
profile=$AGENT_ACCEPTANCE_PROFILE
mkfifo "$profile/monitor"
pw-cat -r --raw --target fixture-mic-A --format s16 --rate 24000 --channels 1 --latency 20ms -     >"$profile/monitor" 2>"$profile/monitor.log" &
pipewire_monitor=$!
python3 -u "$fixture/../verification-05-b/monitor.py" record <"$profile/monitor" >"$profile/monitor.tsv" &
analyzer=$!
trap 'kill "$pipewire_monitor" "$analyzer" 2>/dev/null || true; wait' EXIT
"$AGENT_TRANSLATION_BINARY" "$@"
