#!/usr/bin/env python3
"""UCI protocol test of a binary searching on several threads (Lazy SMP).

Drives one engine process with `Threads` set and checks what a GUI or a match manager relies on
when helper threads are running: every `go` is answered with a well-formed `bestmove`, `stop`
ends a search at once, a ponder search does not answer before `ponderhit` or `stop`, `go nodes`
holds its limit over all threads together, and neither a long run of very short searches nor a
change of `Threads` or `Hash` between (or during) searches leaves the engine hanging.

Whether the move is legal is not checked here: the unit tests do that for the search with
helpers, and the match manager does it for every move of every game.

    python3 scripts/smp_uci_test.py <engine-binary> [--threads 4] [--positions 50] [--cycles 1000]

Exits 0 when every check passes and 1 on the first failure, printing the engine's last lines.
"""

import argparse
import os
import re
import subprocess
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

from uci_smoke_test import BESTMOVE, MIDGAME, Engine  # noqa: E402

DEFAULT_OPENINGS = os.path.join(
    os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "openings", "book_width.txt")
NODES = re.compile(r"\bnodes (\d+)")


class Failure(Exception):
    def __init__(self, step, seen):
        super().__init__(step)
        self.step = step
        self.seen = seen


def is_bestmove(line):
    return line.startswith("bestmove")


def ready(engine):
    engine.send("isready")
    line, seen = engine.expect(lambda l: l == "readyok", 60)
    if line is None:
        raise Failure("no readyok", seen)


def bestmove(engine, step, timeout):
    """Waits for `bestmove`; returns (seconds waited, the lines read, the bestmove line)."""
    started = time.monotonic()
    line, seen = engine.expect(is_bestmove, timeout)
    if line is None:
        raise Failure(f"{step}: no bestmove within {timeout}s", seen)
    if not BESTMOVE.match(line):
        raise Failure(f"{step}: malformed '{line}'", seen)
    return time.monotonic() - started, seen, line


def silent(engine, step, seconds):
    """Fails if a `bestmove` arrives within `seconds`."""
    line, seen = engine.expect(is_bestmove, seconds)
    if line is not None:
        raise Failure(f"{step}: answered '{line}' before it was allowed to", seen)


