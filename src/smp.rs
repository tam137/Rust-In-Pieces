//! Lazy SMP (Matt-Magie step 133): the helper threads of one `go`.
//!
//! With `Threads` above 1 the search of a `go` runs on several threads. The first is the search of
//! a single-threaded build, unchanged: it owns the clock, the node limit, `MultiPV`, pondering and
//! every line of output, and its best move is the one played. Each further thread - a helper -
//! searches the same position in an iterative deepening loop of its own, on a board, killers, a
//! history, counter moves and a correction history of its own. The threads meet in the
//! transposition table only: what one has searched, another finds there, and because their move
//! orders drift apart they do not search the same tree twice.
//!
//! A helper has no clock and no node limit. It runs until the main thread tells it to stop, over
//! a flag of its own: the engine's stop flag also ends the wait for `ponderhit`, so the main
//! thread could not raise that one after a search that ended on its depth or on a mate.
//!
//! `Service` is shared by reference - the network, the move generator and the pawn hash table are
//! all `Sync` - so a helper costs its search tables and its stack, not a second copy of the net.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use crate::config::Config;
use crate::model::{Board, EngineState, NodeSharing, SearchShared, SearchTables, SharedNodes, Stats, NEVER_PONDERING};
use crate::service::Service;
use crate::zobrist::ZobristTable;

/// Stack of a helper thread. The search keeps the accumulators of every ply on the stack and
/// recurses once per ply; this is four times what the game thread runs the same search on.
const HELPER_STACK_BYTES: usize = 8 * 1024 * 1024;

/// The flag that ends the helpers, on a cache line of its own: every helper reads it at every
/// node, so it must not share a line with anything that is written while they search.
#[repr(align(64))]
struct StopFlag(AtomicBool);

/// The helper threads of a running `go`, from [`Helpers::start`] to [`Helpers::finish`].
pub struct Helpers {
    stop: Arc<StopFlag>,
    nodes: Arc<SharedNodes>,
    /// One per helper asked for; `None` where the thread could not be started.
    handles: Vec<Option<JoinHandle<SearchTables>>>,
}

impl Helpers {
    /// Starts one helper for every entry of `tables`, each searching `board` on its own copy.
    /// With no tables nothing is started, and the `go` is that of a single-threaded build.
    ///
    /// `tables` are the helpers' killers, history, counter moves and correction history. They
    /// come back from [`Self::finish`], so that a helper starts its next search from what it
    /// learned in this one, as the main thread does. `zobrist_table` is the table of this `go`,
    /// the same one the main thread searches with.
    pub fn start(
        tables: Vec<SearchTables>,
        board: &Board,
        config: &Config,
        service: &Arc<Service>,
        engine_state: &Arc<EngineState>,
        zobrist_table: &Arc<ZobristTable>,
    ) -> Helpers {
        let stop = Arc::new(StopFlag(AtomicBool::new(false)));
        let nodes = Arc::new(SharedNodes::default());
        let mut helper_config = config.clone();
        // Only the main thread writes to the GUI.
        helper_config.print_info_string_during_search = false;

        let handles = tables.into_iter().enumerate().map(|(index, tables)| {
            let board = board.clone();
            let config = helper_config.clone();
            let (service, state) = (Arc::clone(service), Arc::clone(engine_state));
            let (zobrist_table, stop, nodes) = (Arc::clone(zobrist_table), Arc::clone(&stop), Arc::clone(&nodes));
            let spawned = std::thread::Builder::new()
                .name(format!("search-helper-{}", index + 1))
                .stack_size(HELPER_STACK_BYTES)
                .spawn(move || helper_search(index, board, &config, &service, &state, &zobrist_table, &stop.0, nodes, tables));
            match spawned {
                Ok(handle) => Some(handle),
                Err(e) => {
                    engine_state.log_sender.send(format!("search helper {} could not be started: {}", index + 1, e)).ok();
                    None
                }
            }
        }).collect();

        Helpers { stop, nodes, handles }
    }

    /// How the main thread's node count relates to the helpers', for its `Stats`.
    pub fn node_sharing(&self) -> NodeSharing {
        if self.handles.is_empty() {
            NodeSharing::Alone
        } else {
            NodeSharing::Main(Arc::clone(&self.nodes))
        }
    }

