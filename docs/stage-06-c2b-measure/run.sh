#!/bin/sh
# Run one measurement inside the disposable screen session, with no network.
# Usage: run.sh <test binary> <evidence directory> <model profile directory> <part>
# <part> is ready, revocation, idle, asks, cancel or memory. The evidence directory
# holds asks.json and screens/. For `memory`, AGENT_MEASURE_CHAT_MODEL names a
# local chat model.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
binary=$1 evidence=$2 profile=$3 part=$4
export AGENT_MEASURE_PROFILE="$profile"
export AGENT_MEASURE_CONTROLLER="$here/controller.py"
export AGENT_MEASURE_SCREENS="$evidence/screens"
export AGENT_MEASURE_ASKS="$evidence/asks.json"
exec unshare --user --map-root-user --net "$here/session.sh" \
    "$binary" --ignored --exact "capture::measure::measure_$part" --nocapture --test-threads=1
