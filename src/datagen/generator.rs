//! The self-play game generator of `rip-datagen` (Matt-Magie step 102, stage A).
//!
//! A `Generator` plays games against itself and returns one line per recorded position in
//! bullet's text format, `fen | score | result`, score in centipawns and result (1.0 / 0.5 / 0.0)
//! both from White's point of view. Threads, files, logs and manifests are `runner`'s business.
//!
//! A game:
//! - opens with 8-12 plies that are random with probability 50 % each (search move otherwise);
//!   they are not recorded, and the game is dropped if the first searched position after them
//!   is already decided (|score| above the opening limit);
//! - continues with a soft node limit per move: iterative deepening stops after the iteration in
//!   which the limit is reached; a hard limit (a multiple of it by default) stops an exploding
//!   iteration inside, and the move of the last finished iteration is played;
//! - ends by mate, stalemate, threefold repetition, the fifty-move rule, insufficient material or
//!   the move limit, or is adjudicated: a win when |score| stays at or above the win threshold for
//!   several plies, a draw when |score| stays within the draw band for several plies late enough;
//! - records only quiet positions: not in check, best move neither capture nor promotion, no mate
//!   or tablebase score;
//! - with Syzygy tables (`syzygy_path`, rip-datagen 1.2.0) ends at the first position the tables
//!   cover, with the tables' result under the fifty-move rule; the search probes them as well.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32};

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

use crate::config::Config;
use crate::model::{
    BLACK_BISHOP, BLACK_KING, Board, EngineState, GameStatus, MATE_SCORE_THRESHOLD, MoveList,
    SearchContext, Stats, Turn, WHITE_BISHOP, WHITE_KING,
};
use crate::service::Service;

/// Settings of a data generation run.
#[derive(Debug, Clone, PartialEq)]
pub struct GameSettings {
    /// Seed of this generator's random numbers (one per thread, see `seeds::thread_seed`).
    pub seed: u64,
    /// Soft node limit per move, in visited positions (`Stats::calculated_nodes`, every move played
    /// in the main and the Quiescence Search); until v0.54.6-NNUE in generated moves, about six
    /// times as many (5.6 measured), so the old 5000 match about 1000 now - the default since the
    /// r6 run (Matt-Magie step 108).
    pub nodes: u64,
    /// Hard node limit per move: the running iteration stops when the move has visited this many
    /// positions, and the last finished iteration decides. 0 = `HARD_NODES_FACTOR` x `nodes`.
    pub hard_nodes: u64,
    pub random_plies_min: u32,
    pub random_plies_max: u32,
    /// Probability in percent that an opening ply is random.
    pub random_prob: u32,
    /// Drop the game if |score| exceeds this after the opening plies (centipawns).
    pub opening_limit: i16,
    pub win_cp: i16,
    pub win_plies: u32,
    pub draw_cp: i16,
    pub draw_from_move: i32,
    pub draw_plies: u32,
    /// Games are drawn at this full move number.
    pub max_moves: i32,
    pub hash_entries: usize,
    /// Share of the recordable positions that is written, in (0, 1]: fewer positions per game,
    /// so a data budget spreads over more independent games.
    pub sample: f64,
    /// Polyglot book for the opening; `None` keeps the random opening.
    pub book: Option<String>,
    /// Range of book plies per game (the book phase ends earlier when the book has no move).
    pub book_plies_min: u32,
    pub book_plies_max: u32,
    /// Range of random-phase plies after the book (random with `random_prob`, else searched).
    pub book_random_min: u32,
    pub book_random_max: u32,
    /// Syzygy tables (`syzygy_path`); the runner loads them once. `None` plays as before 1.2.0.
    pub syzygy_path: Option<String>,
}

impl Default for GameSettings {
    fn default() -> Self {
        Self {
            seed: 1,
            nodes: 1_000,
            hard_nodes: 0,
            random_plies_min: 8,
            random_plies_max: 12,
            random_prob: 50,
            opening_limit: 400,
            win_cp: 2_000,
            win_plies: 4,
            draw_cp: 10,
            draw_from_move: 40,
            draw_plies: 8,
            max_moves: 400,
            hash_entries: 1 << 20,
            sample: 0.33,
            book: None,
            book_plies_min: 4,
            book_plies_max: 16,
            book_random_min: 2,
            book_random_max: 4,
            syzygy_path: None,
        }
    }
}

/// The automatic hard node limit, in multiples of the soft one (Matt-Magie step 118).
pub const HARD_NODES_FACTOR: u64 = 32;

impl GameSettings {
    /// The hard node limit per move in visited positions.
    pub fn hard_limit(&self) -> u64 {
        if self.hard_nodes == 0 {
            self.nodes.saturating_mul(HARD_NODES_FACTOR)
        } else {
            self.hard_nodes
        }
    }
}

/// Mixed into the seed of the `--sample` generator so it differs from the game generator.
const SAMPLE_SEED_SALT: u64 = 0x5341_4d50_4c45_0001;

/// Loads a Polyglot opening book.
pub fn load_book(path: &str) -> Result<crate::polyglot::PolyglotBook, String> {
    let book =
        crate::polyglot::PolyglotBook::load(path).map_err(|e| format!("book {path}: {e}"))?;
    if book.len() == 0 {
        return Err(format!("book {path}: no entries"));
    }
    Ok(book)
}

