#!/usr/bin/env python3
"""Turns a quantised 8-bucket network into an equivalent 12- or 16-bucket one (roadmap 9.2, 9.2b).

The `queen-buckets` layout moves the positions of buckets 2-5 with a queen on the board to buckets
8-11. Copying the output weights and biases of buckets 2-5 into 8-11 gives a network that evaluates
every position exactly as the original does; with --buckets 16 (`endgame-buckets`) buckets 12-15
copy bucket 1 as well. It checks the engine's `queen-buckets` build end to end:
rip-netcheck built with the feature must report the same numbers for the split network as the
default build for the original. Layout of `quantised.bin` (i16, little endian): feature transformer
weights (10 x 768 x H), its biases (H), output weights (buckets x 2H), output biases (buckets),
zero-padded to a multiple of 64 bytes.

Usage: split_output_buckets.py <in quantised.bin> <out quantised.bin> [--hidden 512] [--buckets 12|16]
"""
import argparse
import sys

INPUT_BUCKETS, INPUT_SIZE, ALIGN = 10, 768, 64
SPLIT = (2, 3, 4, 5)
ENDGAME_SPLIT = (1, 1, 1, 1)


def split(data, hidden, buckets=12):
    ft = (INPUT_BUCKETS * INPUT_SIZE * hidden + hidden) * 2
    out_w = 8 * 2 * hidden * 2
    size = ft + out_w + 8 * 2
    if len(data) != -(-size // ALIGN) * ALIGN:
        raise ValueError(f"{len(data)} bytes is no 8-bucket network with {hidden} hidden neurons")
    weights = [data[ft + b * 4 * hidden:ft + (b + 1) * 4 * hidden] for b in range(8)]
    biases = [data[ft + out_w + 2 * b:ft + out_w + 2 * b + 2] for b in range(8)]
    copies = SPLIT + (ENDGAME_SPLIT if buckets == 16 else ())
    body = data[:ft] + b"".join(weights + [weights[b] for b in copies]) + b"".join(biases + [biases[b] for b in copies])
    return body + bytes(-len(body) % ALIGN)


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("src")
    ap.add_argument("dst")
    ap.add_argument("--hidden", type=int, default=512)
    ap.add_argument("--buckets", type=int, choices=(12, 16), default=12)
    args = ap.parse_args(argv)
    with open(args.src, "rb") as f:
        out = split(f.read(), args.hidden, args.buckets)
    with open(args.dst, "wb") as f:
        f.write(out)
    print(f"{args.src} -> {args.dst} ({len(out)} bytes, {args.buckets} buckets)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
