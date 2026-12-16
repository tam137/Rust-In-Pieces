#!/usr/bin/env python3
"""Tests for `scripts/nnue_manifest.py`.

Run with `python3 scripts/test_nnue_manifest.py`. Pure standard library.
"""

import hashlib
import json
import os
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import nnue_manifest as nm  # noqa: E402

CONFIG_LINE = (
    'datagen: DatagenConfig { out: "/some/where/part_1.txt", games: 480000, seed: 2000001, '
    'nodes: 5000, random_plies_min: 8, random_plies_max: 12, random_prob: 50, opening_limit: 400, '
    'win_cp: 2000, win_plies: 4, draw_cp: 10, draw_from_move: 40, draw_plies: 8, max_moves: 400, '
    'hash_entries: 1048576, report_every: 5000, sample: 0.33 }'
)
DONE_OLD = (
    "done: games 109000 | dropped 61766 | positions 8275035 | filtered 26.8 % | "
    "W/D/L 41.7/19.6/38.7 % | plies/game 76 | 422 pos/s"
)
REPORT_NEW = (
    "games 415000 | dropped 236791 | positions 10406128 | filtered 26.8 % | sampled out 49.0 % | "
    "W/D/L 41.8/19.4/38.8 % | plies/game 75 | 138 pos/s"
)


def write(path, text):
    with open(path, "w") as f:
        f.write(text)


def read(path):
    with open(path) as f:
        return f.read()


class ParseLines(unittest.TestCase):
    def test_the_rust_debug_config_line_becomes_a_dict(self):
        cfg = nm.parse_config_line(CONFIG_LINE)
        self.assertEqual(cfg["seed"], 2000001)
        self.assertEqual(cfg["sample"], 0.33)
        self.assertEqual(cfg["out"], "part_1.txt")  # file name only, no host path
        self.assertEqual(cfg["nodes"], 5000)

    def test_option_values_and_book_paths(self):
        line = CONFIG_LINE.replace(" }", ', book: Some("/x/y/codekiddy.bin"), book_plies_min: 4 }')
        cfg = nm.parse_config_line(line)
        self.assertEqual(cfg["book"], "codekiddy.bin")  # file name only
        self.assertEqual(cfg["book_plies_min"], 4)
        self.assertIsNone(nm.parse_config_line(CONFIG_LINE.replace(" }", ", book: None }"))["book"])

    def test_a_config_line_without_sample_is_the_old_generator(self):
        line = CONFIG_LINE.replace(", sample: 0.33", "")
        self.assertNotIn("sample", nm.parse_config_line(line))

    def test_counter_lines_old_and_new(self):
        old = nm.parse_counter_line(DONE_OLD)
        self.assertTrue(old["done"])
        self.assertEqual((old["games"], old["dropped"], old["positions"]), (109000, 61766, 8275035))
        self.assertEqual(old["wdl_percent"], [41.7, 19.6, 38.7])
        self.assertNotIn("sampled_out_percent", old)
        new = nm.parse_counter_line(REPORT_NEW)
        self.assertFalse(new["done"])
        self.assertEqual(new["sampled_out_percent"], 49.0)
        self.assertEqual(new["plies_per_game"], 75)

    def test_book_plies_are_read_and_do_not_shadow_plies_per_game(self):
        line = REPORT_NEW.replace("plies/game 75 |", "plies/game 75 | book plies/game 8.1 |")
        c = nm.parse_counter_line(line)
        self.assertEqual((c["plies_per_game"], c["book_plies_per_game"]), (75, 8.1))
        self.assertNotIn("book_plies_per_game", nm.parse_counter_line(REPORT_NEW))

    def test_other_lines_are_not_counters(self):
        self.assertIsNone(nm.parse_counter_line("started 12 processes"))


