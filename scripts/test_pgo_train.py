#!/usr/bin/env python3
"""Tests for the training plan of `scripts/pgo_train.py`.

Run with `python3 scripts/test_pgo_train.py`. Pure standard library, no engine needed.
"""

import os
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import pgo_train  # noqa: E402
from measure_stage0 import POSITIONS  # noqa: E402


class TrainingRuns(unittest.TestCase):
    def test_every_position_is_searched_once_per_thread_count(self):
        runs = pgo_train.training_runs([1, 2])
        self.assertEqual(len(runs), 2 * len(POSITIONS))
        for threads in (1, 2):
            fens = [fen for _, fen, run_threads in runs if run_threads == threads]
            self.assertEqual(fens, [fen for _, fen in POSITIONS])

    def test_the_thread_counts_are_run_in_the_order_given(self):
        runs = pgo_train.training_runs([2, 1])
        self.assertEqual([threads for _, _, threads in runs[:len(POSITIONS)]], [2] * len(POSITIONS))
        self.assertEqual(runs[-1][2], 1)

    def test_a_run_carries_the_name_of_its_position(self):
        name, fen, threads = pgo_train.training_runs([1])[0]
        self.assertEqual((name, fen, threads), (POSITIONS[0][0], POSITIONS[0][1], 1))


class Options(unittest.TestCase):
    def test_a_run_sets_the_hash_and_its_thread_count(self):
        self.assertEqual(pgo_train.engine_options(2), (("Hash", "64"), ("Threads", "2")))


class Arguments(unittest.TestCase):
    def test_the_defaults_cover_one_and_two_threads(self):
        args = pgo_train.parse_args(["engine"])
        self.assertEqual((args.binary, args.depth, args.threads), ("engine", pgo_train.DEFAULT_DEPTH, [1, 2]))

    def test_depth_and_threads_can_be_set(self):
        args = pgo_train.parse_args(["engine", "--depth", "12", "--threads", "1", "4"])
        self.assertEqual((args.depth, args.threads), (12, [1, 4]))

    def test_a_thread_count_below_one_is_refused(self):
        with self.assertRaises(SystemExit):
            pgo_train.parse_args(["engine", "--threads", "0"])

    def test_a_depth_below_one_is_refused(self):
        with self.assertRaises(SystemExit):
            pgo_train.parse_args(["engine", "--depth", "0"])


if __name__ == "__main__":
    unittest.main()
