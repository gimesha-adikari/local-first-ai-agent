#!/usr/bin/env bash
# Synthesize original fixture text without access to a microphone.
set -euo pipefail
directory=$(dirname "$(realpath "$0")")
"$directory/../verification-05-a/make-samples.sh" "$1"
espeak-ng -v es -s 130 -w "$1/es.wav" "Hola, buenos días. ¿Cómo estás? Muchas gracias. Hasta mañana."
{
    for _ in {1..14}; do
        printf '%s\n'             'The field team reached the orchard in the morning. They measured the water level before opening the gate.'             'Across the river, the station recorded a stronger wind from the north. The afternoon train remained on schedule.'             'The workshop keeps a small telescope beside the window. Its mirror was cleaned with a soft cloth.'
    done
} | espeak-ng -v en-us -s 162 -w "$1/continuous.wav" --stdin