    /// The positions the helpers have visited so far, in blocks of 1024 per helper.
    pub fn nodes(&self) -> usize {
        self.nodes.get()
    }

    /// Stops the helpers, waits for them and returns their tables, as many as were handed to
    /// [`Self::start`].
    ///
    /// A helper that panicked must not take the `go` with it: the main thread has a move, and an
    /// engine that never answers loses on time. Its tables are gone with it and are replaced by
    /// empty ones, as are those of a helper that could not be started.
    pub fn finish(mut self, logger: &std::sync::mpsc::Sender<String>) -> Vec<SearchTables> {
        self.stop.0.store(true, Ordering::Relaxed);
        std::mem::take(&mut self.handles).into_iter().enumerate().map(|(index, handle)| {
            match handle.map(JoinHandle::join) {
                Some(Ok(tables)) => tables,
                Some(Err(_)) => {
                    logger.send(format!("search helper {} panicked; the main thread's move is played", index + 1)).ok();
                    SearchTables::new()
                }
                None => SearchTables::new(),
            }
        }).collect()
    }
}

impl Drop for Helpers {
    /// Helpers that are dropped without [`Helpers::finish`] - the thread that started them is
    /// unwinding - are told to stop as well: they have no clock and would search on for good.
    fn drop(&mut self) {
        self.stop.0.store(true, Ordering::Relaxed);
    }
}

