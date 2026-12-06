#!/usr/bin/env python3
"""Census of a bullet training set by piece count and queens on the board (roadmap 9.1).

Reads bullet's 32-byte `ChessBoard` records (bulletformat: occupancy u64, 16 bytes of 4-bit pieces
in occupancy order, score i16, result u8, both king squares, 3 spare bytes). A record is stored from
the side to move's view: piece nibble = colour << 3 | type, colour 0 = side to move, type 0..5 =
P N B R Q K. The piece count is popcount(occupancy) - kings and pawns included - as in the output
bucket of trainer and engine: bucket = (pieces - 2) // 4 (`MaterialCount<8>`).

Queens are classified as none / side to move only / opponent only / both. With --blocks and
--block-size the set is sampled in evenly spaced blocks over the whole file (a shuffled set makes
any block a uniform sample; spreading the blocks guards against an unshuffled one).

With --endgame the positions of 2-9 pieces (output buckets 0-1) are classified by material type
instead (roadmap 9.2b): pawn ending, rook ending (rooks and pawns), minor pieces only (and pawns),
rook and minor pieces, and any queen on the board.

Usage:
  bucket_census.py <set.data> [--blocks 200] [--block-size 100000] [--json out.json] [--endgame]
"""
import argparse
import json
import os
import struct
import sys

RECORD = 32
QUEEN_CLASSES = ("none", "stm", "opp", "both")
OUTPUT_BUCKETS = 8


def _nibble_table():
    """Per byte: queens of the side to move and of the opponent in the low and the high nibble."""
    table = []
    for byte in range(256):
        low, high = byte & 0xF, byte >> 4
        table.append(((low == 4, low == 12), (high == 4, high == 12)))
    return table


NIBBLES = _nibble_table()


def classify(record):
    """(pieces, queen class, result 0/1/2, score) of one 32-byte record."""
    occ, = struct.unpack_from("<Q", record, 0)
    pieces = occ.bit_count()
    stm = opp = False
    pcs = record[8:24]
    for idx in range(pieces):
        stm_q, opp_q = NIBBLES[pcs[idx >> 1]][idx & 1]
        stm |= stm_q
        opp |= opp_q
    score, result = struct.unpack_from("<hB", record, 24)
    queen = "both" if stm and opp else "stm" if stm else "opp" if opp else "none"
    return pieces, queen, result, score


ENDGAME_CLASSES = ("pawns", "rooks", "minors", "rooks_minors", "queens")
ENDGAME_MAX_PIECES = 9


def endgame_class(record):
    """(pieces, material class) of a record with at most 9 pieces, else None."""
    occ, = struct.unpack_from("<Q", record, 0)
    pieces = occ.bit_count()
    if pieces > ENDGAME_MAX_PIECES:
        return None
    types = set()
    pcs = record[8:24]
    for idx in range(pieces):
        types.add((pcs[idx >> 1] >> (4 * (idx & 1))) & 0b111)
    if 4 in types:
        cls = "queens"
    elif 3 in types and (1 in types or 2 in types):
        cls = "rooks_minors"
    elif 3 in types:
        cls = "rooks"
    elif 1 in types or 2 in types:
        cls = "minors"
    else:
        cls = "pawns"
    return pieces, cls


