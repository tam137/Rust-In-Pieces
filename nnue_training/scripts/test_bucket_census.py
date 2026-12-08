#!/usr/bin/env python3
"""Tests of bucket_census.py: records are built as bulletformat's `ChessBoard::from_str` builds them."""
import os
import struct
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import bucket_census as bc  # noqa: E402


def record(fen, score=0, result=1):
    """32-byte ChessBoard of `fen` (side to move's view), as bulletformat 1.8 encodes it."""
    board, stm = fen.split()[:2]
    black = stm == "b"
    squares = {}
    for i, row in enumerate(board.split("/")):
        col = 0
        for ch in row:
            if ch.isdigit():
                col += int(ch)
                continue
            piece = "PNBRQKpnbrqk".index(ch)
            piece = (piece // 6) << 3 | (piece % 6)
            sq = 8 * i + col
            if black:
                piece ^= 8
                sq ^= 56
            squares[sq] = piece
            col += 1
    # The census needs only the piece count and the nibbles in ascending square order; the exact
    # square numbering of bulletformat does not matter for it (checked against bullet-utils).
    occ = 0
    for sq in squares:
        occ |= 1 << sq
    pcs = bytearray(16)
    for idx, sq in enumerate(sorted(squares)):
        pcs[idx // 2] |= squares[sq] << (4 * (idx & 1))
    return struct.pack("<Q", occ) + bytes(pcs) + struct.pack("<hBBB", score, result, 0, 0) + bytes(3)


class Census(unittest.TestCase):
    def test_queen_classes_are_seen_from_the_side_to_move(self):
        cases = [
            ("4k3/8/8/8/8/8/8/4K3 w - - 0 1", 2, "none"),
            ("3qk3/8/8/8/8/8/8/3QK3 w - - 0 1", 4, "both"),
            ("4k3/8/8/8/8/8/8/3QK3 w - - 0 1", 3, "stm"),
            ("4k3/8/8/8/8/8/8/3QK3 b - - 0 1", 3, "opp"),
            ("3qk3/8/8/8/8/8/8/4K3 b - - 0 1", 3, "stm"),
            ("rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1", 32, "both"),
            ("rnb1kbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR b KQkq - 0 1", 31, "opp"),
        ]
        for fen, pieces, queen in cases:
            p, q, _, _ = bc.classify(record(fen))
            self.assertEqual((p, q), (pieces, queen), fen)

    def test_unused_nibbles_are_not_read_as_pawns_or_queens(self):
        # Zero nibbles beyond the piece count would read as own pawns; a 4 there would be a queen.
        rec = bytearray(record("4k3/8/8/8/8/8/8/4K3 w - - 0 1"))
        rec[8 + 5] = 0x44
        self.assertEqual(bc.classify(bytes(rec))[:2], (2, "none"))

    def test_endgame_classes_by_material_type(self):
        cases = [
            ("4k3/p7/8/8/8/8/P7/4K3 w - - 0 1", (4, "pawns")),
            ("4k3/8/8/8/8/8/8/4K3 w - - 0 1", (2, "pawns")),
            ("r3k3/p7/8/8/8/8/P7/R3K3 b - - 0 1", (6, "rooks")),
            ("4k3/p4n2/8/8/8/8/P7/2B1K3 w - - 0 1", (6, "minors")),
            ("r3k3/p7/8/8/8/8/P7/2B1K3 w - - 0 1", (6, "rooks_minors")),
            ("3qk3/8/8/8/8/8/8/R3K3 w - - 0 1", (4, "queens")),
        ]
        for fen, expected in cases:
            self.assertEqual(bc.endgame_class(record(fen)), expected, fen)
        self.assertIsNone(bc.endgame_class(record("rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1")))

    def test_buckets_match_material_count_8(self):
        self.assertEqual([bc.bucket(p) for p in (2, 5, 6, 9, 10, 29, 30, 32)], [0, 0, 1, 1, 2, 6, 7, 7])

    def test_census_counts_draws_and_samples_blocks(self):
        recs = [record("3qk3/8/8/8/8/8/8/3QK3 w - - 0 1", 50, 1)] * 6 + \
               [record("4k3/8/8/8/8/8/8/4K3 w - - 0 1", -20, 2)] * 4
        with tempfile.NamedTemporaryFile(suffix=".data", delete=False) as f:
            f.write(b"".join(recs))
        try:
            total, counts = bc.census(f.name, 100, 100)
            self.assertEqual(total, 10)
            self.assertEqual(counts[(4, "both")], [6, 6, 300])
            self.assertEqual(counts[(2, "none")], [4, 0, 80])
            total, counts = bc.census(f.name, 2, 1)  # records 0 and 5
            self.assertEqual(sum(c[0] for c in counts.values()), 2)
            self.assertIn("sampled positions: 2", bc.report(counts))
        finally:
            os.unlink(f.name)



def king_record(ksq, opp_ksq):
    """A record that only carries the two king squares (bytes 27 and 28), each in its own side's
    view with a1 = 0, as bulletformat stores them (`ksq`, `opp_ksq`)."""
    return bytes(24) + struct.pack("<hBBB", 0, 1, ksq, opp_ksq) + bytes(3)


class KingCensus(unittest.TestCase):
    def test_half_board_square_is_mirrored_to_files_a_to_d(self):
        # e1 (4) mirrors to d1 = half-board index 3; h8 (63) to a8 = rank 7, file 0 -> 28.
        self.assertEqual(bc.half_board(4), 3)
        self.assertEqual(bc.half_board(3), 3)
        self.assertEqual(bc.half_board(63), 28)
        self.assertEqual(bc.half_board(0), 0)
        self.assertEqual(bc.half_board(9), 5)

    def test_both_kings_count_once_each(self):
        counts = bc.king_counts([king_record(6, 2), king_record(4, 60)])
        # g1 -> b1 (1), c1 (2), e1 -> d1 (3), e8 -> d8 (31)
        self.assertEqual(counts, {1: 1, 2: 1, 3: 1, 31: 1})

    def test_layouts_refine_the_current_ten_buckets(self):
        for name, layout in bc.KING_LAYOUTS.items():
            if name == "current":
                continue
            self.assertEqual(len(set(layout)), 16, name)
            for b in set(layout):
                parents = {bc.KING_LAYOUTS["current"][sq] for sq in range(32) if layout[sq] == b}
                self.assertEqual(len(parents), 1, (name, b))

if __name__ == "__main__":
    unittest.main()
