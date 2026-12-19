#!/usr/bin/env python3
"""Training run of a profile-guided build: fixed-depth searches with an instrumented engine.

`scripts/build_pgo.sh` builds the engine with `-Cprofile-generate` and calls this script with it.
Every search runs in a process of its own through `scripts/uci_driver.py`, which waits for
`bestmove` and then sends `quit`: an instrumented binary writes its counters when it exits, and
the runs of one build add up in the same profile file.

The corpus is `measure_stage0.POSITIONS` - openings, middlegames and endgames - searched once per
thread count, so the helper threads of a multi-threaded search are profiled as well. A build made
from this profile must not be timed on the same corpus (`scripts/measure_throughput.py` uses it);
time it on the opening pool with `scripts/measure_tree_size.py` instead.

Usage:
    scripts/pgo_train.py <instrumented binary> [--depth 18] [--threads 1 2]
"""
import argparse
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

from measure_stage0 import POSITIONS  # noqa: E402
import uci_driver  # noqa: E402

DEFAULT_DEPTH = 18
DEFAULT_THREADS = (1, 2)
# An instrumented binary searches several times slower than a release build.
SEARCH_TIMEOUT_S = 1800


def training_runs(threads):
    """Every position of the corpus once per thread count, as `(name, fen, threads)`."""
    return [(name, fen, count) for count in threads for name, fen in POSITIONS]


def engine_options(threads):
    """The UCI options of one training search."""
    return (("Hash", "64"), ("Threads", str(threads)))


def positive(text):
    """`argparse` type of a whole number of at least one."""
    value = int(text)
    if value < 1:
        raise argparse.ArgumentTypeError(f"{text} is below 1")
    return value


def parse_args(argv):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("binary", help="engine built with -Cprofile-generate")
    parser.add_argument("--depth", type=positive, default=DEFAULT_DEPTH)
    parser.add_argument("--threads", type=positive, nargs="+", default=list(DEFAULT_THREADS))
    return parser.parse_args(argv)


def main(argv):
    args = parse_args(argv)
    runs = training_runs(args.threads)
    for number, (name, fen, threads) in enumerate(runs, start=1):
        result = uci_driver.search(
            args.binary, fen, args.depth, options=engine_options(threads), timeout=SEARCH_TIMEOUT_S)
        if not result.best_move:
            print(f"Error: no bestmove for '{name}' with {threads} thread(s).", file=sys.stderr)
            return 1
        print(f"[{number}/{len(runs)}] {name}, {threads} thread(s): depth {result.depth} in {result.time_ms} ms",
              flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
