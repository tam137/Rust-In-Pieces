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

With `--datagen-config` the binary is an instrumented `rip-datagen` instead: it plays a short run
of its own with the game settings of that configuration file - node limit, openings, tables - and a
fixed seed, writing into `--work-dir`, so the profile is the one of the data generator's real work.

Usage:
    scripts/pgo_train.py <instrumented suprah> [--depth 18] [--threads 1 2]
    scripts/pgo_train.py <instrumented rip-datagen> --datagen-config <file> --work-dir <dir> [--games 400]
"""
import argparse
import json
import os
import subprocess
import sys
import tomllib

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

from measure_stage0 import POSITIONS  # noqa: E402
import uci_driver  # noqa: E402

DEFAULT_DEPTH = 18
DEFAULT_THREADS = (1, 2)
# An instrumented binary searches several times slower than a release build.
SEARCH_TIMEOUT_S = 1800

# The data generator's training run: a fixed seed, so two builds profile the same games, and four
# threads - the counters of an instrumented binary are not atomic, so more threads would lose more
# of their increments to races without adding paths.
DEFAULT_DATAGEN_GAMES = 400
DATAGEN_THREADS = 4
DATAGEN_SEED = 1
DATAGEN_SOURCE = "pgo-training"
# Keys of a rip-datagen configuration that hold paths resolved against the file's directory.
DATAGEN_PATH_KEYS = ("book", "syzygy_path")


def training_runs(threads):
    """Every position of the corpus once per thread count, as `(name, fen, threads)`."""
    return [(name, fen, count) for count in threads for name, fen in POSITIONS]


def engine_options(threads):
    """The UCI options of one training search."""
    return (("Hash", "64"), ("Threads", str(threads)))


def datagen_training_config(settings, base_dir, data_dir, games, threads, seed):
    """The configuration of a training run: the game settings of `settings`, the run settings replaced.

    Relative book and table paths are resolved against `base_dir`, the directory of the file they
    were read from, because the training configuration is written somewhere else.
    """
    derived = dict(settings)
    for key in DATAGEN_PATH_KEYS:
        value = derived.get(key, "")
        if value and not os.path.isabs(value):
            derived[key] = os.path.join(base_dir, value)
    derived.update(source=DATAGEN_SOURCE, data_dir=data_dir, games=games, threads=threads, seed=seed)
    return derived


def toml_text(settings):
    """A flat table of strings, booleans and numbers as TOML, one `key = value` line each."""
    def value(v):
        if isinstance(v, bool):
            return "true" if v else "false"
        if isinstance(v, str):
            return json.dumps(v, ensure_ascii=False)
        return repr(v)
    return "".join(f"{key} = {value(v)}\n" for key, v in settings.items())


def datagen_command(binary, config_path):
    """The foreground run of the data generator with the training configuration."""
    return [binary, "run", "--config", config_path]


def run_datagen(args):
    """Writes the training configuration into the work directory and plays the run to its end."""
    with open(args.datagen_config, "rb") as source:
        settings = tomllib.load(source)
    work_dir = os.path.abspath(args.work_dir)
    config = datagen_training_config(
        settings, os.path.dirname(os.path.abspath(args.datagen_config)), os.path.join(work_dir, "data"),
        games=args.games, threads=DATAGEN_THREADS, seed=DATAGEN_SEED)
    os.makedirs(work_dir, exist_ok=True)
    config_path = os.path.join(work_dir, "training.toml")
    with open(config_path, "w") as out:
        out.write(toml_text(config))
    print(f"Data generator run: {args.games} games, {DATAGEN_THREADS} threads, seed {DATAGEN_SEED}", flush=True)
    return subprocess.run(datagen_command(args.binary, config_path)).returncode


def positive(text):
    """`argparse` type of a whole number of at least one."""
    value = int(text)
    if value < 1:
        raise argparse.ArgumentTypeError(f"{text} is below 1")
    return value


def parse_args(argv):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("binary", help="suprah or rip-datagen built with -Cprofile-generate")
    parser.add_argument("--depth", type=positive, default=DEFAULT_DEPTH)
    parser.add_argument("--threads", type=positive, nargs="+", default=list(DEFAULT_THREADS))
    parser.add_argument("--datagen-config", help="rip-datagen configuration whose game settings are played")
    parser.add_argument("--work-dir", help="directory of the data generator's training run")
    parser.add_argument("--games", type=positive, default=DEFAULT_DATAGEN_GAMES)
    args = parser.parse_args(argv)
    if args.datagen_config and not args.work_dir:
        parser.error("--datagen-config needs --work-dir")
    return args


def main(argv):
    args = parse_args(argv)
    if args.datagen_config:
        return run_datagen(args)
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
