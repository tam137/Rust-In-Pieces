//! The groups a test position is counted under, so that a network's error can be broken down by
//! material configuration (roadmap `task.md` 9.4). A position belongs to `all`, to exactly one
//! output bucket, to exactly one queen class, and to any number of the configuration groups.

use crate::model::{
    BLACK_BISHOP, BLACK_KNIGHT, BLACK_PAWN, BLACK_QUEEN, BLACK_ROOK, Board, WHITE_BISHOP,
    WHITE_KNIGHT, WHITE_PAWN, WHITE_QUEEN, WHITE_ROOK,
};
use crate::nnue_service::{NNUE_OUTPUT_BUCKETS, NNUEService};

/// Search scores at least this large (centipawns) with a drawn game are the fortress candidates.
pub const DRAWN_BIG_SCORE_CP: i32 = 300;

/// The group names around the output buckets. The `queen-buckets` build has four more buckets
/// (roadmap 9.2): `bucket8`-`bucket11` are buckets 2-5 with a queen on the board.
macro_rules! group_names {
    ($($bucket:literal),*) => {
        [
            "all",
            $($bucket,)*
            "queens_none",
            "queens_one_side",
            "queens_both",
            "opposite_bishops",
            "rook_ending",
            "rook_ending_rook_pawn",
            "pawn_ending",
            "rook_against_minor",
            "drawn_big_score",
        ]
    };
}

/// Every group, in report order. Index into this list is the group's id.
#[cfg(not(feature = "queen-buckets"))]
pub const GROUP_NAMES: [&str; 1 + NNUE_OUTPUT_BUCKETS + 3 + 6] = group_names!(
    "bucket0", "bucket1", "bucket2", "bucket3", "bucket4", "bucket5", "bucket6", "bucket7"
);
#[cfg(all(feature = "queen-buckets", not(feature = "endgame-buckets")))]
pub const GROUP_NAMES: [&str; 1 + NNUE_OUTPUT_BUCKETS + 3 + 6] = group_names!(
    "bucket0", "bucket1", "bucket2", "bucket3", "bucket4", "bucket5", "bucket6", "bucket7",
    "bucket8", "bucket9", "bucket10", "bucket11"
);
/// `endgame-buckets` (roadmap 9.2b): `bucket12`-`bucket15` are bucket 1 with rooks only, minor
/// pieces only, pawns only and a queen.
#[cfg(feature = "endgame-buckets")]
pub const GROUP_NAMES: [&str; 1 + NNUE_OUTPUT_BUCKETS + 3 + 6] = group_names!(
    "bucket0", "bucket1", "bucket2", "bucket3", "bucket4", "bucket5", "bucket6", "bucket7",
    "bucket8", "bucket9", "bucket10", "bucket11", "bucket12", "bucket13", "bucket14", "bucket15"
);

const ALL: usize = 0;
const BUCKET0: usize = 1;
const QUEENS_NONE: usize = BUCKET0 + NNUE_OUTPUT_BUCKETS;
const QUEENS_ONE_SIDE: usize = QUEENS_NONE + 1;
const QUEENS_BOTH: usize = QUEENS_NONE + 2;
const OPPOSITE_BISHOPS: usize = QUEENS_NONE + 3;
const ROOK_ENDING: usize = OPPOSITE_BISHOPS + 1;
const ROOK_ENDING_ROOK_PAWN: usize = OPPOSITE_BISHOPS + 2;
const PAWN_ENDING: usize = OPPOSITE_BISHOPS + 3;
const ROOK_AGAINST_MINOR: usize = OPPOSITE_BISHOPS + 4;
const DRAWN_BIG_SCORE: usize = OPPOSITE_BISHOPS + 5;

pub const GROUP_COUNT: usize = GROUP_NAMES.len();

/// Squares of the a- and h-file (index `rank * 8 + file`).
const ROOK_FILES: u64 = 0x8181_8181_8181_8181;
/// Squares with an even `rank + file` (a1, c1, ... the dark squares).
const DARK_SQUARES: u64 = 0xAA55_AA55_AA55_AA55;

