#!/usr/bin/env bash
# Offline checks of how the build resolves the pinned Kokoro runtime archive.
# A stub `curl` records its use and fails, so nothing is downloaded. Without a
# real archive this cannot show a successful build; it shows that the build is
# wired into the committed Tauri config, that an empty cache attempts the pinned
# https download, and that a named, cached or wrong archive is never replaced
# by a download.
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
script="$root/scripts/build-kokoro-worker.sh"
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }

config="$root/apps/desktop/src-tauri/tauri.conf.json"
build=$(sed -n 's/.*"beforeBuildCommand": *"\(.*\)".*/\1/p' "$config")
[[ $build == *"build-kokoro-worker.sh release && npm run build" ]] ||
    fail "beforeBuildCommand does not run the pinned runtime step before the frontend build: $build"
dev=$(sed -n 's/.*"beforeDevCommand": *"\(.*\)".*/\1/p' "$config")
[[ $dev == *"build-kokoro-worker.sh debug && npm run dev" ]] ||
    fail "beforeDevCommand does not run the runtime step: $dev"

mkdir "$work/bin"
cat >"$work/bin/curl" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"$CURL_LOG"
exit 22
STUB
chmod +x "$work/bin/curl"
export PATH="$work/bin:$PATH" CURL_LOG="$work/curl.log"

run() { # name, then env assignments and arguments for the script
    local name=$1
    shift
    : >"$CURL_LOG"
    rm -rf -- "$work/target"
    set +e
    env CARGO_TARGET_DIR="$work/target" "$@" >"$work/$name.out" 2>&1
    status=$?
    set -e
}

# 1. Empty cache, nothing named: the pinned https download is attempted once.
run empty "$script" release
[[ $status -ne 0 ]] || fail "empty cache: expected failure with the stub curl"
grep -q -- "--proto =https" "$CURL_LOG" || fail "empty cache: no https-only download"
grep -q "releases/download/v2.0.3/sherpa-onnx-v2.0.3-linux-x64-shared.tar.bz2" "$CURL_LOG" ||
    fail "empty cache: wrong download URL"
grep -q -- "--max-filesize 29936514" "$CURL_LOG" || fail "empty cache: download not bounded"

# 2. A named archive that does not exist: no download.
run missing AGENT_KOKORO_ARCHIVE="$work/absent.tar.bz2" "$script" release
[[ $status -ne 0 ]] || fail "missing named archive: expected failure"
grep -q "archive not found" "$work/missing.out" || fail "missing named archive: no clear message"
[[ ! -s $CURL_LOG ]] || fail "missing named archive: curl was used"

# 3. A named archive with the wrong content: refused, no download.
printf 'not the runtime' >"$work/wrong.tar.bz2"
run wrong AGENT_KOKORO_ARCHIVE="$work/wrong.tar.bz2" "$script" release
[[ $status -ne 0 ]] || fail "wrong named archive: expected failure"
grep -q "refusing to use it" "$work/wrong.out" || fail "wrong named archive: no clear message"
[[ ! -s $CURL_LOG ]] || fail "wrong named archive: curl was used"

# 4. The same through the second argument.
run argument "$script" release "$work/wrong.tar.bz2"
[[ $status -ne 0 ]] || fail "wrong argument archive: expected failure"
[[ ! -s $CURL_LOG ]] || fail "wrong argument archive: curl was used"

# 5. A wrong archive already in the cache: refused, no download.
: >"$CURL_LOG"
rm -rf -- "$work/target"
mkdir -p "$work/target/kokoro-runtime"
cp "$work/wrong.tar.bz2" "$work/target/kokoro-runtime/sherpa-onnx-v2.0.3-linux-x64-shared.tar.bz2"
set +e
CARGO_TARGET_DIR="$work/target" "$script" release >"$work/cached.out" 2>&1
status=$?
set -e
[[ $status -ne 0 ]] || fail "wrong cached archive: expected failure"
grep -q "refusing to use it" "$work/cached.out" || fail "wrong cached archive: no clear message"
[[ ! -s $CURL_LOG ]] || fail "wrong cached archive: curl was used"
[[ ! -e $work/target/release/agent-kokoro-runtime ]] || fail "a refused archive staged files"

echo "kokoro archive handling: all checks passed"
