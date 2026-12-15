#!/usr/bin/env python3
"""How well a binary's search scales with `Threads` (Lazy SMP).

Two questions, per thread count N:

1. Throughput. Nodes per second of one process searching with N threads, against the sum of N
   separate single-threaded processes that search at the same time on the same CPUs. The second
   figure is what the hardware gives N busy cores - with more cores active the clock rate drops,
   and memory bandwidth is shared - so the ratio isolates what the threads cost each other:
   contention for the transposition table, a cache line that two of them write. A ratio below
   about 0.9 says the threads are in each other's way.

2. Time to depth. Wall time of `go depth D` with N threads against one, position by position.
   Lazy SMP does not divide the work, so this grows far more slowly than the throughput.

Every process is pinned to the CPUs named with `--cpus`, the first N of them for a run with N
threads. Name logical CPUs on distinct physical cores: two threads on the two hardware threads
of one core measure the core, not the engine.

    python3 scripts/measure_smp_scaling.py <engine> --cpus 0,1,2,3 [--threads 1,2,4]
        [--positions 24] [--movetime 1000] [--depth 14] [--hash 256]
"""

import argparse
import os
import re
import statistics
import subprocess
import sys
import threading
import time

DEFAULT_OPENINGS = os.path.join(
    os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "openings", "book_width.txt")
NODES = re.compile(r"\bnodes (\d+)")
TIME = re.compile(r"\btime (\d+)")


class Engine:
    def __init__(self, path, cpus, threads, hash_mb):
        self.proc = subprocess.Popen(
            [os.path.abspath(path)], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL, text=True, bufsize=1,
            preexec_fn=lambda: os.sched_setaffinity(0, cpus))
        self.send("uci")
        self.wait("uciok")
        for name, value in (("OwnBook", "false"), ("Hash", hash_mb), ("Threads", threads)):
            self.send(f"setoption name {name} value {value}")
        self.ready()

    def send(self, line):
        self.proc.stdin.write(line + "\n")
        self.proc.stdin.flush()

    def wait(self, token):
        lines = []
        for line in self.proc.stdout:
            lines.append(line.strip())
            if line.startswith(token):
                return lines
        raise RuntimeError("the engine ended")

    def ready(self):
        self.send("isready")
        self.wait("readyok")

    def search(self, moves, go):
        """Runs `go` on a fresh game; returns (nodes, engine ms of the last info line, wall s)."""
        self.send("ucinewgame")
        self.ready()
        self.send(f"position startpos moves {moves}")
        started = time.monotonic()
        self.send(go)
        lines = self.wait("bestmove")
        wall = time.monotonic() - started
        info = [l for l in lines if l.startswith("info depth") and NODES.search(l) and TIME.search(l)]
        if not info:
            return 0, 0, wall
        return int(NODES.search(info[-1]).group(1)), int(TIME.search(info[-1]).group(1)), wall

    def quit(self):
        self.send("quit")
        self.proc.wait(timeout=10)


def load_positions(path, count):
    with open(path) as handle:
        lines = [line.split() for line in handle if line.split()]
    step = max(1, len(lines) // count)
    return [" ".join(moves) for moves in lines[::step][:count]]


def throughput(engine, positions, movetime):
    """Nodes per second over all positions: the nodes and the time of each last `info` line."""
    nodes = time_ms = 0
    for moves in positions:
        n, ms, _ = engine.search(moves, f"go movetime {movetime}")
        nodes += n
        time_ms += ms
    return nodes * 1000.0 / max(time_ms, 1)


def separate_processes(path, cpus, positions, movetime, hash_mb):
    """The summed throughput of one single-threaded process per CPU, all searching at once."""
    engines = [Engine(path, {cpu}, 1, hash_mb) for cpu in cpus]
    results = [0.0] * len(engines)

    def work(index):
        results[index] = throughput(engines[index], positions, movetime)

    workers = [threading.Thread(target=work, args=(i,)) for i in range(len(engines))]
    for worker in workers:
        worker.start()
    for worker in workers:
        worker.join()
    for engine in engines:
        engine.quit()
    return sum(results)


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("engine")
    parser.add_argument("--cpus", required=True,
                        help="logical CPUs to pin to, comma separated, on distinct physical cores")
    parser.add_argument("--threads", default="1,2,4")
    parser.add_argument("--positions", type=int, default=24)
    parser.add_argument("--movetime", type=int, default=1000)
    parser.add_argument("--depth", type=int, default=14)
    parser.add_argument("--hash", type=int, default=256)
    parser.add_argument("--openings", default=DEFAULT_OPENINGS)
    args = parser.parse_args()

    cpus = [int(cpu) for cpu in args.cpus.split(",")]
    counts = [int(count) for count in args.threads.split(",")]
    if max(counts) > len(cpus):
        sys.exit(f"{max(counts)} threads need {max(counts)} CPUs, --cpus names {len(cpus)}")
    positions = load_positions(args.openings, args.positions)
    print(f"{len(positions)} positions, movetime {args.movetime} ms, depth {args.depth}, "
          f"Hash {args.hash} MB")

    print("\nThroughput (nodes per second)")
    print(f"{'threads':>7} {'one process':>12} {'N processes':>12} {'ratio':>6} {'vs 1 thread':>11}")
    single = None
    for count in counts:
        pinned = cpus[:count]
        engine = Engine(args.engine, set(pinned), count, args.hash)
        together = throughput(engine, positions, args.movetime)
        engine.quit()
        apart = separate_processes(args.engine, pinned, positions, args.movetime, args.hash)
        if single is None:
            single = together
        print(f"{count:>7} {together:>12.0f} {apart:>12.0f} {together / apart:>6.3f} "
              f"{together / single:>10.2f}x")

    print(f"\nTime to depth {args.depth} (wall time, per position against one thread)")
    print(f"{'threads':>7} {'total s':>8} {'speed-up total':>14} {'median':>7}")
    base = None
    for count in counts:
        engine = Engine(args.engine, set(cpus[:count]), count, args.hash)
        walls = [engine.search(moves, f"go depth {args.depth}")[2] for moves in positions]
        engine.quit()
        if base is None:
            base = walls
        ratios = [one / many for one, many in zip(base, walls) if many > 0]
        print(f"{count:>7} {sum(walls):>8.1f} {sum(base) / sum(walls):>13.2f}x "
              f"{statistics.median(ratios):>6.2f}x")


if __name__ == "__main__":
    main()