/// The iterative deepening loop of helper `index` (0 for the first helper). Returns its tables.
#[allow(clippy::too_many_arguments)]
fn helper_search(
    index: usize,
    mut board: Board,
    config: &Config,
    service: &Service,
    engine_state: &EngineState,
    zobrist_table: &ZobristTable,
    stop: &AtomicBool,
    nodes: Arc<SharedNodes>,
    mut tables: SearchTables,
) -> SearchTables {
    let shared = SearchShared {
        zobrist_table,
        stop_flag: stop,
        pondering: &NEVER_PONDERING,
        pv_nodes: &engine_state.pv_nodes,
        log_sender: &engine_state.log_sender,
    };
    // What the game thread does for the main thread's tables at the start of the `go`.
    if config.history_age_per_go {
        tables.age();
    }
    let white = board.white_to_move;
    let mut prev_score: Option<i16> = None;
    // Every second helper starts one ply deeper, so that the threads do not begin in step.
    for depth in (2 + (index % 2) as i32)..=config.max_depth {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let mut stats = Stats {
            node_sharing: NodeSharing::Helper { counter: Arc::clone(&nodes), published: 0 },
            ..Stats::default()
        };
        // No target time and no node limit: only `stop` ends a helper's iteration early.
        let result = service.search.search(&mut board, depth, white, &mut stats, config, service,
            &shared, &mut tables, std::time::Instant::now(), None, prev_score, &[]);
        stats.publish_nodes();
        if result.completed {
            prev_score = Some(result.get_eval());
        }
    }
    tables
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    use super::Helpers;
    use crate::config::Config;
    use crate::model::{EngineState, NodeSharing, SearchShared, SearchTables, Stats};
    use crate::service::Service;

    const MIDGAME: &str = "r1bq1rk1/pp2bppp/2n1pn2/3p4/2PP4/2N1PN2/PP3PPP/R2QKB1R w KQ - 0 9";

    fn engine_state() -> (Arc<EngineState>, std::sync::mpsc::Receiver<String>) {
        let (tx_log, rx_log) = std::sync::mpsc::channel::<String>();
        (Arc::new(EngineState {
            stop_flag: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            pondering: std::sync::atomic::AtomicBool::new(false),
            debug_flag: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            zobrist_table: std::sync::RwLock::new(Arc::new(crate::zobrist::ZobristTable::with_capacity(1 << 18))),
            pv_nodes: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            pv_nodes_len: Arc::new(std::sync::atomic::AtomicI32::new(0)),
            logger: Arc::new(std::sync::RwLock::new(Arc::new(|_| {}))),
            log_sender: tx_log,
            search_tables: std::sync::Mutex::new(SearchTables::new()),
        }), rx_log)
    }

    fn tables(count: usize) -> Vec<SearchTables> {
        (0..count).map(|_| SearchTables::new()).collect()
    }

    /// Without tables there is no helper: nothing is started, nothing is shared, and `finish`
    /// returns at once. This is `Threads = 1`.
    #[test]
    fn no_tables_start_no_helper() {
        let service = Arc::new(Service::new());
        let (state, _log) = engine_state();
        let table = state.zobrist_table.read().unwrap().clone();
        let board = service.fen.set_fen(MIDGAME);
        let helpers = Helpers::start(Vec::new(), &board, &Config::new(), &service, &state, &table);
        assert!(matches!(helpers.node_sharing(), NodeSharing::Alone));
        assert_eq!(helpers.nodes(), 0);
        assert!(helpers.finish(&state.log_sender).is_empty());
        assert_eq!(table.hashfull(), 0, "nobody searched");
    }

    /// Helpers search until they are told to stop, fill the table of the `go`, publish their
    /// nodes, leave the engine's stop flag and the board alone, and hand every table back.
    #[test]
    fn helpers_search_until_finish_and_return_their_tables() {
        let service = Arc::new(Service::new());
        let (state, _log) = engine_state();
        let table = state.zobrist_table.read().unwrap().clone();
        table.new_search();
        let board = service.fen.set_fen(MIDGAME);
        let fen_before = service.fen.get_fen(&board);

        let helpers = Helpers::start(tables(3), &board, &Config::new(), &service, &state, &table);
        assert!(matches!(helpers.node_sharing(), NodeSharing::Main(_)));
        std::thread::sleep(Duration::from_millis(150));
        assert!(helpers.nodes() > 3 * 1024, "the helpers publish what they visit, got {}", helpers.nodes());
        let published = helpers.nodes();

        let stopping = Instant::now();
        let returned = helpers.finish(&state.log_sender);
        assert!(stopping.elapsed() < Duration::from_millis(100), "the helpers took {:?} to stop", stopping.elapsed());
        assert_eq!(returned.len(), 3);
        assert!(returned.iter().all(|t| t.history_table.iter().flatten().flatten().any(|&entry| entry != 0)),
            "every helper searched on the tables it was given and returned them");
        assert!(table.hashfull() > 0, "the helpers stored into the table of the go");
        assert!(!state.stop_flag.load(Ordering::SeqCst), "a helper never touches the engine's stop flag");
        assert_eq!(service.fen.get_fen(&board), fen_before, "a helper searches on a copy of the board");
        assert!(published > 0);
    }

    /// Helpers that nobody finished stop when their handle goes away.
    #[test]
    fn dropped_helpers_stop_searching() {
        let service = Arc::new(Service::new());
        let (state, _log) = engine_state();
        let table = state.zobrist_table.read().unwrap().clone();
        let board = service.fen.set_fen(MIDGAME);
        let helpers = Helpers::start(tables(2), &board, &Config::new(), &service, &state, &table);
        let nodes = Arc::clone(&helpers.nodes);
        std::thread::sleep(Duration::from_millis(50));
        drop(helpers);
        std::thread::sleep(Duration::from_millis(100));
        let settled = nodes.get();
        std::thread::sleep(Duration::from_millis(200));
        assert!(settled > 0);
        assert_eq!(nodes.get(), settled, "a dropped helper still searches");
    }

    /// `go nodes` with helpers: the main thread's limit counts what the helpers have published,
    /// so the `go` as a whole stops at the limit and not at the limit times the thread count.
    #[test]
    fn the_node_limit_of_the_main_thread_counts_the_helpers_nodes() {
        const LIMIT: usize = 200_000;
        let service = Arc::new(Service::new());
        let config = Config::new();
        let mut alone_nodes = 0;
        for helper_count in [0usize, 3] {
            let (state, _log) = engine_state();
            let table = state.zobrist_table.read().unwrap().clone();
            table.new_search();
            let mut board = service.fen.set_fen(MIDGAME);
            let helpers = Helpers::start(tables(helper_count), &board, &config, &service, &state, &table);
            // The helpers are under way before the main thread starts to count, however few
            // CPUs the test is given.
            while helper_count > 0 && helpers.nodes() == 0 {
                std::thread::sleep(Duration::from_millis(1));
            }
            let shared = SearchShared::of(&state, &table);
            let mut own = 0;
            let mut prev_score = None;
            for depth in 2..=config.max_depth {
                if state.stop_flag.load(Ordering::SeqCst) {
                    break;
                }
                let mut stats = Stats {
                    node_limit: Some(LIMIT.saturating_sub(own)),
                    node_sharing: helpers.node_sharing(),
                    ..Stats::default()
                };
                let white = board.white_to_move;
                let result = service.search.search(&mut board, depth, white, &mut stats, &config, &service,
                    &shared, &mut state.search_tables.lock().unwrap(), Instant::now(), None, prev_score, &[]);
                own += stats.calculated_nodes;
                if result.completed {
                    prev_score = Some(result.get_eval());
                }
            }
            let total = own + helpers.nodes();
            helpers.finish(&state.log_sender);
            assert!(state.stop_flag.load(Ordering::SeqCst), "the limit ended the search");
            // The main thread checks once per 1024 positions. What the helpers add between its
            // last check and the reading above depends on the scheduler, so with helpers only
            // the main thread's own share is bounded from above here; `scripts/smp_uci_test.py`
            // checks the count the engine reports.
            assert!(total + 2048 >= LIMIT, "{} helpers: stopped at {} of {}", helper_count, total, LIMIT);
            if helper_count == 0 {
                assert!(total <= LIMIT + 2048, "alone: {} positions against a limit of {}", total, LIMIT);
                alone_nodes = own;
            } else {
                assert!(own < alone_nodes && own <= LIMIT,
                    "with helpers the main thread itself visits fewer: {} against {}", own, alone_nodes);
            }
        }
    }

    /// The best move of a search with helpers is a legal move, position after position, and so is
    /// every move of the variation that is replayed for the next iteration.
    #[test]
    fn a_search_with_helpers_plays_legal_moves() {
        let service = Arc::new(Service::new());
        let config = Config::new();
        let openings = include_str!("../openings/book_width.txt");
        let mut searched = 0;
        for line in openings.lines().filter(|line| !line.trim().is_empty()).step_by(7).take(50) {
            let (state, _log) = engine_state();
            let table = state.zobrist_table.read().unwrap().clone();
            table.new_search();
            let mut game = crate::model::UciGame::new(service.fen.set_init_board());
            for mv in line.split_whitespace() {
                game.do_move(mv);
            }
            game.board.game_status = crate::model::GameStatus::Normal;
            let root = game.board.clone();

            let helpers = Helpers::start(tables(3), &game.board, &config, &service, &state, &table);
            let shared = SearchShared::of(&state, &table);
            let mut best = None;
            let mut prev_score = None;
            for depth in 2..=8 {
                let mut stats = Stats { node_sharing: helpers.node_sharing(), ..Stats::default() };
                let white = game.board.white_to_move;
                let result = service.search.search(&mut game.board, depth, white, &mut stats, &config, &service,
                    &shared, &mut state.search_tables.lock().unwrap(), Instant::now(), None, prev_score, &[]);
                assert!(result.completed);
                prev_score = Some(result.get_eval());
                // What `game_loop` does between two iterations.
                let line = crate::game_handler::legal_prefix(&service, &root, &result.get_pv_move_row(), &config, &state);
                let mut pv = std::collections::HashMap::new();
                let mut position = root.clone();
                for turn in &line {
                    pv.insert(crate::zobrist::gen_hash(&position), *turn);
                    position.do_move(turn);
                }
                *state.pv_nodes.lock().unwrap() = pv;
                best = Some((result.get_best_move_algebraic(), line));
            }
            helpers.finish(&state.log_sender);

            let (best_move, line) = best.unwrap();
            assert!(crate::game_handler::find_legal_move(&service, &root, &best_move, &config, &state).is_some(),
                "{} is not legal after {}", best_move, line.len());
            assert_eq!(line.first().map(|turn| turn.to_algebraic()), Some(best_move), "the variation starts with the move played");
            searched += 1;
        }
        assert_eq!(searched, 50);
    }
}