class DataManifest(unittest.TestCase):
    def make_batch(self, root):
        d = os.path.join(root, "batch")
        os.mkdir(d)
        write(os.path.join(d, "part_1.txt"), "a | 1 | 0.5\nb | 2 | 1.0\n")
        write(os.path.join(d, "part_1.log"), CONFIG_LINE + "\n" + DONE_OLD.replace("109000", "2", 1) + "\n")
        write(os.path.join(d, "part_2.txt"), "c | 3 | 0.0\n")
        cfg2 = CONFIG_LINE.replace("2000001", "2000002").replace("part_1", "part_2")
        write(os.path.join(d, "part_2.log"), cfg2 + "\n" + REPORT_NEW + "\n")
        return d

    def test_parts_totals_and_completeness(self):
        with tempfile.TemporaryDirectory() as root:
            d = self.make_batch(root)
            m = nm.data_manifest(d, note="test")
            self.assertEqual(m["kind"], "data")
            self.assertEqual(m["positions"], 3)  # counted lines, not log counters
            self.assertEqual([p["seed"] for p in m["parts"]], [2000001, 2000002])
            self.assertEqual(m["parts"][0]["lines"], 2)
            want = hashlib.sha256(b"c | 3 | 0.0\n").hexdigest()
            self.assertEqual(m["parts"][1]["sha256"], want)
            self.assertFalse(m["complete"])  # part 2 ended without a `done:` line
            self.assertEqual(m["games"], 2 + 415000)
            self.assertEqual(m["settings"]["nodes"], 5000)
            self.assertEqual(m["note"], "test")

    def test_differing_settings_are_reported_per_part(self):
        with tempfile.TemporaryDirectory() as root:
            d = self.make_batch(root)
            log = os.path.join(d, "part_2.log")
            write(log, read(log).replace("nodes: 5000", "nodes: 8000"))
            m = nm.data_manifest(d)
            self.assertIn("nodes", m["settings_differ"])

    def test_a_derived_batch_without_logs_records_its_source(self):
        with tempfile.TemporaryDirectory() as root:
            d = os.path.join(root, "thin")
            os.mkdir(d)
            write(os.path.join(d, "n1_part_1.txt"), "x | 0 | 0.5\n")
            m = nm.data_manifest(d, derived_from=["n1"], rule="keep each line with p = 1/3")
            self.assertEqual(m["positions"], 1)
            self.assertEqual(m["derived_from"], ["n1"])
            self.assertIsNone(m["games"])

    def test_a_directory_without_parts_is_an_error(self):
        with tempfile.TemporaryDirectory() as root:
            with self.assertRaises(ValueError):
                nm.data_manifest(root)


class RipDatagenManifest(unittest.TestCase):
    """Batches written by `rip-datagen` bring their own manifest; `data` only seals it."""

    def make_batch(self, root, status="done"):
        d = os.path.join(root, "20261124-151409_42")
        os.mkdir(d)
        write(os.path.join(d, "part_1.txt"), "a | 1 | 0.5\nb | 2 | 1.0\n")
        write(os.path.join(d, "part_2.txt"), "c | 3 | 0.0\n")
        nm.write_json(os.path.join(d, "MANIFEST.json"), {
            "schema": 1, "kind": "data", "name": os.path.basename(d), "generator": "rip-datagen",
            "status": status, "positions": 3, "games": 2, "complete": status == "done",
            "settings": {"nodes": 5000, "sample": 1.0},
            "parts": [{"file": "part_1.txt", "thread": 1, "seed": 7, "lines": 2},
                      {"file": "part_2.txt", "thread": 2, "seed": 8, "lines": 1}],
        })
        return d

    def test_a_final_batch_is_sealed_with_hashes_and_keeps_its_fields(self):
        with tempfile.TemporaryDirectory() as root:
            d = self.make_batch(root)
            m = nm.seal_rip_manifest(d, nm.read_json(os.path.join(d, "MANIFEST.json")), note="n")
            self.assertEqual(m["parts"][1]["sha256"], hashlib.sha256(b"c | 3 | 0.0\n").hexdigest())
            self.assertIn("modified", m["parts"][0])
            self.assertIn("sealed", m)
            self.assertEqual((m["status"], m["positions"], m["games"], m["note"]), ("done", 3, 2, "n"))
            self.assertEqual(m["parts"][0]["seed"], 7)

    def test_a_part_that_disagrees_with_the_manifest_is_an_error(self):
        with tempfile.TemporaryDirectory() as root:
            d = self.make_batch(root)
            write(os.path.join(d, "part_2.txt"), "c | 3 | 0.0\nd | 4 | 0.0\n")
            with self.assertRaises(ValueError):
                nm.seal_rip_manifest(d, nm.read_json(os.path.join(d, "MANIFEST.json")))

    def test_a_running_batch_is_refused_unless_it_is_declared_aborted(self):
        with tempfile.TemporaryDirectory() as root:
            d = self.make_batch(root, status="running")
            write(os.path.join(d, "part_2.txt"), "c | 3 | 0.0\nd | 4 | 0.0\n")  # after the last update
            manifest = nm.read_json(os.path.join(d, "MANIFEST.json"))
            with self.assertRaises(ValueError):
                nm.seal_rip_manifest(d, manifest)
            m = nm.seal_rip_manifest(d, manifest, aborted=True)
            self.assertEqual((m["status"], m["positions"], m["parts"][1]["lines"]), ("aborted", 4, 2))
            self.assertFalse(m["complete"])

    def test_the_command_seals_in_place_and_rejects_options_the_binary_records(self):
        with tempfile.TemporaryDirectory() as root:
            d = self.make_batch(root)
            self.assertEqual(nm.main(["data", d]), 0)
            self.assertIn("sha256", nm.read_json(os.path.join(d, "MANIFEST.json"))["parts"][0])
            with self.assertRaises(SystemExit):
                nm.main(["data", d, "--engine-commit", "abc"])

    def test_a_training_set_takes_only_sealed_rip_datagen_batches(self):
        with tempfile.TemporaryDirectory() as root:
            d = self.make_batch(root)
            data = os.path.join(root, "set.data")
            with open(data, "wb") as f:
                f.write(b"\0" * 64)
            with self.assertRaises(SystemExit):
                nm.main(["set", data, "--source", d])
            nm.main(["data", d])
            self.assertEqual(nm.main(["set", data, "--source", d]), 0)
            self.assertEqual(nm.read_json(data + ".json")["sources"][0]["positions"], 3)