/// Result of a finished game.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    WhiteWin,
    Draw,
    BlackWin,
}

impl Outcome {
    /// Result label of bullet's text format, from White's point of view.
    pub fn label(self) -> &'static str {
        match self {
            Outcome::WhiteWin => "1.0",
            Outcome::Draw => "0.5",
            Outcome::BlackWin => "0.0",
        }
    }
}

/// One line of training data.
pub fn format_line(fen: &str, score_white: i16, outcome: Outcome) -> String {
    format!("{fen} | {score_white} | {}", outcome.label())
}

/// Whether a searched position is recorded: quiet and with a centipawn score.
pub fn is_recordable(in_check: bool, best_move: &Turn, score_white: i16) -> bool {
    !in_check
        && best_move.capture == 0
        && !best_move.is_promotion()
        && score_white.abs() < MATE_SCORE_THRESHOLD
        && score_white.abs() < crate::syzygy::TB_WIN_IN_MAX_PLY
}

/// The result of a game that has reached a position the loaded Syzygy tables cover, by a capture
/// or a pawn move (`halfmove_clock` 0, the fresh counter a WDL table needs): the tables' value
/// under the fifty-move rule, so a cursed win and a blessed loss are draws. `None` otherwise.
pub fn tablebase_outcome(board: &Board, halfmove_clock: u32) -> Option<Outcome> {
    if halfmove_clock != 0 {
        return None;
    }
    let wdl = crate::syzygy::probe_wdl(board)?;
    Some(match (wdl.signum(), board.white_to_move) {
        (0, _) => Outcome::Draw,
        (1, true) | (-1, false) => Outcome::WhiteWin,
        _ => Outcome::BlackWin,
    })
}

/// Win and draw adjudication over consecutive searched plies.
#[derive(Debug, Clone)]
pub struct Adjudicator {
    win_cp: i16,
    win_plies: u32,
    draw_cp: i16,
    draw_from_move: i32,
    draw_plies: u32,
    /// Positive: plies in a row with White winning, negative: with Black winning.
    win_streak: i32,
    draw_streak: u32,
}

impl Adjudicator {
    pub fn new(cfg: &GameSettings) -> Self {
        Self {
            win_cp: cfg.win_cp,
            win_plies: cfg.win_plies,
            draw_cp: cfg.draw_cp,
            draw_from_move: cfg.draw_from_move,
            draw_plies: cfg.draw_plies,
            win_streak: 0,
            draw_streak: 0,
        }
    }

    /// Feeds the score of the position just searched (White's view) at full move `move_number`.
    pub fn observe(&mut self, score_white: i16, move_number: i32) -> Option<Outcome> {
        self.win_streak = if score_white >= self.win_cp {
            self.win_streak.max(0) + 1
        } else if score_white <= -self.win_cp {
            self.win_streak.min(0) - 1
        } else {
            0
        };
        if self.win_streak.unsigned_abs() >= self.win_plies {
            return Some(if self.win_streak > 0 {
                Outcome::WhiteWin
            } else {
                Outcome::BlackWin
            });
        }

        self.draw_streak =
            if move_number >= self.draw_from_move && score_white.abs() <= self.draw_cp {
                self.draw_streak + 1
            } else {
                0
            };
        (self.draw_streak >= self.draw_plies).then_some(Outcome::Draw)
    }
}

/// Dead positions: no sequence of legal moves can mate (K v K, K + minor v K, bishops of one
/// colour only).
pub fn insufficient_material(board: &Board) -> bool {
    /// One colour complex of the board (b1, d1, ... - the light squares).
    const LIGHT_SQUARES: u64 = 0x55AA_55AA_55AA_55AA;
    let kings = board.bitboards[WHITE_KING] | board.bitboards[BLACK_KING];
    let others = board.occupied & !kings;
    if others.count_ones() <= 1 {
        // A lone minor piece cannot mate; any other single piece (pawn, rook, queen) can.
        let minors = board.bitboards[crate::model::WHITE_KNIGHT]
            | board.bitboards[crate::model::BLACK_KNIGHT]
            | board.bitboards[WHITE_BISHOP]
            | board.bitboards[BLACK_BISHOP];
        return others == 0 || others & minors == others;
    }
    let bishops = board.bitboards[WHITE_BISHOP] | board.bitboards[BLACK_BISHOP];
    others == bishops && (bishops & LIGHT_SQUARES == 0 || bishops & !LIGHT_SQUARES == 0)
}

/// A FEN with the given halfmove clock and full move number (the engine's own FEN writer has no
/// halfmove clock).
pub fn fen_with_clocks(fen: &str, halfmove_clock: u32, full_move: u32) -> String {
    let fields: Vec<&str> = fen.split_whitespace().take(4).collect();
    format!("{} {halfmove_clock} {full_move}", fields.join(" "))
}

/// Full move number of the position after `ply` half moves from the start position.
pub fn full_move(ply: u32) -> u32 {
    1 + ply / 2
}

