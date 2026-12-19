#!/usr/bin/env bash
# Tests for scripts/build_pgo.sh with stubs for cargo, rustc, llvm-profdata and the training runs.
# Run with `bash scripts/test_build_pgo.sh`; exit status 0 when every case passes. Nothing is
# compiled: the stubs record how they were called and leave the files the real tools would.

SCRIPT="$(cd "$(dirname "$0")" && pwd)/build_pgo.sh"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

failures=0

expect() {
    local what="$1" expected="$2" actual="$3"
    if [ "$actual" = "$expected" ]; then
        echo "ok:   $what"
    else
        echo "FAIL: $what -> '$actual', expected '$expected'"
        failures=$((failures + 1))
    fi
}

expect_contains() {
    local what="$1" needle="$2" haystack="$3"
    case "$haystack" in
        *"$needle"*) echo "ok:   $what" ;;
        *) echo "FAIL: $what -> '$needle' not in '$haystack'"; failures=$((failures + 1)) ;;
    esac
}

# A fresh stub environment per case: $CASE/bin is put first on PATH, $CASE/calls records every call.
new_case() {
    CASE="$WORK/$1"
    mkdir -p "$CASE/bin" "$CASE/sysroot/lib/rustlib/stub-host/bin"
    export CALLS="$CASE/calls" PGO="$CASE/pgo" STUB_SYSROOT="$CASE/sysroot"
    : > "$CALLS"

    cat > "$CASE/bin/cargo" <<'EOF'
#!/usr/bin/env bash
echo "cargo [$RUSTFLAGS] $*" >> "$CALLS"
while [ $# -gt 0 ]; do
    [ "$1" = "--target-dir" ] && target="$2"
    [ "$1" = "--bin" ] && bin="$2"
    shift
done
mkdir -p "$target/release" && echo "binary of $target" > "$target/release/$bin"
EOF
    cat > "$CASE/bin/rustc" <<'EOF'
#!/usr/bin/env bash
case "$*" in
    "--print sysroot") echo "$STUB_SYSROOT" ;;
    "-vV") echo "rustc stub"; echo "host: stub-host" ;;
esac
EOF
    # The training run: the real one makes the instrumented engine write its profile on exit.
    cat > "$CASE/bin/python3" <<'EOF'
#!/usr/bin/env bash
echo "python3 $*" >> "$CALLS"
[ -n "$STUB_NO_PROFILE" ] || echo raw > "$PGO/profiles/default_1.profraw"
EOF
    cat > "$CASE/sysroot/lib/rustlib/stub-host/bin/llvm-profdata" <<'EOF'
#!/usr/bin/env bash
echo "llvm-profdata $*" >> "$CALLS"
while [ $# -gt 0 ]; do
    [ "$1" = "-o" ] && echo merged > "$2"
    shift
done
EOF
    chmod +x "$CASE/bin/"* "$CASE/sysroot/lib/rustlib/stub-host/bin/llvm-profdata"
}

run() {
    PATH="$CASE/bin:$PATH" SUPRAH_TARGET_CPU=stubcpu SUPRAH_PGO_DIR="$PGO" RUSTFLAGS= bash "$SCRIPT" "$@" 2>&1
}

call() {
    sed -n "${1}p" "$CALLS"
}

# 1. The four steps in order, each with the flags of build_flags.sh plus its own.
new_case steps
output="$(run)"
expect "steps: exit status" 0 $?
expect "steps: number of calls" 4 "$(wc -l < "$CALLS")"
expect "steps: instrumented build" \
    "cargo [-C target-cpu=stubcpu -Cprofile-generate=$PGO/profiles] build --release --bin suprah --target-dir $PGO/instrumented" "$(call 1)"
expect "steps: training run" \
    "python3 scripts/pgo_train.py $PGO/instrumented/release/suprah --depth 18 --threads 1 2" "$(call 2)"
expect "steps: merge" "llvm-profdata merge -o $PGO/merged.profdata $PGO/profiles" "$(call 3)"
expect "steps: optimised build" \
    "cargo [-C target-cpu=stubcpu -Cprofile-use=$PGO/merged.profdata] build --release --bin suprah --target-dir $PGO/optimised" "$(call 4)"
expect_contains "steps: the result is named" "$PGO/optimised/release/suprah" "$output"

# 2. Features, depth and thread counts are passed on.
new_case options
run --features layer-stack --depth 12 --threads "1 4" > /dev/null
expect "options: instrumented build" \
    "cargo [-C target-cpu=stubcpu -Cprofile-generate=$PGO/profiles] build --release --bin suprah --target-dir $PGO/instrumented --features layer-stack" "$(call 1)"
expect "options: training run" \
    "python3 scripts/pgo_train.py $PGO/instrumented/release/suprah --depth 12 --threads 1 4" "$(call 2)"