def load_positions(path, count):
    with open(path) as handle:
        lines = [line.split() for line in handle if line.split()]
    step = max(1, len(lines) // count)
    return [" ".join(moves) for moves in lines[::step][:count]]


def check_searches(engine, positions):
    for moves in positions:
        engine.send(f"position startpos moves {moves}")
        engine.send("go depth 10")
        bestmove(engine, "go depth 10", 120)
        engine.send(f"position startpos moves {moves}")
        engine.send("go movetime 200")
        waited, _, _ = bestmove(engine, "go movetime 200", 10)
        if waited > 1.0:
            raise Failure(f"go movetime 200 took {waited * 1000:.0f} ms", [])
    print(f"ok: bestmove after go depth 10 and go movetime 200 on {len(positions)} positions")


def check_node_limit(engine, threads, limit=100_000):
    slack = 1024 * (threads + 1) + 1024
    for _ in range(5):
        engine.send("ucinewgame")
        ready(engine)
        engine.send(f"position fen {MIDGAME}")
        engine.send(f"go nodes {limit}")
        _, seen, _ = bestmove(engine, f"go nodes {limit}", 60)
        reported = [int(m.group(1)) for m in map(NODES.search, seen) if m]
        if not reported:
            raise Failure("go nodes: no info line with a node count", seen)
        if max(reported) > limit + slack:
            raise Failure(f"go nodes {limit}: reported {max(reported)} nodes, more than {limit + slack}", seen)
    print(f"ok: go nodes {limit} stays within {slack} nodes of its limit")


def check_infinite_reports_since_go(engine):
    """`go infinite` reports nodes and time since `go`, over all threads: both only ever grow."""
    engine.send("ucinewgame")
    ready(engine)
    engine.send(f"position fen {MIDGAME}")
    engine.send("go infinite")
    time.sleep(0.5)
    engine.send("stop")
    _, seen, _ = bestmove(engine, "stop after go infinite", 10)
    info = [line for line in seen if line.startswith("info depth") and NODES.search(line)]
    nodes = [int(NODES.search(line).group(1)) for line in info]
    times = [int(re.search(r"\btime (\d+)", line).group(1)) for line in info]
    if len(info) < 3:
        raise Failure("go infinite: fewer than three info lines in half a second", seen)
    if nodes != sorted(nodes) or times != sorted(times):
        raise Failure("go infinite: nodes or time fall from one info line to the next", seen)
    if times[-1] < 100:
        raise Failure(f"go infinite: last info after {times[-1]} ms of a 500 ms search", seen)
    print(f"ok: go infinite counts from go, {nodes[-1]} nodes after {times[-1]} ms")


def check_stop(engine, stop_ms):
    worst = 0.0
    for delay in [0.0, 0.001, 0.01, 0.05, 0.3] * 4:
        engine.send(f"position fen {MIDGAME}")
        engine.send("go infinite")
        time.sleep(delay)
        engine.send("stop")
        waited, seen, _ = bestmove(engine, "stop after go infinite", 10)
        worst = max(worst, waited)
        # A stop that arrives before the first iteration is done has nothing to cut short.
        if delay >= 0.05 and waited * 1000 > stop_ms:
            raise Failure(f"stop took {waited * 1000:.0f} ms after {delay}s of go infinite", seen)
    print(f"ok: stop ends go infinite, slowest answer {worst * 1000:.0f} ms")


def check_ponder(engine, stop_ms):
    engine.send(f"position fen {MIDGAME}")
    engine.send("go ponder wtime 2000 btime 2000 winc 100 binc 100")
    silent(engine, "go ponder", 0.5)
    engine.send("ponderhit")
    bestmove(engine, "ponderhit", 10)

    engine.send(f"position fen {MIDGAME}")
    engine.send("go ponder wtime 2000 btime 2000 winc 100 binc 100")
    silent(engine, "go ponder", 0.5)
    engine.send("stop")
    waited, seen, _ = bestmove(engine, "stop after go ponder", 10)
    if waited * 1000 > stop_ms:
        raise Failure(f"stop after go ponder took {waited * 1000:.0f} ms", seen)

    # A ponder search that ends by itself - a forced mate - still waits for the GUI.
    engine.send("position fen 6k1/5ppp/8/8/8/8/5PPP/R5K1 w - - 0 1")
    engine.send("go ponder depth 6")
    silent(engine, "go ponder depth 6 on a mate in one", 0.5)
    engine.send("ponderhit")
    bestmove(engine, "ponderhit after a finished ponder search", 10)
    print("ok: a ponder search answers after ponderhit or stop, not before")


def check_cycles(engine, cycles):
    started = time.monotonic()
    for cycle in range(cycles):
        engine.send(f"position fen {MIDGAME}")
        if cycle % 2 == 0:
            engine.send("go movetime 10")
        else:
            engine.send("go infinite")
            engine.send("stop")
        bestmove(engine, f"cycle {cycle}", 5)
    print(f"ok: {cycles} short searches answered in {time.monotonic() - started:.1f}s")


def check_option_changes(engine, threads):
    def searched(step):
        engine.send(f"position fen {MIDGAME}")
        engine.send("go movetime 100")
        bestmove(engine, step, 10)

    for count in [threads, 1, threads, 2, threads]:
        engine.send(f"setoption name Threads value {count}")
        searched(f"go after Threads {count}")
    for megabytes in [1, 256, 16]:
        engine.send(f"setoption name Hash value {megabytes}")
        ready(engine)
        searched(f"go after Hash {megabytes}")
    engine.send("ucinewgame")
    ready(engine)
    searched("go after ucinewgame")

    # A table swapped under a running search: the threads keep the one they started with.
    engine.send(f"position fen {MIDGAME}")
    engine.send("go infinite")
    time.sleep(0.1)
    engine.send("setoption name Hash value 32")
    time.sleep(0.1)
    engine.send("stop")
    bestmove(engine, "stop after Hash was changed during the search", 10)
    searched("go after Hash was changed during a search")
    print("ok: Threads, Hash and ucinewgame between searches, Hash during one")


def run(args):
    engine = Engine(args.engine)
    try:
        engine.send("uci")
        line, seen = engine.expect(lambda l: l == "uciok", 30)
        if line is None:
            raise Failure("no uciok", seen)
        advertised = [l for l in seen if l.startswith("option name Threads ")]
        if not advertised:
            raise Failure("Threads is not advertised", seen)
        top = int(advertised[0].split(" max ")[1])
        if top < args.threads:
            raise Failure(f"'{advertised[0]}' does not allow {args.threads} threads", seen)
        print(f"ok: {advertised[0]}")
        engine.send("setoption name OwnBook value false")
        engine.send(f"setoption name Threads value {args.threads}")
        engine.send("setoption name Hash value 64")
        ready(engine)

        check_searches(engine, load_positions(args.openings, args.positions))
        check_node_limit(engine, args.threads)
        check_infinite_reports_since_go(engine)
        check_stop(engine, args.stop_ms)
        check_ponder(engine, args.stop_ms)
        check_cycles(engine, args.cycles)
        check_option_changes(engine, args.threads)

        engine.send("quit")
        try:
            engine.proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            raise Failure("engine did not exit after quit", [])
        print("ok: quit")
        return 0
    except Failure as failure:
        print(f"FAIL: {failure.step}")
        for line in failure.seen[-20:]:
            print(f"  < {line}")
        return 1
    finally:
        if engine.proc.poll() is None:
            engine.proc.kill()


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("engine", help="path to the engine binary")
    parser.add_argument("--threads", type=int, default=4)
    parser.add_argument("--positions", type=int, default=50)
    parser.add_argument("--cycles", type=int, default=1000)
    parser.add_argument("--stop-ms", type=float, default=100.0,
                        help="longest time a stop may take to be answered")
    parser.add_argument("--openings", default=DEFAULT_OPENINGS)
    args = parser.parse_args()
    sys.exit(run(args))


if __name__ == "__main__":
    main()
