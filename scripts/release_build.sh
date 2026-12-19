#!/usr/bin/env bash
# The release binary of build_and_release.sh (sourced, not executed).
#
# A release is built with profile-guided optimisation (scripts/build_pgo.sh): the same search tree
# as a plain build in about 7% less time per node on x86-64 (v0.64.1-NNUE). SUPRAH_PGO=0 builds the
# plain binary instead, for a host without llvm-profdata or to compare the two. A PGO build that
# fails fails the release; it never falls back to a plain build on its own.
#
# Either way the binary ends up in target/release/suprah, where the pipeline deploys it from. The
# flags are those of scripts/build_flags.sh, which the caller has applied.

# Builds target/release/suprah for a release, with PGO unless SUPRAH_PGO=0.
suprah_release_build() {
    local script_dir
    script_dir="$(dirname "${BASH_SOURCE[0]}")"
    case "${SUPRAH_PGO:-1}" in
        1)
            echo "Release build with PGO (SUPRAH_PGO=0 builds without)"
            "$script_dir/build_pgo.sh" --out target/release/suprah
            ;;
        0)
            echo "Release build without PGO (SUPRAH_PGO=0)"
            cargo build --release
            ;;
        *)
            echo "Error: SUPRAH_PGO must be 0 or 1, not '$SUPRAH_PGO'." >&2
            return 2
            ;;
    esac
}
