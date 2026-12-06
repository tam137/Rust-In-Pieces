//! Syzygy endgame tablebases through the vendored Fathom prober (`third_party/fathom`, MIT).
//!
//! The tables are loaded once per process with [`init`] (UCI option `SyzygyPath`, `rip-datagen`
//! key `syzygy_path`); until then every probe returns `None` and the engine searches exactly as
//! without tables. Fathom numbers the squares a1 = 0 ... h8 = 63, as `Board` does.
//!
//! - [`probe_wdl`]: win / draw / loss of a position with at most [`largest`] pieces, no castling
//!   right and a fresh fifty-move counter (the move into it was a capture or a pawn move). Thread
//!   safe; the search and every `rip-datagen` thread call it.
//! - [`probe_root`]: the best move by distance to zeroing (DTZ), which keeps the result and
//!   respects the fifty-move rule. Not thread safe in Fathom, so it is serialised here.

use std::ffi::CString;
use std::os::raw::c_char;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::model::{
    BLACK_BISHOP, BLACK_KING, BLACK_KNIGHT, BLACK_PAWN, BLACK_QUEEN, BLACK_ROOK, Board,
    WHITE_BISHOP, WHITE_KING, WHITE_KNIGHT, WHITE_PAWN, WHITE_QUEEN, WHITE_ROOK,
};

unsafe extern "C" {
    fn tb_init(path: *const c_char) -> bool;
    static TB_LARGEST: u32;
    fn tb_probe_wdl_impl(
        white: u64, black: u64, kings: u64, queens: u64, rooks: u64, bishops: u64, knights: u64,
        pawns: u64, ep: u32, turn: bool,
    ) -> u32;
    fn tb_probe_root_impl(
        white: u64, black: u64, kings: u64, queens: u64, rooks: u64, bishops: u64, knights: u64,
        pawns: u64, rule50: u32, ep: u32, turn: bool, results: *mut u32,
    ) -> u32;
}

const TB_RESULT_FAILED: u32 = 0xFFFF_FFFF;

/// Score of a tablebase win at ply 0, side-to-move-relative; the search returns
/// `TB_WIN_SCORE - ply`. Above every evaluation and below the mate scores
/// (`model::MATE_SCORE_THRESHOLD`), so a real mate is still preferred and the Transposition Table
/// keeps treating it as an ordinary score.
pub const TB_WIN_SCORE: i16 = 28_000;
/// Scores this large or larger come from a tablebase (or a mate): no evaluation reaches them.
pub const TB_WIN_IN_MAX_PLY: i16 = TB_WIN_SCORE - crate::search_service::MAX_PLY as i16;

/// Largest piece count the loaded tables cover; 0 while none are loaded.
static LARGEST: AtomicU32 = AtomicU32::new(0);
/// Serialises `tb_init` and `tb_probe_root_impl`, which Fathom does not make thread safe.
static FATHOM: Mutex<()> = Mutex::new(());

/// The game-theoretical value of a position for the side to move. `CursedWin` and `BlessedLoss`
/// are a win and a loss that the fifty-move rule turns into a draw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wdl {
    Loss,
    BlessedLoss,
    Draw,
    CursedWin,
    Win,
}

impl Wdl {
    fn from_fathom(value: u32) -> Option<Self> {
        Some(match value {
            0 => Wdl::Loss,
            1 => Wdl::BlessedLoss,
            2 => Wdl::Draw,
            3 => Wdl::CursedWin,
            4 => Wdl::Win,
            _ => return None,
        })
    }

    /// The value under the fifty-move rule, as games are adjudicated: +1 win, 0 draw, -1 loss.
    pub fn signum(self) -> i8 {
        match self {
            Wdl::Win => 1,
            Wdl::Loss => -1,
            Wdl::BlessedLoss | Wdl::Draw | Wdl::CursedWin => 0,
        }
    }
}

/// The DTZ-best root move: from, to (a1 = 0) and the promotion piece (0 none, 1 queen, 2 rook,
/// 3 bishop, 4 knight - Fathom's numbering), with the position's value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RootMove {
    pub from: u8,
    pub to: u8,
    pub promotion: u8,
    pub wdl: Wdl,
    pub dtz: u32,
}