def bucket(pieces):
    return min((pieces - 2) // 4, OUTPUT_BUCKETS - 1)


def census(path, blocks, block_size, classify_fn=None):
    """Counts per (pieces, class): positions, draws, sum of |score|; the class is the queen class,
    or with `classify_fn` (for example `endgame_class`) its class, records it maps to None skipped."""
    total_records = os.path.getsize(path) // RECORD
    if blocks * block_size >= total_records:
        starts = [0]
        block_size = total_records
    else:
        step = total_records // blocks
        starts = [i * step for i in range(blocks)]
    counts = {}
    with open(path, "rb") as f:
        for start in starts:
            f.seek(start * RECORD)
            data = f.read(block_size * RECORD)
            for off in range(0, len(data) - RECORD + 1, RECORD):
                rec = data[off:off + RECORD]
                if classify_fn is None:
                    pieces, queen, result, score = classify(rec)
                else:
                    got = classify_fn(rec)
                    if got is None:
                        continue
                    pieces, queen = got
                    score, result = struct.unpack_from("<hB", rec, 24)
                c = counts.setdefault((pieces, queen), [0, 0, 0])
                c[0] += 1
                c[1] += result == 1
                c[2] += abs(score)
    return total_records, counts


def report(counts):
    """Text tables: per piece count and per output bucket, shares of all sampled positions."""
    n = sum(c[0] for c in counts.values())
    lines = [f"sampled positions: {n}", "",
             "pieces  share   " + "  ".join(f"{q:>6}" for q in QUEEN_CLASSES) + "   any-queen  draw%"]

    def row(label, keys):
        cells = [sum(counts.get((p, q), [0])[0] for p in keys) for q in QUEEN_CLASSES]
        tot = sum(cells)
        if tot == 0:
            return None
        draws = sum(counts.get((p, q), [0, 0])[1] for p in keys for q in QUEEN_CLASSES)
        share = "  ".join(f"{100 * c / n:6.2f}" for c in cells)
        anyq = 100 * (tot - cells[0]) / tot
        return f"{label:>6}  {100 * tot / n:5.2f}   {share}   {anyq:8.1f}  {100 * draws / tot:5.1f}"

    for p in range(2, 33):
        r = row(str(p), [p])
        if r:
            lines.append(r)
    lines += ["", "output buckets (pieces), shares of all; any-queen and draw% within the bucket"]
    for b in range(OUTPUT_BUCKETS):
        keys = [p for p in range(2, 33) if bucket(p) == b]
        r = row(f"{b}:{keys[0]}-{keys[-1]}", keys)
        if r:
            lines.append(r)
    return "\n".join(lines)


def endgame_report(counts, sampled):
    """Per class and per bucket 0/1: share of all sampled positions, draw rate, mean |score|."""
    lines = [f"sampled positions: {sampled}", "",
             "class          bucket0(2-5)            bucket1(6-9)            together",
             "               share  draw%  |score|   share  draw%  |score|   share"]
    for cls in ENDGAME_CLASSES:
        cells, tot = [], 0
        for b in (0, 1):
            keys = [(p, cls) for p in range(2, ENDGAME_MAX_PIECES + 1) if bucket(p) == b]
            n = sum(counts.get(k, [0])[0] for k in keys)
            d = sum(counts.get(k, [0, 0])[1] for k in keys)
            a = sum(counts.get(k, [0, 0, 0])[2] for k in keys)
            tot += n
            cells.append(f"{100 * n / sampled:6.2f} {100 * d / max(n, 1):6.1f} {a / max(n, 1):8.0f}")
        lines.append(f"{cls:13s}  " + "   ".join(cells) + f"   {100 * tot / sampled:6.2f}")
    return "\n".join(lines)


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("data")
    ap.add_argument("--blocks", type=int, default=200)
    ap.add_argument("--block-size", type=int, default=100_000)
    ap.add_argument("--json")
    ap.add_argument("--endgame", action="store_true")
    args = ap.parse_args(argv)
    if args.endgame:
        total, counts = census(args.data, args.blocks, args.block_size, endgame_class)
        sampled = min(total, args.blocks * args.block_size)
        print(f"set: {os.path.basename(args.data)}, {total} records")
        print(endgame_report(counts, sampled))
        if args.json:
            with open(args.json, "w") as f:
                json.dump({"set": os.path.basename(args.data), "records": total, "sampled": sampled,
                           "counts": [{"pieces": p, "class": c, "positions": v[0], "draws": v[1], "abs_score_sum": v[2]}
                                      for (p, c), v in sorted(counts.items())]}, f, indent=1)
        return 0
    total, counts = census(args.data, args.blocks, args.block_size)
    print(f"set: {os.path.basename(args.data)}, {total} records")
    print(report(counts))
    if args.json:
        out = {"set": os.path.basename(args.data), "records": total,
               "counts": [{"pieces": p, "queens": q, "positions": c[0], "draws": c[1], "abs_score_sum": c[2]}
                          for (p, q), c in sorted(counts.items())]}
        with open(args.json, "w") as f:
            json.dump(out, f, indent=1)
    return 0


if __name__ == "__main__":
    sys.exit(main())