class SetManifest(unittest.TestCase):
    def test_positions_from_the_32_byte_records(self):
        with tempfile.TemporaryDirectory() as root:
            data = os.path.join(root, "x.data")
            with open(data, "wb") as f:
                f.write(b"\0" * 96)
            m = nm.set_manifest(data, sources=[{"name": "s33", "positions": 3}])
            self.assertEqual(m["positions"], 3)
            self.assertEqual(m["sha256"], hashlib.sha256(b"\0" * 96).hexdigest())
            self.assertEqual(m["sources"][0]["name"], "s33")

    def test_a_size_that_is_no_multiple_of_32_is_an_error(self):
        with tempfile.TemporaryDirectory() as root:
            data = os.path.join(root, "x.data")
            with open(data, "wb") as f:
                f.write(b"\0" * 33)
            with self.assertRaises(ValueError):
                nm.set_manifest(data, sources=[])


class SetAsSource(unittest.TestCase):
    """A finished training set can be a source of a new set (its raw batches may be gone)."""

    def make_set(self, root, name="old.data", records=3, sources=None):
        data = os.path.join(root, name)
        with open(data, "wb") as f:
            f.write(b"\1" * (32 * records))
        sources = sources if sources is not None else [{"name": "b1", "positions": 2, "games": 1},
                                                       {"name": "b2", "positions": 1, "games": 1}]
        nm.write_json(data + ".json", nm.set_manifest(data, sources=sources))
        return data

    def test_a_set_source_records_name_kind_positions_games_and_both_hashes(self):
        with tempfile.TemporaryDirectory() as root:
            old = self.make_set(root)
            entry = nm.source_entry(old)
            self.assertEqual(entry["name"], "old.data")
            self.assertEqual(entry["kind"], "set")
            self.assertEqual(entry["positions"], 3)
            self.assertEqual(entry["games"], 2)
            self.assertEqual(entry["sha256"], hashlib.sha256(b"\1" * 96).hexdigest())
            self.assertEqual(entry["manifest_sha256"], nm.sha256_file(old + ".json"))

    def test_games_are_unknown_when_a_source_of_the_set_has_none(self):
        with tempfile.TemporaryDirectory() as root:
            old = self.make_set(root, sources=[{"name": "b1", "positions": 3, "games": None}])
            self.assertIsNone(nm.source_entry(old)["games"])

    def test_a_set_without_manifest_is_an_error(self):
        with tempfile.TemporaryDirectory() as root:
            data = os.path.join(root, "bare.data")
            with open(data, "wb") as f:
                f.write(b"\0" * 32)
            with self.assertRaises(ValueError):
                nm.source_entry(data)

    def test_a_set_whose_size_disagrees_with_its_manifest_is_an_error(self):
        with tempfile.TemporaryDirectory() as root:
            old = self.make_set(root)
            with open(old, "ab") as f:
                f.write(b"\0" * 32)
            with self.assertRaises(ValueError):
                nm.source_entry(old)

    def test_check_set_verifies_size_and_on_request_the_hash(self):
        with tempfile.TemporaryDirectory() as root:
            old = self.make_set(root)
            self.assertEqual(nm.main(["check-set", old]), 0)
            self.assertEqual(nm.main(["check-set", old, "--sha256"]), 0)
            with open(old, "r+b") as f:
                f.write(b"\0")
            self.assertEqual(nm.main(["check-set", old]), 0)
            self.assertEqual(nm.main(["check-set", old, "--sha256"]), 1)

    def test_a_new_set_mixes_batches_and_sets_and_keeps_the_chain(self):
        with tempfile.TemporaryDirectory() as root:
            old = self.make_set(root)
            batch = RipDatagenManifest().make_batch(root)
            nm.main(["data", batch])
            new = os.path.join(root, "new.data")
            with open(new, "wb") as f:
                f.write(b"\0" * (32 * 6))
            self.assertEqual(nm.main(["set", new, "--source", old, "--source", batch]), 0)
            m = nm.read_json(new + ".json")
            self.assertEqual([s["name"] for s in m["sources"]], ["old.data", "20261124-151409_42"])
            self.assertEqual(m["sources"][0]["kind"], "set")
            self.assertNotIn("kind", m["sources"][1])
            self.assertIn("old.data", nm.render_register([m]))


