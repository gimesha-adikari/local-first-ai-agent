#!/usr/bin/env bash
# Build the application-owned worker and stage its two pinned runtime libraries.
# Downloads here are developer build dependencies. Model setup is in the app.
set -euo pipefail

profile=${1:?Specify debug or release}
case "$profile" in debug|release) ;; *) exit 2 ;; esac
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
[[ $(uname -s) == Linux && $(uname -m) == x86_64 ]] || exit 0
target=${CARGO_TARGET_DIR:-"$root/target"}
major=sherpa-onnx-v2.0.3-linux-x64-shared
digest=615b1bf0140bf09051c15fde6579e48543696352ebd477217d2e69b49d9aec13
cache="$target/kokoro-runtime"
archive=${2:-"$cache/$major.tar.bz2"}
mkdir -p "$target/$profile" "$cache"
scratch=$(mktemp -d "$cache/stage.XXXXXXXX")
trap 'rm -rf -- "$scratch"' EXIT

verify() {
    [[ $(wc -c < "$1") == 29936514 ]] &&
        printf '%s  %s\n' "$digest" "$1" | sha256sum --check --status
}
if [[ ! -f "$archive" && $# -eq 1 ]]; then
    curl --fail --location --proto '=https' --proto-redir '=https' --retry 2 \
        --connect-timeout 15 --max-time 300 --max-filesize 29936514 \
        "https://github.com/k2-fsa/sherpa-onnx/releases/download/v2.0.3/$major.tar.bz2" \
        --output "$scratch/runtime.tar.bz2"
    verify "$scratch/runtime.tar.bz2"
    mv -- "$scratch/runtime.tar.bz2" "$archive"
fi
verify "$archive"
tar -xjf "$archive" -C "$scratch" \
    "$major/include/sherpa-onnx/c-api/c-api.h" \
    "$major/lib/libsherpa-onnx-c-api.so" "$major/lib/libonnxruntime.so"
library="$scratch/$major/lib"
"${CC:-cc}" -std=c11 -O2 -Wall -Wextra -Werror \
    -I"$scratch/$major/include" "$root/crates/speech-worker/native/kokoro.c" \
    -L"$library" -Wl,-rpath,'$ORIGIN' -Wl,-z,relro,-z,now \
    -lsherpa-onnx-c-api -lm -o "$library/agent-kokoro-worker"
[[ $("$library/agent-kokoro-worker" --version) == 2.0.3 ]]

out="$target/$profile/agent-kokoro-runtime"
mkdir -p "$out"
for file in libonnxruntime.so libsherpa-onnx-c-api.so agent-kokoro-worker; do
    mv -f -- "$library/$file" "$out/$file"
done