expect "options: optimised build" \
    "cargo [-C target-cpu=stubcpu -Cprofile-use=$PGO/merged.profdata] build --release --bin suprah --target-dir $PGO/optimised --features layer-stack" "$(call 4)"

# 3. --out copies the optimised binary and makes it executable.
new_case out
run --out "$CASE/deploy/engine" > /dev/null
expect "out: exit status" 0 $?
expect "out: content" "binary of $PGO/optimised" "$(cat "$CASE/deploy/engine" 2>/dev/null)"
expect "out: executable" yes "$([ -x "$CASE/deploy/engine" ] && echo yes || echo no)"

# 4. Profiles of an earlier run never reach the merge.
new_case stale
mkdir -p "$PGO/profiles" && echo old > "$PGO/profiles/stale.profraw"
run > /dev/null
expect "stale: old profile removed" "default_1.profraw" "$(ls "$PGO/profiles")"

# 5. Without llvm-profdata nothing is built, and the message says how to get it.
new_case no-profdata
rm "$STUB_SYSROOT/lib/rustlib/stub-host/bin/llvm-profdata"
output="$(run)"
expect "no-profdata: exit status" 1 $?
expect "no-profdata: nothing was built" 0 "$(wc -l < "$CALLS")"
expect_contains "no-profdata: hint" "rustup component add llvm-tools" "$output"

# 6. A training run that leaves no profile stops the build before the merge.
new_case no-profile
output="$(STUB_NO_PROFILE=1 run)"
expect "no-profile: exit status" 1 $?
expect "no-profile: stopped after the training run" 2 "$(wc -l < "$CALLS")"
expect_contains "no-profile: message" "no profile" "$output"

# 7. An unknown option is a usage error before anything runs.
new_case usage
output="$(run --bogus)"
expect "usage: exit status" 2 $?
expect "usage: nothing ran" 0 "$(wc -l < "$CALLS")"
expect_contains "usage: usage line" "Usage:" "$output"

# 8. The data generator: both builds of rip-datagen, its training run with the given configuration.
new_case datagen
echo 'nodes = 1000' > "$CASE/ls1.toml"
output="$(run --bin rip-datagen --datagen-config "$CASE/ls1.toml" --features layer-stack --out "$CASE/deploy/rip-datagen")"
expect "datagen: exit status" 0 $?
expect "datagen: instrumented build" \
    "cargo [-C target-cpu=stubcpu -Cprofile-generate=$PGO/profiles] build --release --bin rip-datagen --target-dir $PGO/instrumented --features layer-stack" "$(call 1)"
expect "datagen: training run" \
    "python3 scripts/pgo_train.py $PGO/instrumented/release/rip-datagen --datagen-config $CASE/ls1.toml --work-dir $PGO/datagen" "$(call 2)"
expect "datagen: optimised build" \
    "cargo [-C target-cpu=stubcpu -Cprofile-use=$PGO/merged.profdata] build --release --bin rip-datagen --target-dir $PGO/optimised --features layer-stack" "$(call 4)"
expect "datagen: deployed" "binary of $PGO/optimised" "$(cat "$CASE/deploy/rip-datagen" 2>/dev/null)"

# 9. A relative configuration path is taken from where the script was called.
new_case datagen-relative
echo 'nodes = 1000' > "$CASE/ls1.toml"
(cd "$CASE" && run --bin rip-datagen --datagen-config ls1.toml) > /dev/null
expect "datagen-relative: training run" \
    "python3 scripts/pgo_train.py $PGO/instrumented/release/rip-datagen --datagen-config $CASE/ls1.toml --work-dir $PGO/datagen" "$(call 2)"

# 10. The training directory of an earlier run is removed before the new run writes into it.
new_case datagen-stale
echo 'nodes = 1000' > "$CASE/ls1.toml"
mkdir -p "$PGO/datagen/data" && echo old > "$PGO/datagen/data/rip-datagen.lock"
run --bin rip-datagen --datagen-config "$CASE/ls1.toml" > /dev/null
expect "datagen-stale: old run removed" no "$([ -e "$PGO/datagen/data/rip-datagen.lock" ] && echo yes || echo no)"

# 11. rip-datagen without a configuration, a missing configuration, or an unknown binary is a usage error.
new_case datagen-usage
output="$(run --bin rip-datagen)"
expect "datagen-usage: no configuration" 2 $?
output="$(run --bin rip-datagen --datagen-config "$CASE/missing.toml")"
expect "datagen-usage: missing configuration" 2 $?
output="$(run --bin other)"
expect "datagen-usage: unknown binary" 2 $?
output="$(run --datagen-config "$CASE/missing.toml")"
expect "datagen-usage: configuration for suprah" 2 $?
expect "datagen-usage: nothing ran" 0 "$(wc -l < "$CALLS")"

if [ "$failures" -eq 0 ]; then
    echo "All build_pgo tests passed."
else
    echo "$failures build_pgo test(s) failed."
    exit 1
fi
