#!/usr/bin/env bash
# Builds the engine with profile-guided optimisation (PGO): an instrumented build searches a fixed
# corpus, and a second build uses the counters it wrote to lay out branches, inlining and code.
# The search tree is the one of a plain build; only the time per node changes.
#
# The profile is made anew by every call and belongs to the source it was made from; nothing of it
# is committed. Everything lives under target/pgo (SUPRAH_PGO_DIR overrides the directory).
#
# A PGO build is a deployment build. Every engine of one match or throughput run must be built the
# same way (skills/matchplay_measurement_procedure.md, section 5), so variants of a measurement
# stay plain builds unless the build itself is what is measured.
#
# The flags are those of scripts/build_flags.sh: x86-64-v3 on x86-64, SUPRAH_TARGET_CPU overrides
# (`native` for a binary that only has to run on this host).
#
# Needs llvm-profdata of the Rust toolchain in use: `rustup component add llvm-tools`. The one of
# a system LLVM usually reads another profile format version.
#
# Usage: scripts/build_pgo.sh [--out <file>] [--features <list>] [--depth <n>] [--threads "<n> ..."]
#   --out       copy the optimised binary to this file
#   --features  Cargo features of both builds
#   --depth     search depth of the training run (default 18)
#   --threads   thread counts of the training run (default "1 2")

set -u

usage() {
    sed -n 's/^# \(Usage: .*\)$/\1/p' "$0" >&2
}

OUT=""
FEATURES=""
DEPTH=18
THREADS="1 2"
while [ $# -gt 0 ]; do
    case "$1" in
        --out|--features|--depth|--threads)
            if [ $# -lt 2 ]; then
                usage
                exit 2
            fi
            case "$1" in
                --out) OUT="$2" ;;
                --features) FEATURES="$2" ;;
                --depth) DEPTH="$2" ;;
                --threads) THREADS="$2" ;;
            esac
            shift 2
            ;;
        *)
            usage
            exit 2
            ;;
    esac
done

# --out is relative to where the script was called from, everything else to the repository root.
case "$OUT" in
    ""|/*) ;;
    *) OUT="$PWD/$OUT" ;;
esac
cd "$(dirname "$0")/.." || exit 1

# rustc and the profiling runtime resolve relative paths against their own working directories.
PGO_DIR="${SUPRAH_PGO_DIR:-target/pgo}"
case "$PGO_DIR" in
    /*) ;;
    *) PGO_DIR="$PWD/$PGO_DIR" ;;
esac
PROFILES="$PGO_DIR/profiles"
MERGED="$PGO_DIR/merged.profdata"
INSTRUMENTED="$PGO_DIR/instrumented"
OPTIMISED="$PGO_DIR/optimised"

HOST="$(rustc -vV | sed -n 's/^host: //p')"
PROFDATA="$(rustc --print sysroot)/lib/rustlib/$HOST/bin/llvm-profdata"
if [ ! -x "$PROFDATA" ]; then
    echo "Error: llvm-profdata of this Rust toolchain is missing. Install it with: rustup component add llvm-tools" >&2
    exit 1
fi

source scripts/build_flags.sh
suprah_apply_build_flags || exit 1
BASE_FLAGS="$RUSTFLAGS"

FEATURE_ARGS=()
if [ -n "$FEATURES" ]; then
    FEATURE_ARGS=(--features "$FEATURES")
fi

# RUSTFLAGS with one profile flag appended, or the profile flag alone when there are no others.
flags_with() {
    echo "${BASE_FLAGS:+$BASE_FLAGS }$1"
}

rm -rf "$PROFILES"
mkdir -p "$PROFILES"

echo "PGO 1/4: instrumented build"
RUSTFLAGS="$(flags_with "-Cprofile-generate=$PROFILES")" \
    cargo build --release --bin suprah --target-dir "$INSTRUMENTED" "${FEATURE_ARGS[@]}" || exit 1

echo "PGO 2/4: training run (depth $DEPTH, threads $THREADS)"
# shellcheck disable=SC2086  # the thread counts are separate arguments
python3 scripts/pgo_train.py "$INSTRUMENTED/release/suprah" --depth "$DEPTH" --threads $THREADS || exit 1
if ! ls "$PROFILES"/*.profraw > /dev/null 2>&1; then
    echo "Error: the training run left no profile in $PROFILES." >&2
    exit 1
fi

echo "PGO 3/4: merging the profile"
"$PROFDATA" merge -o "$MERGED" "$PROFILES" || exit 1

echo "PGO 4/4: optimised build"
RUSTFLAGS="$(flags_with "-Cprofile-use=$MERGED")" \
    cargo build --release --bin suprah --target-dir "$OPTIMISED" "${FEATURE_ARGS[@]}" || exit 1

RESULT="$OPTIMISED/release/suprah"
if [ -n "$OUT" ]; then
    mkdir -p "$(dirname "$OUT")"
    cp "$RESULT" "$OUT" && chmod +x "$OUT" || exit 1
    RESULT="$OUT"
fi
echo "PGO build: $RESULT"