class NetManifest(unittest.TestCase):
    LOG = (
        "=== Suprah NNUE trainer ===\n"
        "Data            : ../nnue_data/n1_100m.data\n"
        "Superbatches    : 1 to 10 (6104 batches of 16384)\n"
        "Layout          : (768x10 mirrored -> 256)x2 -> 1x8, SCReLU\n"
        "WDL / scale     : 0 / 400\n"
        "Learning rate   : cosine 0.001 -> 2.4300002e-6\n"
        "\x1b[36mBeginning Training\x1b[0m\n"
    )

    def test_the_trainer_header_is_parsed(self):
        h = nm.parse_trainer_log(self.LOG)
        self.assertEqual(h["data"], "n1_100m.data")
        self.assertEqual((h["superbatch_start"], h["superbatch_end"], h["batches_per_superbatch"]), (1, 10, 6104))
        self.assertEqual((h["hidden"], h["wdl"], h["eval_scale"]), (256, 0.0, 400.0))

    def test_net_manifest_hashes_the_checkpoint(self):
        with tempfile.TemporaryDirectory() as root:
            ck = os.path.join(root, "w00", "w00-10")
            os.makedirs(ck)
            with open(os.path.join(ck, "quantised.bin"), "wb") as f:
                f.write(b"net")
            log = os.path.join(root, "w00_run.log")
            write(log, self.LOG)
            m = nm.net_manifest(ck, log_path=log, set_sha256="abc")
            self.assertEqual(m["name"], "w00-10")
            self.assertEqual(m["quantised_sha256"], hashlib.sha256(b"net").hexdigest())
            self.assertEqual(m["training"]["wdl"], 0.0)
            self.assertEqual(m["set_sha256"], "abc")
            self.assertEqual(m["results"], [])

    def test_results_are_appended(self):
        m = {"kind": "net", "results": []}
        nm.add_result(m, "gauntlet", "40.5 % / 30.0 %", when="2026-11-12")
        self.assertEqual(m["results"], [{"kind": "gauntlet", "value": "40.5 % / 30.0 %", "date": "2026-11-12"}])


class Register(unittest.TestCase):
    def test_one_row_per_object(self):
        objs = [
            {"kind": "data", "name": "s33", "positions": 125, "games": 5, "complete": False, "settings": {"sample": 0.33}},
            {"kind": "set", "name": "x.data", "positions": 7, "sources": [{"name": "s33"}], "sha256": "ab" * 32},
            {"kind": "net", "name": "w00-10", "set_name": "x.data", "training": {"wdl": 0.0, "superbatch_end": 10},
             "quantised_sha256": "cd" * 32, "results": [{"kind": "gauntlet", "value": "40 %"}]},
        ]
        text = nm.render_register(objs)
        self.assertIn("| s33 |", text)
        self.assertIn("| x.data |", text)
        self.assertIn("| w00-10 |", text)
        self.assertIn("gauntlet: 40 %", text)


