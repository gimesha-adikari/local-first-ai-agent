#!/usr/bin/env bash
# Generate development audio without using a microphone.
set -euo pipefail
mkdir -p "$1"
espeak-ng -v en-us -s 140 -w "$1/en.wav" "Please close the window and bring me a glass of water."
espeak-ng -v es -s 150 -w "$1/es.wav" "Hola, buenos días. ¿Cómo estás? Muchas gracias. Hasta mañana."
espeak-ng -v fr-fr -s 150 -w "$1/fr.wav" "Bonjour, comment allez-vous? Merci beaucoup et à bientôt."
ffmpeg -y -hide_banner -loglevel error \
    -f lavfi -i 'anoisesrc=color=white:amplitude=0.20:duration=2.5:seed=6432' \
    -ar 48000 -ac 1 "$1/noise.wav"
