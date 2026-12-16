#!/bin/bash
# Tests build_set.sh with a fake bullet-utils: batch parts are converted, an earlier training set
# (<name>.data with its .data.json) goes to interleave unconverted, the new manifest records both
# kinds of source, and a broken set source stops the build before anything is written.
# No real data, no bullet-utils. Run: nnue_training/scripts/test_build_set.sh
set -u
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
MANIFEST="$SCRIPT_DIR/../../scripts/nnue_manifest.py"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
FAILS=0
check() { if eval "$2"; then echo "ok   $1"; else echo "FAIL $1"; FAILS=$((FAILS + 1)); fi; }

# The fake bullet-utils logs every call; convert writes one 32-byte record per text line,
# interleave concatenates, shuffle copies.
cat > "$WORK/bu" <<'EOS'
#!/bin/bash
echo "$*" >> "$CALLS"
cmd=$1; shift; ins=(); out=; input=
while [ $# -gt 0 ]; do
    case "$1" in
        --output) out=$2; shift ;; --input) input=$2; shift ;; --from|--mem-used-mb) shift ;;
        *) ins+=("$1") ;;
    esac
    shift
done
case "$cmd" in
    convert) head -c $(( $(wc -l < "$input") * 32 )) /dev/zero > "$out" ;;
    interleave) cat "${ins[@]}" > "$out" ;;
    shuffle) cp "$input" "$out" ;;
esac
EOS
chmod +x "$WORK/bu"

# setup: a sealed rip-datagen batch b1 (3 positions) and an earlier set old.data (4 records).
setup() {
    rm -rf "$WORK/d"; mkdir -p "$WORK/d/b1"
    printf 'a | 1 | 0.5\nb | 2 | 1.0\n' > "$WORK/d/b1/part_1.txt"
    printf 'c | 3 | 0.0\n' > "$WORK/d/b1/part_2.txt"
    cat > "$WORK/d/b1/MANIFEST.json" <<'EOJ'
{"schema": 1, "kind": "data", "name": "b1", "generator": "rip-datagen", "status": "done",
 "positions": 3, "games": 2, "complete": true, "settings": {"sample": 1.0},
 "parts": [{"file": "part_1.txt", "thread": 1, "seed": 7, "lines": 2},
           {"file": "part_2.txt", "thread": 2, "seed": 8, "lines": 1}]}
EOJ
    python3 "$MANIFEST" data "$WORK/d/b1" > /dev/null
    head -c 128 /dev/urandom > "$WORK/d/old.data"
    python3 - "$MANIFEST" "$WORK/d/old.data" <<'EOP'
import importlib.util, sys
spec = importlib.util.spec_from_file_location("nm", sys.argv[1]); nm = importlib.util.module_from_spec(spec)
spec.loader.exec_module(nm)
nm.write_json(sys.argv[2] + ".json", nm.set_manifest(sys.argv[2], [{"name": "gone", "positions": 4, "games": 3}]))
EOP
    : > "$WORK/calls"
}
build() { (cd "$WORK" && env BULLET_UTILS="$WORK/bu" CALLS="$WORK/calls" "$@" "$SCRIPT_DIR/build_set.sh" new "$WORK/d" b1 old.data > "$WORK/out" 2>&1); }
src_kinds() { python3 -c "import json; print(' '.join(s['name'] + ':' + s.get('kind', 'batch') for s in json.load(open('$WORK/d/new.data.json'))['sources']))"; }

setup; build; rc=$?
check "batch plus set builds" "[ $rc -eq 0 ]"
check "only the batch parts are converted" "[ \$(grep -c '^convert' $WORK/calls) -eq 2 ] && ! grep -q '^convert.*old.data' $WORK/calls"
check "the set goes to interleave as it is" "grep -q '^interleave.* old.data' $WORK/calls"
check "records of batch and set add up" "[ \$(stat -c %s $WORK/d/new.data) -eq \$(( (3 + 4) * 32 )) ]"
check "the manifest records both kinds of source" "[ \"\$(src_kinds)\" = 'b1:batch old.data:set' ]"
check "the earlier set is untouched" "[ -f $WORK/d/old.data ] && [ \$(stat -c %s $WORK/d/old.data) -eq 128 ]"

setup; head -c 32 /dev/zero >> "$WORK/d/old.data"; build; rc=$?
check "a set whose size disagrees stops the build" "[ $rc -eq 2 ] && [ ! -e $WORK/d/new.data ] && [ ! -s $WORK/calls ]"

setup; rm "$WORK/d/old.data.json"; build; rc=$?
check "a set without manifest stops the build" "[ $rc -eq 2 ] && [ ! -e $WORK/d/new.data ]"

setup; printf '\0' | dd of="$WORK/d/old.data" bs=1 seek=5 conv=notrunc 2> /dev/null; build; rc=$?
check "without VERIFY_SETS a changed byte is not hashed" "[ $rc -eq 0 ]"
setup; printf 'x' | dd of="$WORK/d/old.data" bs=1 seek=5 conv=notrunc 2> /dev/null; build VERIFY_SETS=1; rc=$?
check "VERIFY_SETS=1 finds a changed byte" "[ $rc -eq 2 ] && [ ! -e $WORK/d/new.data ]"

setup; (cd "$WORK" && env BULLET_UTILS="$WORK/bu" CALLS="$WORK/calls" "$SCRIPT_DIR/build_set.sh" old "$WORK/d" b1 > /dev/null 2>&1)
check "an existing set is not rebuilt" "[ \$(stat -c %s $WORK/d/old.data) -eq 128 ] && [ ! -s $WORK/calls ]"

setup; (cd "$WORK" && env BULLET_UTILS="$WORK/bu" CALLS="$WORK/calls" "$SCRIPT_DIR/build_set.sh" new "$WORK/d" b1 new.data > /dev/null 2>&1); rc=$?
check "a set cannot be its own source" "[ $rc -eq 2 ] && [ ! -e $WORK/d/new.data ]"

setup; rm "$WORK/d/b1"/part_*.txt; build; rc=$?
check "a batch whose raw parts are deleted stops the build" "[ $rc -eq 2 ] && [ ! -e $WORK/d/new.data ] && [ ! -s $WORK/calls ]"

[ "$FAILS" -eq 0 ] && echo "all passed" || { echo "$FAILS failed"; exit 1; }