/// Loads the tables below `path` (several directories separated by `:`); an empty path unloads
/// them. Returns the largest piece count covered, 0 when nothing was found.
pub fn init(path: &str) -> Result<u32, String> {
    let _guard = FATHOM.lock().unwrap_or_else(|e| e.into_inner());
    let c_path = CString::new(path).map_err(|_| "SyzygyPath contains a NUL byte".to_string())?;
    // SAFETY: Fathom copies the path; the guard keeps every other Fathom call out meanwhile.
    let ok = unsafe { tb_init(c_path.as_ptr()) };
    // SAFETY: TB_LARGEST is written by tb_init only, which the guard serialises.
    let largest = if ok { unsafe { TB_LARGEST } } else { 0 };
    LARGEST.store(largest, Ordering::Release);
    if ok { Ok(largest) } else { Err(format!("cannot load Syzygy tables from {path:?}")) }
}

/// Largest piece count of the loaded tables, 0 without tables.
#[inline(always)]
pub fn largest() -> u32 {
    LARGEST.load(Ordering::Relaxed)
}

/// Fathom's bitboards of a position: white, black, kings, queens, rooks, bishops, knights, pawns.
fn bitboards(board: &Board) -> [u64; 8] {
    let bb = &board.bitboards;
    [
        board.white_pieces,
        board.black_pieces,
        bb[WHITE_KING] | bb[BLACK_KING],
        bb[WHITE_QUEEN] | bb[BLACK_QUEEN],
        bb[WHITE_ROOK] | bb[BLACK_ROOK],
        bb[WHITE_BISHOP] | bb[BLACK_BISHOP],
        bb[WHITE_KNIGHT] | bb[BLACK_KNIGHT],
        bb[WHITE_PAWN] | bb[BLACK_PAWN],
    ]
}

fn castling(board: &Board) -> bool {
    board.white_possible_to_castle_long
        || board.white_possible_to_castle_short
        || board.black_possible_to_castle_long
        || board.black_possible_to_castle_short
}

fn en_passant(board: &Board) -> u32 {
    if board.field_for_en_passante >= 0 { board.field_for_en_passante as u32 } else { 0 }
}

/// Whether the tables cover the position: few enough pieces and no castling right.
#[inline(always)]
pub fn covers(board: &Board) -> bool {
    let largest = largest();
    largest != 0 && board.occupied.count_ones() <= largest && !castling(board)
}

/// Win / draw / loss for the side to move. The caller guarantees a fresh fifty-move counter (a
/// WDL table answers for a position just after a capture or a pawn move); `None` when the tables
/// do not cover the position or the probe failed.
pub fn probe_wdl(board: &Board) -> Option<Wdl> {
    if !covers(board) {
        return None;
    }
    let [w, b, k, q, r, bi, n, p] = bitboards(board);
    // SAFETY: plain values in, a code out; Fathom's WDL probe is thread safe.
    let result = unsafe {
        tb_probe_wdl_impl(w, b, k, q, r, bi, n, p, en_passant(board), board.white_to_move)
    };
    if result == TB_RESULT_FAILED { None } else { Wdl::from_fathom(result) }
}

