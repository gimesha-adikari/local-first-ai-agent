#!/usr/bin/env bash
# Reuse synthetic speech and keep the continuous clip finite for model switching.
set -euo pipefail
fixture=$(dirname "$(realpath "$0")")
directory=${1:?Pass a disposable samples directory}
"$fixture/../verification-05-c/make-samples.sh" "$directory"
ffmpeg -y -hide_banner -loglevel error -i "$directory/continuous.wav" -t 48 "$directory/translation-burst.wav"