class MatchResults(unittest.TestCase):
    REF = ("1200 Partien gegen v0.52.0-NNUE (1s+150ms, gepaart): 15:32:44 games 1209 Elo -29.4 [-43.1, -15.8] "
           "LLR -3.25 guard -6.97 (min 1200 max 1200)")
    DIRECT = ("5000 Partien gegen all281w00 (1s+150ms, gepaart): 14:39:01 games 5005 Elo +6.1 [-0.4, +12.6] "
              "LLR +1.66 guard +1.02 (min 5000 max 5000)")

    def test_elo_interval_games_opponent_and_time_control_are_read(self):
        r = nm.parse_match(self.REF)
        self.assertEqual((r["elo"], r["lo"], r["hi"], r["games"]), (-29.4, -43.1, -15.8, 1209))
        self.assertEqual((r["opponent"], r["tc"]), ("v0.52.0-NNUE", "1s+150ms"))

    def test_a_positive_direct_comparison(self):
        r = nm.parse_match(self.DIRECT)
        self.assertEqual((r["elo"], r["lo"], r["hi"], r["opponent"]), (6.1, -0.4, 12.6, "all281w00"))

    def test_text_without_elo_is_no_match(self):
        self.assertIsNone(nm.parse_match("13,0 % / 16,5 % gegen v0.52.0-/v0.51.0-NNUE (je 100)"))

    def test_the_latest_reference_match_is_chosen(self):
        net = {"results": [{"kind": "match", "value": self.DIRECT},
                           {"kind": "match", "value": self.REF.replace("Elo -29.4", "Elo -30.0")},
                           {"kind": "match", "value": self.REF}]}
        self.assertEqual(nm.reference_match(net, "v0.52.0-NNUE")["elo"], -29.4)
        self.assertIsNone(nm.reference_match(net, "v0.99.0-NNUE"))


class NetOverview(unittest.TestCase):
    @staticmethod
    def net(name, elo=None, created="2026-11-13T10:00:00", **extra):
        results = []
        if elo is not None:
            results.append({"kind": "match", "value": f"gegen v0.52.0-NNUE (1s+150ms): games 1200 Elo {elo:+.1f} "
                                                      f"[{elo - 14:+.1f}, {elo + 14:+.1f}]"})
        return {"kind": "net", "name": name, "checkpoint_modified": created, "set_name": "m187.data",
                "training": {"wdl": 0.0, "superbatch_end": 19, "hidden": 256}, "results": results, **extra}

    def test_rows_are_sorted_by_elo_and_unmeasured_nets_come_last(self):
        objs = [self.net("weak", -80.0), self.net("old"), self.net("best", -7.5), {"kind": "set", "name": "x"}]
        self.assertEqual([r["name"] for r in nm.net_rows(objs, "v0.52.0-NNUE")], ["best", "weak", "old"])

    def test_the_table_shows_date_elo_summary_and_other_measurements(self):
        net = self.net("allrndw00-28", -3.0, created="2026-11-15T09:00:00", summary="Buchdaten durch r3a ersetzt")
        net["results"].append({"kind": "match", "value": MatchResults.DIRECT})
        net["results"].append({"kind": "offline", "value": "Korr. 0,94"})
        text = nm.render_nets(nm.net_rows([net], "v0.52.0-NNUE"), "v0.52.0-NNUE")
        for part in ("allrndw00-28", "2026-11-15", "-3.0 [-17.0, +11.0]", "Buchdaten durch r3a ersetzt",
                     "vs all281w00 +6.1 [-0.4, +12.6]"):
            self.assertIn(part, text)
        self.assertNotIn("Korr. 0,94", text)
        self.assertIn("Korr. 0,94", nm.render_nets(nm.net_rows([net], "v0.52.0-NNUE"), "v0.52.0-NNUE", True))

    def test_the_superbatch_is_the_checkpoint_not_the_planned_run_end(self):
        net = self.net("n1i-10")
        net["training"]["superbatch_end"] = 20
        self.assertEqual(nm.net_rows([net], "v0.52.0-NNUE")[0]["sb"], 10)

    def test_gauntlets_are_shown_for_nets_without_a_reference_match(self):
        net = self.net("w00-10")
        net["results"].append({"kind": "gauntlet", "value": "40,5 % / 30,0 % gegen v0.52.0-/v0.51.0-NNUE (je 100)"})
        self.assertIn("gauntlet 40,5 % / 30,0 % gegen v0.52.0-/v0.51.0-NNUE",
                      nm.render_nets(nm.net_rows([net], "v0.52.0-NNUE"), "v0.52.0-NNUE"))

    def test_the_register_has_date_elo_and_summary(self):
        text = nm.render_register([self.net("m187w02-19", -29.4, summary="WDL 0,2")])
        for part in ("2026-11-13", "-29.4", "WDL 0,2"):
            self.assertIn(part, text)

    def test_describe_sets_the_summary(self):
        with tempfile.TemporaryDirectory() as ck:
            nm.write_json(os.path.join(ck, "MANIFEST.json"), {"kind": "net", "name": "x"})
            nm.main(["describe", ck, "Erstes Netz"])
            self.assertEqual(nm.read_json(os.path.join(ck, "MANIFEST.json"))["summary"], "Erstes Netz")


