#!/usr/bin/env bash
# Tests for scripts/release_build.sh with stubs for cargo and scripts/build_pgo.sh.
# Run with `bash scripts/test_release_build.sh`; exit status 0 when every case passes.

HELPER="$(cd "$(dirname "$0")" && pwd)/release_build.sh"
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

# A repository of stubs: the helper next to a build_pgo.sh that records its call, cargo on PATH.
new_case() {
    CASE="$WORK/$1"
    mkdir -p "$CASE/scripts" "$CASE/bin"
    cp "$HELPER" "$CASE/scripts/release_build.sh"
    export CALLS="$CASE/calls"
    : > "$CALLS"
    cat > "$CASE/scripts/build_pgo.sh" <<'STUB'
#!/usr/bin/env bash
echo "build_pgo $*" >> "$CALLS"
exit "${STUB_PGO_STATUS:-0}"
STUB
    cat > "$CASE/bin/cargo" <<'STUB'
#!/usr/bin/env bash
echo "cargo $*" >> "$CALLS"
STUB
    chmod +x "$CASE/scripts/build_pgo.sh" "$CASE/bin/cargo"
}

build() {
    (cd "$CASE" && PATH="$CASE/bin:$PATH" && source scripts/release_build.sh && suprah_release_build) > /dev/null 2>&1
}

# 1. By default the release binary is the PGO build, written where the pipeline copies it from.
new_case default
unset SUPRAH_PGO
build
expect "default: exit status" 0 $?
expect "default: PGO build" "build_pgo --out target/release/suprah" "$(cat "$CALLS")"

# 2. SUPRAH_PGO=1 says the same explicitly.
new_case explicit
SUPRAH_PGO=1 build
expect "explicit: PGO build" "build_pgo --out target/release/suprah" "$(cat "$CALLS")"

# 3. SUPRAH_PGO=0 builds the plain binary.
new_case plain
SUPRAH_PGO=0 build
expect "plain: exit status" 0 $?
expect "plain: cargo build" "cargo build --release" "$(cat "$CALLS")"

# 4. A failed PGO build fails the release build instead of falling back to a plain one.
new_case failed
STUB_PGO_STATUS=1 build
expect "failed: exit status" 1 $?
expect "failed: no plain build" "build_pgo --out target/release/suprah" "$(cat "$CALLS")"

# 5. Any other value is refused before anything is built.
new_case invalid
SUPRAH_PGO=yes build
expect "invalid: exit status" 2 $?
expect "invalid: nothing built" "" "$(cat "$CALLS")"

if [ "$failures" -eq 0 ]; then
    echo "All release_build tests passed."
else
    echo "$failures release_build test(s) failed."
    exit 1
fi