/// Whether the game is over before the side to move searches: mate, stalemate, threefold,
/// fifty-move rule, dead position or move limit.
pub fn game_end(
    board: &Board,
    legal_moves: usize,
    in_check: bool,
    halfmove_clock: u32,
    ply: u32,
    max_moves: i32,
) -> Option<Outcome> {
    // `do_move` marks a threefold repetition; move generation returns nothing afterwards.
    if board.game_status == GameStatus::Draw {
        return Some(Outcome::Draw);
    }
    if legal_moves == 0 {
        return Some(match (in_check, board.white_to_move) {
            (false, _) => Outcome::Draw,
            (true, true) => Outcome::BlackWin,
            (true, false) => Outcome::WhiteWin,
        });
    }
    let move_limit_reached = full_move(ply) as i64 > max_moves as i64;
    (halfmove_clock >= 100 || insufficient_material(board) || move_limit_reached)
        .then_some(Outcome::Draw)
}

/// Counters of a run.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Counters {
    pub games: u64,
    pub dropped: u64,
    pub positions: u64,
    pub filtered: u64,
    /// Recordable positions left out by `--sample`.
    pub skipped: u64,
    /// Book plies played in all games (dropped ones included).
    pub book_plies: u64,
    /// Searches stopped by the hard node limit.
    pub hard_stops: u64,
    /// Games ended by the Syzygy tables.
    pub tb_adjudicated: u64,
    pub plies: u64,
    pub white_wins: u64,
    pub draws: u64,
    pub black_wins: u64,
}

/// The recorded lines of one game, or `None` when the game was dropped after its opening.
pub struct GameRecord {
    pub lines: Option<Vec<String>>,
    pub plies: u32,
    pub filtered: u32,
    /// Recordable positions left out by `--sample`.
    pub skipped: u32,
    pub outcome: Option<Outcome>,
    /// Book moves that opened the game (empty without `--book`).
    pub opening: Vec<String>,
    /// Searches of this game stopped by the hard node limit.
    pub hard_stops: u32,
    /// Whether the Syzygy tables decided the result.
    pub tb_adjudicated: bool,
}

impl Counters {
    /// Adds one game, recorded or dropped.
    pub fn add(&mut self, game: &GameRecord) {
        self.plies += game.plies as u64;
        self.filtered += game.filtered as u64;
        self.skipped += game.skipped as u64;
        self.book_plies += game.opening.len() as u64;
        self.hard_stops += game.hard_stops as u64;
        self.tb_adjudicated += game.tb_adjudicated as u64;
        let Some(lines) = &game.lines else {
            self.dropped += 1;
            return;
        };
        self.games += 1;
        self.positions += lines.len() as u64;
        match game.outcome {
            Some(Outcome::WhiteWin) => self.white_wins += 1,
            Some(Outcome::Draw) => self.draws += 1,
            Some(Outcome::BlackWin) => self.black_wins += 1,
            None => {}
        }
    }
}

/// One data generation thread: the engine with its own tables and random numbers.
pub struct Generator {
    cfg: GameSettings,
    config: Config,
    service: Service,
    state: Arc<EngineState>,
    rng: StdRng,
    /// Draws only the `--sample` decisions, so the games do not depend on the sample rate.
    sample_rng: StdRng,
    book: Option<crate::polyglot::PolyglotBook>,
    /// Searches stopped by the hard node limit since the start of the game.
    hard_stops: std::cell::Cell<u32>,
    /// Keeps the engine's log channel open; the search only logs on failures.
    _log: std::sync::mpsc::Receiver<String>,
}

impl Generator {
    pub fn new(cfg: GameSettings) -> Self {
        let (log_sender, log) = std::sync::mpsc::channel();
        let state = Arc::new(EngineState {
            stop_flag: Arc::new(AtomicBool::new(false)),
            pondering: AtomicBool::new(false),
            debug_flag: Arc::new(AtomicBool::new(false)),
            zobrist_table: std::sync::RwLock::new(Arc::new(
                crate::zobrist::ZobristTable::with_capacity(cfg.hash_entries),
            )),
            pv_nodes: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            pv_nodes_len: Arc::new(AtomicI32::new(0)),
            logger: Arc::new(std::sync::RwLock::new(Arc::new(|_| {}))),
            log_sender,
            search_tables: std::sync::Mutex::new(crate::model::SearchTables::new()),
        });
        // The playing configuration of the engine, without the UCI info lines.
        let mut config = Config::new();
        config.print_info_string_during_search = false;
        config.max_zobrist_hash_entries = cfg.hash_entries;
        let rng = StdRng::seed_from_u64(cfg.seed);
        let sample_rng = StdRng::seed_from_u64(cfg.seed ^ SAMPLE_SEED_SALT);
        let book = cfg
            .book
            .as_deref()
            .map(|path| load_book(path).unwrap_or_else(|e| panic!("{e}")));
        Self {
            cfg,
            config,
            service: Service::new(),
            state,
            rng,
            sample_rng,
            book,
            hard_stops: std::cell::Cell::new(0),
            _log: log,
        }
    }

