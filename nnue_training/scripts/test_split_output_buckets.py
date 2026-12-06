#!/usr/bin/env python3
"""Tests of split_output_buckets.py on a synthetic network with a tiny hidden layer."""
import os
import struct
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import split_output_buckets as sob  # noqa: E402


def network(hidden, buckets):
    ft = list(range(sob.INPUT_BUCKETS * sob.INPUT_SIZE * hidden + hidden))
    out_w = [1000 * b + i for b in range(buckets) for i in range(2 * hidden)]
    out_b = [-b - 1 for b in range(buckets)]
    body = struct.pack(f"<{len(ft)}h", *[v % 30000 for v in ft]) + struct.pack(f"<{len(out_w)}h", *out_w) \
        + struct.pack(f"<{buckets}h", *out_b)
    return body + bytes(-len(body) % sob.ALIGN)


class Split(unittest.TestCase):
    def test_buckets_8_to_11_copy_buckets_2_to_5_and_the_rest_is_unchanged(self):
        hidden = 4
        src = network(hidden, 8)
        out = sob.split(src, hidden)
        ft = (sob.INPUT_BUCKETS * sob.INPUT_SIZE * hidden + hidden) * 2
        self.assertEqual(out[:ft], src[:ft])
        weights = struct.unpack_from(f"<{12 * 2 * hidden}h", out, ft)
        per = 2 * hidden
        for b in range(8):
            self.assertEqual(weights[b * per:(b + 1) * per], tuple(1000 * b + i for i in range(per)))
        for new, old in zip(range(8, 12), sob.SPLIT):
            self.assertEqual(weights[new * per:(new + 1) * per], weights[old * per:(old + 1) * per])
        biases = struct.unpack_from("<12h", out, ft + 12 * per * 2)
        self.assertEqual(biases, (-1, -2, -3, -4, -5, -6, -7, -8, -3, -4, -5, -6))
        self.assertEqual(len(out) % sob.ALIGN, 0)
        self.assertEqual(len(out), len(network(hidden, 12)))

    def test_16_buckets_copy_bucket_1_into_12_to_15(self):
        hidden = 4
        out = sob.split(network(hidden, 8), hidden, 16)
        ft = (sob.INPUT_BUCKETS * sob.INPUT_SIZE * hidden + hidden) * 2
        per = 2 * hidden
        weights = struct.unpack_from(f"<{16 * per}h", out, ft)
        for new in range(12, 16):
            self.assertEqual(weights[new * per:(new + 1) * per], weights[per:2 * per])
        biases = struct.unpack_from("<16h", out, ft + 16 * per * 2)
        self.assertEqual(biases[12:], (-2, -2, -2, -2))
        self.assertEqual(len(out), len(network(hidden, 16)))

    def test_a_file_of_the_wrong_size_is_refused(self):
        with self.assertRaises(ValueError):
            sob.split(network(4, 12), 4)


if __name__ == "__main__":
    unittest.main()