/// The ids of the groups the position belongs to; `score` and `result` are the record's labels
/// (White's point of view).
pub fn groups_of(board: &Board, score: i32, result: f64) -> Vec<usize> {
    let bb = &board.bitboards;
    let count = |i: usize| bb[i].count_ones();
    let (wq, bq) = (count(WHITE_QUEEN), count(BLACK_QUEEN));
    let (wr, br) = (count(WHITE_ROOK), count(BLACK_ROOK));
    let (wminor, bminor) = (
        count(WHITE_BISHOP) + count(WHITE_KNIGHT),
        count(BLACK_BISHOP) + count(BLACK_KNIGHT),
    );

    let mut groups = vec![ALL, BUCKET0 + NNUEService::get_output_bucket(board)];
    groups.push(match (wq > 0, bq > 0) {
        (false, false) => QUEENS_NONE,
        (true, true) => QUEENS_BOTH,
        _ => QUEENS_ONE_SIDE,
    });

    if count(WHITE_BISHOP) == 1 && count(BLACK_BISHOP) == 1 {
        let white_dark = bb[WHITE_BISHOP] & DARK_SQUARES != 0;
        let black_dark = bb[BLACK_BISHOP] & DARK_SQUARES != 0;
        if white_dark != black_dark {
            groups.push(OPPOSITE_BISHOPS);
        }
    }
    let no_queens_or_minors = wq + bq + wminor + bminor == 0;
    if no_queens_or_minors && wr > 0 && br > 0 {
        groups.push(ROOK_ENDING);
        if (bb[WHITE_PAWN] | bb[BLACK_PAWN]) & ROOK_FILES != 0 {
            groups.push(ROOK_ENDING_ROOK_PAWN);
        }
    }
    if no_queens_or_minors && wr + br == 0 {
        groups.push(PAWN_ENDING);
    }
    if wq + bq == 0
        && ((wr == br + 1 && bminor > wminor) || (br == wr + 1 && wminor > bminor))
    {
        groups.push(ROOK_AGAINST_MINOR);
    }
    if result == 0.5 && score.abs() >= DRAWN_BIG_SCORE_CP {
        groups.push(DRAWN_BIG_SCORE);
    }
    groups
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fen_service::FenService;

    fn names(fen: &str, score: i32, result: f64) -> Vec<&'static str> {
        groups_of(&FenService.set_fen(fen), score, result).into_iter().map(|g| GROUP_NAMES[g]).collect()
    }

    #[test]
    fn the_start_position_is_in_the_last_bucket_with_both_queens() {
        let start = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";
        assert_eq!(names(start, 20, 0.5), ["all", "bucket7", "queens_both"]);
    }

    #[test]
    fn opposite_coloured_bishops_are_told_from_same_coloured_ones() {
        // c1 is dark, f8 is dark; c8 is light.
        assert!(names("2b1k3/4p3/8/8/8/8/4P3/2B1K3 w - - 0 1", 0, 0.5).contains(&"opposite_bishops"));
        assert!(!names("5bk1/4p3/8/8/8/8/4P3/2B1K3 w - - 0 1", 0, 0.5).contains(&"opposite_bishops"));
        // Two bishops on one side is no opposite-bishop ending.
        assert!(!names("2b1k3/8/8/8/8/8/8/2BBK3 w - - 0 1", 0, 0.5).contains(&"opposite_bishops"));
    }

    #[test]
    fn rook_endings_need_a_rook_each_and_nothing_else_but_pawns() {
        // Six pieces: bucket 1, or with `endgame-buckets` its rook-ending bucket 12.
        let bucket = if cfg!(feature = "endgame-buckets") { "bucket12" } else { "bucket1" };
        assert_eq!(names("r3k3/4p3/8/8/8/8/4P3/R3K3 w - - 0 1", 0, 0.5),
            ["all", bucket, "queens_none", "rook_ending"]);
        assert!(names("r3k3/p7/8/8/8/8/4P3/R3K3 w - - 0 1", 0, 0.5).contains(&"rook_ending_rook_pawn"));
        assert!(names("r3k3/7p/8/8/8/8/4P3/R3K3 w - - 0 1", 0, 0.5).contains(&"rook_ending_rook_pawn"));
        assert!(!names("r3k3/4p3/8/8/8/8/4P3/R3KN2 w - - 0 1", 0, 0.5).contains(&"rook_ending"));
        assert!(!names("4k3/4p3/8/8/8/8/4P3/R3K3 w - - 0 1", 0, 0.5).contains(&"rook_ending"));
    }

    #[test]
    fn pawn_endings_have_kings_and_pawns_only() {
        assert!(names("4k3/4p3/8/8/8/8/4P3/4K3 w - - 0 1", 0, 0.5).contains(&"pawn_ending"));
        assert!(!names("4k3/4p3/8/8/8/8/4P3/R3K3 w - - 0 1", 0, 0.5).contains(&"pawn_ending"));
    }

    #[test]
    fn queen_against_no_queen_is_the_queens_one_side_class_and_counted_once() {
        assert_eq!(names("r3k3/8/8/8/8/8/8/3QK3 b - - 0 1", 0, 0.5), ["all", "bucket0", "queens_one_side"]);
        assert_eq!(names("3qk3/8/8/8/8/8/8/3QK3 w - - 0 1", 0, 0.5), ["all", "bucket0", "queens_both"]);
        let mut unique = GROUP_NAMES.to_vec();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), GROUP_COUNT);
    }

    #[test]
    fn the_exchange_is_a_rook_against_a_minor_piece() {
        assert!(names("4k3/4n3/8/8/8/8/8/R3K3 w - - 0 1", 0, 0.5).contains(&"rook_against_minor"));
        assert!(names("r3k3/8/8/8/8/8/8/2B1K3 w - - 0 1", 0, 0.5).contains(&"rook_against_minor"));
        // Rook against nothing, or with queens on the board, is not counted.
        assert!(!names("4k3/8/8/8/8/8/8/R3K3 w - - 0 1", 0, 0.5).contains(&"rook_against_minor"));
        assert!(!names("3qk3/4n3/8/8/8/8/8/R2QK3 w - - 0 1", 0, 0.5).contains(&"rook_against_minor"));
    }

    #[test]
    fn a_large_score_in_a_drawn_game_is_a_fortress_candidate() {
        let fen = "4k3/8/8/8/8/8/8/R3K3 w - - 0 1";
        assert!(names(fen, 300, 0.5).contains(&"drawn_big_score"));
        assert!(names(fen, -450, 0.5).contains(&"drawn_big_score"));
        assert!(!names(fen, 299, 0.5).contains(&"drawn_big_score"));
        assert!(!names(fen, 600, 1.0).contains(&"drawn_big_score"));
    }

    #[test]
    fn every_position_has_exactly_one_bucket_and_one_queen_class() {
        for fen in crate::netcheck::metrics::tests::SAMPLE_FENS {
            let g = names(fen, 0, 0.5);
            assert_eq!(g.iter().filter(|n| n.starts_with("bucket")).count(), 1, "{fen}");
            assert_eq!(g.iter().filter(|n| n.starts_with("queens_")).count(), 1, "{fen}");
            assert_eq!(g[0], "all");
        }
    }
}