    /// Clears everything a game leaves behind, as `ucinewgame` does.
    fn new_game(&self) {
        self.state.pv_nodes.lock().unwrap().clear();
        self.state
            .pv_nodes_len
            .store(0, std::sync::atomic::Ordering::SeqCst);
        self.service.pawn_table.clear();
        self.state.zobrist_table.read().unwrap().clear();
        self.state.search_tables.lock().unwrap().reset();
    }

    /// Legal moves of the side to move and whether it is in check.
    pub fn legal_moves(&self, board: &mut Board) -> (MoveList, bool) {
        let table = self.state.zobrist_table.read().unwrap().clone();
        let history_table = [[[0i32; 64]; 64]; 2];
        let context = SearchContext {
            zobrist_table: &table,
            stop_flag: &self.state.stop_flag,
            pondering: &self.state.pondering,
            pv_nodes: &crate::model::NO_PV_NODES,
            killer_moves: [None; 2],
            history_table: &history_table,
            counter_move: None,
            start_time: std::time::Instant::now(),
            target_time: None,
            root_moves_total: 0,
            root_moves_searched: 0,
            root_depth: 0,
        };
        let mut moves = MoveList::new();
        let mut stats = Stats::default();
        self.service.move_gen.generate_valid_moves_list(
            board,
            &mut stats,
            &self.config,
            &context,
            false,
            &mut moves,
        );
        (moves, self.service.move_gen.is_in_check(board))
    }

    /// Searches the position with the soft and the hard node limit; returns the best move and its
    /// score from White's point of view.
    pub fn search(&self, board: &mut Board) -> (Turn, i16) {
        /// Depth cap of the iterative deepening; the node limit ends the search long before.
        const MAX_DEPTH: i32 = 64;

        // The per-`go` preparation of `game_handler.rs`.
        crate::search_diag::new_search_generation();
        {
            let table = self.state.zobrist_table.read().unwrap();
            table.new_search();
            table.set_ways(self.config.tt_cluster_size);
        }
        if self.config.history_age_per_go {
            self.state.search_tables.lock().unwrap().age();
        }

        // A hard stop of the previous search leaves the flag set.
        self.state
            .stop_flag
            .store(false, std::sync::atomic::Ordering::Relaxed);
        let hard = self.cfg.hard_limit();
        let mut best: Option<(Turn, i16)> = None;
        let mut prev_score = None;
        let mut nodes = 0u64;
        for depth in 2..=MAX_DEPTH {
            // The first iteration always finishes, so there is a move to fall back on.
            let node_limit =
                best.map(|_| hard.saturating_sub(nodes).max(1).min(usize::MAX as u64) as usize);
            let mut stats = Stats {
                node_limit,
                ..Stats::default()
            };
            let white = board.white_to_move;
            let result = self.service.search.get_moves(
                board,
                depth,
                white,
                &mut stats,
                &self.config,
                &self.service,
                &self.state,
                std::time::Instant::now(),
                None,
                prev_score,
            );
            if result.completed
                && let Some(turn) = result.variants.first().and_then(|v| v.best_move)
            {
                prev_score = Some(result.get_eval());
                best = Some((turn, result.get_eval()));
            }
            nodes += stats.calculated_nodes as u64;
            if !result.completed {
                self.hard_stops.set(self.hard_stops.get() + 1);
                self.state
                    .stop_flag
                    .store(false, std::sync::atomic::Ordering::Relaxed);
                break;
            }
            if nodes >= self.cfg.nodes {
                break;
            }
        }
        best.expect("the search returned no move in a position with legal moves")
    }

    /// A book move for the position, drawn by book weight from the game generator, or `None`
    /// when the book has no (legal) move here.
    fn book_move(&mut self, board: &Board, moves: &MoveList) -> Option<(Turn, String)> {
        let book = self.book.as_ref()?;
        let entries = book.find_entries(board);
        if entries.is_empty() {
            return None;
        }
        let total: u32 = entries.iter().map(|e| e.weight as u32).sum();
        let entry = if total == 0 {
            &entries[self.rng.gen_range(0..entries.len())]
        } else {
            let mut pick = self.rng.gen_range(0..total);
            entries
                .iter()
                .find(|e| {
                    if pick < e.weight as u32 {
                        true
                    } else {
                        pick -= e.weight as u32;
                        false
                    }
                })
                .unwrap_or(&entries[0])
        };
        let mv = crate::polyglot::normalise_castling(board, &entry.to_algebraic());
        moves.moves[..moves.len]
            .iter()
            .find(|t| t.to_algebraic() == mv)
            .map(|t| (*t, mv))
    }

