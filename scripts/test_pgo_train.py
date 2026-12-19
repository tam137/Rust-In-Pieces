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


class DatagenTrainingConfig(unittest.TestCase):
    SOURCE = {"source": "local-ls1", "data_dir": "/data", "threads": 12, "games": 0, "seed": "random",
              "nodes": 1000, "sample": 0.33, "book": "", "syzygy_path": "/tables"}

    def derive(self, **changes):
        settings = dict(self.SOURCE, **changes)
        return pgo_train.datagen_training_config(settings, "/conf", "/work/data", games=400, threads=4, seed=1)

    def test_the_run_settings_are_replaced(self):
        cfg = self.derive()
        self.assertEqual((cfg["data_dir"], cfg["games"], cfg["threads"], cfg["seed"], cfg["source"]),
                         ("/work/data", 400, 4, 1, "pgo-training"))

    def test_the_game_settings_are_kept(self):
        cfg = self.derive()
        self.assertEqual((cfg["nodes"], cfg["sample"], cfg["syzygy_path"]), (1000, 0.33, "/tables"))

    def test_relative_book_and_tables_are_resolved_against_the_source_file(self):
        cfg = self.derive(book="books/lines.epd", syzygy_path="syzygy")
        self.assertEqual((cfg["book"], cfg["syzygy_path"]), ("/conf/books/lines.epd", "/conf/syzygy"))

    def test_an_empty_book_stays_off(self):
        self.assertEqual(self.derive()["book"], "")

    def test_the_source_settings_are_not_changed(self):
        settings = dict(self.SOURCE)
        pgo_train.datagen_training_config(settings, "/conf", "/work/data", games=400, threads=4, seed=1)
        self.assertEqual(settings, self.SOURCE)


class TomlText(unittest.TestCase):
    def test_a_flat_table_reads_back_unchanged(self):
        import tomllib
        settings = {"source": 'a "quoted" \\ name', "games": 400, "sample": 0.33, "flag": True, "seed": "random"}
        self.assertEqual(tomllib.loads(pgo_train.toml_text(settings)), settings)


class DatagenArguments(unittest.TestCase):
    def test_a_datagen_run_takes_its_config_and_work_directory(self):
        args = pgo_train.parse_args(["engine", "--datagen-config", "ls1.toml", "--work-dir", "w"])
        self.assertEqual((args.datagen_config, args.work_dir, args.games, args.threads),
                         ("ls1.toml", "w", pgo_train.DEFAULT_DATAGEN_GAMES, [1, 2]))

    def test_a_datagen_run_without_a_work_directory_is_refused(self):
        with self.assertRaises(SystemExit):
            pgo_train.parse_args(["engine", "--datagen-config", "ls1.toml"])

    def test_the_datagen_command_runs_the_training_config(self):
        self.assertEqual(pgo_train.datagen_command("bin/rip-datagen", "w/training.toml"),
                         ["bin/rip-datagen", "run", "--config", "w/training.toml"])


if __name__ == "__main__":
    unittest.main()