/// The DTZ-best move of a covered position with `rule50` half-moves since the last capture or
/// pawn move; `None` when not covered, failed, or the side to move has no move (mate, stalemate).
pub fn probe_root(board: &Board, rule50: u32) -> Option<RootMove> {
    if !covers(board) {
        return None;
    }
    let [w, b, k, q, r, bi, n, p] = bitboards(board);
    let _guard = FATHOM.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: no results array is passed (NULL); the guard serialises the non-thread-safe call.
    let result = unsafe {
        tb_probe_root_impl(
            w, b, k, q, r, bi, n, p, rule50, en_passant(board), board.white_to_move,
            std::ptr::null_mut(),
        )
    };
    if result == TB_RESULT_FAILED {
        return None;
    }
    let from = ((result >> 10) & 0x3F) as u8;
    let to = ((result >> 4) & 0x3F) as u8;
    if from == 0 && to == 0 {
        return None; // checkmate or stalemate: no move to suggest
    }
    Some(RootMove {
        from,
        to,
        promotion: ((result >> 16) & 0x7) as u8,
        wdl: Wdl::from_fathom(result & 0xF)?,
        dtz: result >> 20,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::fen_service::FenService;

    #[test]
    fn fathom_bitboards_follow_the_board() {
        let board = FenService.set_fen("4k3/8/8/8/8/8/4P3/R3K2N w - - 0 1");
        let [w, b, k, q, r, bi, n, p] = bitboards(&board);
        let sq = |name: &str| {
            let bytes = name.as_bytes();
            1u64 << ((bytes[1] - b'1') * 8 + (bytes[0] - b'a'))
        };
        assert_eq!(k, sq("e1") | sq("e8"));
        assert_eq!(r, sq("a1"));
        assert_eq!(n, sq("h1"));
        assert_eq!(p, sq("e2"));
        assert_eq!((q, bi), (0, 0));
        assert_eq!(w, sq("a1") | sq("e1") | sq("h1") | sq("e2"));
        assert_eq!(b, sq("e8"));
    }

    #[test]
    fn without_tables_nothing_is_covered() {
        // No test calls `init` outside the `#[ignore]` ones, which run in their own process.
        if largest() == 0 {
            let board = FenService.set_fen("4k3/8/8/8/8/8/8/3QK3 w - - 0 1");
            assert!(!covers(&board));
            assert_eq!(probe_wdl(&board), None);
            assert_eq!(probe_root(&board, 0), None);
        }
    }

    #[test]
    fn the_fifty_move_values_count_as_draws() {
        assert_eq!(
            [Wdl::Loss, Wdl::BlessedLoss, Wdl::Draw, Wdl::CursedWin, Wdl::Win].map(Wdl::signum),
            [-1, 0, 0, 0, 1]
        );
    }

    /// The tables of `SYZYGY_PATH` (3-5 pieces): `SYZYGY_PATH=<dir> cargo test --release -- --ignored syzygy`.
    /// Only with `--ignored`: loaded tables are global to the test process and would change the
    /// search of the ordinary tests running beside them.
    /// Loads them once per test process: a second `tb_init` while another test probes would pull
    /// the tables away under it.
    pub(crate) fn load() -> bool {
        static LOADED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *LOADED.get_or_init(|| match std::env::var("SYZYGY_PATH") {
            Ok(path) => {
                assert_eq!(init(&path), Ok(5), "expected the 3-5 piece tables in {path}");
                true
            }
            Err(_) => {
                eprintln!("SYZYGY_PATH is not set");
                false
            }
        })
    }

    #[test]
    #[ignore = "needs the Syzygy tables in SYZYGY_PATH"]
    fn syzygy_known_positions() {
        if !load() {
            return;
        }
        let wdl = |fen: &str| probe_wdl(&FenService.set_fen(fen));
        // KQ v K: win for the queen side, loss for the bare king.
        assert_eq!(wdl("4k3/8/8/8/8/8/8/3QK3 w - - 0 1"), Some(Wdl::Win));
        assert_eq!(wdl("4k3/8/8/8/8/8/8/3QK3 b - - 0 1"), Some(Wdl::Loss));
        // KR v KR: draw.
        assert_eq!(wdl("1r2k3/8/8/8/8/8/8/R5K1 w - - 0 1"), Some(Wdl::Draw));
        // KP v K: the rook pawn with the defending king in front is a draw, a central pawn with
        // the king ahead of it a win.
        assert_eq!(wdl("k7/8/8/8/8/8/P7/K7 w - - 0 1"), Some(Wdl::Draw));
        assert_eq!(wdl("4k3/8/8/8/8/4K3/4P3/8 w - - 0 1"), Some(Wdl::Win));
        // KNN v K with the kings in the centre: no forced mate, a draw.
        assert_eq!(wdl("8/8/3k4/8/8/3K4/8/1NN5 w - - 0 1"), Some(Wdl::Draw));
        // Castling rights are never covered; six pieces are not either.
        assert_eq!(wdl("r3k3/8/8/8/8/8/8/R3K3 w Qq - 0 1"), None);
        assert_eq!(wdl("r3k3/p7/8/8/8/8/P7/R3K2N w - - 0 1"), None);
    }

    #[test]
    #[ignore = "needs the Syzygy tables in SYZYGY_PATH"]
    fn syzygy_root_move_keeps_the_win() {
        if !load() {
            return;
        }
        // KQ v K: the suggested move must keep the win.
        let mut board = FenService.set_fen("4k3/8/8/8/8/8/8/3QK3 w - - 0 1");
        let root = probe_root(&board, 0).expect("a covered position");
        assert_eq!(root.wdl, Wdl::Win);
        let mv = crate::notation_util::NotationUtil::get_turn_from_notation(&format!(
            "{}{}",
            square_name(root.from),
            square_name(root.to)
        ));
        board.do_move(&mv);
        // After the move the bare king's side is lost; a quiet move needs the WDL probe's fresh
        // counter only for the table lookup itself, which is position-based.
        assert_eq!(probe_wdl(&board), Some(Wdl::Loss));
        // Mate on the board: no move to suggest.
        let mated = FenService.set_fen("4k3/4Q3/4K3/8/8/8/8/8 b - - 0 1");
        assert_eq!(probe_root(&mated, 0), None);
    }

    fn square_name(sq: u8) -> String {
        format!("{}{}", (b'a' + sq % 8) as char, (b'1' + sq / 8) as char)
    }
}