    /// Plays one game from the start position.
    pub fn play_game(&mut self) -> GameRecord {
        self.new_game();
        self.hard_stops.set(0);
        let mut board = self.service.fen.set_init_board();
        // Without a book the opening ends after a random number of random-phase plies (drawn
        // first, exactly as before the book existed); with a book it ends a few random-phase
        // plies after the book phase, which is decided move by move.
        let mut book_left = 0;
        let mut opening_end = if self.book.is_some() {
            book_left = self
                .rng
                .gen_range(self.cfg.book_plies_min..=self.cfg.book_plies_max);
            None
        } else {
            Some(
                self.rng
                    .gen_range(self.cfg.random_plies_min..=self.cfg.random_plies_max),
            )
        };
        let mut opening: Vec<String> = Vec::new();
        let mut adjudicator = Adjudicator::new(&self.cfg);
        let mut positions: Vec<(String, i16)> = Vec::new();
        let (mut ply, mut halfmove_clock, mut filtered, mut skipped) = (0u32, 0u32, 0u32, 0u32);

        let mut tb_adjudicated = false;
        let outcome = loop {
            let (moves, in_check) = self.legal_moves(&mut board);
            if let Some(outcome) = game_end(
                &board,
                moves.len,
                in_check,
                halfmove_clock,
                ply,
                self.cfg.max_moves,
            ) {
                break outcome;
            }
            if self.cfg.syzygy_path.is_some()
                && let Some(outcome) = tablebase_outcome(&board, halfmove_clock)
            {
                tb_adjudicated = true;
                break outcome;
            }

            let mut book_turn = None;
            if opening_end.is_none() {
                if book_left > 0
                    && let Some((turn, mv)) = self.book_move(&board, &moves)
                {
                    book_left -= 1;
                    opening.push(mv);
                    book_turn = Some(turn);
                } else {
                    let extra = self
                        .rng
                        .gen_range(self.cfg.book_random_min..=self.cfg.book_random_max);
                    opening_end = Some(ply + extra);
                }
            }
            let random_plies = opening_end.unwrap_or(u32::MAX);

            let turn = if let Some(turn) = book_turn {
                turn
            } else if ply < random_plies {
                if self.rng.gen_range(0..100) < self.cfg.random_prob {
                    moves.moves[self.rng.gen_range(0..moves.len)]
                } else {
                    self.search(&mut board).0
                }
            } else {
                let (turn, score) = self.search(&mut board);
                if ply == random_plies && score.abs() > self.cfg.opening_limit {
                    return GameRecord {
                        lines: None,
                        plies: ply,
                        filtered,
                        skipped,
                        outcome: None,
                        opening,
                        hard_stops: self.hard_stops.get(),
                        tb_adjudicated,
                    };
                }
                if !is_recordable(in_check, &turn, score) {
                    filtered += 1;
                } else if self.cfg.sample < 1.0 && self.sample_rng.r#gen::<f64>() >= self.cfg.sample
                {
                    skipped += 1;
                } else {
                    let fen = self.service.fen.get_fen(&board);
                    positions.push((fen_with_clocks(&fen, halfmove_clock, full_move(ply)), score));
                }
                if let Some(outcome) = adjudicator.observe(score, full_move(ply) as i32) {
                    break outcome;
                }
                turn
            };

            let pawn_move = matches!(board.mailbox[turn.from as usize], 10 | 20);
            halfmove_clock = if pawn_move || turn.capture != 0 {
                0
            } else {
                halfmove_clock + 1
            };
            board.do_move(&turn);
            ply += 1;
        };

        let lines = positions
            .iter()
            .map(|(fen, score)| format_line(fen, *score, outcome))
            .collect();
        GameRecord {
            lines: Some(lines),
            plies: ply,
            filtered,
            skipped,
            outcome: Some(outcome),
            opening,
            hard_stops: self.hard_stops.get(),
            tb_adjudicated,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fen_service::FenService;

    fn quiet_move() -> Turn {
        crate::notation_util::NotationUtil::get_turn_from_notation("e2e4")
    }

    #[test]
    fn lines_carry_score_and_result_from_whites_view() {
        let fen = "4k3/8/8/8/8/8/8/3QK3 b - - 0 1";
        assert_eq!(
            format_line(fen, 950, Outcome::WhiteWin),
            format!("{fen} | 950 | 1.0")
        );
        assert_eq!(
            format_line(fen, -12, Outcome::Draw),
            format!("{fen} | -12 | 0.5")
        );
        assert_eq!(
            format_line(fen, -700, Outcome::BlackWin),
            format!("{fen} | -700 | 0.0")
        );
    }

    #[test]
    fn only_quiet_positions_with_centipawn_scores_are_recorded() {
        let quiet = quiet_move();
        let mut capture = quiet;
        capture.capture = 21;
        let mut promotion = crate::notation_util::NotationUtil::get_turn_from_notation("a7a8q");
        promotion.capture = 0;
        assert!(promotion.is_promotion());

        assert!(is_recordable(false, &quiet, 35));
        assert!(!is_recordable(true, &quiet, 35));
        assert!(!is_recordable(false, &capture, 35));
        assert!(!is_recordable(false, &promotion, 35));
        assert!(!is_recordable(false, &quiet, MATE_SCORE_THRESHOLD));
        assert!(!is_recordable(false, &quiet, -MATE_SCORE_THRESHOLD - 5));
    }

    #[test]
    fn a_win_needs_the_threshold_on_consecutive_plies() {
        let cfg = GameSettings::default();
        let mut adj = Adjudicator::new(&cfg);
        assert_eq!(adj.observe(2100, 30), None);
        assert_eq!(adj.observe(2500, 31), None);
        assert_eq!(adj.observe(1999, 31), None); // streak broken
        for _ in 0..3 {
            assert_eq!(adj.observe(2000, 32), None);
        }
        assert_eq!(adj.observe(3000, 33), Some(Outcome::WhiteWin));

        let mut adj = Adjudicator::new(&cfg);
        assert_eq!(adj.observe(-2500, 20), None);
        assert_eq!(adj.observe(2500, 20), None); // sign change restarts
        for _ in 0..3 {
            assert_eq!(adj.observe(-2600, 21), None);
        }
        assert_eq!(adj.observe(-2600, 22), Some(Outcome::BlackWin));
    }

    #[test]
    fn a_draw_needs_a_small_score_late_enough_on_consecutive_plies() {
        let cfg = GameSettings::default();
        let mut adj = Adjudicator::new(&cfg);
        for _ in 0..20 {
            assert_eq!(adj.observe(0, 39), None); // too early
        }
        for _ in 0..7 {
            assert_eq!(adj.observe(-10, 40), None);
        }
        assert_eq!(adj.observe(11, 41), None); // streak broken
        for _ in 0..7 {
            assert_eq!(adj.observe(10, 42), None);
        }
        assert_eq!(adj.observe(3, 43), Some(Outcome::Draw));
    }

    #[test]
    fn dead_positions_are_recognised() {
        let dead = [
            "4k3/8/8/8/8/8/8/4K3 w - - 0 1",
            "4k3/8/8/8/8/8/8/2N1K3 w - - 0 1",
            "4kb2/8/8/8/8/8/8/4K3 b - - 0 1",
            "2b1k3/8/8/8/8/8/8/3BK3 w - - 0 1", // c8 and d1 are both light squares
        ];
        let alive = [
            "4k3/8/8/8/8/8/4P3/4K3 w - - 0 1",
            "4k3/8/8/8/8/8/8/R3K3 w - - 0 1",
            "4k3/8/8/8/8/8/8/1NN1K3 w - - 0 1",
            "3bk3/8/8/8/8/8/8/3BK3 w - - 0 1", // d8 dark, d1 light
            "4k3/8/8/8/8/8/8/1N1BK3 w - - 0 1",
        ];
        for fen in dead {
            assert!(
                insufficient_material(&FenService.set_fen(fen)),
                "{fen} should be dead"
            );
        }
        for fen in alive {
            assert!(
                !insufficient_material(&FenService.set_fen(fen)),
                "{fen} is not dead"
            );
        }
    }

    fn small(seed: u64) -> GameSettings {
        GameSettings {
            seed,
            nodes: 300,
            hash_entries: 1 << 14,
            ..GameSettings::default()
        }
    }

    #[test]
    fn clocks_replace_the_last_two_fen_fields() {
        let fen = "4k3/8/8/8/8/8/8/3QK3 b - - 0 1";
        assert_eq!(
            fen_with_clocks(fen, 13, 57),
            "4k3/8/8/8/8/8/8/3QK3 b - - 13 57"
        );
        assert_eq!(
            (full_move(0), full_move(1), full_move(2), full_move(17)),
            (1, 1, 2, 9)
        );
    }

    #[test]
    fn games_end_by_the_rules() {
        let generator = Generator::new(small(1));
        let verdict = |fen: &str, halfmove: u32, ply: u32| {
            let mut board = FenService.set_fen(fen);
            let (moves, in_check) = generator.legal_moves(&mut board);
            game_end(&board, moves.len, in_check, halfmove, ply, 400)
        };
        // Fool's mate: White is mated.
        assert_eq!(
            verdict(
                "rnb1kbnr/pppp1ppp/8/4p3/6Pq/5P2/PPPPP2P/RNBQKBNR w KQkq - 1 3",
                0,
                4
            ),
            Some(Outcome::BlackWin)
        );
        // Black is mated.
        assert_eq!(
            verdict("6Qk/6K1/8/8/8/8/8/8 b - - 0 1", 0, 60),
            Some(Outcome::WhiteWin)
        );
        assert_eq!(
            verdict("7k/5Q2/6K1/8/8/8/8/8 b - - 0 1", 0, 60),
            Some(Outcome::Draw)
        ); // stalemate
        assert_eq!(
            verdict("4k3/8/8/8/8/8/8/2N1K3 w - - 0 1", 0, 60),
            Some(Outcome::Draw)
        ); // dead
        assert_eq!(
            verdict("4k3/8/8/8/8/8/8/R3K3 w - - 0 1", 100, 160),
            Some(Outcome::Draw)
        ); // fifty moves
        assert_eq!(verdict("4k3/8/8/8/8/8/8/R3K3 w - - 0 1", 99, 160), None);
        assert_eq!(verdict("4k3/8/8/8/8/8/8/R3K3 w - - 0 1", 0, 798), None); // move 400
        assert_eq!(
            verdict("4k3/8/8/8/8/8/8/R3K3 w - - 0 1", 0, 800),
            Some(Outcome::Draw)
        ); // move 401
    }

    #[test]
    fn search_scores_are_from_whites_view() {
        let generator = Generator::new(small(1));
        for (fen, white_ahead) in [
            ("4k3/8/8/8/8/8/8/3QK3 w - - 0 1", true),
            ("4k3/8/8/8/8/8/8/3QK3 b - - 0 1", true),
            ("3qk3/8/8/8/8/8/8/4K3 w - - 0 1", false),
            ("3qk3/8/8/8/8/8/8/4K3 b - - 0 1", false),
        ] {
            let (_, score) = generator.search(&mut FenService.set_fen(fen));
            assert_eq!(score > 300, white_ahead, "{fen}: {score}");
            assert_eq!(score < -300, !white_ahead, "{fen}: {score}");
        }
    }

    /// Matt-Magie step 118: the soft limit is only checked between iterations, so a single
    /// exploding iteration could hang a thread for half an hour (step 115). The hard limit stops
    /// it inside the iteration; the move of the last finished iteration is played.
    #[test]
    fn a_hard_limit_ends_an_iteration_and_keeps_the_last_finished_move() {
        let generator = Generator::new(GameSettings {
            nodes: 1_000_000_000,
            hard_nodes: 3_000,
            ..small(1)
        });
        let fen = "r1bq1rk1/pp2bppp/2n1pn2/3p4/2PP4/2N1PN2/PP1B1PPP/R2QKB1R w KQ - 0 8";
        let mut board = FenService.set_fen(fen);
        let (moves, _) = generator.legal_moves(&mut board);
        let (turn, _) = generator.search(&mut board);
        assert!(
            moves.moves[..moves.len].contains(&turn),
            "{turn:?} is not legal"
        );
        assert_eq!(generator.hard_stops.get(), 1);
        // The stop of the last search does not leak into the next one.
        let (turn, _) = generator.search(&mut board);
        assert!(moves.moves[..moves.len].contains(&turn));
        assert_eq!(generator.hard_stops.get(), 2);
        assert!(
            !generator
                .state
                .stop_flag
                .load(std::sync::atomic::Ordering::Relaxed)
        );
    }

    /// A hard limit that is never reached changes nothing: the same games as without one.
    #[test]
    fn an_unreached_hard_limit_leaves_the_games_unchanged() {
        let play_with = |hard_nodes| {
            let mut generator = Generator::new(GameSettings {
                hard_nodes,
                ..small(5)
            });
            let game = generator.play_game();
            (game.lines, game.hard_stops)
        };
        let (reference, _) = play_with(u64::MAX);
        let (lines, hard_stops) = play_with(0);
        assert_eq!(hard_stops, 0);
        assert_eq!(lines, reference);
    }

    #[test]
    fn the_automatic_hard_limit_is_a_multiple_of_the_soft_one() {
        let g = GameSettings {
            nodes: 1000,
            ..GameSettings::default()
        };
        assert_eq!(g.hard_nodes, 0);
        assert_eq!(g.hard_limit(), 1000 * HARD_NODES_FACTOR);
        assert_eq!(
            GameSettings {
                hard_nodes: 7777,
                ..g
            }
            .hard_limit(),
            7777
        );
    }

    /// rip-datagen 1.2.0: a game that reaches a covered position by a capture ends with the
    /// tables' result for White; not after a quiet move (the WDL tables need a fresh counter).
    #[test]
    #[ignore = "needs the Syzygy tables in SYZYGY_PATH; run with --ignored syzygy only"]
    fn syzygy_games_end_with_the_tablebase_result() {
        if !crate::syzygy::tests::load() {
            return;
        }
        let outcome = |fen: &str, clock: u32| tablebase_outcome(&FenService.set_fen(fen), clock);
        // K+Q against K, either side to move: White wins.
        assert_eq!(outcome("4k3/8/8/8/8/8/8/3QK3 w - - 0 1", 0), Some(Outcome::WhiteWin));
        assert_eq!(outcome("4k3/8/8/8/8/8/8/3QK3 b - - 0 1", 0), Some(Outcome::WhiteWin));
        assert_eq!(outcome("3qk3/8/8/8/8/8/8/4K3 w - - 0 1", 0), Some(Outcome::BlackWin));
        // K+R against K+R: a draw.
        assert_eq!(outcome("1r2k3/8/8/8/8/8/8/R5K1 w - - 0 1", 0), Some(Outcome::Draw));
        // Not after a quiet move, and not with six pieces.
        assert_eq!(outcome("4k3/8/8/8/8/8/8/3QK3 w - - 3 1", 3), None);
        assert_eq!(outcome("r3k3/p7/8/8/8/8/P7/R3K2N w - - 0 1", 0), None);
        // A whole game with the tables ends by them and records no covered or tablebase score.
        let mut generator = Generator::new(GameSettings {
            syzygy_path: Some(std::env::var("SYZYGY_PATH").unwrap()),
            ..small(11)
        });
        let mut ended_by_table = 0;
        for _ in 0..6 {
            let game = generator.play_game();
            ended_by_table += game.tb_adjudicated as u32;
            for line in game.lines.iter().flatten() {
                let score: i32 = line.split(" | ").nth(1).unwrap().trim().parse().unwrap();
                assert!(score.abs() < crate::syzygy::TB_WIN_IN_MAX_PLY as i32, "{line}");
                let pieces = line.split(' ').next().unwrap().chars().filter(char::is_ascii_alphabetic).count();
                assert!(pieces > 5, "{line}");
            }
        }
        eprintln!("{ended_by_table} of 6 games ended by the tables");
    }

    fn play(seed: u64, games: usize) -> Vec<String> {
        let mut generator = Generator::new(small(seed));
        let mut lines = Vec::new();
        let mut played = 0;
        while played < games {
            if let Some(game) = generator.play_game().lines {
                lines.extend(game);
                played += 1;
            }
        }
        lines
    }

    #[test]
    fn games_are_recorded_consistently_and_reproducibly() {
        let lines = play(7, 2);
        assert!(lines.len() > 20, "only {} positions", lines.len());
        let min_ply = GameSettings::default().random_plies_min;
        let results: std::collections::HashSet<&str> = lines
            .iter()
            .map(|l| l.rsplit(" | ").next().unwrap())
            .collect();
        assert!(results.len() <= 2, "one result per game: {results:?}");
        for line in &lines {
            let fields: Vec<&str> = line.split(" | ").collect();
            assert_eq!(fields.len(), 3, "{line}");
            let fen = fields[0];
            let score: i16 = fields[1].parse().unwrap();
            assert!(score.abs() < MATE_SCORE_THRESHOLD);
            assert!(["1.0", "0.5", "0.0"].contains(&fields[2]), "{line}");
            let board = FenService.set_fen(fen);
            assert_eq!(
                FenService.get_fen(&board).split(' ').next(),
                fen.split(' ').next(),
                "{fen}"
            );
            let f: Vec<&str> = fen.split(' ').collect();
            let ply = 2 * (f[5].parse::<u32>().unwrap() - 1) + u32::from(f[1] == "b");
            assert!(ply >= min_ply, "opening ply {ply} recorded: {line}");
        }
        assert_eq!(lines, play(7, 2), "same seed, same data");
        assert_ne!(lines, play(8, 2), "other seed, other data");
    }

    #[test]
    fn sampling_keeps_the_games_and_writes_a_subset() {
        let collect = |sample: f64| {
            let mut generator = Generator::new(GameSettings { sample, ..small(7) });
            let (mut lines, mut skipped, mut played) = (Vec::new(), 0u32, 0);
            while played < 3 {
                let game = generator.play_game();
                if let Some(game_lines) = game.lines {
                    lines.extend(game_lines);
                    skipped += game.skipped;
                    played += 1;
                }
            }
            (lines, skipped)
        };
        let (full, none_skipped) = collect(1.0);
        let (part, skipped) = collect(0.33);
        assert_eq!(none_skipped, 0);
        assert_eq!(
            part.len() as u32 + skipped,
            full.len() as u32,
            "the same games are played"
        );
        assert!(
            part.iter().all(|line| full.contains(line)),
            "sampled lines come from the full data"
        );
        let share = part.len() as f64 / full.len() as f64;
        assert!(
            (0.2..0.47).contains(&share),
            "kept {share:.2} of the positions"
        );
    }

    #[test]
    fn a_missing_book_is_an_error() {
        assert!(load_book("no/such/book.bin").is_err());
        assert!(load_book("Performance.bin").is_ok());
    }

    fn book_cfg(seed: u64) -> GameSettings {
        GameSettings {
            book: Some("Performance.bin".to_string()),
            book_plies_min: 6,
            book_plies_max: 6,
            ..small(seed)
        }
    }

    #[test]
    fn book_games_open_with_book_moves_and_record_only_after_the_opening() {
        let mut generator = Generator::new(book_cfg(11));
        let book = load_book("Performance.bin").unwrap();
        let mut checked = 0;
        while checked < 3 {
            let game = generator.play_game();
            // Every book move is a book entry of the position it was played in.
            let mut board = FenService.set_init_board();
            assert!(
                !game.opening.is_empty() && game.opening.len() <= 6,
                "{:?}",
                game.opening
            );
            for mv in &game.opening {
                let candidates: Vec<String> = book
                    .find_entries(&board)
                    .iter()
                    .map(|e| crate::polyglot::normalise_castling(&board, &e.to_algebraic()))
                    .collect();
                assert!(
                    candidates.contains(mv),
                    "{mv} is not a book move here: {candidates:?}"
                );
                board.do_move(&crate::notation_util::NotationUtil::get_turn_from_notation(
                    mv,
                ));
            }
            if let Some(lines) = game.lines {
                let first_recorded =
                    game.opening.len() as u32 + GameSettings::default().book_random_min;
                for line in &lines {
                    let f: Vec<&str> = line.split(' ').collect();
                    let ply = 2 * (f[5].parse::<u32>().unwrap() - 1) + u32::from(f[1] == "b");
                    assert!(ply >= first_recorded, "opening ply {ply} recorded: {line}");
                }
                checked += 1;
            }
        }
    }

    #[test]
    fn book_games_are_reproducible_and_differ_from_random_openings() {
        let collect = |cfg: GameSettings| {
            let mut generator = Generator::new(cfg);
            (0..4)
                .map(|_| generator.play_game().opening)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            collect(book_cfg(5)),
            collect(book_cfg(5)),
            "same seed, same openings"
        );
        assert_ne!(
            collect(book_cfg(5)),
            collect(book_cfg(6)),
            "other seed, other openings"
        );
        assert!(
            collect(small(5)).iter().all(Vec::is_empty),
            "no book, no book moves"
        );
    }
}