class OfflineResults(unittest.TestCase):
    """`offline` reads a `rip-netcheck eval --json` report into the manifests of the networks it scored."""

    @staticmethod
    def report(data, nets):
        groups = lambda mse: {"all": {"n": 2000000, "mae_cp": 133.4, "score_mse": mse, "result_xent": 0.5104,
                                      "wdl_mse": {"0.0": mse, "0.2": mse * 1.8, "0.5": mse * 5.9},
                                      "corr": 0.9628}}
        return {"tool": "rip-netcheck", "engine": "0.61.0", "hidden": 512, "data": data, "limit": None,
                "skipped_lines": 0,
                "nets": [{"name": os.path.basename(ck), "path": os.path.join(ck, "quantised.bin"),
                          "fnv": "f9b654b8", "groups": groups(mse)} for ck, mse in nets]}

    def setUp(self):
        self.root = tempfile.TemporaryDirectory()
        self.ck = os.path.join(self.root.name, "a-10")
        self.bare = os.path.join(self.root.name, "pad")
        os.makedirs(self.ck)
        os.makedirs(self.bare)
        nm.write_json(os.path.join(self.ck, "MANIFEST.json"), {"kind": "net", "name": "a-10", "results": []})
        self.json = os.path.join(self.root.name, "eval.json")

    def tearDown(self):
        self.root.cleanup()

    def run_offline(self, data, nets):
        nm.write_json(self.json, self.report(data, nets))
        return nm.main(["offline", self.json, "--date", "2026-12-02"])

    def results(self):
        return nm.read_json(os.path.join(self.ck, "MANIFEST.json"))["results"]

    def test_the_overall_metrics_become_an_m1_result_with_the_test_set_named(self):
        self.run_offline("/x/holdout/m1_test_2m.txt", [(self.ck, 0.0053)])
        (r,) = self.results()
        self.assertEqual((r["kind"], r["date"], r["data"]), ("m1", "2026-12-02", "m1_test_2m.txt"))
        self.assertAlmostEqual(r["metrics"]["wdl0.5"], 0.0053 * 5.9)
        for part in ("wdl0.5×1000 31.27", "score_mse×1000 5.30", "MAE 133.4 cp", "n 2000000", "m1_test_2m.txt"):
            self.assertIn(part, r["value"])

    def test_a_rerun_on_the_same_test_set_replaces_the_result_and_another_set_adds_one(self):
        self.run_offline("/x/m1_test_2m.txt", [(self.ck, 0.0060)])
        self.run_offline("/x/m1_test_2m.txt", [(self.ck, 0.0053)])
        self.run_offline("/x/m1_test.txt", [(self.ck, 0.0054)])
        self.assertEqual([(r["data"], round(r["metrics"]["score_mse"], 4)) for r in self.results()],
                         [("m1_test_2m.txt", 0.0053), ("m1_test.txt", 0.0054)])

    def test_a_network_without_a_manifest_is_skipped(self):
        self.assertEqual(self.run_offline("/x/m1_test_2m.txt", [(self.ck, 0.0053), (self.bare, 0.0053)]), 0)
        self.assertFalse(os.path.exists(os.path.join(self.bare, "MANIFEST.json")))
        self.assertEqual(len(self.results()), 1)

    def test_the_overview_shows_the_wdl05_loss_on_the_sample(self):
        self.run_offline("/x/m1_test.txt", [(self.ck, 0.0099)])
        self.run_offline("/x/m1_test_2m.txt", [(self.ck, 0.0053)])
        net = nm.read_json(os.path.join(self.ck, "MANIFEST.json"))
        net["training"] = {}
        text = nm.render_nets(nm.net_rows([net], "v0.52.0-NNUE"), "v0.52.0-NNUE")
        self.assertIn("M1 wdl0.5", text)
        self.assertIn("31.27", text)
        self.assertNotIn("m1:", text)  # the full line only with --all


class JsonRoundTrip(unittest.TestCase):
    def test_write_and_read(self):
        with tempfile.TemporaryDirectory() as root:
            path = os.path.join(root, "MANIFEST.json")
            nm.write_json(path, {"kind": "data", "schema": nm.SCHEMA})
            self.assertEqual(json.loads(read(path))["schema"], nm.SCHEMA)


if __name__ == "__main__":
    unittest.main()
