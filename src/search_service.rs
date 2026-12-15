use std::collections::VecDeque;
use std::sync::Arc;
use crate::config::Config;
use crate::model::{Board, GameStatus, SearchResult, Stats, Turn, Variant, SearchContext, EngineState, RIP_COULDN_SEND_TO_LOG_BUFFER_QUEUE};
use crate::service::Service;
use crate::move_gen_service::MoveGenService;


/// Hard upper bound for the search ply. All ply-indexed search tables (killer moves)
/// are sized accordingly, so no ply may ever exceed this limit.
pub const MAX_PLY: usize = 128;

/// A capture is waiting for its Static Exchange Evaluation exactly while it still stands in the
/// capture band. The Transposition Table move and the promotions rank above the band and are
/// never lazily evaluated, which is what the pre-band literal of 100,000 also achieved for them.
const SEE_PENDING_FLOOR: i32 = crate::model::BAND_CAPTURE << crate::model::RANK_TIEBREAK_BITS;
const SEE_PENDING_CEILING: i32 = crate::model::BAND_PROMOTION << crate::model::RANK_TIEBREAK_BITS;

/// A capture that failed the evaluation drops below every quiet move and out of the window above,
/// so it is evaluated once and searched last.
const SEE_DEMOTION: i32 =
    (crate::model::BAND_CAPTURE + 1_000_000) << crate::model::RANK_TIEBREAK_BITS;

/// The rank the Quiescence Search gives the Transposition Table move, above every generated rank.
const QSEARCH_TT_RANK: i32 =
    (crate::model::BAND_TT + 1_000_000) << crate::model::RANK_TIEBREAK_BITS;

pub struct SearchService;

/// What the singular verification search came back with.
///
/// The search is a null-window probe of this same node with the Transposition Table move
/// excluded, placed at `threshold = tt_eval - singular_margin * depth`. Its two outcomes are two
/// different pieces of information and the search costs the same either way:
///
/// * `eval < threshold` — nothing else comes close, the table move is **singular** and is
///   extended by a ply.
/// * `eval >= threshold` — something else reaches the threshold too. Useless on its own, but when
///   `threshold >= beta` it means this node beats `beta` without the table move, and the
///   **multicut** can end the node there.
///
/// Only the first was read before v0.38.0, which is why the rule extended and never collected.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct SingularVerdict {
    /// What the reduced search returned with the table move excluded.
    eval: i16,
    /// The null window it was searched around.
    threshold: i16,
}

impl SingularVerdict {
    fn is_singular(&self) -> bool {
        self.eval < self.threshold
    }
}

/// How a child is searched, for the expected-cut-node flag (Matt-Magie step 70).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ChildSearch {
    /// A move searched to its full depth, at the node's window or at a null window.
    FullDepth,
    /// A move searched at a reduced depth (Late Move Reductions) over a null window.
    Reduced,
    /// The null move.
    NullMove,
    /// The same node again: a verification search with the same side to move.
    SameNode,
}

impl SearchService {

    pub fn new() -> Self {
        SearchService
    }

    pub fn get_moves(
        &self,
        board: &mut Board,
        depth: i32,
        white: bool,
        stats: &mut Stats,
        config: &Config,
        service: &Service,
        engine_state: &Arc<EngineState>,
        start_time: std::time::Instant,
        target_time: Option<i32>,
        // Score of the previous *completed* iterative deepening iteration, used to seed
        // the aspiration window. `None` disables aspiration for this search.
        prev_score: Option<i16>,
    ) -> SearchResult {
        self.get_moves_excluding(board, depth, white, stats, config, service, engine_state,
            start_time, target_time, prev_score, &[])
    }

    /// [`Self::get_moves`] without the root moves in `excluded`: the search of a further
    /// `MultiPV` line (`task.md` 8.2). With nothing excluded it is `get_moves` node for node.
    pub fn get_moves_excluding(
        &self,
        board: &mut Board,
        depth: i32,
        white: bool,
        stats: &mut Stats,
        config: &Config,
        service: &Service,
        engine_state: &Arc<EngineState>,
        start_time: std::time::Instant,
        target_time: Option<i32>,
        prev_score: Option<i16>,
        excluded: &[Turn],
    ) -> SearchResult {
        // Killers, history and counter moves live in `EngineState` and persist across the
        // iterative deepening loop, so the depth-8 search inherits what depth 7 learned about
        // this position instead of starting from an empty table. `task.md` 23.1 on `master`.
        // The lock is taken once per call and never on a search path; whoever searches through
        // this entry point - the start-up benchmark, `test`, datagen - searches on one thread.
        let table = engine_state.zobrist_table.read().unwrap().clone();
        let shared = crate::model::SearchShared::of(engine_state, &table);
        let mut tables = engine_state.search_tables.lock().unwrap();
        self.search(board, depth, white, stats, config, service, &shared, &mut tables,
            start_time, target_time, prev_score, excluded)
    }

    /// One iterative deepening iteration on the calling thread: what [`Self::get_moves_excluding`]
    /// runs, with everything the search shares or keeps between iterations handed in instead of
    /// read from `EngineState`.
    ///
    /// `shared` is what the search threads of one `go` have in common (Lazy SMP, Matt-Magie step
    /// 133): the transposition table, the principal variation, and the stop flag this thread
    /// obeys. `tables` is the thread's own: killers, history, counter moves, correction history
    /// and the node buffers. Two threads never search with the same `tables`.
    #[allow(clippy::too_many_arguments)]
    pub fn search(
        &self,
        board: &mut Board,
        depth: i32,
        white: bool,
        stats: &mut Stats,
        config: &Config,
        service: &Service,
        shared: &crate::model::SearchShared,
        tables: &mut crate::model::SearchTables,
        start_time: std::time::Instant,
        target_time: Option<i32>,
        prev_score: Option<i16>,
        excluded: &[Turn],
    ) -> SearchResult {
        let prof_start = crate::nnue_prof::cycles();
        let mut search_config = config.clone();
        search_config.pre_sort_moves = false;
        let config = &search_config;
        let logger = shared.log_sender.clone();

        // Always ensure that WhiteGivesCheck and BlackGivesCheck are initialized in local_map
                
        // Repetitions strictly inside this search are draws at their second occurrence.
        board.search_root_len = board.history_len;

        let zobrist_table = shared.zobrist_table;
        let stop_flag = shared.stop_flag;
        // The variation changes between two iterations only, so the search follows a copy of its own.
        let pv_nodes = &crate::model::PvNodes::of(shared.pv_nodes);

        // The history is halved on entry, so an entry that stopped earning cutoffs decays
        // instead of holding its rank until the global overflow pass happens to fire. This is
        // one iterative deepening iteration, not one `go`, so that halving runs once per depth
        // -- see `SearchTables::age` -- unless `history_age_per_go` moves it to the start of the
        // `go` in `game_handler` (Matt-Magie step 92 on `master`, step 93 here).
        // A further `MultiPV` line is the same iteration again, which has already aged them.
        if !config.history_age_per_go && excluded.is_empty() {
            tables.age();
        }
        let killer_moves = &mut *tables.killer_moves;
        let history_table = &mut *tables.history_table;
        let correction_history = &mut tables.correction_history;
        let counter_moves = &mut *tables.counter_moves;

        let mut context = SearchContext {
            zobrist_table,
            stop_flag,
            pondering: shared.pondering,
            pv_nodes,
            killer_moves: [None; 2],
            history_table: &*history_table,
            counter_move: None,
            start_time,
            target_time,
            root_moves_total: 0,
            root_moves_searched: 0,
            root_depth: depth,
        };

        // One buffer set per recursion level: the root keeps the first and hands the rest to
        // `minimax`. The arena belongs to `SearchTables` and outlives the search, so the root
        // list is cleared before generation, as `minimax` clears its own; see
        // `model::NodeBuffers` for why reusing the buffers cannot move the search tree.
        let mut acc_stack = crate::nnue_service::AccStack::new();
        let network = config.use_nnue && service.eval.nnue_net.loaded;
        if network {
            acc_stack[0] = crate::nnue_service::NNUEService::compute_accumulator(board, &service.eval.nnue_net);
        }
        // The piece-square sums are read by the classical evaluation only (task 6.1).
        board.set_pst_tracking(!network);
        let (root_level, deeper) = tables.buffers
            .split_first_mut()
            .expect("the arena is allocated with SEARCH_LEVELS entries");
        let crate::model::NodeBuffers { moves: turns, pv: child_pv } = root_level;
        turns.clear();
        service.move_gen.generate_valid_moves_list(board, stats, config, &context, true, turns);
        if !excluded.is_empty() {
            let mut kept = 0;
            for idx in 0..turns.len {
                let turn = turns.moves[idx];
                if !excluded.contains(&turn) {
                    turns.moves[kept] = turn;
                    kept += 1;
                }
            }
            turns.len = kept;
        }

        // Sorting and SEE are deferred (Lazy Move Picking & Lazy SEE)

        // Seed the aspiration window from the previous iterative deepening iteration.
        // This score is supplied by the caller: the root position is never written to the
        // Transposition Table, so probing the TT here can only ever yield an unrelated
        // entry and would leave the aspiration window permanently disabled.
        let prev_eval = if depth > 2 && config.enable_aspiration {
            prev_score.map(|val| val.clamp(-30000, 30000))
        } else {
            None
        };

        let mut alpha: i16 = i16::MIN;
        let mut beta: i16 = i16::MAX;
        // The re-search loop below terminates only because `delta` grows until it reaches
        // `aspiration_window_max_delta` and the full-window escape hatch fires. Both of these
        // parameters are SPSA-tunable, and a delta of zero or a multiplier below two would
        // leave the widening stationary and the loop unable to finish. Clamping the two
        // inputs here keeps the guarantee a property of the search rather than of the tuner's
        // declared ranges; at the shipped defaults (15 and 4) both clamps are no-ops.
        let mut delta = config.aspiration_window_initial_delta.max(1);
        let widening_multiplier = config.aspiration_window_multiplier.max(2);

        if let Some(val) = prev_eval {
            alpha = val.saturating_sub(delta);
            beta = val.saturating_add(delta);
        }

        let mut search_result;

        loop {
            search_result = SearchResult::default();
            search_result.calculated_depth = depth;
            search_result.is_white_move = white;
            search_result.is_pv_search_result = true;
            search_result.window_alpha = alpha;
            search_result.window_beta = beta;
            search_result.best_score = if white { i16::MIN } else { i16::MAX };
            search_result.second_best_score = if white { i16::MIN } else { i16::MAX };

            let mut current_alpha = alpha;
            let mut current_beta = beta;
            #[cfg(feature = "search-diag")]
            crate::search_diag::record_root_pass();

            let mut best_eval = if white { i16::MIN } else { i16::MAX };
            let total_root_moves = turns.len as i32;
            context.root_moves_total = total_root_moves;
            context.root_moves_searched = 0;

            let mut turn_counter = 0;

            let mut i = 0;
            while i < turns.len {
                let mut best_idx = i;
                for j in (i + 1)..turns.len {
                    if turns.moves[j].precedes(&turns.moves[best_idx]) {
                        best_idx = j;
                    }
                }
                turns.moves.swap(i, best_idx);

                if turns.moves[i].capture != 0 && turns.moves[i].rank >= SEE_PENDING_FLOOR && turns.moves[i].rank < SEE_PENDING_CEILING && !self.see_ge(board, &turns.moves[i], 0, config, &service.move_gen) {
                    turns.moves[i].rank -= SEE_DEMOTION;
                    continue; // rank decreased, re-evaluate this index to find the next best move
                }

                let turn = &turns.moves[i];

                // Check time at the start of each root move
                if context.out_of_time(turn_counter, total_root_moves) {
                    stop_flag.store(true, std::sync::atomic::Ordering::Relaxed);
                }

                if stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
                    Self::stamp_interrupted_pass(&mut search_result, stats, turn_counter, context.start_time);
                    break;
                }

                turn_counter += 1;
                context.root_moves_searched = turn_counter - 1;
                // The slot request starts as soon as the child key is known, inside the move, and
                // overlaps with the rest of the move, move generation and evaluation.
                let mi = board.do_move_prefetching(turn, context.zobrist_table);
                if config.use_nnue && service.eval.nnue_net.loaded {
                    crate::nnue_prof::step_into(1, false);
                    Self::update_child_accumulator(&mut acc_stack, 0, 1, board, turn, &mi, &service.eval.nnue_net);
                }

                let child_context = SearchContext {
                    zobrist_table: context.zobrist_table,
                    stop_flag: context.stop_flag,
                    pondering: context.pondering,
                    pv_nodes: context.pv_nodes,
                    killer_moves: killer_moves[1],
                    history_table: &*history_table,
                    counter_move: if config.enable_counter_moves {
                        counter_moves[turn.from as usize][turn.to as usize]
                    } else {
                        None
                    },
                    start_time: context.start_time,
                    target_time: context.target_time,
                    root_moves_total: context.root_moves_total,
                    root_moves_searched: context.root_moves_searched,
                    root_depth: depth,
                };

                // `minimax` is negamax: its window and its score belong to the side to move at
                // the node it is entered on, which here is the *opponent* of the side to move at
                // the root. The root keeps the absolute, White-positive scale that
                // `SearchResult`, the aspiration window and the UCI layer are written in, so the
                // conversion happens here, in `root_child_window` and in `absolute`, and nowhere
                // else.
                //
                // With `root_pvs`, the first move is the pass's one PV node and every later move
                // only has to show whether it beats the bound already held; a move that does is
                // searched again as a PV node, with the full window, for its exact score and line.
                let scout = config.root_pvs && turn_counter > 1;
                let absolute = |score: i16| if white { score.saturating_neg() } else { score };
                let completed = |score: i16| {
                    (!stop_flag.load(std::sync::atomic::Ordering::Relaxed)).then(|| absolute(score))
                };

                let (child_alpha, child_beta) = Self::root_child_window(white, current_alpha, current_beta, scout);
                let first_eval = completed(self.minimax(board, turn, depth - 1,
                    child_alpha, child_beta, stats, config, service, &child_context, !scout,
                    Self::child_cut_node(ChildSearch::FullDepth, !scout, false), false, None, child_pv,
                    1, &mut *killer_moves, &mut *history_table, &mut *correction_history, &mut *counter_moves, deeper, &mut acc_stack).1);
                let (scout_eval, mut full_eval) = if scout { (first_eval, None) } else { (None, first_eval) };

                let re_searched = scout_eval
                    .is_some_and(|bound| Self::root_scout_beats_bound(white, bound, current_alpha, current_beta));
                #[cfg(feature = "search-diag")]
                if scout_eval.is_some() {
                    crate::search_diag::record_root_scout(re_searched);
                }
                if re_searched {
                    let (child_alpha, child_beta) = Self::root_child_window(white, current_alpha, current_beta, false);
                    full_eval = completed(self.minimax(board, turn, depth - 1,
                        child_alpha, child_beta, stats, config, service, &child_context, true,
                        Self::child_cut_node(ChildSearch::FullDepth, true, false), false, None, child_pv,
                        1, &mut *killer_moves, &mut *history_table, &mut *correction_history, &mut *counter_moves, deeper, &mut acc_stack).1);
                }
                // The clock cut the re-search of a move already proven better than the best so far.
                let re_search_cut = re_searched && full_eval.is_none();

                let Some(min_max_eval) = Self::root_move_score(scout_eval, full_eval) else {
                    board.undo_move(turn, mi);
                    Self::stamp_interrupted_pass(&mut search_result, stats, turn_counter, context.start_time);
                    break;
                };
                if re_search_cut {
                    // Whatever line the cut re-search left behind is unfinished; the move alone
                    // is what was proven.
                    child_pv[0] = None;
                }
                #[cfg(feature = "search-diag")]
                if re_searched {
                    let new_best = if white { min_max_eval > best_eval } else { min_max_eval < best_eval };
                    crate::search_diag::record_root_research(!re_search_cut, new_best);
                }

                if white {
                    if min_max_eval > search_result.best_score {
                        search_result.second_best_score = search_result.best_score;
                        search_result.best_score = min_max_eval;
                    } else if min_max_eval > search_result.second_best_score {
                        search_result.second_best_score = min_max_eval;
                    }
                } else if min_max_eval < search_result.best_score {
                    search_result.second_best_score = search_result.best_score;
                    search_result.best_score = min_max_eval;
                } else if min_max_eval < search_result.second_best_score {
                    search_result.second_best_score = min_max_eval;
                }



                board.undo_move(turn, mi);
                if white {
                    if min_max_eval > best_eval {
                        best_eval = min_max_eval;
                        current_alpha = current_alpha.max(min_max_eval);
                        let mut best_move_row = VecDeque::new();
                        best_move_row.push_back(Some(*turn));
                        for mv in child_pv.iter().take_while(|x| x.is_some()) {
                            best_move_row.push_back(*mv);
                        }
                        search_result.add_variant(Variant { best_move: Some(*turn), move_row: best_move_row, eval: min_max_eval });
                        search_result.is_white_move = white;
                        search_result.variants.sort_by(|a, b| b.eval.cmp(&a.eval)); // Highest first for white
                        stats.best_turn_nr = turn_counter as i8;
                        let calc_time_ms = context.start_time.elapsed().as_millis();
                        stats.calc_time_ms = calc_time_ms as usize;
                        stats.calculate();
                        stats.hashfull = context.zobrist_table.hashfull();
                        if config.print_info_string_during_search {
                            if let Err(_e) = service.stdout.write_get_result(&service.uci_parser.get_info_str(&search_result, stats)) {
                                logger.send("stdout channel closed during search".to_string())
                                    .expect(RIP_COULDN_SEND_TO_LOG_BUFFER_QUEUE);
                                break;
                            }
                        }
                    }
                } else if min_max_eval < best_eval {
                    best_eval = min_max_eval;
                    current_beta = current_beta.min(min_max_eval);
                    let mut best_move_row = VecDeque::new();
                    best_move_row.push_back(Some(*turn));
                    for mv in child_pv.iter().take_while(|x| x.is_some()) {
                        best_move_row.push_back(*mv);
                    }
                    search_result.add_variant(Variant { best_move: Some(*turn), move_row: best_move_row, eval: min_max_eval });
                    search_result.is_white_move = white;
                    search_result.variants.sort_by(|a, b| a.eval.cmp(&b.eval)); // Lowest first for black
                    search_result.stats.best_turn_nr = turn_counter as i8;
                    let calc_time_ms = context.start_time.elapsed().as_millis();
                    stats.calc_time_ms = calc_time_ms as usize;
                    stats.calculate();
                    stats.hashfull = context.zobrist_table.hashfull();
                    if config.print_info_string_during_search {
                        if let Err(_e) = service.stdout.write_get_result(&service.uci_parser.get_info_str(&search_result, stats)) {
                            logger.send("stdout channel closed during search".to_string())
                                .expect(RIP_COULDN_SEND_TO_LOG_BUFFER_QUEUE);
                            break;
                        }
                    } 
                }

                if re_search_cut {
                    Self::stamp_interrupted_pass(&mut search_result, stats, turn_counter, context.start_time);
                    break;
                }

                // A pass that failed high against the aspiration window ends here: the
                // aspiration loop searches it again with a wider window, and every move left
                // would only be handed an empty one.
                if config.root_pvs && current_alpha >= current_beta {
                    #[cfg(feature = "search-diag")]
                    crate::search_diag::record_root_cutoff();
                    break;
                }
                i += 1;
            }

            if !config.enable_aspiration || prev_eval.is_none() || stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
                break;
            }

            let best_score = search_result.get_eval();

            // Fail-Low / Fail-High handling. Only the bound that actually failed is
            // relaxed; the opposite bound still holds and widening it as well would
            // discard information the search just proved and enlarge the re-search tree.
            let failed_low = best_score <= alpha;
            let failed_high = best_score >= beta;

            if failed_low || failed_high {
                if delta >= config.aspiration_window_max_delta {
                    // The window has been widened repeatedly without converging. Fall back
                    // to a full window so the iteration terminates in one more pass.
                    alpha = i16::MIN;
                    beta = i16::MAX;
                } else if failed_low {
                    alpha = best_score.saturating_sub(delta);
                } else {
                    beta = best_score.saturating_add(delta);
                }
                delta = delta.saturating_mul(widening_multiplier);
                continue;
            }

            break;
        }

        let calc_time_ms = context.start_time.elapsed().as_millis();
        search_result.stats = stats.clone();
        search_result.stats.calc_time_ms = calc_time_ms as usize;
        search_result.completed = !stop_flag.load(std::sync::atomic::Ordering::Relaxed);
        board.search_root_len = usize::MAX;
        stats.hashfull = context.zobrist_table.hashfull();
        crate::nnue_prof::end_search(prof_start);
        crate::nnue_prof::dump();
        crate::search_diag::dump();
        crate::search_diag::dump_tt(context.zobrist_table);
        crate::search_diag::dump_tree(
            search_result.stats.calculated_nodes,
            search_result.stats.eval_nodes,
        );
        search_result
    }

    /// The lines 2 to `lines` of a `MultiPV` iteration (`task.md` 8.2), after `first`, the
    /// iteration's normal search: line `k` searches the root without the first moves of the lines
    /// before it, seeded with `prev_scores[k - 1]`, line `k`'s score at the previous depth. Stops
    /// at the first line the clock interrupts or that has no move left, so every line returned is
    /// complete. Each comes with its own statistics. `on_line` sees every line searched, as soon as
    /// it ends, with its statistics and whether it completed, so the caller can report the ranking
    /// line by line and count the nodes of an interrupted one too. `node_budget` is what `go nodes`
    /// leaves for all of them together, in visited positions, and `node_sharing` what the helper
    /// threads of the `go` count towards it. `shared` and `tables` as in [`Self::search`].
    #[allow(clippy::too_many_arguments)]
    pub fn get_further_lines(
        &self,
        board: &mut Board,
        depth: i32,
        lines: usize,
        first: &SearchResult,
        prev_scores: &[Option<i16>],
        config: &Config,
        service: &Service,
        shared: &crate::model::SearchShared,
        tables: &mut crate::model::SearchTables,
        start_time: std::time::Instant,
        target_time: Option<i32>,
        on_line: &mut dyn FnMut(&SearchResult, &Stats, bool),
        node_budget: Option<usize>,
        node_sharing: &crate::model::NodeSharing,
    ) -> Vec<(SearchResult, Stats)> {
        let mut visited = 0;
        let white = board.white_to_move;
        let mut excluded: Vec<Turn> = first.variants.first().and_then(|v| v.best_move).into_iter().collect();
        let mut further = Vec::new();
        for k in 1..lines {
            if excluded.len() < k {
                break;
            }
            let mut stats = Stats {
                node_limit: node_budget.map(|budget| budget.saturating_sub(visited)),
                node_sharing: node_sharing.clone(),
                ..Stats::default()
            };
            let seed = prev_scores.get(k).copied().flatten();
            let result = self.search(board, depth, white, &mut stats, config, service,
                shared, tables, start_time, target_time, seed, &excluded);
            let best = result.variants.first().and_then(|v| v.best_move);
            let complete = result.completed && best.is_some();
            visited += stats.calculated_nodes;
            on_line(&result, &stats, complete);
            let Some(best) = best.filter(|_| complete) else { break };
            excluded.push(best);
            further.push((result, stats));
        }
        further
    }

    /// The window a root move's child is searched with.
    ///
    /// The root works on the absolute, White-positive scale and `minimax` is negamax, so a White
    /// root negates the window for its child and a Black root does not. `scout` marks a later
    /// root move on the root's Principal Variation Search (`Config::root_pvs`): it only has to
    /// show whether it beats the bound the root already holds, `current_alpha` for White and
    /// `current_beta` for Black, and is searched on a null window there.
    ///
    /// Saturating throughout: a full window starts at `i16::MIN`, and the bounds can sit at a mate
    /// score. What saturation leaves outside the mate range, the child's Mate Distance Pruning
    /// clamps before anything reads it.
    #[inline(always)]
    fn root_child_window(white: bool, current_alpha: i16, current_beta: i16, scout: bool) -> (i16, i16) {
        let (alpha, beta) = match (scout, white) {
            (false, _) => (current_alpha, current_beta),
            (true, true) => (current_alpha, current_alpha.saturating_add(1)),
            (true, false) => (current_beta.saturating_sub(1), current_beta),
        };
        if white {
            (beta.saturating_neg(), alpha.saturating_neg())
        } else {
            (alpha, beta)
        }
    }

    /// Whether a root move's null-window score beats the bound it was searched at, on the absolute
    /// scale, so that it has to be searched again with the full window to get its exact score and
    /// its line. A score at the bound is not better: it ties the move already held.
    #[inline(always)]
    fn root_scout_beats_bound(white: bool, score: i16, current_alpha: i16, current_beta: i16) -> bool {
        if white { score > current_alpha } else { score < current_beta }
    }

    /// What a root move leaves for the root to record: `full` is the score of its full-window
    /// search and `scout` of its null-window one, each `None` where that search did not run or
    /// the clock interrupted it.
    ///
    /// A null-window fail-high whose re-search the clock cut short is still kept, with the bound
    /// it proved: the move is better than the best so far, and R19 (`game_handler.rs`,
    /// `proven_better_while_interrupted`) exists to play such a move rather than throw it away.
    /// An interrupted null-window search proved nothing and leaves nothing.
    #[inline(always)]
    fn root_move_score(scout: Option<i16>, full: Option<i16>) -> Option<i16> {
        full.or(scout)
    }

    /// Stamps the statistics of a root pass the clock ended, at the move it was on.
    fn stamp_interrupted_pass(search_result: &mut SearchResult, stats: &Stats, turn_counter: i32,
                              start_time: std::time::Instant) {
        search_result.stats = stats.clone();
        search_result.stats.best_turn_nr = turn_counter as i8;
        search_result.stats.calc_time_ms = start_time.elapsed().as_millis() as usize;
    }


    /// Writes `mv` followed by the child's principal variation into `pv`.
    ///
    /// Every reader of a line stops at its first `None` - `get_moves` collects it with
    /// `take_while`, and a table cutoff writes `[m, None]` - so the child's line is copied up to
    /// and including its terminator and the rest of `pv` is left as it was. Clearing all 128 slots
    /// on entry and copying 127 on every alpha raise, which this replaces, wrote about 4 KB per
    /// node for the same line.
    #[inline(always)]
    fn write_pv(pv: &mut [Option<Turn>; 128], mv: Turn, child_pv: &[Option<Turn>; 128]) {
        pv[0] = Some(mv);
        let len = child_pv[..127].iter().position(Option::is_none).map_or(127, |end| end + 1);
        pv[1..=len].copy_from_slice(&child_pv[..len]);
    }

    #[inline(always)]
    fn get_piece_value(&self, piece: u8, _config: &Config) -> i16 {
        match piece {
            10 | 20 => crate::pst::PIECE_EVAL_PAWN,
            11 | 21 => crate::pst::PIECE_EVAL_ROOK,
            12 | 22 => crate::pst::PIECE_EVAL_KNIGHT,
            13 | 23 => crate::pst::PIECE_EVAL_BISHOP,
            14 | 24 => crate::pst::PIECE_EVAL_QUEEN,
            15 | 25 => 20000, // King has "infinite" value proxy
            _ => 0,
        }
    }

    fn get_least_valuable_attacker(&self, board: &Board, target_idx: u8, white: bool, occupied: u64, movegen: &MoveGenService) -> Option<(u8, u8)> {
        let attackers_mask = movegen.get_attackers_mask_for_see(board, !white, target_idx, occupied);
        let active_attackers = attackers_mask & occupied;
        if active_attackers == 0 {
            return None;
        }

        let piece_order = if white {
            [
                (10, crate::model::WHITE_PAWN),
                (12, crate::model::WHITE_KNIGHT),
                (13, crate::model::WHITE_BISHOP),
                (11, crate::model::WHITE_ROOK),
                (14, crate::model::WHITE_QUEEN),
                (15, crate::model::WHITE_KING),
            ]
        } else {
            [
                (20, crate::model::BLACK_PAWN),
                (22, crate::model::BLACK_KNIGHT),
                (23, crate::model::BLACK_BISHOP),
                (21, crate::model::BLACK_ROOK),
                (24, crate::model::BLACK_QUEEN),
                (25, crate::model::BLACK_KING),
            ]
        };

        for &(piece_val, bb_idx) in &piece_order {
            let intersect = board.bitboards[bb_idx] & active_attackers;
            if intersect != 0 {
                let attacker_sq = intersect.trailing_zeros() as u8;
                return Some((attacker_sq, piece_val));
            }
        }

        None
    }

    #[inline(always)]
    pub fn see(&self, board: &Board, mv: &Turn, config: &Config, movegen: &MoveGenService) -> i16 {
        let from = mv.from as usize;
        let to = mv.to as usize;

        let mut gain = [0i16; 32];
        let mut depth = 0;

        let mut current_attacker = board.get_piece_at(mv.from);

        let mut occupied = board.occupied;
        occupied &= !(1u64 << from);

        // En passant is the one capture whose victim does not stand on the arrival square: the
        // captured pawn is beside it, so `get_piece_at(mv.to)` reports an empty square and the
        // pawn would additionally keep blocking the exchange rays. Both have to be corrected
        // before the swap list is built, or a defended en passant capture scores a full pawn
        // too low and is pruned as a losing capture.
        let is_en_passant = (current_attacker == 10 || current_attacker == 20)
            && mv.capture != 0
            && mv.promotion == 0
            && mv.to as i8 == board.field_for_en_passante;

        gain[0] = if is_en_passant {
            let captured_sq = if current_attacker == 10 { to - 8 } else { to + 8 };
            occupied &= !(1u64 << captured_sq);
            crate::pst::PIECE_EVAL_PAWN
        } else {
            self.get_piece_value(board.get_piece_at(mv.to), config)
        };

        let mut white_to_move = !board.white_to_move;

        while let Some((attacker_sq, attacker_piece)) = self.get_least_valuable_attacker(board, to as u8, white_to_move, occupied, movegen) {
            if depth >= 31 {
                break;
            }
            depth += 1;
            gain[depth] = self.get_piece_value(current_attacker, config);
            current_attacker = attacker_piece;
            occupied &= !(1u64 << attacker_sq);
            white_to_move = !white_to_move;
        }

        while depth > 0 {
            gain[depth - 1] -= gain[depth].max(0);
            depth -= 1;
        }

        gain[0]
    }

    /// A lower bound of [`Self::see`] from two lookups: the opponent may always decline to
    /// recapture, so the exchange never ends below the victim minus the capturing piece. The
    /// victim and the capturer are valued exactly as `see` values them, en passant included, and
    /// its back-propagation subtracts at most the capturer's value from the victim, which is what
    /// makes this a bound of `see` itself and not only of the true exchange.
    #[inline(always)]
    pub fn see_floor(&self, board: &Board, mv: &Turn, config: &Config) -> i16 {
        let attacker = board.get_piece_at(mv.from);
        let is_en_passant = (attacker == 10 || attacker == 20)
            && mv.capture != 0
            && mv.promotion == 0
            && mv.to as i8 == board.field_for_en_passante;
        let victim = if is_en_passant {
            crate::pst::PIECE_EVAL_PAWN
        } else {
            self.get_piece_value(board.get_piece_at(mv.to), config)
        };
        victim - self.get_piece_value(attacker, config)
    }

    /// `see(mv) >= threshold`, answered from [`Self::see_floor`] whenever the floor already clears
    /// the threshold - a capture of an equal or more valuable piece against a non-positive one.
    #[inline(always)]
    pub fn see_ge(&self, board: &Board, mv: &Turn, threshold: i16, config: &Config, movegen: &MoveGenService) -> bool {
        self.see_floor(board, mv, config) >= threshold
            || self.see(board, mv, config, movegen) >= threshold
    }

    /// One negamax node. `alpha`, `beta` and the returned score are **relative to the side to
    /// move**: a higher score is better for whoever is on move, whichever colour that is. The
    /// absolute, White-positive scale that `SearchResult` and the UCI layer are written in is
    /// entered and left exactly once, in [`Self::get_moves`].
    ///
    /// Three of the recursive calls below — the Null Move verification search, the razoring
    /// Quiescence Search and [`Self::singular_verification`] — re-enter *this same node* with a
    /// different move list or depth. They keep the window and the score as they are. Every other
    /// recursion follows a `do_move` or a null move, and negates both.
    fn minimax(&self, board: &mut Board, turn: &Turn, depth: i32,
        mut alpha: i16, mut beta: i16, stats: &mut Stats, config: &Config, service: &Service,
        context: &SearchContext, is_pv: bool, cut_node: bool,
        skip_null_move: bool,
        excluded_move: Option<Turn>,
        pv: &mut [Option<Turn>; 128],
        ply: i32, killer_moves: &mut [[Option<Turn>; 2]; 128],
        history_table: &mut [[[i32; 64]; 64]; 2],
        correction_history: &mut crate::model::CorrectionTables,
        counter_moves: &mut [[Option<Turn>; 64]; 64],
        buffers: &mut [crate::model::NodeBuffers],
        acc_stack: &mut crate::nnue_service::AccStack)
        -> (Option<Turn>, i16) {
        debug_assert!(!(is_pv && cut_node), "a PV node is never an expected cut node");

        // The two properties the whole negamax conversion rests on. `white` used to be threaded
        // through as a parameter and was always the board's own side to move; and `get_moves`
        // enters at ply 1, while the three same-node re-entries pass `ply` unchanged. The second
        // one is what guarantees Mate Distance Pruning always runs, and therefore that `alpha`
        // and `beta` are inside `[-(MATE_SCORE - ply), MATE_SCORE - ply]` before any other code
        // reads them — which is what makes every negation below exact.
        debug_assert!(ply > 0, "minimax entered at ply 0: Mate Distance Pruning would not run");

        let white = board.white_to_move;

        // Every reader of a principal variation stops at its first `None`, so an empty line is
        // one write. See `write_pv`.
        pv[0] = None;

        // Saturating index for all ply-indexed tables (killer moves and accumulator stack).
        let ply_idx = (ply.max(0) as usize).min(MAX_PLY - 1);

        // This node's buffers, and the ones its children may use. Constructing them per node
        // instead writes about 6 KB that nothing reads back, which is what `model::NodeBuffers`
        // documents. The fallback builds them on the stack the way every node used to, so an
        // arena that runs out costs time and not correctness.
        let mut fallback_buffers;
        let mut no_deeper: [crate::model::NodeBuffers; 0] = [];
        let (level, deeper) = match buffers.split_first_mut() {
            Some(split) => split,
            None => {
                fallback_buffers = crate::model::NodeBuffers::new();
                (&mut fallback_buffers, &mut no_deeper[..])
            }
        };
        let crate::model::NodeBuffers { moves: turns, pv: child_pv } = level;

        if context.stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
            // An abandoned search returns its worst possible score. `-i16::MAX` rather than
            // `i16::MIN` so that a parent may negate it; the value is discarded by every caller
            // once the stop flag is set, and the Transposition Table write below is skipped, so
            // the one-unit difference from the pre-refactor sentinel reaches nothing.
            return (None, -i16::MAX);
        }

        // A position on the board for the third time is a draw, whatever its table entry, its
        // static evaluation or a Quiescence Search say about it - and every one of those used to
        // answer first. The only draw test sat after move generation, so a repeated position was
        // scored from the entry an earlier visit stored, Null Move Pruning, Reverse Futility
        // Pruning and razoring returned their static bounds ahead of it, and the Quiescence Search
        // stood pat. The engine walked into threefolds from won positions because the table still
        // read them as won. Nothing is stored: the draw belongs to the path, not the position.
        if board.game_status == GameStatus::Draw {
            return (None, 0);
        }

        // Hard ply ceiling. Check Extensions can keep the remaining depth constant along a
        // forcing line, so the ply may grow past the nominal root depth. Terminating with a
        // static evaluation here guarantees that every ply-indexed table access below stays
        // within bounds and that the search tree remains finite.
        if ply >= MAX_PLY as i32 - 1 {
            let (abs_alpha, abs_beta) = Self::absolute_window(white, alpha, beta);
            let absolute = service.eval.calc_eval_known_check_with_acc(
                board, config, &service.move_gen, &service.pawn_table,
                abs_alpha, abs_beta, config.lazy_eval_margin_search, turn.gives_check,
                if config.use_nnue && service.eval.nnue_net.loaded { crate::nnue_prof::needed_at(ply_idx); Some(&acc_stack[ply_idx]) } else { None },
            );
            return (None, Self::relative_score(white, absolute));
        }

        // Extension budget bookkeeping. Without extensions the search satisfies
        // `depth == root_depth - ply` exactly, so any surplus depth is precisely the
        // number of extensions already granted along the path to this node. Reduced
        // searches (NMP, LMR) enter with a smaller depth and would otherwise appear to
        // have budget to spare, so the count is clamped at zero.
        let extensions_used = (depth + ply - context.root_depth).max(0);
        let extension_budget = if config.check_extension_budget_divisor > 0 {
            context.root_depth / config.check_extension_budget_divisor
        } else {
            i32::MAX
        };
        let may_extend = extensions_used < extension_budget;

        // Mate Distance Pruning at node entry. Both bounds are expressed through
        // `MATE_SCORE` so they stay exactly as wide as the scores the terminal nodes
        // below can actually produce.
        if ply > 0 {
            let mate_value = crate::model::MATE_SCORE - ply as i16;
            if mate_value < beta {
                beta = beta.min(mate_value);
                if alpha >= beta {
                    return (None, beta);
                }
            }
            let mate_value = -(crate::model::MATE_SCORE - ply as i16);
            if mate_value > alpha {
                alpha = alpha.max(mate_value);
                if alpha >= beta {
                    return (None, alpha);
                }
            }
        }

        let mut tt_move = None;
        // The singularity candidate for this node: the de-normalised Transposition Table score,
        // the depth it was established at, and the bound it carries. Captured separately from the
        // cutoff below because Singular Extensions accept an entry up to
        // `singular_tt_depth_margin` plies shallower than this node, which is less than the
        // cutoff demands. Guarded by the feature flag so the shipped search pays one bool test
        // and not the de-normalisation.
        let mut tt_entry: Option<(i16, i32, crate::zobrist::TranspositionType)> = None;
        // The full static evaluation of this position, White-positive, as soon as one is known -
        // from the entry, or computed here without a lazy return - and [`NO_STATIC_EVAL`]
        // until then. Every store of this node carries it (`task.md` 25.3).
        let mut node_static_eval = crate::zobrist::NO_STATIC_EVAL;

        // Transposition Table Lookup
        if depth > 0 && config.use_zobrist {
            if board.cached_hash == 0 {
                board.cached_hash = crate::zobrist::gen_hash(board);
            }
            if let Some(entry) = context.zobrist_table.get_entry(board.cached_hash) {
                tt_move = entry.decompress_move(board);
                node_static_eval = entry.static_eval;
                if config.enable_singular_extensions {
                    let mut candidate_eval = entry.eval;
                    if candidate_eval > 30000 {
                        candidate_eval -= ply as i16;
                    } else if candidate_eval < -30000 {
                        candidate_eval += ply as i16;
                    }
                    tt_entry = Some((candidate_eval, entry.depth as i32, entry.entry_type));
                }
                // A verification search for Singular Extensions must not be answered out of the
                // table: the entry describes this position *with* the excluded move in it, and
                // returning it would hand back the very score the verification is trying to beat.
                //
                // With `tt_cut_pv_guard` a PV node does not end on the entry either: the entry
                // holds one move and no line, so the reported variation would stop here.
                if excluded_move.is_none() && entry.depth as i32 >= depth
                    && !(config.tt_cut_pv_guard && is_pv) {
                    let mut entry_eval = entry.eval;
                    // De-normalize mate score
                    if entry_eval > 30000 {
                        entry_eval -= ply as i16;
                    } else if entry_eval < -30000 {
                        entry_eval += ply as i16;
                    }

                    let decompressed = tt_move;

                    match entry.entry_type {
                        crate::zobrist::TranspositionType::Exact => {
                            if let Some(m) = decompressed {
                                pv[0] = Some(m);
                                pv[1] = None;
                            }
                            return (decompressed, entry_eval);
                        }
                        crate::zobrist::TranspositionType::LowerBound => {
                            alpha = alpha.max(entry_eval);
                            if alpha >= beta {
                                if let Some(m) = decompressed {
                                    pv[0] = Some(m);
                                    pv[1] = None;
                                }
                                return (decompressed, entry_eval);
                            }
                        }
                        crate::zobrist::TranspositionType::UpperBound => {
                            beta = beta.min(entry_eval);
                            if alpha >= beta {
                                if let Some(m) = decompressed {
                                    pv[0] = Some(m);
                                    pv[1] = None;
                                }
                                return (decompressed, entry_eval);
                            }
                        }
                    }
                }
            }
        }

        // Syzygy tablebases (Matt-Magie step 121). A position with few enough pieces, reached by a
        // capture or a pawn move (a fresh fifty-move counter, which a WDL table needs) and without
        // a castling right, has a known value, and the node returns it: `TB_WIN_SCORE - ply` for a
        // win, its negation for a loss, 0 for a draw (also a win or loss the fifty-move rule
        // turns into one). It is taken as exact. A faster mate inside the table is not searched
        // for - the root plays a covered position from the table anyway - while a mate the search
        // finds before the table still scores above every tablebase win. Stored deeper than any
        // search reaches. Without tables `largest()` is 0 and nothing changes.
        if depth > 0
            && excluded_move.is_none()
            && crate::syzygy::largest() != 0
            && board.history_len > 0
            && board.irreversible_floor + 1 == board.history_len
            && let Some(wdl) = crate::syzygy::probe_wdl(board)
        {
            stats.tb_hits += 1;
            let value = match wdl.signum() {
                1 => crate::syzygy::TB_WIN_SCORE - ply as i16,
                -1 => -(crate::syzygy::TB_WIN_SCORE - ply as i16),
                _ => 0,
            };
            if config.use_zobrist {
                context.zobrist_table.insert_entry(
                    board.cached_hash,
                    crate::zobrist::TranspositionEntry {
                        key: board.cached_hash,
                        eval: value,
                        depth: (depth + 6).min(i8::MAX as i32) as i8,
                        entry_type: crate::zobrist::TranspositionType::Exact,
                        best_move: crate::zobrist::TranspositionEntry::compress_move(None),
                        static_eval: node_static_eval,
                    },
                );
            }
            return (None, value);
        }

        // Window actually searched, captured *after* a Transposition Table hit may have
        // narrowed alpha/beta. The bound stored below must describe the search that was
        // really performed: classifying a fail-soft score against the pre-narrowing window
        // would label a fail-low result as Exact and corrupt the table.
        let orig_alpha = alpha;
        let orig_beta = beta;

        // Precalculate static_eval for RFP and Futility Pruning when depth > 0 and not in check.
        // Evaluation is absolute and this search is negamax, so the window is converted on the
        // way in and the score on the way out. That single negation is what lets Reverse
        // Futility Pruning, razoring and Futility Pruning below each be one branch instead of two.
        //
        // Matt-Magie step 77 (master step 51): a position's static evaluation never changes, so one
        // the entry carries is used as it is. It is the raw full value; the Correction History is
        // applied on top of it below, exactly as on a computed one.
        let mut raw_static_eval_full = false;
        let static_eval = if depth > 0 && !turn.gives_check {
            #[cfg(feature = "search-diag")]
            crate::search_diag::record_static_eval(false);
            let absolute = if node_static_eval != crate::zobrist::NO_STATIC_EVAL {
                #[cfg(feature = "search-diag")]
                Self::diag_check_served_static_eval(false, node_static_eval, board, config, service);
                raw_static_eval_full = true;
                node_static_eval
            } else {
                let (abs_alpha, abs_beta) = Self::absolute_window(white, alpha, beta);
                let (absolute, full) = service.eval.calc_eval_known_check_with_acc_full(
                    board, config, &service.move_gen, &service.pawn_table,
                    abs_alpha, abs_beta, config.lazy_eval_margin_search, false,
                    if config.use_nnue && service.eval.nnue_net.loaded { crate::nnue_prof::needed_at(ply_idx); Some(&acc_stack[ply_idx]) } else { None },
                );
                raw_static_eval_full = full;
                if full {
                    node_static_eval = absolute;
                }
                absolute
            };
            let relative = Self::relative_score(white, absolute);
            // Matt-Magie step 74 (master step 64): every reader below -- Reverse Futility
            // Pruning, the Null Move gate, razoring and Futility Pruning -- sees the corrected
            // value.
            if config.enable_correction_history {
                Self::corrected_eval(correction_history, relative, white, board, config)
            } else {
                relative
            }
        } else {
            0
        };

        // 0. Reverse Futility Pruning (RFP) / Static Null Move Pruning, ahead of Null Move Pruning
        // where the published formulation has it (`task.md` 21.3). The order decides no cut -- a
        // node this rule may cut would be cut behind a failed null search all the same, see
        // `Config::rfp_before_nmp` -- so ahead of it the rule only spares that null search.
        if config.rfp_before_nmp
            && let Some(score) = self.reverse_futility_cut(board, turn, depth, beta, static_eval, is_pv, config)
        {
            #[cfg(feature = "search-diag")]
            crate::search_diag::record_rfp_cut(depth, is_pv,
                Self::nmp_would_search(config, skip_null_move, depth, is_pv, static_eval, beta));
            return (None, score);
        }

        // The candidate population for `task.md` 20.1 and 20.2: every node that reached this
        // rule before the two guards below existed. Compiled out unless `search-diag` is on, so
        // the shipped build re-evaluates nothing.
        #[cfg(feature = "search-diag")]
        if config.enable_nmp
            && !skip_null_move
            && depth >= config.nmp_depth_threshold
            && !turn.gives_check
            && self.has_non_pawn_material(board, board.white_to_move)
        {
            crate::search_diag::record_nmp_candidate(
                depth,
                config.nmp_pv_guard && is_pv,
                config.nmp_static_eval_gate && static_eval < beta,
            );
        }

        // 0. Null Move Pruning (NMP)
        //
        // The two guards below are `task.md` 20.2 and 20.1. Both are placed ahead of
        // `has_non_pawn_material`, the only call in this condition: everything above it is a
        // comparison on a value that is already in a register.
        if config.enable_nmp
            && !skip_null_move
            && depth >= config.nmp_depth_threshold
            && !turn.gives_check
            // 20.2. The rule speculates, and on the principal variation the score it returns is
            // the one that reaches the root. Razoring, Futility Pruning and Late Move Pruning all
            // carry this guard already; this rule and Reverse Futility Pruning did not. Ships
            // disabled -- see `task.md` 20.2 and the note on `Config::nmp_pv_guard`.
            && (!config.nmp_pv_guard || !is_pv)
            // 20.1. The null move asks whether giving the opponent a free move still fails high.
            // At a node whose *static* evaluation is already below `beta`, that question has a
            // predictable answer and the reduced search that asks it is close to pure cost.
            //
            // On this branch `calc_eval` returns the network score before the lazy-evaluation
            // block is reached, so the gate reads a full evaluation and the lazy contract that
            // makes it safe on `master` is not even needed here.
            && (!config.nmp_static_eval_gate || static_eval >= beta)
            // A mated `beta` is cleared by every static evaluation, and the reduced null search
            // cannot see a quiet mate, so the cut would claim "not mated that fast" without
            // evidence. The same bound every other pruning rule carries.
            && beta.abs() < 20000
            && self.has_non_pawn_material(board, board.white_to_move)
        {
            // `static_eval` is the sentinel `0` outside `depth > 0 && !turn.gives_check`. This
            // rule needs `depth >= nmp_depth_threshold` and `!turn.gives_check`, which is a
            // strict subset, so the gate above can never read the sentinel.
            debug_assert!(depth > 0 && !turn.gives_check,
                "NMP reached a node where `static_eval` is the sentinel 0");
            let old_white_to_move = board.white_to_move;
            let old_field_for_en_passante = board.field_for_en_passante;
            let old_hash = board.cached_hash;
            // A null child without a legal move writes `Draw` onto the board, and nothing undoes
            // a null move the way `undo_move` undoes a real one, so the status is saved here.
            let old_game_status = board.game_status.clone();
            // A null move pushes no history entry, so nothing before it may count as a repetition
            // of what follows: the cycle a pass makes possible is not one either side can force.
            let old_irreversible_floor = board.irreversible_floor;
            board.irreversible_floor = board.history_len;

            // Make Null Move. The hash is derived from the position as it still stands, because
            // the en passant key is only part of it when the side to move can actually capture.
            board.cached_hash = crate::zobrist::null_move_hash(board);
            board.white_to_move = !board.white_to_move;
            board.field_for_en_passante = -1;

            let reduced_depth = Self::nmp_child_depth(depth, config);

            let child_ply_idx = ((ply + 1).max(0) as usize).min(MAX_PLY - 1);
            if config.use_nnue && service.eval.nnue_net.loaded {
                crate::nnue_prof::step_into(child_ply_idx, true);
                acc_stack[child_ply_idx] = acc_stack[ply_idx];
            }

            // The side to move has changed even though no move was played, so this is one of
            // the recursions that negates: the child searches the null window at `-beta`, and
            // its score comes back on the opponent's scale.
            let null_eval = -self.minimax(
                board, turn, reduced_depth,
                -beta, -beta + 1, stats, config, service, context,
                is_pv, Self::child_cut_node(ChildSearch::NullMove, is_pv, cut_node), true, None, child_pv, ply + 1, killer_moves, history_table, correction_history, counter_moves, deeper, acc_stack
            ).1;

            // Undo Null Move
            board.white_to_move = old_white_to_move;
            board.field_for_en_passante = old_field_for_en_passante;
            board.cached_hash = old_hash;
            board.game_status = old_game_status;
            board.irreversible_floor = old_irreversible_floor;

            if null_eval >= beta {
                // Verification Search for high depths. The null move has already been undone,
                // so this re-searches *this* node at a reduced depth and therefore runs at
                // `ply`, not `ply + 1`: the position's distance from the root has not changed.
                // Passing `ply + 1` would tighten Mate Distance Pruning by one ply and would
                // write a mate score normalised against the wrong ply under this node's own
                // hash - which the early return below then leaves in place as the entry for
                // this position.
                if config.nmp_verification && depth >= config.nmp_verification_threshold {
                    // Same node, same side to move, same ply: the window and the score pass
                    // through unchanged.
                    let verify_eval = self.minimax(
                        board, turn, reduced_depth,
                        alpha, beta, stats, config, service, context,
                        is_pv, Self::child_cut_node(ChildSearch::SameNode, is_pv, cut_node), true, None, child_pv, ply, killer_moves, history_table, correction_history, counter_moves, deeper, acc_stack
                    ).1;

                    #[cfg(feature = "search-diag")]
                    crate::search_diag::record_nmp_verification(verify_eval >= beta);

                    if verify_eval >= beta {
                        #[cfg(feature = "search-diag")]
                        crate::search_diag::record_nmp_cut();
                        return (None, beta);
                    }
                } else {
                    #[cfg(feature = "search-diag")]
                    crate::search_diag::record_nmp_cut();
                    return (None, beta);
                }
            }
        }

        // 0.5. Reverse Futility Pruning behind Null Move Pruning: the order of every release up to
        // v0.46.3, kept behind `rfp_before_nmp` off. At `depth >= nmp_depth_threshold` this only
        // ever sees a node whose null search failed or never ran.
        if !config.rfp_before_nmp
            && let Some(score) = self.reverse_futility_cut(board, turn, depth, beta, static_eval, is_pv, config)
        {
            #[cfg(feature = "search-diag")]
            crate::search_diag::record_rfp_cut(depth, is_pv,
                Self::nmp_would_search(config, skip_null_move, depth, is_pv, static_eval, beta));
            return (None, score);
        }

        // 0.6. Razoring at depth 1.
        //
        // When the static evaluation trails the window by more than `razoring_margin`, one ply is
        // very unlikely to recover the gap, and the node's whole move loop is spent proving a
        // fail-low that a Quiescence Search can establish directly. The qsearch is a verification,
        // not an assumption: only a score that confirms the fail-low is returned, so a tactical
        // recovery inside the horizon still puts the node back into the normal search.
        //
        // This overlaps by construction with Futility Pruning, which at depth 1 already deletes
        // the quiet, unimportant moves under a narrower margin. What razoring adds is the rest of
        // the node - captures, promotions, checking moves, the TT move, killers and the counter
        // move - each of which is otherwise played and searched at depth 0, i.e. one qsearch per
        // move where the rule needs one for the whole node.
        //
        // The early return deliberately bypasses the Transposition Table write below, exactly as
        // Null Move Pruning and Reverse Futility Pruning do. `task.md` 8.1 cost roughly two
        // hundred Elo by writing a fail-soft score into the table; a rule that returns before the
        // store cannot repeat it.
        if config.enable_razoring
            && depth == 1
            && !is_pv
            && !turn.gives_check
            && alpha.abs() < 20000
            && beta.abs() < 20000
            && static_eval + config.razoring_margin <= alpha
        {
            // Same node at depth 0, i.e. a Quiescence Search of this position: the window and
            // the score pass through unchanged.
            let razor_eval = self.minimax(
                board, turn, 0,
                alpha, alpha + 1, stats, config, service, context,
                false, Self::child_cut_node(ChildSearch::SameNode, false, cut_node), skip_null_move, None, child_pv, ply, killer_moves, history_table,
                correction_history, counter_moves, deeper, acc_stack
            ).1;
            if razor_eval <= alpha {
                return (None, razor_eval);
            }
        }

        let counter_move = if config.enable_counter_moves && ply > 0 {
            counter_moves[turn.from as usize][turn.to as usize]
        } else {
            None
        };

        // SearchContext for current ply with specific killer moves and counter move
        let current_context = SearchContext {
            zobrist_table: context.zobrist_table,
            stop_flag: context.stop_flag,
            pondering: context.pondering,
            pv_nodes: context.pv_nodes,
            killer_moves: killer_moves[ply_idx],
            history_table,
            counter_move,
            start_time: context.start_time,
            target_time: context.target_time,
            root_moves_total: context.root_moves_total,
            root_moves_searched: context.root_moves_searched,
            root_depth: context.root_depth,
        };

        // 0.8. ProbCut (Matt-Magie step 83 on master, ported in step 85, `task.md` 26). Ahead of the
        // node's own move generation. This branch has no Internal Iterative Reduction, so the gate
        // reads the node's own depth. See [`Self::probcut`].
        if config.enable_probcut
            && depth >= config.probcut_min_depth
            && !is_pv
            && !turn.gives_check
            && excluded_move.is_none()
            && beta.abs() < 20000
            && self.probcut(
                board, depth, beta, static_eval, ply, cut_node, stats, config, service,
                &current_context, turns, child_pv, killer_moves, history_table,
                correction_history, counter_moves, deeper, acc_stack)
        {
            return (None, beta);
        }

        // Quiescence Search (depth <= 0)
        if depth <= 0 {
            stats.add_eval_nodes(1);

            let mut tt_move = None;

            // 1. Transposition Table Lookup in Quiescence Search
            if config.use_zobrist && config.enable_qs_tt {
                if board.cached_hash == 0 {
                    board.cached_hash = crate::zobrist::gen_hash(board);
                }
                if let Some(entry) = context.zobrist_table.get_entry(board.cached_hash) {
                    tt_move = entry.decompress_move(board);
                    if entry.static_eval != crate::zobrist::NO_STATIC_EVAL {
                        node_static_eval = entry.static_eval;
                    }
                    // `tt_cut_pv_guard`: a PV node searches its captures out, as in the main search.
                    if entry.depth >= 0 && !(config.tt_cut_pv_guard && is_pv) {
                        let mut entry_eval = entry.eval;
                        // De-normalize mate score
                        if entry_eval > 30000 {
                            entry_eval -= ply as i16;
                        } else if entry_eval < -30000 {
                            entry_eval += ply as i16;
                        }

                        match entry.entry_type {
                            crate::zobrist::TranspositionType::Exact => {
                                if let Some(m) = tt_move {
                                    pv[0] = Some(m);
                                    pv[1] = None;
                                }
                                return (tt_move, entry_eval);
                            }
                            crate::zobrist::TranspositionType::LowerBound => {
                                alpha = alpha.max(entry_eval);
                                if alpha >= beta {
                                    if let Some(m) = tt_move {
                                        pv[0] = Some(m);
                                        pv[1] = None;
                                    }
                                    return (tt_move, entry_eval);
                                }
                            }
                            crate::zobrist::TranspositionType::UpperBound => {
                                beta = beta.min(entry_eval);
                                if alpha >= beta {
                                    if let Some(m) = tt_move {
                                        pv[0] = Some(m);
                                        pv[1] = None;
                                    }
                                    return (tt_move, entry_eval);
                                }
                            }
                        }
                    }
                }
            }

            // Window actually searched, captured after a Transposition Table hit may have
            // narrowed alpha/beta (see the equivalent note in the main search).
            let orig_alpha = alpha;
            let orig_beta = beta;

            let in_check = turn.gives_check;
            let mut stand_pat = 0;
            // Dead store: in check the move loop always assigns before this is read, because a
            // check with no legal reply returns as checkmate above; out of check `stand_pat`
            // takes its place immediately below.
            let mut eval = -i16::MAX;
            let mut best_move: Option<Turn> = None;

            if !in_check {
                #[cfg(feature = "search-diag")]
                crate::search_diag::record_static_eval(true);
                // From the entry when it carries the evaluation, as in the main search above.
                let absolute = if node_static_eval != crate::zobrist::NO_STATIC_EVAL {
                    #[cfg(feature = "search-diag")]
                    Self::diag_check_served_static_eval(true, node_static_eval, board, config, service);
                    node_static_eval
                } else {
                    let (abs_alpha, abs_beta) = Self::absolute_window(white, alpha, beta);
                    let (absolute, full) = service.eval.calc_eval_known_check_with_acc_full(
                        board, config, &service.move_gen, &service.pawn_table,
                        abs_alpha, abs_beta, config.lazy_eval_margin_qs, false,
                        if config.use_nnue && service.eval.nnue_net.loaded { crate::nnue_prof::needed_at(ply_idx); Some(&acc_stack[ply_idx]) } else { None },
                    );
                    if full {
                        node_static_eval = absolute;
                    }
                    absolute
                };
                stand_pat = Self::relative_score(white, absolute);
                if config.enable_correction_history {
                    stand_pat = Self::corrected_eval(correction_history, stand_pat, white, board, config);
                }
                eval = stand_pat;

                // Stand-pat cutoff. Standing pat is a lower bound on what the side to move can
                // reach, so a score at or above beta ends the node and is stored as such.
                if stand_pat >= beta {
                    if config.use_zobrist && config.enable_qs_tt && !context.stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
                        let mut stored_eval = stand_pat;
                        if stand_pat > 30000 {
                            stored_eval = stand_pat.saturating_add(ply as i16);
                        } else if stand_pat < -30000 {
                            stored_eval = stand_pat.saturating_sub(ply as i16);
                        }
                        context.zobrist_table.insert_entry(
                            board.cached_hash,
                            crate::zobrist::TranspositionEntry {
                                key: board.cached_hash,
                                eval: stored_eval,
                                depth: 0,
                                entry_type: crate::zobrist::TranspositionType::LowerBound,
                                best_move: 0,
                                static_eval: node_static_eval,
                            },
                        );
                    }
                    return (None, stand_pat);
                }
                alpha = alpha.max(stand_pat);
            }

            turns.clear();
            if in_check {
                service.move_gen.generate_valid_moves_list(board, stats, config, &current_context, true, turns);
            } else {
                service.move_gen.generate_valid_moves_list_capture(board, stats, config, &current_context, true, turns);
            }

            if turns.is_empty() {
                if in_check {
                    return (None, Self::terminal_score(board, ply));
                }
                return (None, stand_pat);
            }

            // Move ordering: If tt_move matches a generated turn, prioritize it with top rank
            if let Some(tt_m) = tt_move {
                for t in turns.moves.iter_mut().take(turns.len) {
                    if *t == tt_m {
                        t.rank = QSEARCH_TT_RANK;
                        break;
                    }
                }
            }

            for i in 0..turns.len {
                let mut best_idx = i;
                for j in (i + 1)..turns.len {
                    if turns.moves[j].precedes(&turns.moves[best_idx]) {
                        best_idx = j;
                    }
                }
                turns.moves.swap(i, best_idx);
                let capture_turn = &turns.moves[i];

                if config.enable_delta_pruning && !in_check && capture_turn.promotion == 0 {
                    let gain = match capture_turn.capture {
                        10 | 20 => crate::pst::PIECE_EVAL_PAWN,
                        11 | 21 => crate::pst::PIECE_EVAL_ROOK,
                        12 | 22 => crate::pst::PIECE_EVAL_KNIGHT,
                        13 | 23 => crate::pst::PIECE_EVAL_BISHOP,
                        14 | 24 => crate::pst::PIECE_EVAL_QUEEN,
                        15 | 25 => crate::pst::PIECE_EVAL_KING,
                        _ => 0,
                    };
                    let delta_margin = config.delta_pruning_margin;
                    if stand_pat + gain + delta_margin < alpha {
                        continue;
                    }
                }

                // SEE Pruning: Skip capture moves that lose material (SEE < 0)
                if !in_check && capture_turn.promotion == 0 && !self.see_ge(board, capture_turn, 0, config, &service.move_gen) {
                    continue;
                }

                if stats.calculated_nodes & 1023 == 0 && context.limit_reached(stats) {
                    context.stop_flag.store(true, std::sync::atomic::Ordering::Relaxed);
                }

                if context.stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
                stats.add_calculated_nodes(1);
                // The slot request starts as soon as the child key is known, inside the move, and
                // overlaps with the rest of the move, move generation and evaluation.
                let mi = board.do_move_prefetching(capture_turn, context.zobrist_table);
                let child_ply_idx = ((ply + 1).max(0) as usize).min(MAX_PLY - 1);
                if config.use_nnue && service.eval.nnue_net.loaded {
                    crate::nnue_prof::step_into(child_ply_idx, false);
                    Self::update_child_accumulator(acc_stack, ply_idx, child_ply_idx, board, capture_turn, &mi, &service.eval.nnue_net);
                }
                let min_max_eval = -self.minimax(board, capture_turn, depth - 1,
                    -beta, -alpha, stats, config, service, &current_context, true,
                    Self::child_cut_node(ChildSearch::FullDepth, true, cut_node), false, None, child_pv,
                    ply + 1, killer_moves, history_table, correction_history, counter_moves, deeper, acc_stack).1;
                board.undo_move(capture_turn, mi);

                if eval < min_max_eval {
                    eval = min_max_eval;
                    alpha = alpha.max(min_max_eval);
                    best_move = Some(*capture_turn);
                    Self::write_pv(pv, *capture_turn, child_pv);
                }

                if beta <= alpha {
                    break;
                }
            }

            // Transposition Table Write for Quiescence Search
            if config.use_zobrist && config.enable_qs_tt && !context.stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
                let entry_type = Self::bound_for(white, eval, orig_alpha, orig_beta);

                let mut stored_eval = eval;
                // Normalize mate score
                if eval > 30000 {
                    stored_eval = eval.saturating_add(ply as i16);
                } else if eval < -30000 {
                    stored_eval = eval.saturating_sub(ply as i16);
                }

                context.zobrist_table.insert_entry(
                    board.cached_hash,
                    crate::zobrist::TranspositionEntry {
                        key: board.cached_hash,
                        eval: stored_eval,
                        depth: 0,
                        entry_type,
                        best_move: crate::zobrist::TranspositionEntry::compress_move(best_move),
                        static_eval: node_static_eval,
                    },
                );
            }

            return (best_move, eval);
        }

        // Standard Search (depth > 0)
        turns.clear();
        service.move_gen.generate_valid_moves_list(board, stats, config, &current_context, true, turns);

        // Fail-hard running score. Fail-soft was tried in v0.30.0 and reverted in v0.30.3:
        // starting the score outside the window instead of at its bound measured **-168 Elo**
        // over 60 games against an otherwise identical build. Do not reintroduce it without a
        // cross-version gauntlet, and see specification 2.3 in `task.md`.
        let mut eval = alpha;
        let mut best_move: Option<Turn> = None;

        if turns.is_empty() || board.game_status != GameStatus::Normal {
            return (None, Self::terminal_score(board, ply));
        }

        // Stage-0 opportunity measurement (`task.md` 1.2.2). The scan is `cfg`-gated rather
        // than merely cheap, so the default build's search is byte-for-byte the code it was
        // before the counters existed.
        #[cfg(feature = "search-diag")]
        crate::search_diag::record_interior_node(
            turns.moves[..turns.len]
                .iter()
                .any(|t| t.rank >= crate::search_diag::RANK_STAGE0_FLOOR),
            tt_move.is_some(),
        );

        // One-Reply Extension. A node with a single legal move is not a branching point,
        // so the extra ply costs one node rather than a subtree. It is also the criterion
        // that keeps sacrificial forcing lines inside the horizon: the reply to a mating
        // queen sacrifice is forced, even though the sacrifice itself loses material and
        // is therefore rejected by `check_extension_require_safe`.
        let depth = if config.enable_one_reply_extension && turns.len == 1 && may_extend {
            depth + 1
        } else {
            depth
        };

        // Sorting and SEE are deferred (Lazy Move Picking & Lazy SEE)

        let mut turn_counter = 0;
        #[cfg(feature = "search-diag")]
        let mut diag_first_rank: i32 = 0;
        #[cfg(feature = "search-diag")]
        let mut diag_first_class = crate::search_diag::MoveClass::Quiet;
        // Two separate counters. `searched_quiet_len` bounds the writes into the fixed-size
        // history-malus store, while `quiet_count` counts quiet moves without a ceiling so the
        // Late Move Pruning threshold stays reachable. Sharing one counter capped the LMP
        // trigger at 64 and made `lmp_max_depth` values from 6 upwards silent no-ops, because
        // `lmp_base_moves + 2 * depth^2` exceeds 64 there. The shipped default of 4 has a
        // threshold of 35 and is unaffected, so the default search tree does not move.
        let mut searched_quiet_moves = [None; 64];
        let mut searched_quiet_len = 0;
        let mut quiet_count = 0;

        let mut i = 0;
        while i < turns.len {
            let mut best_idx = i;
            for j in (i + 1)..turns.len {
                if turns.moves[j].precedes(&turns.moves[best_idx]) {
                    best_idx = j;
                }
            }
            turns.moves.swap(i, best_idx);

            // The one move a Singular Extension verification search must not see. The exclusion
            // is a property of this node alone and is never inherited: `minimax` is re-entered
            // with `excluded_move` set and passes `None` to every child.
            if let Some(excluded) = excluded_move {
                if turns.moves[i] == excluded {
                    i += 1;
                    continue;
                }
            }

            // Lazy SEE. A capture is evaluated exactly once: on its first selection its rank is
            // still inside the capture band, and demoting it out of that band keeps this branch from
            // firing a second time when it is selected again from the tail of the list.
            // Nothing below reads a non-negative value, and a floor of zero or more proves one.
            if turns.moves[i].capture != 0 && turns.moves[i].rank >= SEE_PENDING_FLOOR && turns.moves[i].rank < SEE_PENDING_CEILING
                && self.see_floor(board, &turns.moves[i], config) < 0 {
                let see_value = self.see(board, &turns.moves[i], config, &service.move_gen);
                if see_value < 0 {
                    // 0.7. SEE pruning of bad captures. A capture that loses more than
                    // `bad_capture_see_threshold * depth` is skipped outright rather than searched
                    // at the tail of the move list. The threshold tightens with depth, so the rule
                    // is aggressive near the horizon and nearly inert in the upper tree.
                    //
                    // `!gives_check` is the canary guard: an SEE gate on *checking* moves was
                    // measured and rejected in `task.md` 8.2 because it deletes `3.Qg8+` of
                    // Philidor's Legacy. That move is quiet rather than a capture, so it cannot
                    // reach this branch, but a checking sacrifice that *is* a capture would.
                    if config.enable_bad_capture_pruning
                        && !is_pv
                        && !turn.gives_check
                        && !turns.moves[i].gives_check
                        && turns.moves[i].promotion == 0
                        && alpha.abs() < 20000
                        && beta.abs() < 20000
                        && see_value < config.bad_capture_see_threshold.saturating_mul(depth as i16)
                    {
                        i += 1;
                        continue;
                    }
                    turns.moves[i].rank -= SEE_DEMOTION;
                    continue; // rank decreased, re-evaluate this index
                }
            }

            let current_turn = &turns.moves[i];

            // 0.75. Late Move Pruning (LMP). Once enough quiet moves have been searched at low
            // depth, the remainder are statistically irrelevant and are skipped entirely instead
            // of being searched at a reduced depth by LMR.
            //
            // `!current_turn.gives_check` keeps quiet sacrificial checks out of the rule. They are
            // ranked with `give_check_rank_bonus * 10000` and therefore appear far too early to be
            // pruned in practice, but the guard is what makes that a property of the rule rather
            // than of the current move ordering.
            if config.enable_lmp
                && depth <= config.lmp_max_depth
                && !is_pv
                && !turn.gives_check
                && current_turn.capture == 0
                && current_turn.promotion == 0
                && !current_turn.gives_check
                && alpha.abs() < 20000
                && beta.abs() < 20000
                && quiet_count as i32 > config.lmp_base_moves + 2 * depth * depth
            {
                i += 1;
                continue;
            }

            // `task.md` section 11 measurement: would Late Move Pruning have deleted this move if
            // the `gives_check` guard were not there? Evaluated here, where `quiet_count` still
            // holds the value the rule itself saw, and consumed once the move has been searched.
            #[cfg(feature = "search-diag")]
            let diag_lmp_blocked = config.enable_lmp
                && depth <= config.lmp_max_depth
                && !is_pv
                && !turn.gives_check
                && current_turn.capture == 0
                && current_turn.promotion == 0
                && current_turn.gives_check
                && alpha.abs() < 20000
                && beta.abs() < 20000
                && quiet_count as i32 > config.lmp_base_moves + 2 * depth * depth;

            // 0.8. Futility Pruning (FP) at low search depths
            if config.enable_futility_pruning
                && depth <= config.futility_max_depth
                && !is_pv
                && !turn.gives_check
                && current_turn.capture == 0
                && current_turn.promotion == 0
                && !current_turn.gives_check
                && alpha.abs() < 20000
            {
                let is_important = Some(*current_turn) == tt_move
                    || Some(*current_turn) == killer_moves[ply_idx][0]
                    || Some(*current_turn) == killer_moves[ply_idx][1]
                    || Some(*current_turn) == current_context.counter_move;

                if !is_important {
                    let futility_margin = config.futility_margin_base + config.futility_margin_slope * depth as i16;
                    if static_eval + futility_margin <= alpha {
                        i += 1;
                        continue;
                    }
                }
            }

            // The same question for Futility Pruning. `is_important` is restated rather than
            // hoisted so that the shipped rule above keeps its early exit and its codegen.
            #[cfg(feature = "search-diag")]
            let diag_fp_blocked = config.enable_futility_pruning
                && depth <= config.futility_max_depth
                && !is_pv
                && !turn.gives_check
                && current_turn.capture == 0
                && current_turn.promotion == 0
                && current_turn.gives_check
                && alpha.abs() < 20000
                && !(Some(*current_turn) == tt_move
                    || Some(*current_turn) == killer_moves[ply_idx][0]
                    || Some(*current_turn) == killer_moves[ply_idx][1]
                    || Some(*current_turn) == current_context.counter_move)
                && {
                    let futility_margin =
                        config.futility_margin_base + config.futility_margin_slope * depth as i16;
                    static_eval + futility_margin <= alpha
                };

            if stats.calculated_nodes & 1023 == 0 && context.limit_reached(stats) {
                context.stop_flag.store(true, std::sync::atomic::Ordering::Relaxed);
            }

            if context.stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
                break;
            }
            turn_counter += 1;
            #[cfg(feature = "search-diag")]
            {
                if turn_counter == 1 {
                    diag_first_rank = current_turn.rank;
                    diag_first_class = if current_turn.rank >= crate::search_diag::RANK_STAGE0_FLOOR {
                        crate::search_diag::MoveClass::PvOrTt
                    } else if current_turn.capture != 0 {
                        crate::search_diag::MoveClass::Capture
                    } else if current_turn.gives_check {
                        crate::search_diag::MoveClass::QuietCheck
                    } else if Some(*current_turn) == current_context.killer_moves[0]
                        || Some(*current_turn) == current_context.killer_moves[1]
                        || Some(*current_turn) == current_context.counter_move
                    {
                        crate::search_diag::MoveClass::KillerOrCounter
                    } else {
                        crate::search_diag::MoveClass::Quiet
                    };
                }
            }
            if current_turn.capture == 0 {
                if searched_quiet_len < searched_quiet_moves.len() {
                    searched_quiet_moves[searched_quiet_len] = Some(*current_turn);
                    searched_quiet_len += 1;
                }
                quiet_count += 1;
            }
            stats.add_calculated_nodes(1);

            // Check Extension: a move that gives check is searched one ply deeper so the
            // forcing sequence is resolved instead of being truncated at the horizon.
            // The Static Exchange Evaluation is computed before the move is played, and
            // only when the gate is actually enabled, so an unfiltered extension keeps
            // costing nothing extra.
            let check_extension = config.enable_check_extension
                && current_turn.gives_check
                && ply < config.check_extension_max_ply
                && depth >= config.check_extension_min_depth
                && (config.check_extension_max_depth <= 0
                    || depth <= config.check_extension_max_depth)
                && may_extend
                && (!config.check_extension_require_safe
                    || self.see_ge(board, current_turn, 0, config, &service.move_gen));

            // Singular Extension: the Transposition Table move is searched one ply deeper when no
            // alternative comes within `singular_margin * depth` of it. The guards before the
            // verification search are ordered by cost, cheapest first — the search itself is a
            // reduced search of this whole node and is the only expensive term.
            //
            // `turns.len > 1` is not an optimisation. With a single legal move the exclusion
            // search has nothing left to search, returns its fail-low bound, and would report
            // every such node as singular; the One-Reply Extension already owns that case.
            let singular_verdict = if !check_extension
                && config.enable_singular_extensions
                && may_extend
                && excluded_move.is_none()
                && ply > 0
                && turns.len > 1
                && depth >= config.singular_min_depth
                && Some(*current_turn) == tt_move
            {
                self.singular_verdict(
                    board, turn, depth, ply, cut_node, tt_entry, *current_turn,
                    stats, config, service, context, killer_moves, history_table, correction_history, counter_moves,
                    child_pv, deeper, acc_stack,
                )
            } else {
                None
            };

            #[cfg(feature = "search-diag")]
            if let Some(verdict) = singular_verdict {
                crate::search_diag::record_singular_outcome(
                    is_pv, cut_node, verdict.is_singular(), verdict.threshold >= beta,
                );
            }

            // Singular-beta multicut: the verification search's *other* answer.
            //
            // A fail high says some move other than the table move also reaches the threshold.
            // When the threshold is itself at or above `beta`, that is a demonstration — at the
            // verification search's reduced depth — that this node beats `beta` without the table
            // move having been searched at all, so there is nothing left to establish here.
            //
            // The cut returns without writing the Transposition Table, and that is not an
            // optimisation. The value is a reduced-depth inference about a position searched with
            // a legal move removed; publishing it under this position's hash is the defect
            // `task.md` 8.1 records at roughly two hundred Elo. The guard chain above is shared
            // with the extension unchanged, so a build with this flag off searches the same tree
            // as v0.37.2 — including `may_extend`, which is an extension budget and does not
            // describe the cut, but widening it would run more verification searches and is a
            // second change with its own price.
            if config.enable_singular_multicut {
                if let Some(verdict) = singular_verdict {
                    if !verdict.is_singular() && verdict.threshold >= beta {
                        return (None, verdict.threshold);
                    }
                }
            }

            // The check extension and the singular verification exclude each other: the
            // verification only runs without a check extension.
            let extension = if check_extension {
                1
            } else {
                Self::singular_child_extension(singular_verdict, beta, is_pv, cut_node, config)
            };
            let child_depth = depth - 1 + extension;

            // And for Late Move Reductions, through the same helper the rule itself uses.
            #[cfg(feature = "search-diag")]
            let diag_lmr_blocked = config.enable_lmr
                && depth >= 3
                && turn_counter > config.lmr_move_threshold
                && current_turn.capture == 0
                && current_turn.promotion == 0
                && current_turn.gives_check
                && Self::lmr_reduction(
                    config,
                    depth,
                    turn_counter,
                    is_pv,
                    Some(*current_turn) == killer_moves[ply_idx][0]
                        || Some(*current_turn) == killer_moves[ply_idx][1],
                    Some(*current_turn) == current_context.counter_move,
                    history_table[crate::model::history_side(white)]
                        [current_turn.from as usize][current_turn.to as usize],
                ) > 0;

            // The fourth guard: the SEE pruning of bad captures also exempts a checking move.
            // `see` is recomputed here rather than remembered from the lazy-SEE block above,
            // because a demoted capture is re-selected at a different index and no per-move slot
            // exists to carry the flag across. The extra call costs the diag build time and
            // nothing else — it cannot move the tree.
            #[cfg(feature = "search-diag")]
            let diag_see_blocked = config.enable_bad_capture_pruning
                && !is_pv
                && !turn.gives_check
                && current_turn.capture != 0
                && current_turn.gives_check
                && current_turn.promotion == 0
                && alpha.abs() < 20000
                && beta.abs() < 20000
                && self.see(board, current_turn, config, &service.move_gen)
                    < config.bad_capture_see_threshold.saturating_mul(depth as i16);

            // `add_calculated_nodes` for this move has already run, so the delta taken after
            // `undo_move` is the subtree below it and excludes the move itself.
            #[cfg(feature = "search-diag")]
            let diag_nodes_before = stats.calculated_nodes;

            // The slot request starts as soon as the child key is known, inside the move, and
            // overlaps with the rest of the move, move generation and evaluation.
            let mi = board.do_move_prefetching(current_turn, context.zobrist_table);
            let child_ply_idx = ((ply + 1).max(0) as usize).min(MAX_PLY - 1);
            if config.use_nnue && service.eval.nnue_net.loaded {
                crate::nnue_prof::step_into(child_ply_idx, false);
                Self::update_child_accumulator(acc_stack, ply_idx, child_ply_idx, board, current_turn, &mi, &service.eval.nnue_net);
            }

            // Dead store: either the reduced search below assigns it, or the Principal
            // Variation Search does.
            let mut min_max_eval = -i16::MAX;
            let mut searched = false;

            // 1. Late Move Reductions (LMR)
            if config.enable_lmr 
                && depth >= 3
                && turn_counter > config.lmr_move_threshold 
                && current_turn.capture == 0 
                && current_turn.promotion == 0 
                && !current_turn.gives_check 
            {
                let is_killer = Some(*current_turn) == killer_moves[ply_idx][0]
                    || Some(*current_turn) == killer_moves[ply_idx][1];
                let is_counter = Some(*current_turn) == current_context.counter_move;
                let hist_val = history_table[crate::model::history_side(white)]
                    [current_turn.from as usize][current_turn.to as usize];
                crate::search_diag::record_lmr_history(
                    hist_val,
                    config.lmr_history_good_threshold,
                    config.lmr_history_bad_threshold,
                );
                let reduction = Self::lmr_reduction(
                    config, depth, turn_counter, is_pv, is_killer, is_counter, hist_val,
                );

                if reduction > 0 {
                    let clamped_reduction = reduction.clamp(1, depth - 2);
                    let reduced_depth = depth - 1 - clamped_reduction;

                    min_max_eval = -self.minimax(
                        board, current_turn, reduced_depth,
                        -alpha - 1, -alpha, stats, config, service, &current_context,
                        false, Self::child_cut_node(ChildSearch::Reduced, false, cut_node), false, None, child_pv, ply + 1, killer_moves, history_table, correction_history, counter_moves, deeper, acc_stack
                    ).1;
                    // The reduced search failed low, so the move is confirmed uninteresting and
                    // no full-depth re-search is needed.
                    if min_max_eval <= alpha {
                        searched = true;
                    }
                }
            }

            // 2. Principal Variation Search (PVS)
            if !searched {
                if config.enable_pvs && turn_counter > 1 {
                    min_max_eval = -self.minimax(
                        board, current_turn, child_depth,
                        -alpha - 1, -alpha, stats, config, service, &current_context,
                        false, Self::child_cut_node(ChildSearch::FullDepth, false, cut_node), false, None, child_pv, ply + 1, killer_moves, history_table, correction_history, counter_moves, deeper, acc_stack
                    ).1;

                    // The null window only proved the move is not worse than the best so far.
                    // A score strictly inside the real window has to be established properly.
                    if min_max_eval > alpha && min_max_eval < beta {
                        min_max_eval = -self.minimax(
                            board, current_turn, child_depth,
                            -beta, -alpha, stats, config, service, &current_context,
                            true, Self::child_cut_node(ChildSearch::FullDepth, true, cut_node), false, None, child_pv, ply + 1, killer_moves, history_table, correction_history, counter_moves, deeper, acc_stack
                        ).1;
                    }
                } else {
                    min_max_eval = -self.minimax(
                        board, current_turn, child_depth,
                        -beta, -alpha, stats, config, service, &current_context,
                        is_pv, Self::child_cut_node(ChildSearch::FullDepth, is_pv, cut_node), false, None, child_pv, ply + 1, killer_moves, history_table, correction_history, counter_moves, deeper, acc_stack
                    ).1;
                }
            }

            board.undo_move(current_turn, mi);

            #[cfg(feature = "search-diag")]
            crate::search_diag::record_searched_move(
                current_turn.gives_check,
                current_turn.capture != 0,
                turn.gives_check,
                diag_lmr_blocked,
                diag_lmp_blocked,
                diag_fp_blocked,
                diag_see_blocked,
                (stats.calculated_nodes - diag_nodes_before) as u64,
            );

            if eval < min_max_eval {
                eval = min_max_eval;
                alpha = alpha.max(min_max_eval);
                best_move = Some(*current_turn);
                Self::write_pv(pv, *current_turn, child_pv);
                if config.in_debug && turn_counter > 30 {
                    stats.add_turn_nr_gt_threshold(1);
                    stats.add_log(format!("{}, move {} was the {} lvl:{}",
                    service.fen.get_fen(board), &current_turn.to_algebraic(), turn_counter, config.search_depth - depth));
                };
            }
            if beta <= alpha {
                #[cfg(feature = "search-diag")]
                crate::search_diag::record_cutoff(turn_counter, diag_first_rank, diag_first_class);
                if depth > 0 && current_turn.capture == 0 {
                    // Killer Move storage
                    if Some(*current_turn) != killer_moves[ply_idx][0] {
                        killer_moves[ply_idx][1] = killer_moves[ply_idx][0];
                        killer_moves[ply_idx][0] = Some(*current_turn);
                    }

                    // History Heuristic Accumulation. `task.md` 23.2: credited to the side that
                    // played the move, which at this point is still this node's side to move —
                    // the move was undone before the cutoff was taken.
                    let side = crate::model::history_side(white);
                    let from = current_turn.from as usize;
                    let to = current_turn.to as usize;
                    // `task.md` 23.3: the gravity update, so the entry converges towards the cap
                    // rather than growing until something rescales it.
                    // Matt-Magie step 95: bonus and malus are curves with their own parameters;
                    // the defaults are `depth * depth` for both.
                    let bonus = crate::model::history_curve(
                        config.hist_bonus_quad, config.hist_bonus_lin, depth);
                    let malus = crate::model::history_curve(
                        config.hist_malus_quad, config.hist_malus_lin, depth);
                    crate::model::history_gravity(&mut history_table[side][from][to], bonus);

                    // History Malus for previously searched quiet moves. The same update with a
                    // negative bonus, which is what carries a refuted quiet below zero and makes
                    // it distinguishable from one that was never searched.
                    if config.enable_history_malus {
                        for bad_move_opt in searched_quiet_moves.iter().take(searched_quiet_len) {
                            if let Some(bad_move) = *bad_move_opt {
                                if bad_move != *current_turn {
                                    let b_from = bad_move.from as usize;
                                    let b_to = bad_move.to as usize;
                                    crate::model::history_gravity(
                                        &mut history_table[side][b_from][b_to], -malus);
                                }
                            }
                        }
                    }

                    // Counter-Moves Heuristic storage
                    if config.enable_counter_moves && ply > 0 {
                        counter_moves[turn.from as usize][turn.to as usize] = Some(*current_turn);
                    }

                    // No overflow protection: `history_gravity` cannot drive an entry past
                    // `MAX_HISTORY`, so the rescaling pass over 4096 entries that `task.md` 23.3
                    // replaces is gone, and with it `history_max_threshold`.
                }
                break;
            }
            i += 1;
        }

        // Transposition Table Write. An exclusion search is never stored: its score describes a
        // position with a legal move removed, and publishing that under this position's hash is
        // the defect `task.md` 8.1 records as roughly two hundred Elo.
        let stopped = context.stop_flag.load(std::sync::atomic::Ordering::Relaxed);
        let entry_type = Self::bound_for(white, eval, orig_alpha, orig_beta);

        // Matt-Magie step 75 (master step 70): whether the expected cut nodes really cut more often.
        #[cfg(feature = "search-diag")]
        if !is_pv && excluded_move.is_none() && !stopped {
            crate::search_diag::record_nonpv_node(
                cut_node, entry_type == crate::zobrist::TranspositionType::LowerBound);
        }

        // Matt-Magie step 74 (master step 64): what this node proved about its static evaluation,
        // credited to the pawn structure. `static_eval` is the corrected value the node searched with.
        if config.enable_correction_history
            && !stopped
            && Self::correction_update_allowed(turn.gives_check, excluded_move.is_some(),
                raw_static_eval_full, best_move, eval, static_eval, entry_type)
        {
            correction_history.update(white, board, depth, eval, static_eval,
                config.corr_hist_limit, config.enable_correction_history_non_pawn);
        }

        if config.use_zobrist
            && excluded_move.is_none()
            && !stopped {
            let mut stored_eval = eval;
            // Normalize mate score
            if eval > 30000 {
                stored_eval = eval.saturating_add(ply as i16);
            } else if eval < -30000 {
                stored_eval = eval.saturating_sub(ply as i16);
            }

            context.zobrist_table.insert_entry(
                board.cached_hash,
                crate::zobrist::TranspositionEntry {
                    key: board.cached_hash,
                    eval: stored_eval,
                    depth: depth as i8,
                    entry_type,
                    best_move: crate::zobrist::TranspositionEntry::compress_move(best_move),
                    static_eval: node_static_eval,
                },
            );
        }

        (best_move, eval)
    }

    


    /// The side-to-move-relative static evaluation with every enabled Correction History table
    /// applied (Matt-Magie step 74, master steps 64 and 66).
    #[inline(always)]
    fn corrected_eval(tables: &crate::model::CorrectionTables, relative: i16, white: bool,
        board: &Board, config: &Config) -> i16 {
        let non_pawn_div = config.enable_correction_history_non_pawn.then_some(config.corr_hist_non_pawn_div);
        tables.corrected(relative, white, board, config.corr_hist_div, non_pawn_div)
    }

    /// Whether a finished main-search node may teach the Correction History (Matt-Magie step 74, master step 64).
    ///
    /// Not in check (there is no static evaluation), not the singular verification (its score
    /// describes the position with a move removed), only over a full raw evaluation (a lazy one
    /// is a bound for its window), not when a capture or a promotion was best (the error is then
    /// tactics, not the pawn structure), not a mate score, and only in the direction a bound
    /// proves: a fail-high above the corrected evaluation, a fail-low below it, an exact score
    /// always. Both scores are side-to-move-relative.
    #[inline(always)]
    fn correction_update_allowed(in_check: bool, excluded: bool, raw_full: bool,
        best_move: Option<Turn>, result: i16, corrected: i16,
        bound: crate::zobrist::TranspositionType) -> bool {
        use crate::zobrist::TranspositionType;
        if in_check || excluded || !raw_full {
            return false;
        }
        if best_move.is_some_and(|m| m.capture != 0 || m.promotion != 0) {
            return false;
        }
        if (result as i32).abs() >= crate::model::MATE_SCORE_THRESHOLD as i32 {
            return false;
        }
        match bound {
            TranspositionType::LowerBound => result > corrected,
            TranspositionType::UpperBound => result < corrected,
            TranspositionType::Exact => true,
        }
    }


    /// Whether the Transposition Table move at this node is *singular*: whether every other
    /// move falls short of the table's score by more than `singular_margin * depth`.
    ///
    /// The question is settled by a reduced search of this same position with that one move
    /// excluded, over a null window placed exactly at the threshold, so that the search's own
    /// fail-low or fail-high *is* the answer. Three properties of that search are established by
    /// its arguments rather than by any code here:
    ///
    /// * it runs at `ply`, not `ply + 1`. The position has not changed, only the move list has,
    ///   which is the same argument the Null Move verification search makes for itself. Passing
    ///   `ply + 1` would tighten Mate Distance Pruning by a ply the search has not actually
    ///   travelled.
    /// * it passes `skip_null_move`. A Null Move verification inside it would re-enter this node
    ///   a third time and would have to carry the exclusion with it; forbidding the rule is
    ///   cheaper than threading it, and the verification is a null-window search that Reverse
    ///   Futility Pruning already serves.
    /// * `excluded_move` suppresses the Transposition Table cutoff and the Transposition Table
    ///   store at the re-entered node, and nothing else. Every early return it can still take —
    ///   Mate Distance Pruning, Null Move Pruning, Reverse Futility Pruning, razoring — either
    ///   never consults the move list at all or, in razoring's case, verifies through a
    ///   Quiescence Search that includes the excluded move. Including a move can only raise a
    ///   maximising node's score and lower a minimising one's, so a razoring fail-low proven
    ///   *with* the move implies the same fail-low without it. Each of those returns therefore
    ///   errs towards "not singular", never towards a groundless extension.
    ///
    /// Returns `None` when the table entry cannot support the question at all, so the diagnostic
    /// in [`Self::singular_verdict`] can separate a candidate that was refused from one that was
    /// verified and found wanting. The caller reads a refusal as "no extension and no cut".
    #[allow(clippy::too_many_arguments)]
    fn singular_verification(&self, board: &mut Board, turn: &Turn, depth: i32,
        ply: i32, cut_node: bool,
        tt_entry: Option<(i16, i32, crate::zobrist::TranspositionType)>, tt_move: Turn,
        stats: &mut Stats, config: &Config, service: &Service, context: &SearchContext,
        killer_moves: &mut [[Option<Turn>; 2]; 128],
        history_table: &mut [[[i32; 64]; 64]; 2],
        correction_history: &mut crate::model::CorrectionTables,
        counter_moves: &mut [[Option<Turn>; 64]; 64],
        pv_buffer: &mut [Option<Turn>; 128],
        buffers: &mut [crate::model::NodeBuffers],
        acc_stack: &mut crate::nnue_service::AccStack) -> Option<SingularVerdict> {

        let (tt_eval, tt_depth, tt_type) = tt_entry?;

        // The entry has to be deep enough to be worth a verification search at all.
        if tt_depth < depth - config.singular_tt_depth_margin {
            return None;
        }

        // ...and it has to bound the score in the direction that makes "the table move really
        // does achieve this" a true statement. Scores are relative to the side to move, so the
        // published `BOUND_LOWER` condition holds at either colour: an upper bound cannot
        // support a claim that a move reaches a score.
        let bound_supports_the_move = matches!(
            tt_type,
            crate::zobrist::TranspositionType::Exact
                | crate::zobrist::TranspositionType::LowerBound
        );
        if !bound_supports_the_move || tt_eval.abs() >= 20000 {
            return None;
        }

        // A verification at depth 0 is a Quiescence Search, and the Quiescence Search generates
        // its own moves without the exclusion. It would answer a different question.
        let verification_depth = ((depth - 1) / 2 - config.singular_depth_reduction).max(0);
        if verification_depth < 1 {
            return None;
        }

        let margin = config.singular_margin.saturating_mul(depth as i16);

        // Same node, same side to move, same ply — only the move list differs — so the window
        // and the score pass through unchanged.
        let threshold = tt_eval.saturating_sub(margin);
        let eval = self.minimax(
            board, turn, verification_depth,
            threshold - 1, threshold, stats, config, service, context,
            false, Self::child_cut_node(ChildSearch::SameNode, false, cut_node), true, Some(tt_move), pv_buffer, ply, killer_moves, history_table,
            correction_history, counter_moves, buffers, acc_stack,
        ).1;
        Some(SingularVerdict { eval, threshold })
    }

    /// [`Self::singular_verification`], plus the `task.md` section 4 diagnostic: how many nodes
    /// asked the question, how many could be answered, how many said yes, and what the answers
    /// cost in interior nodes. The counters are compiled out unless the `search-diag` feature is
    /// on, and the node delta is taken around the call rather than inside it so the measurement
    /// cannot reach into the search it measures.
    #[allow(clippy::too_many_arguments)]
    fn singular_verdict(&self, board: &mut Board, turn: &Turn, depth: i32, ply: i32, cut_node: bool,
        tt_entry: Option<(i16, i32, crate::zobrist::TranspositionType)>, tt_move: Turn,
        stats: &mut Stats, config: &Config, service: &Service, context: &SearchContext,
        killer_moves: &mut [[Option<Turn>; 2]; 128],
        history_table: &mut [[[i32; 64]; 64]; 2],
        correction_history: &mut crate::model::CorrectionTables,
        counter_moves: &mut [[Option<Turn>; 64]; 64],
        pv_buffer: &mut [Option<Turn>; 128],
        buffers: &mut [crate::model::NodeBuffers],
        acc_stack: &mut crate::nnue_service::AccStack) -> Option<SingularVerdict> {

        #[cfg(feature = "search-diag")]
        let nodes_before = stats.calculated_nodes as u64;

        let verdict = self.singular_verification(
            board, turn, depth, ply, cut_node, tt_entry, tt_move,
            stats, config, service, context, killer_moves, history_table, correction_history, counter_moves,
            pv_buffer, buffers, acc_stack,
        );

        #[cfg(feature = "search-diag")]
        crate::search_diag::record_singular(
            depth,
            verdict.is_some(),
            verdict.is_some_and(|v| v.is_singular()),
            stats.calculated_nodes as u64 - nodes_before,
        );

        verdict
    }

    /// Whether a child is an expected cut node, after Stockfish (Matt-Magie step 75, master step 70).
    ///
    /// A PV child never is. A reduced search is a null-window probe that expects the move to fail
    /// low, i.e. its child to cut. A full-depth child (at the node's own window or a null window)
    /// and the null move alternate the expectation: a cut node's children are all nodes and an
    /// all node's children are cut nodes. A verification re-enters the same node and keeps it.
    fn child_cut_node(kind: ChildSearch, child_is_pv: bool, parent_cut: bool) -> bool {
        if child_is_pv {
            return false;
        }
        match kind {
            ChildSearch::Reduced => true,
            ChildSearch::FullDepth | ChildSearch::NullMove => !parent_cut,
            ChildSearch::SameNode => parent_cut,
        }
    }

    /// The depth Null Move Pruning searches the null child at, `task.md` 20.
    ///
    /// `depth - 1 - (nmp_reduction + depth / nmp_dynamic_divisor)`, floored at 0, where 0 is the
    /// Quiescence Search. The move's own ply is subtracted on top of the reduction, so the
    /// published `depth - R` with `R = 3 + depth / 3` is `nmp_reduction` 2 with a divisor of 3
    /// here - not 3 with 3, which is one ply beyond it. A divisor of 0 or below falls back to 6,
    /// the divisor before 20, rather than dividing by zero.
    fn nmp_child_depth(depth: i32, config: &Config) -> i32 {
        let divisor = if config.nmp_dynamic_divisor > 0 { config.nmp_dynamic_divisor } else { 6 };
        (depth - 1 - (config.nmp_reduction + depth / divisor)).max(0)
    }

    /// ProbCut (Matt-Magie step 83, `task.md` 26): does some capture beat the raised bound
    /// `probcut_beta = beta + probcut_margin` at reduced depth? If one does, the node beats its
    /// real `beta` too, and the caller returns `beta`.
    ///
    /// Only captures whose Static Exchange clears `probcut_beta - static_eval` are tried: a capture
    /// that cannot win that much by material does not lift the static evaluation over the raised
    /// bound. Each is confirmed twice at the null window of `probcut_beta`, first by a Quiescence
    /// Search, which refutes most of them cheaply, then by a real search at
    /// `depth - probcut_reduction` (at least 1).
    ///
    /// The caller has gated out PV nodes, nodes in check, the singular verification and a `beta`
    /// near the mate scores. Two more refusals live here:
    /// * a raised bound that runs into the mate scores;
    /// * a table entry at least as deep as the reduced search that already scores below the raised
    ///   bound - the reduced search would only repeat it.
    ///
    /// Nothing is stored on a cut: this engine's speculative table writes have been expensive
    /// (`task.md` 8.1), and pricing the store is a step of its own. The node's move buffer is
    /// borrowed for the captures; the node has not generated its own moves yet and clears the
    /// buffer before it does.
    #[allow(clippy::too_many_arguments)]
    fn probcut(&self, board: &mut Board, depth: i32, beta: i16, static_eval: i16, ply: i32,
        cut_node: bool, stats: &mut Stats, config: &Config, service: &Service,
        context: &SearchContext, turns: &mut crate::model::MoveList, child_pv: &mut [Option<Turn>; 128],
        killer_moves: &mut [[Option<Turn>; 2]; 128],
        history_table: &mut [[[i32; 64]; 64]; 2],
        correction_history: &mut crate::model::CorrectionTables,
        counter_moves: &mut [[Option<Turn>; 64]; 64],
        deeper: &mut [crate::model::NodeBuffers],
        acc_stack: &mut crate::nnue_service::AccStack) -> bool {
        let probcut_beta = beta.saturating_add(config.probcut_margin);
        if probcut_beta >= 20000 {
            return false;
        }
        let child_depth = (depth - config.probcut_reduction).max(1);
        let ply_idx = (ply.max(0) as usize).min(MAX_PLY - 1);
        let child_ply_idx = ((ply + 1).max(0) as usize).min(MAX_PLY - 1);

        if config.use_zobrist
            && let Some(entry) = context.zobrist_table.get_entry(board.cached_hash)
        {
            let mut entry_eval = entry.eval;
            if entry_eval > 30000 {
                entry_eval -= ply as i16;
            } else if entry_eval < -30000 {
                entry_eval += ply as i16;
            }
            if entry.depth as i32 >= child_depth && entry_eval < probcut_beta {
                return false;
            }
        }

        let see_threshold = probcut_beta.saturating_sub(static_eval);
        #[cfg(feature = "search-diag")]
        let (diag_start, mut diag_tries, mut diag_qs_held) = (stats.calculated_nodes, 0u64, 0u64);
        let mut cut = false;

        turns.clear();
        service.move_gen.generate_valid_moves_list_capture(board, stats, config, context, true, turns);

        for i in 0..turns.len {
            let mut best_idx = i;
            for j in (i + 1)..turns.len {
                if turns.moves[j].precedes(&turns.moves[best_idx]) {
                    best_idx = j;
                }
            }
            turns.moves.swap(i, best_idx);
            let capture = turns.moves[i];

            if !self.see_ge(board, &capture, see_threshold, config, &service.move_gen) {
                continue;
            }

            if stats.calculated_nodes & 1023 == 0 && context.limit_reached(stats) {
                context.stop_flag.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            if context.stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
                break;
            }
            stats.add_calculated_nodes(1);
            #[cfg(feature = "search-diag")]
            {
                diag_tries += 1;
            }

            let child_cut = Self::child_cut_node(ChildSearch::FullDepth, false, cut_node);
            let mi = board.do_move_prefetching(&capture, context.zobrist_table);
            // Matt-Magie step 85: the child's accumulator, as every other child gets it.
            if config.use_nnue && service.eval.nnue_net.loaded {
                crate::nnue_prof::step_into(child_ply_idx, false);
                Self::update_child_accumulator(acc_stack, ply_idx, child_ply_idx, board, &capture, &mi, &service.eval.nnue_net);
            }
            let mut score = -self.minimax(board, &capture, 0,
                -probcut_beta, -probcut_beta + 1, stats, config, service, context,
                false, child_cut, false, None, child_pv, ply + 1, killer_moves,
                history_table, correction_history, counter_moves, deeper, acc_stack).1;
            if score >= probcut_beta {
                #[cfg(feature = "search-diag")]
                {
                    diag_qs_held += 1;
                }
                score = -self.minimax(board, &capture, child_depth,
                    -probcut_beta, -probcut_beta + 1, stats, config, service, context,
                    false, child_cut, false, None, child_pv, ply + 1, killer_moves,
                    history_table, correction_history, counter_moves, deeper, acc_stack).1;
            }
            board.undo_move(&capture, mi);

            // A search the clock abandoned returns a sentinel, not a score.
            if context.stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
                break;
            }
            if score >= probcut_beta {
                cut = true;
                break;
            }
        }

        #[cfg(feature = "search-diag")]
        crate::search_diag::record_probcut(diag_tries, diag_qs_held, cut,
            (stats.calculated_nodes - diag_start) as u64);
        cut
    }

    /// The table move's extension from the singular verification, Matt-Magie step 75 (master step 69).
    ///
    /// * no verdict (no candidate, or a refused entry) -> 0;
    /// * singular -> +1;
    /// * not singular with `threshold < beta`, in a non-PV node, with the option on -> -1: some
    ///   other move reaches the table score too, so the table move does not carry the node alone
    ///   and is searched one ply shallower. The verification is already paid for.
    ///
    /// Not singular with `threshold >= beta` is the multicut's case; with the multicut on the node
    /// has returned before this is read, with it off the move keeps its depth. The PV is never
    /// shortened (D1a): there the table move is almost always the PV move.
    ///
    /// Matt-Magie step 70: at an expected cut node the negative extension is -2. The search
    /// expects some move to reach `beta` there, and another move already reaches the table score,
    /// so the table move carries the cut even less on its own.
    fn singular_child_extension(verdict: Option<SingularVerdict>, beta: i16, is_pv: bool,
        cut_node: bool, config: &Config) -> i32 {
        match verdict {
            Some(v) if v.is_singular() => 1,
            Some(v) if config.enable_singular_negative_extension && !is_pv && v.threshold < beta => {
                if cut_node && config.enable_singular_cut_node_extension { -2 } else { -1 }
            }
            _ => 0,
        }
    }

    /// Reverse Futility Pruning (Static Null Move Pruning): the score this node returns when its
    /// static evaluation clears `beta` by the margin of its depth, or `None` to search it.
    ///
    /// The early return bypasses the Transposition Table write, exactly as Null Move Pruning and
    /// razoring do.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn reverse_futility_cut(&self, board: &Board, turn: &Turn, depth: i32, beta: i16,
        static_eval: i16, is_pv: bool, config: &Config) -> Option<i16> {
        if config.enable_rfp
            && depth > 0
            && depth <= config.rfp_max_depth
            && !turn.gives_check
            // `task.md` 20.2, the same guard as on Null Move Pruning: this rule returns a score
            // derived from the static evaluation alone, and on the principal variation that
            // score is the one that reaches the root.
            && (!config.rfp_pv_guard || !is_pv)
            // Every static evaluation clears a mated `beta`; see the same guard on Null Move
            // Pruning.
            && beta.abs() < 20000
            && self.has_non_pawn_material(board, board.white_to_move)
        {
            debug_assert!(depth > 0 && !turn.gives_check,
                "RFP reached a node where `static_eval` is the sentinel 0");
            let margin = Self::rfp_margin(depth, config);
            if static_eval - margin >= beta {
                return Some(static_eval - margin);
            }
        }
        None
    }

    /// Whether Null Move Pruning would run a null search at this node, for the `search-diag`
    /// census of `task.md` 21.3: the rule's own conditions apart from the three Reverse Futility
    /// Pruning shares with it (not in check, a non-mated `beta`, non-pawn material).
    #[cfg(feature = "search-diag")]
    fn nmp_would_search(config: &Config, skip_null_move: bool, depth: i32, is_pv: bool,
        static_eval: i16, beta: i16) -> bool {
        config.enable_nmp
            && !skip_null_move
            && depth >= config.nmp_depth_threshold
            && (!config.nmp_pv_guard || !is_pv)
            && (!config.nmp_static_eval_gate || static_eval >= beta)
    }

    /// The surplus over `beta` Reverse Futility Pruning demands at `depth`, `task.md` 21.3.
    #[inline(always)]
    fn rfp_margin(depth: i32, config: &Config) -> i16 {
        config.rfp_margin_per_depth * depth as i16
    }

    /// The Late Move Reduction for one quiet move, before it is clamped against the remaining
    /// depth. A positive value means the move is reduced.
    ///
    /// Extracted from the move loop so that the `search-diag` measurement for `task.md` section
    /// 11 can ask what the reduction *would* have been for a move that gives check, without
    /// restating the damping terms and letting the two copies drift apart. The arithmetic and
    /// its order are unchanged, so the shipped search tree is bit-identical to v0.35.2.
    #[allow(clippy::too_many_arguments)]
    fn lmr_reduction(
        config: &Config,
        depth: i32,
        turn_counter: i32,
        is_pv: bool,
        is_killer: bool,
        is_counter: bool,
        hist_val: i32,
    ) -> i32 {
        let d_idx = (depth as usize).min(63);
        let m_idx = (turn_counter as usize).min(63);
        let mut reduction = config.lmr_table[d_idx][m_idx] as i32;

        // PV-Knoten vorsichtiger reduzieren (Dämpfung um 1)
        if is_pv {
            reduction = reduction.saturating_sub(1);
        }

        // Killer-Moves weniger stark reduzieren (Dämpfung um 1)
        if is_killer {
            reduction = reduction.saturating_sub(1);
        }

        // Counter-Moves weniger stark reduzieren (Dämpfung um 1)
        if is_counter {
            reduction = reduction.saturating_sub(1);
        }

        // History-Koppelung: Verringere Reduktion für gute Züge, erhöhe für historisch extrem schwache
        if hist_val > config.lmr_history_good_threshold {
            reduction = reduction.saturating_sub(1);
        } else if hist_val < config.lmr_history_bad_threshold {
            reduction = reduction.saturating_add(1);
        }

        reduction
    }

    /// The accumulator of the child at `child_idx` after `turn`, from the one at `ply_idx`, written
    /// into its stack slot (Matt-Magie step 79, N1), king-bucket rebuilds from the Finny table (step 82).
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn update_child_accumulator(acc_stack: &mut crate::nnue_service::AccStack,
        ply_idx: usize, child_idx: usize, board: &Board, turn: &Turn,
        move_info: &crate::model::MoveInformation, net: &crate::nnue_service::NNUENetwork) {
        acc_stack.update_child(ply_idx, child_idx, board, turn, move_info, net);
    }

    /// Classify a fail-hard score against the window this node actually searched.
    ///
    /// `alpha == beta` is reachable with `Config::root_pvs` off — the root's own window
    /// bookkeeping can narrow `current_alpha`/`current_beta` onto each other and hand the next
    /// root move an empty window; with it on, a pass whose window closes ends there — and on an
    /// empty window *both* comparisons are true at once, so their order decides the label.
    /// The pre-negamax search made that decision on the absolute, White-positive scale, which
    /// broke the tie towards `UpperBound` at a White node and towards what is `LowerBound` on
    /// this relative scale at a Black node. Reproducing that split is the one place where the
    /// conversion cannot be colour-blind, and it is what keeps the refactor node-identical.
    ///
    /// The Black half of that split stores a bound the search never proved. It is a pre-existing
    /// defect, not one introduced here, and correcting it moves the search tree — so it is
    /// recorded and priced separately; see `task/negamax_refactor_plan.md`.
    #[inline(always)]
    fn bound_for(white: bool, eval: i16, orig_alpha: i16, orig_beta: i16)
        -> crate::zobrist::TranspositionType {
        use crate::zobrist::TranspositionType;
        if white {
            if eval <= orig_alpha {
                TranspositionType::UpperBound
            } else if eval >= orig_beta {
                TranspositionType::LowerBound
            } else {
                TranspositionType::Exact
            }
        } else if eval >= orig_beta {
            TranspositionType::LowerBound
        } else if eval <= orig_alpha {
            TranspositionType::UpperBound
        } else {
            TranspositionType::Exact
        }
    }

    /// `search-diag` only: counts a static evaluation served from the Transposition Table and
    /// computes the full one beside it, so a stored value that is not the position's own shows up
    /// as a mismatch (the gate of Matt-Magie step 51 is zero of them).
    #[cfg(feature = "search-diag")]
    fn diag_check_served_static_eval(qs: bool, served: i16, board: &Board, config: &Config, service: &Service) {
        // Without the node's accumulator: the network then evaluates the board from scratch, which
        // also checks that the incremental accumulator the stored value came from is exact.
        let fresh = service.eval.calc_eval_known_check_with_acc(board, config, &service.move_gen,
            &service.pawn_table, -i16::MAX, i16::MAX, 0, false, None);
        crate::search_diag::record_served_static_eval(qs, served == fresh);
    }

    /// The window this node is searching, restated on the absolute, White-positive scale that
    /// [`crate::eval_service::EvalService::calc_eval`] compares its Lazy Evaluation cutoffs
    /// against. The search itself is negamax and carries a side-to-move-relative window, so at a
    /// Black node the two bounds swap and change sign.
    #[inline(always)]
    fn absolute_window(white: bool, alpha: i16, beta: i16) -> (i16, i16) {
        if white {
            (alpha, beta)
        } else {
            (beta.saturating_neg(), alpha.saturating_neg())
        }
    }

    /// An absolute, White-positive evaluation restated on this node's side-to-move-relative
    /// scale. The inverse of [`Self::absolute_window`] for a single score.
    #[inline(always)]
    fn relative_score(white: bool, absolute: i16) -> i16 {
        if white { absolute } else { absolute.saturating_neg() }
    }

    /// The score of a position with no legal move, relative to the side to move.
    ///
    /// Negamax collapses what used to be two mate constants into one: the side to move is the
    /// side with no reply, so if the position is not a draw it is checkmate *against* the side
    /// to move, and `board.game_status` can only name the opponent as the winner.
    fn terminal_score(board: &Board, ply: i32) -> i16 {
        match board.game_status {
            GameStatus::WhiteWin | GameStatus::BlackWin => {
                debug_assert_ne!(
                    board.game_status == GameStatus::WhiteWin,
                    board.white_to_move,
                    "the side to move cannot be the winner at a node with no legal move"
                );
                -(crate::model::MATE_SCORE - ply as i16)
            }
            GameStatus::Draw => 0,
            _ => panic!("RIP no defined game end"),
        }
    }

    fn has_non_pawn_material(&self, board: &Board, white: bool) -> bool {
        if white {
            (board.bitboards[crate::model::WHITE_ROOK] |
             board.bitboards[crate::model::WHITE_KNIGHT] |
             board.bitboards[crate::model::WHITE_BISHOP] |
             board.bitboards[crate::model::WHITE_QUEEN]) != 0
        } else {
            (board.bitboards[crate::model::BLACK_ROOK] |
             board.bitboards[crate::model::BLACK_KNIGHT] |
             board.bitboards[crate::model::BLACK_BISHOP] |
             board.bitboards[crate::model::BLACK_QUEEN]) != 0
        }
    }

}


#[cfg(test)]
#[cfg(test)]
mod tests {
    use crate::config::Config;
    use crate::service::Service;
    use crate::model::{EngineState, Stats, Turn};
    use crate::zobrist::ZobristTable;
    use std::sync::Arc;

    #[test]
    fn test_dynamic_nmp_verification_search() {
        let fen = "r1bqkbnr/pppp1ppp/2n5/4p3/4P3/5N2/PPPP1PPP/RNBQKB1R w KQkq - 2 3";
        let mut board = Service::new().fen.set_fen(fen);
        let service = Service::new();
        
        // One state per search. The two calls are a paired node-count comparison, and since
        // `task.md` 23.1 the killer, history and counter-move tables live in `EngineState` and
        // survive a search -- a shared state would let the first search order the second one's
        // moves. The Transposition Table was always shared here, which is the same hazard.

        // Config with NMP Enabled
        let mut config_enabled = Config::for_tests();
        config_enabled.enable_nmp = true;
        config_enabled.nmp_depth_threshold = 2;
        config_enabled.nmp_verification = true;
        config_enabled.nmp_verification_threshold = 3;
        config_enabled.nmp_reduction = 2;
        config_enabled.nmp_dynamic_divisor = 6;
        
        // Config with NMP Disabled
        let mut config_disabled = Config::for_tests();
        config_disabled.enable_nmp = false;

        let mut stats_enabled = Stats::new();
        let mut stats_disabled = Stats::new();

        service.search.get_moves(
            &mut board,
            4,
            true,
            &mut stats_enabled,
            &config_enabled,
            &service,
            &fresh_engine_state(),
            std::time::Instant::now(),
            None,
            None,
        );

        service.search.get_moves(
            &mut board,
            4,
            true,
            &mut stats_disabled,
            &config_disabled,
            &service,
            &fresh_engine_state(),
            std::time::Instant::now(),
            None,
            None,
        );

        assert!(stats_enabled.calculated_nodes < stats_disabled.calculated_nodes,
            "Enabled NMP nodes ({}) should be strictly less than disabled NMP nodes ({})!",
            stats_enabled.calculated_nodes, stats_disabled.calculated_nodes);
    }

    /// Builds an isolated engine state so that each search starts from an empty
    /// transposition table and an unset stop flag.
    fn fresh_engine_state() -> Arc<EngineState> {
        let (tx_log, _rx_log) = std::sync::mpsc::channel();
        Arc::new(EngineState {
            stop_flag: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            pondering: std::sync::atomic::AtomicBool::new(false),
            debug_flag: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            zobrist_table: std::sync::RwLock::new(Arc::new(ZobristTable::with_capacity(100_000))),
            pv_nodes: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            pv_nodes_len: Arc::new(std::sync::atomic::AtomicI32::new(0)),
            logger: Arc::new(std::sync::RwLock::new(Arc::new(|_| {}))),
            log_sender: tx_log,
            search_tables: std::sync::Mutex::new(crate::model::SearchTables::new()),
        })
    }

    #[test]
    fn test_the_search_tables_survive_a_search_instead_of_being_rebuilt_from_zero() {
        // `task.md` 23.1 on `master`. The killer, history and counter-move tables used to be
        // allocated inside `get_moves`, which the iterative deepening loop in `game_handler.rs`
        // calls once *per depth* -- so the depth-5 search threw away everything depth 4 had
        // learned about this exact position, and only the Transposition Table survived.
        //
        // This test pins the lifetime, not the strength.
        let service = Service::new();
        let state = fresh_engine_state();
        let config = Config::for_tests();
        let fen = "r1bqkbnr/pppp1ppp/2n5/4p3/4P3/5N2/PPPP1PPP/RNBQKB1R w KQkq - 2 3";

        let mut board = service.fen.set_fen(fen);
        let mut stats = Stats::new();
        service.search.get_moves(
            &mut board, 4, true, &mut stats, &config, &service,
            &state, std::time::Instant::now(), None, None,
        );

        // Entries of 1 do not survive the halving on entry, so the survivors are read off the
        // ones worth at least two points -- a cutoff at depth 2 or deeper.
        let written: Vec<(usize, usize, usize)> = {
            let tables = state.search_tables.lock().unwrap();
            (0..2).flat_map(|s| (0..64).flat_map(move |f| (0..64).map(move |t| (s, f, t))))
                .filter(|(s, f, t)| tables.history_table[*s][*f][*t] >= 2)
                .map(|(s, f, t)| (s, f, t))
                .collect()
        };
        assert!(!written.is_empty(),
            "a depth-4 search must leave its history in the engine state, not in a local");

        let mut board = service.fen.set_fen(fen);
        let mut stats = Stats::new();
        service.search.get_moves(
            &mut board, 5, true, &mut stats, &config, &service,
            &state, std::time::Instant::now(), None, None,
        );

        let tables = state.search_tables.lock().unwrap();
        let survived = written.iter()
            .filter(|(s, f, t)| tables.history_table[*s][*f][*t] > 0).count();
        assert!(survived > 0,
            "the second search must inherit the first one's history; {} of {} entries survived",
            survived, written.len());
    }

    /// Matt-Magie step 64: which finished nodes may teach the Correction History. The allowed
    /// case first, then each condition that refuses it on its own.
    #[test]
    fn test_the_correction_history_learns_only_from_quiet_full_out_of_check_nodes() {
        use crate::zobrist::TranspositionType::{Exact, UpperBound};
        let quiet = Some(Turn::new(12, 28, 0, 0, false, 0));
        let capture = Some(Turn::new(12, 28, 20, 0, false, 0));
        let promotion = Some(Turn::new(52, 60, 0, 14, false, 0));
        let allowed = super::SearchService::correction_update_allowed;
        assert!(allowed(false, false, true, quiet, 40, 10, Exact), "a quiet exact node teaches");
        assert!(allowed(false, false, true, None, -40, 10, UpperBound),
                "a fail-low without a best move teaches");
        assert!(!allowed(true, false, true, quiet, 40, 10, Exact), "in check");
        assert!(!allowed(false, true, true, quiet, 40, 10, Exact), "the singular verification");
        assert!(!allowed(false, false, false, quiet, 40, 10, Exact), "a lazy raw evaluation");
        assert!(!allowed(false, false, true, capture, 40, 10, Exact), "a capture as best move");
        assert!(!allowed(false, false, true, promotion, 40, 10, Exact), "a promotion as best move");
        assert!(!allowed(false, false, true, quiet, crate::model::MATE_SCORE - 5, 10, Exact),
                "a mate score");
        assert!(!allowed(false, false, true, quiet, -(crate::model::MATE_SCORE - 5), 10, Exact),
                "a mated score");
    }

    /// A bound teaches only in the direction it proves: a fail-high only that the evaluation is
    /// too low, a fail-low only that it is too high; an exact score always.
    #[test]
    fn test_the_correction_history_refuses_a_bound_that_contradicts_the_error() {
        use crate::zobrist::TranspositionType::{Exact, LowerBound, UpperBound};
        let quiet = Some(Turn::new(12, 28, 0, 0, false, 0));
        let allowed = super::SearchService::correction_update_allowed;
        assert!(allowed(false, false, true, quiet, 50, 10, LowerBound));
        assert!(!allowed(false, false, true, quiet, 10, 10, LowerBound));
        assert!(!allowed(false, false, true, quiet, -50, 10, LowerBound));
        assert!(allowed(false, false, true, quiet, -50, 10, UpperBound));
        assert!(!allowed(false, false, true, quiet, 10, 10, UpperBound));
        assert!(!allowed(false, false, true, quiet, 50, 10, UpperBound));
        assert!(allowed(false, false, true, quiet, 50, 10, Exact));
        assert!(allowed(false, false, true, quiet, -50, 10, Exact));
    }

    fn correction_entries_after(fen: &str, depth: i32, shape: impl Fn(&mut Config))
        -> crate::model::CorrectionTables {
        let service = Service::new();
        let state = fresh_engine_state();
        let mut config = Config::for_tests();
        shape(&mut config);
        let mut board = service.fen.set_fen(fen);
        let white = board.white_to_move;
        let mut stats = Stats::new();
        service.search.get_moves(&mut board, depth, white, &mut stats, &config, &service,
            &state, std::time::Instant::now(), None, None);
        state.search_tables.lock().unwrap().correction_history.clone()
    }

    fn written_entries(corr: &crate::model::CorrectionTables, white: bool) -> Vec<i16> {
        written(&corr.pawn, white)
    }

    fn written(table: &crate::model::CorrectionHistory, white: bool) -> Vec<i16> {
        (0..crate::model::CORRECTION_HISTORY_SIZE as u64)
            .map(|k| table.entry(white, k)).filter(|&e| e != 0).collect()
    }

    /// Matt-Magie step 66: the non-pawn tables learn only when switched on, and then in both
    /// colours' tables and both side-to-move planes; switched off they stay empty while the pawn
    /// table learns as in v0.49.0.
    #[test]
    fn test_the_non_pawn_correction_tables_learn_only_when_enabled() {
        let off = correction_entries_after(CORR_FEN, 6, |c| {
            c.enable_correction_history = true;
            c.enable_correction_history_non_pawn = false;
        });
        assert!(!written_entries(&off, true).is_empty(), "the pawn table still learns");
        for colour in 0..2 {
            assert!(written(&off.non_pawn[colour], true).is_empty()
                && written(&off.non_pawn[colour], false).is_empty());
        }
        let on = correction_entries_after(CORR_FEN, 6, |c| {
            c.enable_correction_history = true;
            c.enable_correction_history_non_pawn = true;
        });
        for colour in 0..2 {
            assert!(!written(&on.non_pawn[colour], true).is_empty()
                && !written(&on.non_pawn[colour], false).is_empty(),
                "the non-pawn table of colour {} learns in both planes", colour);
        }
    }

    const CORR_FEN: &str = "r1bqkb1r/pp1p1ppp/2n1pn2/2p5/2PP4/2N2N2/PP2PPPP/R1BQKB1R w KQkq - 0 5";

    /// Switched off, the search never writes the table: the switch is what keeps the tree of
    /// v0.48.5.
    #[test]
    fn test_the_correction_history_is_untouched_when_disabled() {
        let corr = correction_entries_after(CORR_FEN, 6, |c| c.enable_correction_history = false);
        assert!(written_entries(&corr, true).is_empty() && written_entries(&corr, false).is_empty());
    }

    /// Switched on, a search learns in both planes and every entry stays inside the limit.
    #[test]
    fn test_the_correction_history_learns_during_a_search() {
        let corr = correction_entries_after(CORR_FEN, 6, |c| c.enable_correction_history = true);
        let (w, b) = (written_entries(&corr, true), written_entries(&corr, false));
        assert!(!w.is_empty() && !b.is_empty(), "both sides learn: {} White, {} Black", w.len(), b.len());
        let limit = Config::for_tests().corr_hist_limit;
        assert!(w.iter().chain(b.iter()).all(|&e| (e as i32).abs() <= limit));
    }

    /// The write names the side to move at the node that learned. A depth-2 search from the start
    /// position has main-search nodes only at depth 1, all of them Black (the root loop and the
    /// Quiescence Search write nothing, and nothing checks), so every entry is Black's.
    #[test]
    fn test_the_correction_history_credits_the_side_to_move() {
        let corr = correction_entries_after(crate::model::INIT_BOARD_FEN, 2,
            |c| c.enable_correction_history = true);
        assert!(written_entries(&corr, true).is_empty(), "no White node was searched");
        assert!(!written_entries(&corr, false).is_empty(), "the Black nodes at depth 1 learned");
    }

    /// Matt-Magie step 74: on this branch the network gives the static evaluation, and every value
    /// it gives is full - so the table learns with the network as it does with the classical
    /// fallback the other tests run on.
    #[test]
    fn test_the_correction_history_learns_with_the_network() {
        assert!(Service::new().eval.nnue_net.loaded, "the embedded network must be loaded");
        let corr = correction_entries_after(CORR_FEN, 6, |c| {
            c.use_nnue = true;
            c.enable_correction_history = true;
        });
        let (w, b) = (written_entries(&corr, true), written_entries(&corr, false));
        assert!(!w.is_empty() && !b.is_empty(), "both sides learn: {} White, {} Black", w.len(), b.len());
        let limit = Config::for_tests().corr_hist_limit;
        assert!(w.iter().chain(b.iter()).all(|&e| (e as i32).abs() <= limit));
    }

    /// Matt-Magie step 93 (master step 92). A depth-1 search writes no history (the root loop in
    /// `get_moves` does not, and its children drop into the Quiescence Search), so a sentinel entry
    /// only moves by the ageing: halved on every call by default, untouched when
    /// `history_age_per_go` moves the halving to the `go` in `game_handler`.
    #[test]
    fn test_get_moves_halves_the_history_unless_it_is_aged_per_go() {
        let service = Service::new();
        let white = crate::model::history_side(true);
        for (per_go, expected) in [(false, 250), (true, 1000)] {
            let state = fresh_engine_state();
            state.search_tables.lock().unwrap().history_table[white][0][63] = 1000;
            let mut config = Config::for_tests();
            config.history_age_per_go = per_go;
            let mut board = service.fen.set_fen(
                "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1");
            for _ in 0..2 {
                service.search.get_moves(
                    &mut board, 1, true, &mut Stats::new(), &config, &service,
                    &state, std::time::Instant::now(), None, None,
                );
            }
            assert_eq!(state.search_tables.lock().unwrap().history_table[white][0][63], expected,
                "history_age_per_go = {}", per_go);
        }
    }

    #[test]
    fn test_history_credits_the_side_that_played_the_move() {
        // `task.md` 23.2, the plumbing risk stated as a test: the write happens at the node whose
        // side to move owns the quiet move, the read happens one ply later during that same
        // side's move generation, and the two must name the same plane.
        //
        // A depth-2 search from the start position isolates it. The root move loop lives in
        // `get_moves` and writes no history; its children are Black nodes at depth 1, which do;
        // their children enter at depth 0 and drop into the Quiescence Search, which has no
        // history at all. So **every** entry a depth-2 search can write belongs to Black, and an
        // index that is swapped, or taken from the board after the move rather than before it,
        // shows up as entries in White's plane.
        let service = Service::new();
        let state = fresh_engine_state();
        let config = Config::for_tests();
        let mut board = service.fen.set_fen(
            "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1");
        let mut stats = Stats::new();

        service.search.get_moves(
            &mut board, 2, true, &mut stats, &config, &service,
            &state, std::time::Instant::now(), None, None,
        );

        let tables = state.search_tables.lock().unwrap();
        let white = crate::model::history_side(true);
        let black = crate::model::history_side(false);
        // Counted, not summed: since `task.md` 23.3 an entry may be negative, so a plane that
        // has been written can still add up to zero or less. What the test asks is which plane
        // was touched at all.
        let white_written = tables.history_table[white].iter().flatten().filter(|&&e| e != 0).count();
        let black_written = tables.history_table[black].iter().flatten().filter(|&&e| e != 0).count();

        assert!(black_written > 0,
            "a depth-2 search cuts at Black nodes, so Black's plane must have entries");
        assert_eq!(white_written, 0,
            "no node in a depth-2 search writes for White; {} entries landed in White's plane",
            white_written);
    }

    #[test]
    fn test_the_malus_drives_a_refuted_quiet_below_zero() {
        // `task.md` 23.3, the point of the whole item stated as a test. The unsigned table
        // saturated at zero, so a quiet move that had been refuted a dozen times read the same 0
        // as one that had never been searched, and `lmr_history_bad_threshold` fired on the
        // second group rather than the first. Two things have to hold for that to be repaired:
        // the malus has to run at all -- it shipped disabled until this item -- and the entry it
        // writes has to be allowed below zero.
        assert!(Config::new().enable_history_malus,
            "the signed table is a no-op while nothing writes a decrement");

        let service = Service::new();
        let state = fresh_engine_state();
        let config = Config::for_tests();
        let mut board = service.fen.set_fen(
            "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1");
        let mut stats = Stats::new();

        service.search.get_moves(
            &mut board, 6, true, &mut stats, &config, &service,
            &state, std::time::Instant::now(), None, None,
        );

        let tables = state.search_tables.lock().unwrap();
        let negative = tables.history_table.iter().flatten().flatten()
            .filter(|&&entry| entry < 0).count();
        let positive = tables.history_table.iter().flatten().flatten()
            .filter(|&&entry| entry > 0).count();

        assert!(negative > 0,
            "a depth-6 search refutes quiet moves, and a refuted quiet has to end below zero");
        assert!(positive > 0,
            "cutoffs still credit the move that took them; {positive} entries above zero");
        assert!(tables.history_table.iter().flatten().flatten()
                .all(|&entry| entry.abs() <= crate::model::MAX_HISTORY),
            "the gravity update is the only writer, so no entry may leave the range");
    }

    /// Matt-Magie step 95: bonus and malus read their own curve parameters. A malus of zero leaves
    /// no entry below zero, a bonus of zero leaves none above it; swapping the two at the call site
    /// fails one of the two halves.
    #[test]
    fn test_the_history_bonus_and_malus_read_their_own_curves() {
        let service = Service::new();
        let fen = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";
        let run = |config: &Config| {
            let state = fresh_engine_state();
            let mut board = service.fen.set_fen(fen);
            let mut stats = Stats::new();
            service.search.get_moves(
                &mut board, 6, true, &mut stats, config, &service,
                &state, std::time::Instant::now(), None, None,
            );
            let tables = state.search_tables.lock().unwrap();
            let entries: Vec<i32> = tables.history_table.iter().flatten().flatten().copied().collect();
            (entries.iter().filter(|&&e| e < 0).count(), entries.iter().filter(|&&e| e > 0).count())
        };

        let mut no_malus = Config::for_tests();
        no_malus.hist_malus_quad = 0;
        no_malus.hist_malus_lin = 0;
        let (negative, positive) = run(&no_malus);
        assert_eq!(negative, 0, "a zero malus curve must write no decrement");
        assert!(positive > 0, "the bonus curve is untouched and still credits cutoffs");

        let mut no_bonus = Config::for_tests();
        no_bonus.hist_bonus_quad = 0;
        no_bonus.hist_bonus_lin = 0;
        let (negative, positive) = run(&no_bonus);
        assert_eq!(positive, 0, "a zero bonus curve must credit nothing");
        assert!(negative > 0, "the malus curve is untouched and still refutes quiet moves");
    }

    #[test]
    fn test_a_fresh_engine_state_starts_with_empty_search_tables() {
        let state = fresh_engine_state();
        let tables = state.search_tables.lock().unwrap();
        assert!(tables.history_table.iter().all(|s| s.iter().all(|r| r.iter().all(|v| *v == 0))));
        assert!(tables.killer_moves.iter().all(|k| k.iter().all(|m| m.is_none())));
        assert!(tables.counter_moves.iter().all(|c| c.iter().all(|m| m.is_none())));
    }

    /// Philidor's Legacy: 1. Nf7+ Kg8 2. Nh6+ Kh8 3. Qg8+ Rxg8 4. Nf7#.
    /// A forced mate in four consisting exclusively of checks, which makes it the
    /// canonical probe for Check Extensions.
    const SMOTHERED_MATE_FEN: &str = "r6k/6pp/8/6N1/8/1Q6/8/6K1 w - - 0 1";

    fn search_smothered_mate(check_extension: bool, depth: i32) -> (i16, usize) {
        let service = Service::new();
        let mut board = service.fen.set_fen(SMOTHERED_MATE_FEN);
        let mut config = Config::for_tests();
        config.enable_check_extension = check_extension;
        // Razoring's quiet-mate blind spot (task.md 3.2) is orthogonal to what this helper
        // tests; pin it off so callers see only the check-extension behaviour they asked for.
        config.enable_razoring = false;
        let mut stats = Stats::new();

        let result = service.search.get_moves(
            &mut board,
            depth,
            true,
            &mut stats,
            &config,
            &service,
            &fresh_engine_state(),
            std::time::Instant::now(),
            None,
            None,
        );

        (result.get_eval(), stats.calculated_nodes)
    }

    /// A check-rich middlegame position. Kiwipete offers many checking moves, so it
    /// separates the extension-shaping parameters clearly.
    const CHECK_RICH_FEN: &str = "r3k2r/p1ppqpb1/bn2pnp1/3PN3/1p2P3/2N2Q1p/PPPBBPPP/R3K2R w KQkq - 0 1";

    /// Runs a fixed-depth search with a caller-shaped configuration and reports the
    /// number of nodes it took. Fixed-depth searches are deterministic, so the counts
    /// are directly comparable between configurations.
    fn search_nodes(fen: &str, depth: i32, shape: impl Fn(&mut Config)) -> usize {
        search_nodes_seeded(fen, depth, None, shape)
    }

    /// `search_nodes` with the previous iteration's score handed in, so the pass runs inside an
    /// aspiration window the way every iteration from depth 3 on does in play.
    fn search_nodes_seeded(fen: &str, depth: i32, seed: Option<i16>, shape: impl Fn(&mut Config)) -> usize {
        let service = Service::new();
        let mut board = service.fen.set_fen(fen);
        let mut config = Config::for_tests();
        shape(&mut config);
        let mut stats = Stats::new();

        service.search.get_moves(
            &mut board, depth, true, &mut stats, &config, &service,
            &fresh_engine_state(), std::time::Instant::now(), None, seed,
        );

        stats.calculated_nodes
    }

    #[test]
    fn test_v0_35_1_ships_both_pruning_rules_enabled() {
        // v0.35.1 is the both-rules build, released alongside v0.35.0 so the two configurations
        // can be compared by hand. LMP carries the measured gain: +19.4 Elo [+10, +29] against
        // v0.34.0 over 3000 games. Bad capture pruning is enabled here despite measuring
        // +3.3 Elo [-4, +11] on top of LMP, pooled over 4600 games on two machines - a neutral
        // result, not a positive one. v0.35.0 is the configuration the measurement supports.
        let config = Config::new();
        assert!(config.enable_lmp, "LMP is measured positive and ships enabled");
        assert!(config.enable_bad_capture_pruning,
            "v0.35.1 is the both-rules build; v0.35.0 ships bad capture pruning off");
    }

    #[test]
    fn test_the_shipped_default_is_the_configuration_that_was_measured() {
        // v0.35.1 ships the `ab-both` configuration, so its default tree must be node-identical
        // to the binary that actually played the 3000-game round robin. This pins it, so a later
        // edit to an unrelated default cannot quietly ship a third configuration. It is the unit
        // test counterpart of the node-identity check v0.34.0 ran on its release candidate.
        //
        // Both searches run with the transposition table **on**. `Config::for_tests()` disables
        // it, and comparing two TT-less trees would have left the released search path - the one
        // the round robin actually played - untested by the gate that claims to pin it.
        let default_tree = search_nodes(CHECK_RICH_FEN, 7, |c| c.use_zobrist = true);
        let measured_variant = search_nodes(CHECK_RICH_FEN, 7, |c| {
            c.use_zobrist = true;
            c.enable_lmp = true;
            c.enable_bad_capture_pruning = true;
        });

        assert_eq!(default_tree, measured_variant,
            "the shipped default must be the measured variant ({} vs {})",
            default_tree, measured_variant);
    }

    /// `task.md` 20.1 and 20.2 both only ever *remove* null searches, so the one thing a unit
    /// test can establish cheaply is that each of them removes something: a guard that never
    /// fires cannot be worth a 6000-game run, and would reach the census as a silent no-op.
    ///
    /// The comparison is against all three switches off, which is v0.42.0's search. It asserts
    /// inequality and nothing about direction: `test_lmp_changes_the_tree` records why a rule
    /// that prunes more can still walk a larger tree - pruning a move that would have cut turns
    /// a cutting node into a fail-low one, and PVS then re-searches the parent on a wide window.
    ///
    /// The pass is seeded, as every iteration from depth 3 on is in play. Unseeded, the only PV
    /// nodes with a finite window are those of re-searches: the first line from the root has the
    /// full window, and Null Move Pruning stays off against a `beta` at mate distance. With
    /// Principal Variation Search at the root there are then too few of them for the Null Move
    /// guard to reach a single node at depth 7; seeded, it does (44008 against 44036 nodes).
    #[test]
    fn test_each_new_nmp_guard_changes_the_tree() {
        // Any finite seed opens an aspiration window.
        const SEED: Option<i16> = Some(0);
        let ungated = search_nodes_seeded(CHECK_RICH_FEN, 7, SEED, |c| {
            c.use_zobrist = true;
            c.nmp_static_eval_gate = false;
            c.nmp_pv_guard = false;
            c.rfp_pv_guard = false;
        });

        for (name, shape) in [
            ("nmp_static_eval_gate", (true, false, false)),
            ("nmp_pv_guard", (false, true, false)),
            ("rfp_pv_guard", (false, false, true)),
        ] {
            let (gate, nmp_pv, rfp_pv) = shape;
            let gated = search_nodes_seeded(CHECK_RICH_FEN, 7, SEED, |c| {
                c.use_zobrist = true;
                c.nmp_static_eval_gate = gate;
                c.nmp_pv_guard = nmp_pv;
                c.rfp_pv_guard = rfp_pv;
            });
            assert_ne!(ungated, gated,
                "{} must reach nodes at depth 7 ({} nodes either way)", name, ungated);
        }
    }

    /// v0.43.0 ships the gate of 20.1 and neither PV guard of 20.2, which is the configuration
    /// the tree census picked and the 6000-game run on `master` priced. `task.md` 20 (Matt-Magie step 76 on this
    /// branch) adds the published depth of the null child, divisor 3, and no verification search. This pins
    /// both, so a later edit cannot quietly ship a configuration nothing measured — the same job
    /// `test_the_shipped_default_is_the_configuration_that_was_measured` does for v0.35.1.
    #[test]
    fn test_the_shipped_nmp_configuration_is_the_one_that_was_measured() {
        let default_tree = search_nodes(CHECK_RICH_FEN, 7, |c| c.use_zobrist = true);
        let explicit = search_nodes(CHECK_RICH_FEN, 7, |c| {
            c.use_zobrist = true;
            c.nmp_static_eval_gate = true;
            c.nmp_pv_guard = false;
            c.rfp_pv_guard = false;
            c.nmp_reduction = 2;
            c.nmp_dynamic_divisor = 3;
            c.nmp_verification = false;
        });
        assert_eq!(default_tree, explicit,
            "the shipped default must be the gate alone, the published depth and no \
             verification ({} vs {})", default_tree, explicit);

        let ungated = search_nodes(CHECK_RICH_FEN, 7, |c| {
            c.use_zobrist = true;
            c.nmp_static_eval_gate = false;
            c.nmp_pv_guard = false;
            c.rfp_pv_guard = false;
        });
        assert_ne!(default_tree, ungated,
            "the gate must be a different tree from the search without it");
        let v0_49_3_nnue = search_nodes(CHECK_RICH_FEN, 7, |c| {
            c.use_zobrist = true;
            c.nmp_dynamic_divisor = 6;
            c.nmp_verification = true;
        });
        assert_ne!(default_tree, v0_49_3_nnue,
            "v0.49.3-NNUE's null move must be a different tree from the shipped default");
    }

    /// `task.md` 20. The child depth the null move searches at, against the table in that
    /// section: v0.46.2's divisor 6, and the published `depth - (3 + depth / 3)`, which is divisor
    /// 3 in this engine's convention because the move's own ply is subtracted separately.
    #[test]
    fn test_nmp_child_depth_follows_the_published_form() {
        let mut config = Config::for_tests();
        config.nmp_reduction = 2;

        config.nmp_dynamic_divisor = 6;
        let v0_49_3_nnue: Vec<i32> = (3..=10).map(|d| super::SearchService::nmp_child_depth(d, &config)).collect();
        assert_eq!(v0_49_3_nnue, vec![0, 1, 2, 2, 3, 4, 5, 6]);

        config.nmp_dynamic_divisor = 3;
        let published: Vec<i32> = (3..=10).map(|d| super::SearchService::nmp_child_depth(d, &config)).collect();
        assert_eq!(published, vec![0, 0, 1, 1, 2, 3, 3, 4]);
        for depth in 3..=10 {
            assert_eq!(published[(depth - 3) as usize], (depth - (3 + depth / 3)).max(0),
                "depth {}: the published depth - R with R = 3 + depth / 3", depth);
        }

        config.nmp_dynamic_divisor = 0;
        assert_eq!(super::SearchService::nmp_child_depth(9, &config), 5, "a divisor of 0 falls back to 6");
    }

    /// `NmpVerification` off is the verification at a threshold no node reaches, so the census
    /// taken with `NmpVerificationThreshold=99` on v0.46.2 measures the tree the switch ships. On,
    /// with a threshold the test depth reaches, it has to change the tree, or the switch is inert.
    ///
    /// The pass is seeded, as every iteration from depth 3 on is in play. Unseeded, with the null
    /// child at the published depth, the switch left the node count at depth 7 unchanged (46285
    /// either way): a verification at depth 3 or 4 re-searches this node at depth 0, which is the
    /// Quiescence Search.
    #[test]
    fn test_the_nmp_verification_switch() {
        const SEED: Option<i16> = Some(0);
        let off = search_nodes_seeded(CHECK_RICH_FEN, 7, SEED, |c| {
            c.use_zobrist = true;
            c.nmp_verification = false;
            c.nmp_verification_threshold = 3;
        });
        let unreachable = search_nodes_seeded(CHECK_RICH_FEN, 7, SEED, |c| {
            c.use_zobrist = true;
            c.nmp_verification = true;
            c.nmp_verification_threshold = 99;
        });
        assert_eq!(off, unreachable,
            "switched off must be the verification at an unreachable threshold ({} vs {})",
            off, unreachable);

        let on = search_nodes_seeded(CHECK_RICH_FEN, 7, SEED, |c| {
            c.use_zobrist = true;
            c.nmp_verification = true;
            c.nmp_verification_threshold = 3;
        });
        assert_ne!(off, on, "the verification must reach nodes at depth 7 ({} nodes either way)", off);
    }

    /// The gate of 20.1 reads `static_eval`, which is the sentinel `0` outside
    /// `depth > 0 && !turn.gives_check`. Null Move Pruning's own guards are a strict subset of
    /// that, and the `debug_assert` in the rule says so. A debug-profile search over a
    /// check-rich position is what would trip it.
    #[test]
    fn test_the_guards_never_read_the_sentinel_static_eval() {
        for depth in 1..=6 {
            search_nodes(CHECK_RICH_FEN, depth, |c| c.use_zobrist = true);
        }
    }

    #[test]
    fn test_lmp_changes_the_tree() {
        // LMP fires, and that is all this test claims. It deliberately does **not** assert that
        // the tree shrinks, because measurement says it does not do so reliably: on
        // `CHECK_RICH_FEN` with the transposition table enabled the searched-node count moves
        // -6.5% at depth 6, -4.9% at depth 7 and **+10.9% at depth 8**.
        //
        // The mechanism is PVS. Pruning a late quiet move that would have produced a beta cutoff
        // turns a cutting node into a fail-low one, and the parent then widens its null window and
        // re-searches. LMP therefore buys shallower subtrees at the price of occasional
        // re-searches, and which side wins is depth-dependent. Only matchplay settles it.
        let without = search_nodes(CHECK_RICH_FEN, 7, |c| c.enable_lmp = false);
        let with = search_nodes(CHECK_RICH_FEN, 7, |c| c.enable_lmp = true);

        assert_ne!(with, without,
            "LMP must reach the move loop ({} with vs {} without)", with, without);
    }

    #[test]
    fn test_lmp_base_moves_controls_how_much_is_pruned() {
        // The threshold is `lmp_base_moves + 2 * depth^2`, so raising the base searches more
        // quiet moves before the rule fires. This is the SPSA-facing lever.
        //
        // It is monotone **in aggregate and not per position**. Pruning a quiet move that would
        // have cut turns a cutting node into a fail-low one and the parent re-searches it, so a
        // single position can come out either way; this sample reads two of its eight cells the
        // other way round. The test used to assert one cell of it, `CHECK_RICH_FEN` at depth 7,
        // and 23.3 flipped exactly that cell by changing the move order the rule sees. The
        // property was never a per-position one — `task.md` records the same lesson for the
        // 14-position corpus, which is why `scripts/measure_tree_size.py` exists.
        let total = |base: i32| -> usize {
            let mut nodes = 0;
            for fen in [CHECK_RICH_FEN, SMOTHERED_MATE_FEN] {
                for depth in [5, 6, 7, 8] {
                    nodes += search_nodes(fen, depth, |c| {
                        c.enable_lmp = true;
                        c.lmp_base_moves = base;
                    });
                }
            }
            nodes
        };

        let aggressive = total(0);
        let permissive = total(12);
        assert!(aggressive < permissive,
            "a lower base must prune more over the sample ({} at base 0 vs {} at base 12)",
            aggressive, permissive);
    }

    #[test]
    fn test_lmp_max_depth_zero_neutralises_the_rule() {
        // As with `check_extension_max_ply`, a zero bound switches the feature off from the
        // tuner without touching the enable flag. The baseline is an explicitly LMP-free tree
        // rather than the default one, because from v0.35.0 the default has LMP enabled.
        let baseline = search_nodes(CHECK_RICH_FEN, 7, |c| c.enable_lmp = false);
        let bounded_out = search_nodes(CHECK_RICH_FEN, 7, |c| {
            c.enable_lmp = true;
            c.lmp_max_depth = 0;
        });

        assert_eq!(baseline, bounded_out,
            "lmp_max_depth = 0 must leave the tree untouched ({} vs {})", baseline, bounded_out);
    }

    #[test]
    fn test_lmp_max_depth_is_inert_above_four() {
        // `task.md` 10.6 asked for a test that LMP still moves the tree at `lmp_max_depth = 8`.
        // It does not, and the reason is not the one that section originally gave.
        //
        // The array cap it blamed is gone - `quiet_count` has run unbounded since v0.35.x - but
        // the threshold `lmp_base_moves + 2 * depth^2` outruns the position instead. At depth 5
        // it demands 53 quiet moves searched at a single node, at depth 6 it demands 75, and no
        // node produces that many: a full move list is rarely over 50 moves and beta cutoffs end
        // most nodes long before it is exhausted. Every value from 4 upwards therefore searches
        // exactly the same tree.
        //
        // The consequence is the one 10.6 cared about and it is unchanged: `tuning/parameters.json`
        // registers `lmp_max_depth` with `max: 8` and the UCI facade advertises `max 10`, so SPSA
        // and any GUI can wander over a flat region from 4 upwards and tune nothing. The fix is
        // the growth term, not the counter and not the advertised bound.
        //
        // This test pins the flat region so that a future change to the threshold formula fails
        // here loudly rather than silently widening what the tuner explores.
        for (name, fen) in [
            ("Kiwipete", CHECK_RICH_FEN),
            ("Middlegame", "r1bqkb1r/pp3ppp/2n1pn2/2pp4/2PP4/2N1PN2/PP3PPP/R1BQKB1R w KQkq - 0 6"),
            ("ClosedCentre", "r1bq1rk1/pp2ppbp/2np1np1/8/2PNP3/2N1B3/PP2BPPP/R2Q1RK1 w - - 0 1"),
        ] {
            let shape = |max_depth: i32| {
                search_nodes(fen, 8, move |c: &mut Config| {
                    c.enable_lmp = true;
                    c.lmp_base_moves = 0;
                    c.lmp_max_depth = max_depth;
                    c.use_zobrist = true;
                })
            };
            let at_four = shape(4);
            for max_depth in [5, 6, 8] {
                assert_eq!(at_four, shape(max_depth),
                    "{}: lmp_max_depth {} must still be inert; if it is not, the threshold \
                     formula changed and `task.md` 10.6 needs rewriting rather than this test \
                     adjusting", name, max_depth);
            }
        }
    }

    #[test]
    fn test_bad_capture_pruning_restricts_the_tree() {
        // Captures with SEE < 0 are searched at the tail of the move list today. Pruning the
        // worst of them removes nodes, and unlike LMP it does so at every depth measured
        // (-4.2% at 6, -7.7% at 7, -7.7% at 8 without the table; -2.8/-7.0/-8.4% with it).
        let without = search_nodes(CHECK_RICH_FEN, 7, |c| c.enable_bad_capture_pruning = false);
        let with = search_nodes(CHECK_RICH_FEN, 7, |c| c.enable_bad_capture_pruning = true);

        assert!(with < without,
            "SEE pruning must shrink the tree ({} with vs {} without)", with, without);
    }

    #[test]
    fn test_bad_capture_see_threshold_tightens_with_its_value() {
        // The gate is `see < threshold * depth`. A more negative threshold demands a worse
        // capture before pruning, so it must prune less.
        let loose = search_nodes(CHECK_RICH_FEN, 7, |c| {
            c.enable_bad_capture_pruning = true;
            c.bad_capture_see_threshold = 0;
        });
        let strict = search_nodes(CHECK_RICH_FEN, 7, |c| {
            c.enable_bad_capture_pruning = true;
            c.bad_capture_see_threshold = -400;
        });

        assert!(loose < strict,
            "a threshold nearer zero must prune more ({} at 0 vs {} at -400)", loose, strict);
    }

    #[test]
    fn test_pruning_rules_preserve_the_smothered_mate() {
        // The canary from `task.md` 8.2. An SEE gate on checking moves was rejected because it
        // deletes `3.Qg8+` of Philidor's Legacy, a queen sacrifice with strongly negative SEE.
        // `Qg8+` is a quiet checking move rather than a capture, so it is LMP that could drop
        // it, not the capture rule; both are asserted because both carry a `gives_check` guard
        // that exists for exactly this reason.
        let service = Service::new();
        let mut board = service.fen.set_fen(SMOTHERED_MATE_FEN);
        let mut config = Config::for_tests();
        config.enable_check_extension = true;
        config.enable_lmp = true;
        config.enable_bad_capture_pruning = true;
        // This canary is about the LMP/SEE `gives_check` guards, not razoring's separate,
        // already-pinned blind spot at this same depth (task.md 3.2).
        config.enable_razoring = false;
        let mut stats = Stats::new();

        let result = service.search.get_moves(
            &mut board, 5, true, &mut stats, &config, &service,
            &fresh_engine_state(), std::time::Instant::now(), None, None,
        );

        assert!(result.get_eval() > 30000,
            "LMP and SEE pruning must not delete the smothered mate, got eval {}",
            result.get_eval());
    }

    #[test]
    fn test_razoring_default_is_on() {
        // Razoring's round-robin gauntlet against suprah-0.35.2 on host C decided it: 1034
        // games, 517 pairs, SPRT H1 accepted (elo0=-10, elo1=0), LLR +2.991 against a +2.944
        // bound, razoring ahead by 14.1 Elo, paired 95% CI [-1, +30]. `task.md` section 3.3
        // records the run.
        let config = Config::new();
        assert!(config.enable_razoring,
            "the razoring gauntlet decided H1 (not harmful); the default ships on");
        assert_eq!(config.razoring_margin, 300);
    }

    #[test]
    fn test_razoring_changes_the_tree() {
        // The rule fires. It is asserted as a change rather than as a shrink for the same reason
        // as LMP: cutting a node short turns a cutting node into a fail-low one, PVS then widens
        // the parent's window and re-searches, so the node count is not monotone in how much is
        // pruned. What must be true is that the tree moves at all - a rule that leaves the tree
        // untouched is a rule whose default never took effect.
        let without = search_nodes(CHECK_RICH_FEN, 7, |c| c.enable_razoring = false);
        let with = search_nodes(CHECK_RICH_FEN, 7, |c| {
            c.enable_razoring = true;
            c.razoring_margin = 300;
        });

        assert_ne!(with, without,
            "razoring must change the searched tree ({} with vs {} without)", with, without);
    }

    #[test]
    fn test_razoring_margin_neutralises_the_rule_when_unreachable() {
        // The trigger is `static_eval + margin <= alpha`, and the rule is additionally gated on
        // `alpha.abs() < 20000`. A margin above that bound therefore makes the condition
        // unsatisfiable and must leave the tree bit-identical. This is the counterpart of
        // `lmp_max_depth = 0`: a way to switch the rule off from the tuner without the flag, and
        // a guard against a margin that silently disables what it is supposed to shape.
        let baseline = search_nodes(CHECK_RICH_FEN, 7, |c| c.enable_razoring = false);
        let unreachable = search_nodes(CHECK_RICH_FEN, 7, |c| {
            c.enable_razoring = true;
            c.razoring_margin = 25000;
        });

        assert_eq!(baseline, unreachable,
            "an unreachable margin must leave the tree untouched ({} vs {})",
            baseline, unreachable);
    }

    #[test]
    fn test_singular_extensions_change_the_tree() {
        // Asserted as a change rather than a shrink or a growth, for the same reason as LMP and
        // razoring: an extension deepens one line and the deeper score moves the windows above
        // it, so the node count is not monotone in how many plies are granted. What must be true
        // is that the rule reaches the tree at all.
        //
        // Both searches run with the transposition table **on**. Singularity is a claim about a
        // table entry, so with `use_zobrist` false the rule has nothing to ask and the test would
        // pass against a completely dead feature - which is exactly what the next test pins.
        let without = search_nodes(CHECK_RICH_FEN, 7, |c| {
            c.use_zobrist = true;
            c.enable_singular_extensions = false;
        });
        let with = search_nodes(CHECK_RICH_FEN, 7, |c| {
            c.use_zobrist = true;
            c.enable_singular_extensions = true;
            c.singular_min_depth = 4;
        });

        assert_ne!(with, without,
            "singular extensions must change the searched tree ({} with vs {} without)",
            with, without);
    }

    #[test]
    fn test_singular_extensions_are_inert_without_the_transposition_table() {
        // The candidate is the table's best move, so without a table there is no candidate and
        // the tree must stay bit-identical. This pins the guard order: the rule may never fall
        // back to "extend the first move searched" when the entry it depends on is absent.
        let baseline = search_nodes(CHECK_RICH_FEN, 7, |c| {
            c.use_zobrist = false;
            c.enable_singular_extensions = false;
        });
        let enabled = search_nodes(CHECK_RICH_FEN, 7, |c| {
            c.use_zobrist = false;
            c.enable_singular_extensions = true;
            c.singular_min_depth = 4;
        });

        assert_eq!(baseline, enabled,
            "without a transposition table the rule must be inert ({} vs {})",
            baseline, enabled);
    }

    #[test]
    fn test_an_unreachable_singular_min_depth_neutralises_the_rule() {
        // The counterpart of `lmp_max_depth = 0` and of the unreachable razoring margin: a way to
        // switch the rule off from the tuner without touching the flag, and a guard against a
        // trigger depth that silently disables what it is supposed to shape.
        let baseline = search_nodes(CHECK_RICH_FEN, 7, |c| {
            c.use_zobrist = true;
            c.enable_singular_extensions = false;
        });
        let unreachable = search_nodes(CHECK_RICH_FEN, 7, |c| {
            c.use_zobrist = true;
            c.enable_singular_extensions = true;
            c.singular_min_depth = 64;
        });

        assert_eq!(baseline, unreachable,
            "an unreachable trigger depth must leave the tree untouched ({} vs {})",
            baseline, unreachable);
    }

    #[test]
    fn test_the_shipped_multicut_configuration_is_the_one_that_was_measured() {
        // v0.38.0 ships the multicut on, priced at +4.6 Elo over 6000 fixed-N games against the
        // otherwise identical build (task.md 10.12). The interval includes zero, so the shipped
        // configuration is exactly the one that played those games and nothing adjacent to it.
        // The counterpart of the singular-extension test below, and of v0.35.1's.
        let config = Config::new();
        assert!(config.enable_singular_multicut,
            "v0.38.0 ships the multicut enabled; that is the configuration that was measured");

        let shipped = search_nodes(CHECK_RICH_FEN, 7, |c| c.use_zobrist = true);
        let measured_variant = search_nodes(CHECK_RICH_FEN, 7, |c| {
            c.use_zobrist = true;
            c.enable_singular_extensions = true;
            c.enable_singular_multicut = true;
        });
        assert_eq!(shipped, measured_variant,
            "the default must be the measured configuration ({} vs {})",
            shipped, measured_variant);
    }

    #[test]
    fn test_the_multicut_changes_the_tree_when_enabled() {
        // Asserted as a change rather than a shrink, for the reason the extension test gives:
        // cutting a node moves the windows above it, so the node count is not monotone in how
        // much is pruned. What must be true is that the rule reaches the tree at all.
        let without = search_nodes(CHECK_RICH_FEN, 7, |c| {
            c.use_zobrist = true;
            c.enable_singular_extensions = true;
            c.singular_min_depth = 4;
            c.enable_singular_multicut = false;
        });
        let with = search_nodes(CHECK_RICH_FEN, 7, |c| {
            c.use_zobrist = true;
            c.enable_singular_extensions = true;
            c.singular_min_depth = 4;
            c.enable_singular_multicut = true;
        });

        assert_ne!(with, without,
            "the multicut must change the searched tree ({} with vs {} without)", with, without);
    }

    #[test]
    fn test_the_multicut_is_inert_without_the_transposition_table() {
        // It is a second reading of a verification search that only exists when there is a table
        // entry to verify. Without a table there is no candidate, no verification and no cut.
        let baseline = search_nodes(CHECK_RICH_FEN, 7, |c| {
            c.use_zobrist = false;
            c.enable_singular_extensions = true;
            c.singular_min_depth = 4;
            c.enable_singular_multicut = false;
        });
        let enabled = search_nodes(CHECK_RICH_FEN, 7, |c| {
            c.use_zobrist = false;
            c.enable_singular_extensions = true;
            c.singular_min_depth = 4;
            c.enable_singular_multicut = true;
        });

        assert_eq!(baseline, enabled,
            "without a transposition table the multicut must be inert ({} vs {})",
            baseline, enabled);
    }

    #[test]
    fn test_the_multicut_does_not_resurrect_a_disabled_rule() {
        // The multicut reads the singular verification search; it must never run one. With
        // singular extensions off there is no verification search to read, and the tree must
        // stay bit-identical however the multicut flag is set.
        let baseline = search_nodes(CHECK_RICH_FEN, 7, |c| {
            c.use_zobrist = true;
            c.enable_singular_extensions = false;
            c.enable_singular_multicut = false;
        });
        let with_multicut = search_nodes(CHECK_RICH_FEN, 7, |c| {
            c.use_zobrist = true;
            c.enable_singular_extensions = false;
            c.enable_singular_multicut = true;
        });

        assert_eq!(baseline, with_multicut,
            "the multicut must not run a verification search of its own ({} vs {})",
            baseline, with_multicut);
    }

    #[test]
    fn test_the_multicut_still_produces_a_root_move() {
        // The cut is an early return carrying a reduced-depth score. `ply > 0` guards it, and
        // `get_moves` is the root, so the value can never become the root's answer. A regression
        // that let it escape upwards would surface here as a search that returns no move at all.
        let service = Service::new();
        let mut board = service.fen.set_fen(CHECK_RICH_FEN);
        let mut config = Config::for_tests();
        config.use_zobrist = true;
        config.enable_singular_extensions = true;
        config.singular_min_depth = 4;
        config.enable_singular_multicut = true;
        let mut stats = Stats::new();

        let result = service.search.get_moves(
            &mut board, 7, true, &mut stats, &config, &service,
            &fresh_engine_state(), std::time::Instant::now(), None, None,
        );

        assert!(!result.variants.is_empty(),
            "the search must still return a root move with the multicut enabled");
    }

    /// Matt-Magie step 70: the expected-cut-node flag of a child, after Stockfish. A PV child is
    /// never a cut node; a reduced (LMR) search expects a cut; a full-depth child searched at a
    /// node's own window or a null window - and the null move - flips the parent's expectation;
    /// a search of the same node (a verification) keeps it.
    #[test]
    fn test_child_cut_node_follows_the_published_propagation() {
        use super::ChildSearch::*;
        let child = super::SearchService::child_cut_node;
        for parent_cut in [false, true] {
            assert!(!child(FullDepth, true, parent_cut), "a PV child is never a cut node");
            assert!(!child(Reduced, true, parent_cut), "not even when reduced");
            assert!(child(Reduced, false, parent_cut), "a reduced null-window child expects a cut");
            assert_eq!(child(FullDepth, false, parent_cut), !parent_cut, "full depth flips");
            assert_eq!(child(NullMove, false, parent_cut), !parent_cut, "the null move flips");
            assert_eq!(child(SameNode, false, parent_cut), parent_cut, "a verification keeps it");
        }
        // The root is a PV node: its first move is a PV child, its scouts are cut nodes.
        assert!(!child(FullDepth, true, false));
        assert!(child(FullDepth, false, false));
    }

    /// Matt-Magie step 69: every outcome of the singular verification and what it does to the
    /// table move's child depth. The multicut case (`threshold >= beta`) returns before the
    /// extension is read when the multicut is on; with it off the function still answers 0.
    #[test]
    fn test_singular_child_extension_covers_every_outcome() {
        let mut on = Config::new();
        on.enable_singular_negative_extension = true;
        let mut off = Config::new();
        off.enable_singular_negative_extension = false;
        let singular = Some(super::SingularVerdict { eval: 49, threshold: 50 });
        let neither = Some(super::SingularVerdict { eval: 50, threshold: 50 });
        let beta = 80;

        for config in [&on, &off] {
            assert_eq!(super::SearchService::singular_child_extension(None, beta, false, false, config), 0,
                "no verdict, no extension");
            assert_eq!(super::SearchService::singular_child_extension(singular, beta, false, false, config), 1,
                "a singular table move is extended in a non-PV node");
            assert_eq!(super::SearchService::singular_child_extension(singular, beta, true, false, config), 1,
                "and in a PV node");
        }
        assert_eq!(super::SearchService::singular_child_extension(neither, beta, false, false, &on), -1,
            "not singular below beta in a non-PV node: one ply shallower");
        assert_eq!(super::SearchService::singular_child_extension(neither, beta, true, false, &on), 0,
            "the Principal Variation is never shortened (D1a)");
        assert_eq!(super::SearchService::singular_child_extension(neither, beta, false, false, &off), 0,
            "off is v0.49.1");
        assert_eq!(super::SearchService::singular_child_extension(neither, 50, false, false, &on), 0,
            "threshold at beta is the multicut's case, never a negative extension");
        assert_eq!(super::SearchService::singular_child_extension(neither, 40, false, false, &on), 0,
            "threshold above beta is the multicut's case too");
    }

    /// Matt-Magie step 70: at an expected cut node the negative extension is -2, elsewhere -1.
    #[test]
    fn test_singular_child_extension_at_cut_nodes() {
        let ext = super::SearchService::singular_child_extension;
        let mut on = Config::new();
        on.enable_singular_negative_extension = true;
        on.enable_singular_cut_node_extension = true;
        let mut cut_off = on.clone();
        cut_off.enable_singular_cut_node_extension = false;
        let mut negative_off = on.clone();
        negative_off.enable_singular_negative_extension = false;
        let singular = Some(super::SingularVerdict { eval: 49, threshold: 50 });
        let neither = Some(super::SingularVerdict { eval: 50, threshold: 50 });

        assert_eq!(ext(neither, 80, false, true, &on), -2, "cut node: two plies shallower");
        assert_eq!(ext(neither, 80, false, false, &on), -1, "all node: one ply, as v0.49.2");
        assert_eq!(ext(neither, 80, false, true, &cut_off), -1, "off is v0.49.2");
        assert_eq!(ext(neither, 80, false, true, &negative_off), 0,
            "the cut-node rule only sharpens the negative extension, it never stands alone");
        assert_eq!(ext(neither, 80, true, false, &on), 0, "the PV is never shortened");
        assert_eq!(ext(singular, 80, false, true, &on), 1, "a singular move is extended at a cut node");
        assert_eq!(ext(neither, 50, false, true, &on), 0, "threshold at beta is the multicut's case");
        assert_eq!(ext(None, 80, false, true, &on), 0, "no verdict, no extension");
    }

    #[test]
    fn test_the_cut_node_extension_changes_the_tree_when_enabled() {
        let without = search_nodes(CHECK_RICH_FEN, 7, |c| {
            c.use_zobrist = true;
            c.singular_min_depth = 4;
            // -2 only sharpens -1; on this branch -1 is not yet on by default in this commit.
            c.enable_singular_negative_extension = true;
            c.enable_singular_cut_node_extension = false;
        });
        let with = search_nodes(CHECK_RICH_FEN, 7, |c| {
            c.use_zobrist = true;
            c.singular_min_depth = 4;
            // -2 only sharpens -1; on this branch -1 is not yet on by default in this commit.
            c.enable_singular_negative_extension = true;
            c.enable_singular_cut_node_extension = true;
        });
        assert_ne!(with, without,
            "the cut-node extension must change the searched tree ({} with vs {} without)",
            with, without);
    }

    #[test]
    fn test_the_cut_node_extension_is_inert_without_a_verification() {
        for (use_zobrist, singular) in [(false, true), (true, false)] {
            let off = search_nodes(CHECK_RICH_FEN, 7, |c| {
                c.use_zobrist = use_zobrist;
                c.enable_singular_extensions = singular;
                c.singular_min_depth = 4;
                c.enable_singular_cut_node_extension = false;
            });
            let on = search_nodes(CHECK_RICH_FEN, 7, |c| {
                c.use_zobrist = use_zobrist;
                c.enable_singular_extensions = singular;
                c.singular_min_depth = 4;
                c.enable_singular_cut_node_extension = true;
            });
            assert_eq!(off, on,
                "zobrist {} / singular {}: the rule must be inert ({} vs {})",
                use_zobrist, singular, off, on);
        }
    }

    #[test]
    fn test_the_cut_node_extension_keeps_the_smothered_mate() {
        let service = Service::new();
        let mut board = service.fen.set_fen(SMOTHERED_MATE_FEN);
        let mut config = Config::for_tests();
        config.use_zobrist = true;
        config.enable_check_extension = true;
        config.enable_lmp = true;
        config.enable_bad_capture_pruning = true;
        config.enable_razoring = false;
        config.singular_min_depth = 4;
        config.enable_singular_cut_node_extension = true;
        let mut stats = Stats::new();

        let result = service.search.get_moves(
            &mut board, 6, true, &mut stats, &config, &service,
            &fresh_engine_state(), std::time::Instant::now(), None, None,
        );

        assert!(result.get_eval() > 30000,
            "the cut-node extension must not lose the smothered mate, got eval {}",
            result.get_eval());
    }

    #[test]
    fn test_the_negative_singular_extension_changes_the_tree_when_enabled() {
        let without = search_nodes(CHECK_RICH_FEN, 7, |c| {
            c.use_zobrist = true;
            c.singular_min_depth = 4;
            c.enable_singular_negative_extension = false;
        });
        let with = search_nodes(CHECK_RICH_FEN, 7, |c| {
            c.use_zobrist = true;
            c.singular_min_depth = 4;
            c.enable_singular_negative_extension = true;
        });
        assert_ne!(with, without,
            "the negative extension must change the searched tree ({} with vs {} without)",
            with, without);
    }

    #[test]
    fn test_the_negative_singular_extension_is_inert_without_a_verification() {
        // It reads the singular verification and never runs one: without a table there is no
        // candidate, and with singular extensions off there is no verification to read.
        for (use_zobrist, singular) in [(false, true), (true, false)] {
            let off = search_nodes(CHECK_RICH_FEN, 7, |c| {
                c.use_zobrist = use_zobrist;
                c.enable_singular_extensions = singular;
                c.singular_min_depth = 4;
                c.enable_singular_negative_extension = false;
            });
            let on = search_nodes(CHECK_RICH_FEN, 7, |c| {
                c.use_zobrist = use_zobrist;
                c.enable_singular_extensions = singular;
                c.singular_min_depth = 4;
                c.enable_singular_negative_extension = true;
            });
            assert_eq!(off, on,
                "zobrist {} / singular {}: the rule must be inert ({} vs {})",
                use_zobrist, singular, off, on);
        }
    }

    #[test]
    fn test_the_negative_singular_extension_keeps_the_smothered_mate() {
        // The canary of `test_pruning_rules_preserve_the_smothered_mate`, with the table and the
        // singular rule live from depth 4 so the negative extension can reach the mating line.
        let service = Service::new();
        let mut board = service.fen.set_fen(SMOTHERED_MATE_FEN);
        let mut config = Config::for_tests();
        config.use_zobrist = true;
        config.enable_check_extension = true;
        config.enable_lmp = true;
        config.enable_bad_capture_pruning = true;
        config.enable_razoring = false;
        config.singular_min_depth = 4;
        config.enable_singular_negative_extension = true;
        let mut stats = Stats::new();

        let result = service.search.get_moves(
            &mut board, 6, true, &mut stats, &config, &service,
            &fresh_engine_state(), std::time::Instant::now(), None, None,
        );

        assert!(result.get_eval() > 30000,
            "the negative singular extension must not lose the smothered mate, got eval {}",
            result.get_eval());
    }

    #[test]
    fn test_the_shipped_singular_configuration_is_the_one_that_was_measured() {
        // v0.37.0 ships the rule on at a trigger depth of 6, and that exact pair is what played
        // the 546-game round robin. This pins both halves: a later edit that flips the flag back,
        // or that moves the trigger depth to the published 8 on the strength of the literature,
        // would ship a search that was never measured. It is the singular-extension counterpart
        // of the test directly above, and of the node-identity check v0.34.0 ran on its candidate.
        //
        // Run with the transposition table **on**: singularity is a claim about a table entry, so
        // with `use_zobrist` false both trees would be the same tree for the wrong reason.
        let shipped = search_nodes(CHECK_RICH_FEN, 7, |c| c.use_zobrist = true);
        let measured_variant = search_nodes(CHECK_RICH_FEN, 7, |c| {
            c.use_zobrist = true;
            c.enable_singular_extensions = true;
            c.singular_min_depth = 6;
        });

        assert!(Config::new().enable_singular_extensions,
            "singular extensions ship enabled since v0.37.0 (task.md 4.2)");
        assert_eq!(Config::new().singular_min_depth, 6,
            "the measured trigger depth is 6, not the published 8 (task.md 4.1)");
        // Ported from master v0.41.1, which measured the whole axis on the classical evaluation
        // and found 0 > 1 > 2 > 3 > 6 > 4. The number was never measured against NNUE; this pins
        // the two branches to the same value, not the claim that it is optimal here.
        assert_eq!(Config::new().singular_margin, 0,
            "singular_margin tracks master v0.41.1 (task.md 8 on master)");
        assert_eq!(shipped, measured_variant,
            "the shipped default must be the measured configuration ({} vs {})",
            shipped, measured_variant);
    }

    #[test]
    fn test_razoring_only_fires_at_depth_one() {
        // Razoring is specified at depth 1 and nowhere else. A search to depth 1 from the root
        // has no interior node at depth 1 below it that is both non-PV and out of check, so the
        // guard is exercised instead through the margin: the rule must be reachable at a depth
        // that contains depth-1 nodes and must leave a depth-1 root search alone.
        let root_without = search_nodes(CHECK_RICH_FEN, 1, |c| c.enable_razoring = false);
        let root_with = search_nodes(CHECK_RICH_FEN, 1, |c| {
            c.enable_razoring = true;
            c.razoring_margin = 0;
        });

        assert_eq!(root_without, root_with,
            "a depth-1 root search is a PV node and must not be razored ({} vs {})",
            root_without, root_with);
    }

    /// Searches Philidor's Legacy with razoring enabled and reports the score.
    fn search_smothered_mate_razored(depth: i32, margin: i16) -> i16 {
        let service = Service::new();
        let mut board = service.fen.set_fen(SMOTHERED_MATE_FEN);
        let mut config = Config::for_tests();
        config.enable_check_extension = true;
        config.enable_lmp = true;
        config.enable_bad_capture_pruning = true;
        config.enable_razoring = true;
        config.razoring_margin = margin;
        let mut stats = Stats::new();

        service.search.get_moves(
            &mut board, depth, true, &mut stats, &config, &service,
            &fresh_engine_state(), std::time::Instant::now(), None, None,
        ).get_eval()
    }

    #[test]
    fn test_razoring_finds_the_smothered_mate_once_it_is_inside_the_search() {
        // The canary of `task.md` 8.2, applied to razoring. Razoring does not delete a move the
        // way the rejected SEE material filter did - it replaces a depth-1 node with a Quiescence
        // Search and returns only if that search confirms the fail-low - so the mate has to
        // survive at every depth at which the mating line is not sitting on the razored horizon.
        for depth in [6, 7, 8] {
            let eval = search_smothered_mate_razored(depth, 300);
            assert!(eval > 30000,
                "razoring must keep the smothered mate at depth {}, got eval {}", depth, eval);
        }
    }

    #[test]
    fn test_razoring_loses_a_mate_delivered_on_the_razored_horizon() {
        // A known and measured cost of the rule, pinned rather than hidden.
        //
        // At depth 5 the mating move `Nf7#` is played from a node the rule razors: after the
        // queen sacrifice White is a queen down, so the static evaluation trails alpha by more
        // than any usable margin. The verification search cannot see the refutation, because
        // `minimax` at `depth <= 0` calls `generate_valid_moves_list_capture` when not in check -
        // Suprah's Quiescence Search generates captures only and never a quiet checking move, and
        // `Nf7#` is quiet. The rule then returns the fail-low it was given.
        //
        // The margin is not the lever: the loss is identical at 200, 300, 500, 900 and 1500,
        // because a queen deficit exceeds all of them. Depth is the lever, and one more iteration
        // is enough - the test above shows the mate coming back at depth 6, 7 and 8, where the
        // mating node is no longer at depth 1.
        //
        // If razoring is ever wanted at depth >= 2, this is the defect that has to be fixed
        // first, and the fix is in the Quiescence Search rather than in razoring: it would have
        // to generate checking moves at its first ply.
        for margin in [200, 300, 500, 900, 1500] {
            assert!(search_smothered_mate_razored(5, margin) < 30000,
                "the depth-5 loss is a pinned known limitation; if it no longer reproduces at \
                 margin {}, the Quiescence Search changed and this test should be deleted rather \
                 than adjusted", margin);
        }

        let service = Service::new();
        let mut board = service.fen.set_fen(SMOTHERED_MATE_FEN);
        let mut config = Config::for_tests();
        config.enable_check_extension = true;
        config.enable_lmp = true;
        config.enable_bad_capture_pruning = true;
        config.enable_razoring = false;
        let mut stats = Stats::new();
        let without = service.search.get_moves(
            &mut board, 5, true, &mut stats, &config, &service,
            &fresh_engine_state(), std::time::Instant::now(), None, None,
        ).get_eval();

        assert!(without > 30000,
            "without razoring the mate is found at depth 5; that is what makes this a cost of \
             the rule rather than a property of the position (got {})", without);
    }

    #[test]
    fn test_check_extension_max_depth_restricts_the_tree() {
        // An extension granted high in the tree multiplies an entire subtree, while the
        // horizon effect it cures is a frontier phenomenon. Restricting extensions to
        // shallow remaining depth must therefore cut the tree substantially.
        let unlimited = search_nodes(CHECK_RICH_FEN, 7, |c| c.enable_check_extension = true);
        let frontier_only = search_nodes(CHECK_RICH_FEN, 7, |c| {
            c.enable_check_extension = true;
            c.check_extension_max_depth = 2;
        });
        let disabled = search_nodes(CHECK_RICH_FEN, 7, |c| c.enable_check_extension = false);

        assert!(frontier_only < unlimited,
            "restricting extensions to the frontier must shrink the tree ({} vs {})",
            frontier_only, unlimited);
        assert_ne!(frontier_only, disabled,
            "the frontier extensions must still reach and change the tree ({} vs {} with extensions off)",
            frontier_only, disabled);
    }

    #[test]
    fn test_check_extension_min_depth_restricts_the_tree() {
        // The counterpart to the frontier restriction: extensions are granted only deep in
        // the tree, where the Quiescence Search cannot resolve the forcing line itself.
        let unlimited = search_nodes(CHECK_RICH_FEN, 7, |c| c.enable_check_extension = true);
        let deep_only = search_nodes(CHECK_RICH_FEN, 7, |c| {
            c.enable_check_extension = true;
            c.check_extension_min_depth = 4;
        });
        let disabled = search_nodes(CHECK_RICH_FEN, 7, |c| c.enable_check_extension = false);

        assert!(deep_only < unlimited,
            "restricting extensions to deep nodes must shrink the tree ({} vs {})",
            deep_only, unlimited);
        assert!(deep_only > disabled,
            "the deep extensions must still be granted ({} vs {} with extensions off)",
            deep_only, disabled);
    }

    #[test]
    fn test_check_extension_require_safe_restricts_the_tree() {
        let unfiltered = search_nodes(CHECK_RICH_FEN, 7, |c| c.enable_check_extension = true);
        let safe_only = search_nodes(CHECK_RICH_FEN, 7, |c| {
            c.enable_check_extension = true;
            c.check_extension_require_safe = true;
        });

        assert!(safe_only < unfiltered,
            "rejecting material-losing checks must shrink the tree ({} vs {})",
            safe_only, unfiltered);
    }

    #[test]
    fn test_extension_budget_restricts_the_tree() {
        let unlimited = search_nodes(CHECK_RICH_FEN, 7, |c| c.enable_check_extension = true);
        let budgeted = search_nodes(CHECK_RICH_FEN, 7, |c| {
            c.enable_check_extension = true;
            c.check_extension_budget_divisor = 8;
        });

        assert!(budgeted < unlimited,
            "a per-path extension budget must shrink the tree ({} vs {})",
            budgeted, unlimited);
    }

    /// The One-Reply Extension is the criterion that survives a material filter: the
    /// reply to a mating queen sacrifice is forced even though the sacrifice loses
    /// material. It must therefore deepen forced lines rather than leave them untouched.
    #[test]
    fn test_one_reply_extension_deepens_forced_lines() {
        let without = search_nodes(SMOTHERED_MATE_FEN, 6, |c| c.enable_check_extension = false);
        let with = search_nodes(SMOTHERED_MATE_FEN, 6, |c| {
            c.enable_check_extension = false;
            c.enable_one_reply_extension = true;
        });

        assert_ne!(with, without,
            "the One-Reply Extension must change the search on a forcing position");
    }

    /// All four extension-shaping parameters ship neutral, so enabling the extension
    /// alone searches exactly the tree an unshaped extension searches. The extension
    /// itself ships disabled since v0.34.0; these parameters shape it once it is on.
    #[test]
    fn test_extension_parameters_are_neutral_at_their_defaults() {
        let defaults = search_nodes(CHECK_RICH_FEN, 7, |c| c.enable_check_extension = true);
        let explicitly_neutral = search_nodes(CHECK_RICH_FEN, 7, |c| {
            c.enable_check_extension = true;
            c.check_extension_require_safe = false;
            c.check_extension_budget_divisor = 0;
            c.check_extension_min_depth = 0;
            c.check_extension_max_depth = 0;
            c.enable_one_reply_extension = false;
        });

        assert_eq!(defaults, explicitly_neutral,
            "the new extension parameters must default to a behaviourally neutral setting");
    }

    /// Regression guard for the dead aspiration window fixed in v0.29.1.
    ///
    /// The window used to be seeded from a Transposition Table probe of the root
    /// position, but the root is never written to the TT, so the probe always missed
    /// and every iteration silently ran with a full window. These tests assert that the
    /// caller-supplied score actually reaches and narrows the root search.
    #[test]
    fn test_aspiration_window_is_seeded_from_previous_score() {
        let service = Service::new();
        // The property is a statement about the window, not about one position: a narrower window
        // prunes more on average, and on a single position it can legitimately lose to a
        // re-search. Summing over a handful of positions asserts what is actually claimed. The
        // first entry is the position this test carried while it was single-position.
        const FENS: [&str; 4] = [
            "r1bqkbnr/pppp1ppp/2n5/4p3/4P3/5N2/PPPP1PPP/RNBQKB1R w KQkq - 2 3",
            "r1bqkb1r/pp3ppp/2n1pn2/2pp4/2PP4/2N1PN2/PP3PPP/R1BQKB1R w KQkq - 0 6",
            "r3k2r/p1ppqpb1/bn2pnp1/3PN3/1p2P3/2N2Q1p/PPPBBPPP/R3K2R w KQkq - 0 1",
            "r1bq1rk1/pp1nbppp/2p1pn2/3p4/2PP4/2NBPN2/PP3PPP/R1BQ1RK1 w - - 0 8",
        ];
        let mut config = Config::for_tests();
        config.enable_aspiration = true;
        // With the Transposition Table, as in play. Without it, every re-pass after a failed
        // window starts from scratch, and with Principal Variation Search at the root - whose
        // null windows already take most of what a narrow window saves - that made the seeded
        // search the larger one on this branch (22685 against 21527 nodes); with the table the
        // seeded window saves again.
        config.use_zobrist = true;

        let mut wide_nodes = 0usize;
        let mut narrow_nodes = 0usize;
        let mut wide = None;
        let mut narrow = None;
        for fen in FENS {
            // Baseline: no previous score, so the search must run with a full window.
            let mut board_wide = service.fen.set_fen(fen);
            let mut stats_wide = Stats::new();
            let wide_result = service.search.get_moves(
                &mut board_wide, 5, true, &mut stats_wide, &config, &service,
                &fresh_engine_state(), std::time::Instant::now(), None, None,
            );

            // Seeded with the true score, the narrowed window must prune the root tree.
            let mut board_narrow = service.fen.set_fen(fen);
            let mut stats_narrow = Stats::new();
            let narrow_result = service.search.get_moves(
                &mut board_narrow, 5, true, &mut stats_narrow, &config, &service,
                &fresh_engine_state(), std::time::Instant::now(), None, Some(wide_result.get_eval()),
            );

            wide_nodes += stats_wide.calculated_nodes;
            narrow_nodes += stats_narrow.calculated_nodes;
            if wide.is_none() {
                wide = Some(wide_result);
                narrow = Some(narrow_result);
            }
        }
        let wide = wide.expect("the corpus is not empty");
        let narrow = narrow.expect("the corpus is not empty");

        assert!(narrow_nodes < wide_nodes,
            "A seeded aspiration window must reduce the node count ({} seeded vs {} full window)",
            narrow_nodes, wide_nodes);

        // Scores are compared with a tolerance rather than for equality: NMP, RFP, futility
        // pruning and LMR are all unsound heuristics whose decisions depend on the current
        // alpha/beta window, so a narrower window legitimately prunes more and can shift the
        // score slightly. A gross deviation would still indicate a broken window.
        let deviation = (narrow.get_eval() as i32 - wide.get_eval() as i32).abs();
        assert!(deviation <= 100,
            "Aspiration search deviated from the full window score by {} cp ({} vs {})",
            deviation, narrow.get_eval(), wide.get_eval());
    }

    #[test]
    fn test_aspiration_recovers_from_a_wrong_seed() {
        // A seed far below the true score forces a fail-high and at least one re-search.
        // The final score must still match the full-window result, otherwise the
        // widening logic would be returning a bound instead of the true value.
        let service = Service::new();
        let fen = "r1bqkbnr/pppp1ppp/2n5/4p3/4P3/5N2/PPPP1PPP/RNBQKB1R w KQkq - 2 3";
        let mut config = Config::for_tests();
        config.enable_aspiration = true;

        let mut board_ref = service.fen.set_fen(fen);
        let mut stats_ref = Stats::new();
        let reference = service.search.get_moves(
            &mut board_ref, 5, true, &mut stats_ref, &config, &service,
            &fresh_engine_state(), std::time::Instant::now(), None, None,
        );

        for bad_seed in [-2000i16, 2000i16] {
            let mut board = service.fen.set_fen(fen);
            let mut stats = Stats::new();
            let result = service.search.get_moves(
                &mut board, 5, true, &mut stats, &config, &service,
                &fresh_engine_state(), std::time::Instant::now(), None, Some(bad_seed),
            );
            // Tolerance rather than equality, for the same reason as in the test above:
            // fail-soft lets a badly seeded search converge inside a narrow window instead
            // of degenerating to a full one, and the unsound pruning heuristics prune more
            // aggressively there. The invariant under test is convergence, not bit equality.
            let deviation = (result.get_eval() as i32 - reference.get_eval() as i32).abs();
            assert!(deviation <= 100,
                "Seed {} deviated from the full-window score by {} cp ({} vs {})",
                bad_seed, deviation, result.get_eval(), reference.get_eval());
        }
    }

    #[test]
    fn test_check_extension_resolves_forcing_mate_beyond_horizon() {
        // At depth 5 the mating line ends exactly one ply past the nominal horizon.
        let (eval_with, _) = search_smothered_mate(true, 5);
        let (eval_without, _) = search_smothered_mate(false, 5);

        assert!(eval_with > 30000,
            "Check Extensions must reveal the forced mate at depth 5, got eval {}", eval_with);
        assert!(eval_without < 30000,
            "Without Check Extensions the mate lies beyond the horizon at depth 5, got eval {}", eval_without);
    }

    #[test]
    fn test_check_extension_deepens_forcing_lines() {
        // The extension only adds plies on checking moves, so the very same search
        // must visit strictly more nodes once it is enabled.
        let (_, nodes_with) = search_smothered_mate(true, 4);
        let (_, nodes_without) = search_smothered_mate(false, 4);

        assert!(nodes_with > nodes_without,
            "Extended search should visit more nodes ({} with vs {} without)",
            nodes_with, nodes_without);
    }

    #[test]
    fn test_check_extension_respects_max_ply_bound() {
        // check_extension_max_ply == 0 disables every extension without touching the
        // enable flag, which is the SPSA-facing way to neutralise the feature.
        let service = Service::new();
        let mut board = service.fen.set_fen(SMOTHERED_MATE_FEN);
        let mut config = Config::for_tests();
        config.enable_check_extension = true;
        config.check_extension_max_ply = 0;
        // Match the razoring=false baseline `search_smothered_mate` now pins, so this stays a
        // check-extension-only comparison.
        config.enable_razoring = false;
        let mut stats = Stats::new();

        service.search.get_moves(
            &mut board, 4, true, &mut stats, &config, &service,
            &fresh_engine_state(), std::time::Instant::now(), None, None,
        );

        let (_, nodes_disabled) = search_smothered_mate(false, 4);
        assert_eq!(stats.calculated_nodes, nodes_disabled,
            "A ply bound of 0 must be search-equivalent to a disabled Check Extension");
    }

    #[test]
    fn test_unbounded_check_extension_terminates_within_ply_ceiling() {
        // With the ply bound raised to the hard ceiling, a highly forcing position must
        // still terminate: the MAX_PLY guard has to stop the recursion and keep every
        // ply-indexed table access in range.
        let service = Service::new();
        let mut board = service.fen.set_fen(SMOTHERED_MATE_FEN);
        let mut config = Config::for_tests();
        config.enable_check_extension = true;
        config.check_extension_max_ply = crate::search_service::MAX_PLY as i32;
        let mut stats = Stats::new();

        let result = service.search.get_moves(
            &mut board, 6, true, &mut stats, &config, &service,
            &fresh_engine_state(), std::time::Instant::now(), None, None,
        );

        assert!(!result.get_best_move_algebraic().is_empty(), "Search must return a best move");
    }

    #[test]
    fn test_logarithmic_lmr_table() {
        let config = Config::new();
        
        // Assert 0 reduction at boundary depths or move indexes
        assert_eq!(config.lmr_table[1][12], 0);
        assert_eq!(config.lmr_table[8][1], 0);
        
        // Assert precalculated values for normal search depth/move counts
        let divisor = config.lmr_divisor as f64 / 100.0;
        let expected_8_12 = (8.0f64.ln() * 12.0f64.ln() / divisor) as i16;
        assert_eq!(config.lmr_table[8][12], expected_8_12.max(0));
        
        let expected_16_16 = (16.0f64.ln() * 16.0f64.ln() / divisor) as i16;
        assert_eq!(config.lmr_table[16][16], expected_16_16.max(0));
        
        let mut config_conservative = Config::new();
        config_conservative.lmr_table = {
            let mut table = [[0i16; 64]; 64];
            let divisor = 2.5;
            for depth in 1..64 {
                for move_idx in 1..64 {
                    let d = depth as f64;
                    let m = move_idx as f64;
                    let reduction = (d.ln() * m.ln() / divisor) as i16;
                    table[depth][move_idx] = reduction.max(0);
                }
            }
            table
        };
        
        // ln(16) * ln(16) / 2.5 = 7.687 / 2.5 = 3.07 -> 3
        assert_eq!(config_conservative.lmr_table[16][16], 3);
    }

    /// `task.md` 23.4: with both history thresholds at 0 the Late Move Reduction rebate reads the
    /// **sign** of the history entry and nothing else. `master` ships those thresholds since
    /// v0.45.1; this branch keeps its own (4000 and the protected 550), so the test sets them and
    /// checks the mechanism only.
    #[test]
    fn test_lmr_history_rebate_reads_the_sign_of_the_entry() {
        let mut config = Config::new();
        config.lmr_history_good_threshold = 0;
        config.lmr_history_bad_threshold = 0;

        // A cell with room for a rebate in both directions, so neither assertion reads a clamp.
        let (depth, turn_counter) = (16i32, 16i32);
        let base = config.lmr_table[depth as usize][turn_counter as usize] as i32;
        assert!(base >= 2, "the pinned cell must leave room for a rebate, got {}", base);

        let reduction = |hist_val| super::SearchService::lmr_reduction(
            &config, depth, turn_counter, false, false, false, hist_val,
        );

        assert_eq!(reduction(1), base - 1,
                   "a quiet move that was ever rewarded reduces one ply less");
        assert_eq!(reduction(crate::model::MAX_HISTORY), base - 1,
                   "the rebate is one ply whatever the magnitude -- it is not a curve");
        assert_eq!(reduction(0), base,
                   "a move the search has never seen keeps the table's reduction");
        assert_eq!(reduction(-1), base + 1,
                   "a refuted quiet move reduces one ply more");
        assert_eq!(reduction(-crate::model::MAX_HISTORY), base + 1,
                   "and the penalty is one ply whatever the magnitude");
    }

    #[test]
    fn test_static_exchange_evaluation() {
        let service = Service::new();
        let config = Config::new();
        
        // 1. Equal trade case (e4 Pawn captures on d5, which is protected by Black's c6 Pawn)
        let fen = "rnbqkbnr/pp1ppppp/2p5/3p4/4P3/8/PPPP1PPP/RNBQKBNR w KQkq - 0 2";
        let board = service.fen.set_fen(fen);
        assert_eq!(board.get_piece_at(35), 20); // Black Pawn
        assert_eq!(board.get_piece_at(42), 20); // Black Pawn
        let mv = Turn {
            from: 28, // e4
            to: 35,   // d5
            capture: 20, // Black Pawn
            promotion: 0,
            order: 0,
            rank: 0,
            gives_check: false,
            eval: 0,
            has_hashed_eval: false,
        };
        let see_val = service.search.see(&board, &mv, &config, &service.move_gen);
        assert_eq!(see_val, 0);
        
        // 2. Favorable trade (White Bishop e2 captures undefended Black Pawn d3)
        let fen2 = "rnbqkbnr/ppp1pppp/8/8/8/3p4/PPPPBPPP/RNBQK1NR w KQkq - 0 1";
        let board2 = service.fen.set_fen(fen2);
        let mv2 = Turn {
            from: 12, // e2
            to: 19,   // d3
            capture: 20,
            promotion: 0,
            order: 0,
            rank: 0,
            gives_check: false,
            eval: 0,
            has_hashed_eval: false,
        };
        let see_val2 = service.search.see(&board2, &mv2, &config, &service.move_gen);
        assert_eq!(see_val2, crate::pst::PIECE_EVAL_PAWN);
        
        // 3. Unfavorable blunder (White Queen d1 captures Black Pawn d5 protected by Knight c6)
        let fen3 = "r1bqkbnr/ppp1pppp/2n5/3p4/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";
        let board3 = service.fen.set_fen(fen3);
        let mv3 = Turn {
            from: 3,  // d1
            to: 35,  // d5
            capture: 20,
            promotion: 0,
            order: 0,
            rank: 0,
            gives_check: false,
            eval: 0,
            has_hashed_eval: false,
        };
        let see_val3 = service.search.see(&board3, &mv3, &config, &service.move_gen);
        assert_eq!(see_val3, crate::pst::PIECE_EVAL_PAWN - crate::pst::PIECE_EVAL_QUEEN);
    }

    /// Task 6.1: a search with the network leaves the board untracked, and `UseNNUE` switched off
    /// afterwards gives the classical evaluation of a freshly built board - from the stale board
    /// directly, and from a following classical search, which turns tracking back on.
    #[test]
    fn a_network_search_stops_pst_tracking_and_switching_to_hce_restores_it() {
        let service = Service::new();
        let (tx_log, _rx_log) = std::sync::mpsc::channel();
        let engine_state = Arc::new(EngineState {
            stop_flag: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            pondering: std::sync::atomic::AtomicBool::new(false),
            debug_flag: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            zobrist_table: std::sync::RwLock::new(Arc::new(ZobristTable::with_capacity(100_000))),
            pv_nodes: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            pv_nodes_len: Arc::new(std::sync::atomic::AtomicI32::new(0)),
            logger: Arc::new(std::sync::RwLock::new(Arc::new(|_| {}))),
            log_sender: tx_log,
            search_tables: std::sync::Mutex::new(crate::model::SearchTables::new()),
        });
        let search = |board: &mut crate::model::Board, config: &Config| {
            service.search.get_moves(board, 4, board.white_to_move, &mut Stats::new(), config, &service,
                &engine_state, std::time::Instant::now(), None, None);
        };
        let mut nnue = Config::new();
        nnue.print_info_string_during_search = false;
        nnue.use_nnue = true;
        let mut hce = nnue.clone();
        hce.use_nnue = false;
        assert!(service.eval.nnue_net.loaded, "the test needs the embedded network");

        let fen = "r1bqk2r/pppp1ppp/2n2n2/2b1p3/2B1P3/3P1N2/PPP2PPP/RNBQK2R w KQkq - 1 5";
        let mut board = service.fen.set_fen(fen);
        search(&mut board, &nnue);
        assert!(!board.track_pst, "a network search does not track the PST");

        // Play on untracked, as the game does between searches, then switch the network off.
        for mv in ["e1g1", "d7d6", "c1g5"] {
            let _ = board.do_move(&crate::notation_util::NotationUtil::get_turn_from_notation(mv));
        }
        let fresh = service.fen.set_fen(&service.fen.get_fen(&board));
        let pawn_table = crate::pawn_hash::PawnHashTable::new(1);
        let eval = |b: &crate::model::Board| service.eval.calc_eval(b, &hce, &service.move_gen, &pawn_table, i16::MIN + 1, i16::MAX, 0);
        assert_eq!(eval(&board), eval(&fresh), "classical evaluation of the stale board");

        search(&mut board, &hce);
        assert!(board.track_pst, "a classical search tracks the PST");
        assert_eq!((board.pst_mg, board.pst_eg), (fresh.pst_mg, fresh.pst_eg));
    }

    #[test]
    fn test_dxf6_pinned_illusion() {
        let fen = "r1bqkb1r/ppp2ppp/2np1B2/1B6/3pP3/2N5/PPP2PPP/R2QK1NR b KQkq - 0 6";
        let mut board = Service::new().fen.set_fen(fen);
        let service = Service::new();
        
        let (tx_log, _rx_log) = std::sync::mpsc::channel();
        let engine_state = Arc::new(EngineState {
            stop_flag: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            pondering: std::sync::atomic::AtomicBool::new(false),
            debug_flag: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            zobrist_table: std::sync::RwLock::new(Arc::new(ZobristTable::with_capacity(100_000))),
            pv_nodes: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            pv_nodes_len: Arc::new(std::sync::atomic::AtomicI32::new(0)),
            logger: Arc::new(std::sync::RwLock::new(Arc::new(|_| {}))),
            log_sender: tx_log,
            search_tables: std::sync::Mutex::new(crate::model::SearchTables::new()),
        });

        let mut config = Config::new();
        config.print_info_string_during_search = false;
        let mut stats = Stats::new();

        // 1. Black search from the starting FEN
        let _result = service.search.get_moves(
            &mut board,
            6,
            false, // Black to move
            &mut stats,
            &config,
            &service,
            &engine_state,
            std::time::Instant::now(),
            None,
            None,
        );

        // 2. Play the moves: d8f6, c3d5, f6d8
        let t1 = crate::notation_util::NotationUtil::get_turn_from_notation("d8f6");
        let _mi1 = board.do_move(&t1);
        let t2 = crate::notation_util::NotationUtil::get_turn_from_notation("c3d5");
        let _mi2 = board.do_move(&t2);
        let t3 = crate::notation_util::NotationUtil::get_turn_from_notation("f6d8");
        let _mi3 = board.do_move(&t3);

        // 3. Verify absolute pin detection and positive SEE
        let is_pinned = service.move_gen.is_pinned_away_from_target(&board, 42, 27, false);
        assert!(is_pinned, "Knight on c6 must be absolutely pinned away from d4!");

        let d1d4 = crate::notation_util::NotationUtil::get_turn_from_notation("d1d4");
        let see_d1d4 = service.search.see(&board, &d1d4, &config, &service.move_gen);
        assert!(see_d1d4 > 0, "SEE of Qxd4 should be positive (reclaiming pawn)!");
    }

    #[test]
    fn test_futility_pruning_node_reduction() {
        let fen = "r1bqkbnr/pppp1ppp/2n5/4p3/4P3/5N2/PPPP1PPP/RNBQKB1R w KQkq - 2 3";
        let mut board = Service::new().fen.set_fen(fen);
        let service = Service::new();
        
        // One state per search. The two calls are a paired node-count comparison, and since
        // `task.md` 23.1 the killer, history and counter-move tables live in `EngineState` and
        // survive a search -- a shared state would let the first search order the second one's
        // moves. The Transposition Table was always shared here, which is the same hazard.

        let mut config_enabled = Config::for_tests();
        config_enabled.enable_futility_pruning = true;
        config_enabled.futility_max_depth = 4;
        config_enabled.futility_margin_base = 100;
        config_enabled.futility_margin_slope = 70;

        let mut config_disabled = Config::for_tests();
        config_disabled.enable_futility_pruning = false;

        let mut stats_enabled = Stats::new();
        let mut stats_disabled = Stats::new();

        service.search.get_moves(
            &mut board,
            5,
            true,
            &mut stats_enabled,
            &config_enabled,
            &service,
            &fresh_engine_state(),
            std::time::Instant::now(),
            None,
            None,
        );

        service.search.get_moves(
            &mut board,
            5,
            true,
            &mut stats_disabled,
            &config_disabled,
            &service,
            &fresh_engine_state(),
            std::time::Instant::now(),
            None,
            None,
        );

        assert!(
            stats_enabled.calculated_nodes < stats_disabled.calculated_nodes,
            "Enabled Futility Pruning nodes ({}) should be strictly less than disabled nodes ({})!",
            stats_enabled.calculated_nodes,
            stats_disabled.calculated_nodes
        );
    }

    #[test]
    fn test_futility_pruning_tactical_safety_guards() {
        let fen = "r1bqk2r/pppp1ppp/2n2n2/4p3/1b2P3/2N2N2/PPPP1PPP/R1BQKB1R w KQkq - 4 5";
        let mut board = Service::new().fen.set_fen(fen);
        let service = Service::new();
        
        let (tx_log, _rx_log) = std::sync::mpsc::channel();
        let engine_state = Arc::new(EngineState {
            stop_flag: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            pondering: std::sync::atomic::AtomicBool::new(false),
            debug_flag: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            zobrist_table: std::sync::RwLock::new(Arc::new(ZobristTable::with_capacity(100_000))),
            pv_nodes: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            pv_nodes_len: Arc::new(std::sync::atomic::AtomicI32::new(0)),
            logger: Arc::new(std::sync::RwLock::new(Arc::new(|_| {}))),
            log_sender: tx_log,
            search_tables: std::sync::Mutex::new(crate::model::SearchTables::new()),
        });

        let mut config = Config::for_tests();
        config.enable_futility_pruning = true;
        config.futility_max_depth = 4;

        let mut stats = Stats::new();

        let search_result = service.search.get_moves(
            &mut board,
            4,
            true,
            &mut stats,
            &config,
            &service,
            &engine_state,
            std::time::Instant::now(),
            None,
            None,
        );

        assert!(!search_result.variants.is_empty(), "SearchResult should contain at least one variant!");
        assert!(search_result.variants[0].best_move.is_some(), "Search with Futility Pruning should return a valid move!");
        assert!(search_result.best_score > -1000, "Score should remain reasonable, got {}", search_result.best_score);
    }

    #[test]
    fn test_mate_score_normalization_overflow_safety() {
        // 1. Direct verification of saturating arithmetic boundary logic
        let max_eval: i16 = i16::MAX - 5;
        let high_ply: i16 = 100;
        let saturated_add = max_eval.saturating_add(high_ply);
        assert_eq!(saturated_add, i16::MAX, "Saturating addition should clamp at i16::MAX instead of overflowing!");

        let min_eval: i16 = i16::MIN + 5;
        let saturated_sub = min_eval.saturating_sub(high_ply);
        assert_eq!(saturated_sub, i16::MIN, "Saturating subtraction should clamp at i16::MIN instead of overflowing!");

        // 2. Search stability verification on a mate in 1 position with aggressive Futility Pruning
        let fen = "r1bqkb1r/pppp1ppp/2n2n2/4p2Q/2B1P3/8/PPPP1PPP/RNB1K1NR w KQkq - 4 4";
        let mut board = Service::new().fen.set_fen(fen);
        let service = Service::new();

        let (tx_log, _rx_log) = std::sync::mpsc::channel();
        let engine_state = Arc::new(EngineState {
            stop_flag: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            pondering: std::sync::atomic::AtomicBool::new(false),
            debug_flag: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            zobrist_table: std::sync::RwLock::new(Arc::new(ZobristTable::with_capacity(100_000))),
            pv_nodes: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            pv_nodes_len: Arc::new(std::sync::atomic::AtomicI32::new(0)),
            logger: Arc::new(std::sync::RwLock::new(Arc::new(|_| {}))),
            log_sender: tx_log,
            search_tables: std::sync::Mutex::new(crate::model::SearchTables::new()),
        });

        let mut config = Config::for_tests();
        config.enable_futility_pruning = true;
        config.futility_max_depth = 4;
        config.futility_margin_base = 100;
        config.futility_margin_slope = 70;

        let mut stats = Stats::new();

        let search_result = service.search.get_moves(
            &mut board,
            4,
            true,
            &mut stats,
            &config,
            &service,
            &engine_state,
            std::time::Instant::now(),
            None,
            None,
        );

        assert!(!search_result.variants.is_empty(), "Search should find mate variants!");
        assert!(search_result.best_score > 30000, "Forced mate score should be > 30000, got {}", search_result.best_score);
    }

    #[test]
    fn test_qs_tt_probe_cutoff() {
        let fen = "r1bqkbnr/pppp1ppp/2n5/4p3/4P3/5N2/PPPP1PPP/RNBQKB1R w KQkq - 2 3";
        let mut board = Service::new().fen.set_fen(fen);
        let service = Service::new();
        board.cached_hash = crate::zobrist::gen_hash(&board);

        let table = Arc::new(ZobristTable::with_capacity(100));
        let test_entry = crate::zobrist::TranspositionEntry {
            key: board.cached_hash,
            eval: 125,
            depth: 0,
            entry_type: crate::zobrist::TranspositionType::Exact,
            best_move: 0,
            static_eval: crate::zobrist::NO_STATIC_EVAL,
        };
        table.insert_entry(board.cached_hash, test_entry);

        let (tx_log, _rx_log) = std::sync::mpsc::channel();
        let engine_state = Arc::new(EngineState {
            stop_flag: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            pondering: std::sync::atomic::AtomicBool::new(false),
            debug_flag: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            zobrist_table: std::sync::RwLock::new(table.clone()),
            pv_nodes: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            pv_nodes_len: Arc::new(std::sync::atomic::AtomicI32::new(0)),
            logger: Arc::new(std::sync::RwLock::new(Arc::new(|_| {}))),
            log_sender: tx_log,
            search_tables: std::sync::Mutex::new(crate::model::SearchTables::new()),
        });

        let mut config = Config::for_tests();
        config.use_zobrist = true;
        config.enable_qs_tt = true;

        let history_table = [[[0i32; 64]; 64]; 2];
        let context = crate::model::SearchContext {
            zobrist_table: &table,
            stop_flag: &engine_state.stop_flag,
            pondering: &engine_state.pondering,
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

        let mut stats = Stats::new();
        let mut pv = [None; 128];
        let mut killer_moves = [[None; 2]; 128];
        let mut history_table_mut = [[[0i32; 64]; 64]; 2];
        let mut counter_moves = [[None; 64]; 64];
        let dummy_turn = Turn::new(0, 0, 0, 0, false, 0);

        let (ret_move, ret_eval) = service.search.minimax(
            &mut board,
            &dummy_turn,
            0, // Quiescence search depth
            -30000,
            30000,
            &mut stats,
            &config,
            &service,
            &context,
            false,
            false,
            false,
            None,
            &mut pv,
            1,
            &mut killer_moves,
            &mut history_table_mut,
            &mut crate::model::CorrectionTables::new(),
            &mut counter_moves,
            &mut crate::model::new_search_buffers(),
            &mut crate::nnue_service::AccStack::new(),
        );

        assert_eq!(ret_eval, 125, "QS TT hit should return exact evaluation 125!");
        assert!(ret_move.is_none());
        assert_eq!(stats.calculated_nodes, 0, "No child nodes should be explored on immediate QS TT cutoff");
    }

    #[test]
    fn test_qs_tt_mate_normalization() {
        // Mate-in-1 position: White to move and play Qxf7#
        let fen = "r1bqkb1r/pppp1ppp/2n5/4p2Q/2B1P3/8/PPPP1PPP/RNB1K1NR w KQkq - 4 4";
        let mut board = Service::new().fen.set_fen(fen);
        let service = Service::new();
        
        let (tx_log, _rx_log) = std::sync::mpsc::channel();
        let engine_state = Arc::new(EngineState {
            stop_flag: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            pondering: std::sync::atomic::AtomicBool::new(false),
            debug_flag: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            zobrist_table: std::sync::RwLock::new(Arc::new(ZobristTable::with_capacity(100_000))),
            pv_nodes: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            pv_nodes_len: Arc::new(std::sync::atomic::AtomicI32::new(0)),
            logger: Arc::new(std::sync::RwLock::new(Arc::new(|_| {}))),
            log_sender: tx_log,
            search_tables: std::sync::Mutex::new(crate::model::SearchTables::new()),
        });

        let mut config = Config::for_tests();
        config.use_zobrist = true;
        config.enable_qs_tt = true;

        let mut stats = Stats::new();
        let search_result = service.search.get_moves(
            &mut board,
            3,
            true,
            &mut stats,
            &config,
            &service,
            &engine_state,
            std::time::Instant::now(),
            None,
            None,
        );

        assert!(search_result.best_score > 32000, "Should detect mate in 1, score: {}", search_result.best_score);
        let best = search_result.variants[0].best_move.expect("Should produce a best move");
        assert_eq!(best.from, 39, "Queen should move from h5 (sq 39)");
        assert_eq!(best.to, 53, "Queen should move to f7 (sq 53)");
    }

    #[test]
    fn test_qs_tt_search_consistency_and_node_reduction() {
        let fen = "r3k2r/p1ppqpb1/bn2pnp1/3PN3/1p2P3/2N2Q1p/PPPBBPPP/R3K2R w KQkq - 0 1";
        let mut board_enabled = Service::new().fen.set_fen(fen);
        let mut board_disabled = board_enabled.clone();
        let service = Service::new();

        let (tx_log, _rx_log) = std::sync::mpsc::channel();
        let engine_state_enabled = Arc::new(EngineState {
            stop_flag: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            pondering: std::sync::atomic::AtomicBool::new(false),
            debug_flag: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            zobrist_table: std::sync::RwLock::new(Arc::new(ZobristTable::with_capacity(500_000))),
            pv_nodes: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            pv_nodes_len: Arc::new(std::sync::atomic::AtomicI32::new(0)),
            logger: Arc::new(std::sync::RwLock::new(Arc::new(|_| {}))),
            log_sender: tx_log.clone(),
            search_tables: std::sync::Mutex::new(crate::model::SearchTables::new()),
        });
        let engine_state_disabled = Arc::new(EngineState {
            stop_flag: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            pondering: std::sync::atomic::AtomicBool::new(false),
            debug_flag: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            zobrist_table: std::sync::RwLock::new(Arc::new(ZobristTable::with_capacity(500_000))),
            pv_nodes: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            pv_nodes_len: Arc::new(std::sync::atomic::AtomicI32::new(0)),
            logger: Arc::new(std::sync::RwLock::new(Arc::new(|_| {}))),
            log_sender: tx_log,
            search_tables: std::sync::Mutex::new(crate::model::SearchTables::new()),
        });

        let mut config_enabled = Config::for_tests();
        config_enabled.use_zobrist = true;
        config_enabled.enable_qs_tt = true;

        let mut config_disabled = Config::for_tests();
        config_disabled.use_zobrist = true;
        config_disabled.enable_qs_tt = false;

        let mut stats_enabled = Stats::new();
        let mut stats_disabled = Stats::new();

        let res_enabled = service.search.get_moves(
            &mut board_enabled,
            5,
            true,
            &mut stats_enabled,
            &config_enabled,
            &service,
            &engine_state_enabled,
            std::time::Instant::now(),
            None,
            None,
        );

        let res_disabled = service.search.get_moves(
            &mut board_disabled,
            5,
            true,
            &mut stats_disabled,
            &config_disabled,
            &service,
            &engine_state_disabled,
            std::time::Instant::now(),
            None,
            None,
        );

        assert!(res_enabled.variants.first().and_then(|v| v.best_move).is_some());
        assert!(res_disabled.variants.first().and_then(|v| v.best_move).is_some());
        assert!(
            stats_enabled.calculated_nodes < stats_disabled.calculated_nodes,
            "QS TT enabled nodes ({}) should be strictly less than disabled nodes ({})",
            stats_enabled.calculated_nodes,
            stats_disabled.calculated_nodes
        );
    }

    /// Builds the node-level context a move generator needs, so a test can obtain the exact
    /// `Turn` values the search would see rather than hand-assembling them.
    fn generate_moves_for(fen: &str) -> (Service, crate::model::Board, crate::model::MoveList) {
        let service = Service::new();
        let mut board = service.fen.set_fen(fen);
        let config = Config::for_tests();
        let mut stats = Stats::new();
        let state = fresh_engine_state();
        let zobrist_table = state.zobrist_table.read().unwrap().clone();
        let history_table = [[[0i32; 64]; 64]; 2];
        let context = crate::model::SearchContext {
            zobrist_table: &zobrist_table,
            stop_flag: &state.stop_flag,
            pondering: &state.pondering,
            pv_nodes: &crate::model::NO_PV_NODES,
            killer_moves: [None; 2],
            history_table: &history_table,
            counter_move: None,
            start_time: std::time::Instant::now(),
            target_time: None,
            root_moves_total: 0,
            root_moves_searched: 0,
            root_depth: 1,
        };
        let mut turns = crate::model::MoveList::new();
        service.move_gen.generate_valid_moves_list(
            &mut board, &mut stats, &config, &context, true, &mut turns);
        drop(context);
        (service, board, turns)
    }

    #[test]
    fn test_see_scores_en_passant_as_an_equal_pawn_trade() {
        // En passant is the only capture whose victim does not stand on the arrival square.
        // Seeding the swap list from `get_piece_at(mv.to)` reads the empty square behind the
        // black pawn and scores the whole capture a full pawn too low. With the shipped
        // `enable_bad_capture_pruning` that turned a legal, perfectly sound capture into a
        // "losing capture" and deleted it from the tree at depth 1, and dropped it from
        // quiescence at every depth.
        let config = Config::for_tests();

        // Black has just played d7-d5. d6 is covered by the pawns on c7 and e7, so exd6 e.p.
        // is a pawn for a pawn: SEE 0.
        let (service, board, turns) =
            generate_moves_for("rnbqkbnr/ppp1pppp/8/3pP3/8/8/PPPP1PPP/RNBQKBNR w KQkq d6 0 3");
        let defended = turns.moves[..turns.len]
            .iter()
            .find(|t| t.to_algebraic() == "e5d6")
            .expect("e5xd6 e.p. must be generated");
        assert_ne!(defended.capture, 0, "the generator marks en passant as a capture");
        assert_eq!(
            service.search.see(&board, defended, &config, &service.move_gen), 0,
            "a defended en passant capture trades pawn for pawn and is worth exactly 0");

        // The same capture with no defender on d6 wins the pawn outright.
        let (service, board, turns) =
            generate_moves_for("4k3/8/8/3pP3/8/8/8/4K3 w - d6 0 3");
        let undefended = turns.moves[..turns.len]
            .iter()
            .find(|t| t.to_algebraic() == "e5d6")
            .expect("e5xd6 e.p. must be generated");
        assert_eq!(
            service.search.see(&board, undefended, &config, &service.move_gen),
            crate::pst::PIECE_EVAL_PAWN,
            "an undefended en passant capture wins a whole pawn");
    }

    #[test]
    fn test_quiescence_search_evaluates_en_passant() {
        // Black just played d7-d5 hanging a pawn to e5xd6 e.p.
        // At depth 1, search considers e5xd6 e.p. and quiescence search correctly recognizes the capture.
        let service = Service::new();
        let mut board = service.fen.set_fen("4k3/8/8/3pP3/8/8/8/4K3 w - d6 0 3");
        let config = Config::for_tests();
        let mut stats = Stats::new();
        let res = service.search.get_moves(
            &mut board, 1, true, &mut stats, &config, &service,
            &fresh_engine_state(), std::time::Instant::now(), None, None,
        );
        let best_move = res.variants.first().and_then(|v| v.best_move);
        assert!(best_move.is_some(), "Search must return a move");
        assert_eq!(best_move.unwrap().to_algebraic(), "e5d6", "White must play e5xd6 en passant");
        assert!(res.get_eval() > 50, "White must evaluate winning the pawn via en passant");
    }

    /// Searches a position to a fixed depth and returns the score from White's point of view.
    fn search_score(fen: &str, depth: i32) -> i16 {
        let service = Service::new();
        let mut board = service.fen.set_fen(fen);
        let white = board.white_to_move;
        let config = Config::for_tests();
        let mut stats = Stats::new();
        service.search.get_moves(
            &mut board, depth, white, &mut stats, &config, &service,
            &fresh_engine_state(), std::time::Instant::now(), None, None,
        ).get_eval()
    }

    /// Matt-Magie step 121: the capture into a covered position is scored from the Syzygy table -
    /// a tablebase win above every evaluation and below every mate score, colour-symmetric.
    #[test]
    #[ignore = "needs the Syzygy tables in SYZYGY_PATH; run with --ignored only"]
    fn syzygy_a_capture_into_a_won_ending_scores_as_a_tablebase_win() {
        if !crate::syzygy::tests::load() {
            return;
        }
        // Qxd2 leaves K+Q against K, a win but no mate within the depth.
        let white = search_score("4k3/8/8/8/8/8/3r4/3QK3 w - - 0 1", 4);
        let black = search_score("3qk3/3R4/8/8/8/8/8/4K3 b - - 0 1", 4);
        assert!(white >= crate::syzygy::TB_WIN_IN_MAX_PLY && white < crate::model::MATE_SCORE_THRESHOLD,
            "white: {white}");
        assert_eq!(black, -white, "the colour mirror scores the same from the other side");
        // Rxd8+ Kxd8 trades into K v K: a draw the table reports at once.
        let drawn = search_score("3rk3/8/8/8/8/8/8/3RK3 w - - 0 1", 4);
        assert!(drawn.abs() < 200, "drawn: {drawn}");
    }

    #[test]
    fn test_mate_scores_are_colour_symmetric() {
        // `model.rs` defines the contract: `MATE_SCORE - ply` for a win, `-(MATE_SCORE - ply)`
        // for a loss, and `format_score` decodes exactly that. Returning `i16::MIN + 1 + ply`
        // for a Black win is one unit too extreme, which made the engine report a mate in three
        // as `mate 2` whenever Black was the mating side.
        //
        // The two positions are exact colour mirrors of the same mate in three
        // (1...Qd1+ 2.Kxd1 Bg4+ 3.Kc1 Rd1#), so their scores must be exact negatives.
        let black_mates = search_score("1k1r4/pp1b1R2/3q2pp/4p3/2B5/4Q3/PPP2B2/2K5 b - - 0 1", 5);
        let white_mates = search_score("2k5/ppp2b2/4q3/2b5/4P3/3Q2PP/PP1B1r2/1K1R4 w - - 0 1", 5);

        assert!(black_mates < -crate::model::MATE_SCORE_THRESHOLD,
            "Black must find the forced mate, got {}", black_mates);
        assert_eq!(-black_mates, white_mates,
            "mirrored mate scores must be exact negatives (Black {}, White {})",
            black_mates, white_mates);

        // And the distance must decode to the true mate in three on both sides.
        let parser = crate::uci_parser_service::UciParserService {};
        assert_eq!("mate 3", parser.format_score(-black_mates));
        assert_eq!("mate 3", parser.format_score(white_mates));
    }

    #[test]
    fn test_terminal_score_is_always_a_loss_for_the_side_to_move() {
        // Negamax collapses the two mate constants into one, and that collapse is only sound
        // because the side to move at a node with no legal reply is never the winner. Both
        // mirrors of the same mate must therefore produce the identical relative score.
        use crate::model::GameStatus;

        let mut white_mated = Service::new().fen.set_fen("7k/8/8/8/8/8/5q2/7K w - - 0 1");
        white_mated.game_status = GameStatus::BlackWin;
        let mut black_mated = Service::new().fen.set_fen("7K/8/8/8/8/8/5Q2/7k b - - 0 1");
        black_mated.game_status = GameStatus::WhiteWin;

        let expected = -(crate::model::MATE_SCORE - 7);
        assert_eq!(crate::search_service::SearchService::terminal_score(&white_mated, 7), expected);
        assert_eq!(crate::search_service::SearchService::terminal_score(&black_mated, 7), expected);

        let mut drawn = Service::new().fen.set_fen("7k/8/8/8/8/8/8/7K w - - 0 1");
        drawn.game_status = GameStatus::Draw;
        assert_eq!(crate::search_service::SearchService::terminal_score(&drawn, 7), 0);
    }

    #[test]
    fn test_transposition_bound_tie_break_stays_colour_dependent_on_an_empty_window() {
        // `alpha == beta` is reachable: the root narrows `current_alpha`/`current_beta` towards
        // each other as it searches, and the next root move can be handed an empty window. There
        // both bound tests are true at once and their order picks the label.
        //
        // The pre-negamax search decided that on the absolute, White-positive scale. Reproducing
        // the split is what keeps the negamax conversion node-identical, so it is pinned here
        // rather than left to the order two comparisons happen to be written in.
        //
        // The Black half is a defect — it publishes a bound the search never proved — and it is
        // deliberately not corrected here. See `task/negamax_refactor_plan.md`.
        use crate::search_service::SearchService;
        use crate::zobrist::TranspositionType;

        assert_eq!(SearchService::bound_for(true, -34, -34, -34), TranspositionType::UpperBound);
        assert_eq!(SearchService::bound_for(false, -34, -34, -34), TranspositionType::LowerBound);

        // On any window the search can actually resolve, the label does not depend on colour.
        for white in [true, false] {
            assert_eq!(SearchService::bound_for(white, 10, 20, 40), TranspositionType::UpperBound);
            assert_eq!(SearchService::bound_for(white, 50, 20, 40), TranspositionType::LowerBound);
            assert_eq!(SearchService::bound_for(white, 30, 20, 40), TranspositionType::Exact);
        }
    }

    #[test]
    fn test_aspiration_re_search_terminates_with_a_degenerate_widening_schedule() {
        // The re-search loop escapes to a full window only once `delta` reaches
        // `aspiration_window_max_delta`. Both inputs to the widening are SPSA-tunable, and a
        // multiplier below two leaves `delta` stationary, so the escape hatch is never reached
        // and `alpha` never moves. With `target_time == None` nothing sets the stop flag either,
        // so the search used to spin forever without ever emitting a move.
        //
        // The search runs on its own thread so a regression fails this test instead of hanging
        // the whole suite.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let service = Service::new();
            let mut board = service.fen.set_fen(CHECK_RICH_FEN);
            let mut config = Config::for_tests();
            config.enable_aspiration = true;
            config.aspiration_window_initial_delta = 0;
            config.aspiration_window_multiplier = 0;
            let mut stats = Stats::new();
            let result = service.search.get_moves(
                &mut board, 4, true, &mut stats, &config, &service,
                &fresh_engine_state(), std::time::Instant::now(), None, Some(-20_000),
            );
            tx.send(result.variants.first().and_then(|v| v.best_move).is_some()).ok();
        });

        let found_a_move = rx
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("the aspiration re-search loop must terminate for every tunable multiplier");
        assert!(found_a_move, "the search must still return a move");
    }

    /// One `minimax` node on `fen`, entered at ply 1 under the shipped configuration as `shape`
    /// leaves it, with an empty table, the way `get_moves` enters a root child. Returns the score
    /// and the board the node leaves behind.
    fn search_node(fen: &str, depth: i32, alpha: i16, beta: i16, shape: impl Fn(&mut Config))
        -> (i16, crate::model::Board) {
        let (score, board, _) = search_node_counted(fen, depth, alpha, beta, shape);
        (score, board)
    }

    /// [`search_node`] that also returns the number of nodes the search took.
    fn search_node_counted(fen: &str, depth: i32, alpha: i16, beta: i16, shape: impl Fn(&mut Config))
        -> (i16, crate::model::Board, usize) {
        let service = Service::new();
        let mut board = service.fen.set_fen(fen);
        let mut config = Config::new();
        // `get_moves` searches with this off, and a node entered directly has to match it.
        config.pre_sort_moves = false;
        shape(&mut config);
        let table = ZobristTable::with_capacity(100_000);
        let state = fresh_engine_state();
        let history_table = [[[0i32; 64]; 64]; 2];
        let context = crate::model::SearchContext {
            zobrist_table: &table,
            stop_flag: &state.stop_flag,
            pondering: &state.pondering,
            pv_nodes: &crate::model::NO_PV_NODES,
            killer_moves: [None; 2],
            history_table: &history_table,
            counter_move: None,
            start_time: std::time::Instant::now(),
            target_time: None,
            root_moves_total: 0,
            root_moves_searched: 0,
            root_depth: depth,
        };
        let mut stats = Stats::new();
        let mut pv = [None; 128];
        let mut killer_moves = [[None; 2]; 128];
        let mut history = [[[0i32; 64]; 64]; 2];
        let mut counter_moves = [[None; 64]; 64];
        let no_move = Turn::new(0, 0, 0, 0, false, 0);
        // The node reads its static evaluation from its own accumulator slot, which `get_moves`
        // fills for a root child before it searches one. Entered directly, the node has to be
        // handed it the same way, or the network evaluates an empty accumulator.
        let mut acc_stack = crate::nnue_service::AccStack::new();
        if config.use_nnue && service.eval.nnue_net.loaded {
            acc_stack[1] = crate::nnue_service::NNUEService::compute_accumulator(&board, &service.eval.nnue_net);
        }
        let (_, score) = service.search.minimax(
            &mut board, &no_move, depth, alpha, beta, &mut stats, &config, &service, &context,
            false, false, false, None, &mut pv, 1, &mut killer_moves, &mut history,
            &mut crate::model::CorrectionTables::new(), &mut counter_moves,
            &mut crate::model::new_search_buffers(), &mut acc_stack,
        );
        (score, board, stats.calculated_nodes)
    }

    #[test]
    fn test_a_null_move_into_stalemate_does_not_leave_the_node_drawn() {
        // White mates with Qb7, but Black to move would be stalemated. The null child generates no
        // move and writes `Draw` onto the shared board, and the node then scored itself 0 because
        // nothing restored the status. The null child has to be searched at depth 2 or more to
        // generate its moves at all: razoring answers at depth 1 and the Quiescence Search at 0.
        // With the null child at the published depth of `task.md` 20 that is depths 7 and 8; until
        // v0.49.3-NNUE it was 5 and 6. Reverse Futility Pruning is off: at its published bound and
        // ahead of the null move (`task.md` 21.3) it cuts this node on its queen first.
        let fen = "k7/2K5/1Q6/8/8/8/8/8 w - - 0 1";
        for depth in [7, 8] {
            assert!(super::SearchService::nmp_child_depth(depth, &Config::for_tests()) >= 2,
                "depth {depth}: the null child must be deep enough to generate its moves");
            let (score, board) = search_node(fen, depth, 0, 1, |c| c.enable_rfp = false);
            assert!(score > crate::model::MATE_SCORE_THRESHOLD,
                "depth {depth}: Qb7# must score as a mate, got {score}");
            assert_eq!(board.game_status, crate::model::GameStatus::Normal,
                "depth {depth}: the null move must not leave a status behind on the board");
        }
    }

    /// Every White move allows Qg2#, so White is mated two plies below this node, and a window
    /// at "mated in 16" must fail low.
    const MATED_IN_TWO_FEN: &str = "8/8/8/8/8/6q1/5k2/N6K w - - 0 1";
    const MATED_BETA: i16 = -(crate::model::MATE_SCORE - 16);

    #[test]
    fn test_reverse_futility_does_not_cut_against_a_mated_beta() {
        // Any static evaluation clears a `beta` in the mated range, so Reverse Futility Pruning
        // answered this node with a static fail high. Null Move Pruning is off to reach it.
        let (score, _) = search_node(MATED_IN_TWO_FEN, 3, MATED_BETA - 1, MATED_BETA,
            |c| c.enable_nmp = false);
        assert!(score < MATED_BETA, "White is mated in two plies, so the node must fail low, got {score}");
    }

    /// White is a queen and two rooks against two pawns up, and the queen stands en prise to the
    /// pawn on d6; `h6` gives the black king air, so `Rb8` is check and not mate. The network
    /// (rnd416w01, v0.53.0-NNUE) evaluates the node at 6006, so against a `beta` of 4800 the
    /// surplus clears the depth-4 margin of 320; a null move hands Black `dxe5`, and what is left
    /// after the queen (between 3700 and 3850) falls below it, so the null search fails. The
    /// fixture depends on the embedded network: with the v0.52.0 network the node read 4472, the
    /// queen-down line about 2540, and `beta` was 3300. `master` pins the same property on a
    /// position without `h6`, where `Rb8` mates - harmless there, because the classical
    /// evaluation lets the rule cut before any move is searched.
    const QUEEN_EN_PRISE_FEN: &str = "6k1/5pp1/3p3p/4Q3/8/8/5PPP/RR4K1 w - - 0 1";
    const QUEEN_EN_PRISE_BETA: i16 = 4800;

    /// `task.md` 21.3: the order of Reverse Futility and Null Move Pruning decides no cut. At a
    /// node the null search cannot cut, because passing loses the queen, Reverse Futility Pruning
    /// cuts in both orders and returns the same `static_eval - margin` - not the `beta` a null
    /// cut would have returned. Ahead of the null move, the node is cut without paying for the
    /// null search.
    #[test]
    fn test_reverse_futility_cuts_a_threatened_node_in_either_order() {
        let beta = QUEEN_EN_PRISE_BETA;
        let run = |before: bool| {
            let (score, _, nodes) = search_node_counted(QUEEN_EN_PRISE_FEN, 4, beta - 1, beta,
                |c| { c.rfp_max_depth = 8; c.rfp_before_nmp = before; });
            (score, nodes)
        };
        let (score_before, nodes_before) = run(true);
        let (score_after, nodes_after) = run(false);

        assert!(score_before > beta,
            "ahead of the null move the node is cut at static_eval - margin above beta, got {score_before}");
        assert_eq!(score_after, score_before,
            "behind a failed null search the same rule cuts with the same score (a null cut would return {beta})");
        assert!(nodes_before < nodes_after,
            "ahead of the null move the null search is spared ({nodes_before} against {nodes_after} nodes)");
    }

    /// The margin is `rfp_margin_per_depth * depth`, and the rule stops at `rfp_max_depth`: at
    /// the shipped 80 and 8 the surplus it demands runs 80, 160, ..., 640.
    #[test]
    fn test_reverse_futility_margin_and_bound() {
        let config = Config::new();
        let margins: Vec<i16> = (1..=8).map(|d| super::SearchService::rfp_margin(d, &config)).collect();
        assert_eq!(margins, vec![80, 160, 240, 320, 400, 480, 560, 640]);

        let beta = QUEEN_EN_PRISE_BETA;
        let cut_at = |bound: i32| {
            search_node_counted(QUEEN_EN_PRISE_FEN, 4, beta - 1, beta,
                |c| { c.rfp_max_depth = bound; c.enable_nmp = false; }).2
        };
        assert!(cut_at(4) < cut_at(3), "a bound of 4 must cut the depth-4 node a bound of 3 searches");
    }

    /// Off, the switch is the order every release up to v0.46.3 searched in (the census checks
    /// that against the v0.46.3 binary, 300 of 300 trees); on, it has to change the tree, or the
    /// switch is inert. The pass is seeded, as every iteration from depth 3 on is in play.
    #[test]
    fn test_the_rfp_before_nmp_switch_changes_the_tree() {
        const SEED: Option<i16> = Some(0);
        let off = search_nodes_seeded(CHECK_RICH_FEN, 7, SEED, |c| {
            c.use_zobrist = true;
            c.rfp_before_nmp = false;
        });
        let on = search_nodes_seeded(CHECK_RICH_FEN, 7, SEED, |c| {
            c.use_zobrist = true;
            c.rfp_before_nmp = true;
        });
        assert_ne!(off, on, "ahead of the null move the rule must spare null searches ({} nodes either way)", off);
    }

    #[test]
    fn test_null_move_does_not_cut_against_a_mated_beta() {
        // The static-eval gate `static_eval >= beta` holds for every mated `beta`, and the reduced
        // null search - a Quiescence Search at this depth - cannot see a quiet mate, so the node
        // returned `beta` as a cutoff. Reverse Futility Pruning is off to isolate the rule.
        let (score, _) = search_node(MATED_IN_TWO_FEN, 3, MATED_BETA - 1, MATED_BETA,
            |c| c.enable_rfp = false);
        assert!(score < MATED_BETA, "White is mated in two plies, so the node must fail low, got {score}");
    }

    #[test]
    fn test_the_shipped_search_fails_low_against_a_mated_beta() {
        let (score, _) = search_node(MATED_IN_TWO_FEN, 3, MATED_BETA - 1, MATED_BETA, |_| {});
        assert!(score < MATED_BETA, "White is mated in two plies, so the node must fail low, got {score}");
    }

    #[test]
    fn test_write_pv_copies_the_child_line_through_its_terminator() {
        let a = Turn::new(12, 28, 0, 0, false, 0);
        let b = Turn::new(52, 36, 0, 0, false, 0);
        // Stale contents everywhere, as a reused buffer holds them.
        let mut pv = [Some(b); 128];

        let mut short = [Some(a); 128];
        short[2] = None;
        super::SearchService::write_pv(&mut pv, b, &short);
        assert_eq!(&pv[..4], &[Some(b), Some(a), Some(a), None]);

        super::SearchService::write_pv(&mut pv, a, &[None; 128]);
        assert_eq!(&pv[..2], &[Some(a), None]);

        // A full child line keeps its first 127 moves, as the full copy did.
        super::SearchService::write_pv(&mut pv, b, &[Some(a); 128]);
        assert_eq!(pv[0], Some(b));
        assert!(pv[1..].iter().all(|m| *m == Some(a)));
    }

    #[test]
    fn test_the_see_floor_is_a_lower_bound_of_see_for_every_move() {
        // `see_ge` answers from the floor whenever it clears the threshold, so the floor must never
        // exceed `see` - for captures, en passant, promotions and quiet moves alike - or the
        // shortcut would change which captures the search prunes and demotes.
        let fens = [
            "r3k2r/p1ppqpb1/bn2pnp1/3PN3/1p2P3/2N2Q1p/PPPBBPPP/R3K2R w KQkq - 0 1",
            "r3k2r/p1ppqpb1/bn2pnp1/3PN3/1p2P3/2N2Q1p/PPPBBPPP/R3K2R b KQkq - 0 1",
            "rnbqkbnr/ppp1p1pp/8/3pPp2/8/8/PPPP1PPP/RNBQKBNR w KQkq f6 0 3",
            "r1n1k3/1P6/8/8/8/8/6p1/4K2R w K - 0 1",
            "r1bq1rk1/pp2bppp/2n1pn2/3p4/2PP4/2N2N2/PP2BPPP/R1BQ1RK1 w - - 0 9",
            "2r3k1/1q1nbppp/r3p3/3pP3/pPpP4/P1Q2N2/2RN1PPP/2R4K b - - 0 22",
        ];
        let mut checked = 0;
        for fen in fens {
            let (service, board, turns) = generate_moves_for(fen);
            let config = Config::for_tests();
            for mv in &turns.moves[..turns.len] {
                let see = service.search.see(&board, mv, &config, &service.move_gen);
                let floor = service.search.see_floor(&board, mv, &config);
                assert!(floor <= see, "{fen}: {} floor {floor} above see {see}", mv.to_algebraic());
                for threshold in [-500, -100, -1, 0, 1, 100, 300] {
                    assert_eq!(
                        service.search.see_ge(&board, mv, threshold, &config, &service.move_gen),
                        see >= threshold,
                        "{fen}: {} at threshold {threshold}", mv.to_algebraic());
                }
                checked += 1;
            }
        }
        assert!(checked > 150, "the corpus must exercise the bound, checked only {checked} moves");
    }

    #[test]
    fn test_a_reused_arena_searches_the_tree_a_fresh_one_does() {
        // The arena belongs to `SearchTables` and outlives a search. Whatever an earlier search
        // left in any level must not reach the next one.
        let fen = "r1bqkbnr/pppp1ppp/2n5/4p3/4P3/5N2/PPPP1PPP/RNBQKB1R w KQkq - 2 3";
        let config = Config::for_tests();
        // A `Service` per search: it owns the pawn hash table, and a warm one evaluates
        // differently from a cold one.
        let search = |state: &Arc<EngineState>| {
            let service = Service::new();
            let mut board = service.fen.set_fen(fen);
            let mut stats = Stats::new();
            let result = service.search.get_moves(&mut board, 5, true, &mut stats, &config,
                &service, state, std::time::Instant::now(), None, None);
            (result.get_eval(), result.get_best_move_algebraic(), stats.calculated_nodes)
        };
        let fresh = search(&fresh_engine_state());

        let dirty = fresh_engine_state();
        {
            let junk = Turn::new(1, 2, 0, 0, false, 0);
            let mut tables = dirty.search_tables.lock().unwrap();
            for level in tables.buffers.iter_mut() {
                level.moves.clear();
                for _ in 0..40 {
                    level.moves.push(junk);
                }
                level.pv = [Some(junk); 128];
            }
        }
        assert_eq!(search(&dirty), fresh);
    }

    /// The position after 1. Nf3 on the board for the third time, Black to move.
    const THREEFOLD_AFTER_NF3: &str = "g1f3 g8f6 f3g1 f6g8 g1f3 g8f6 f3g1 f6g8 g1f3";

    /// The board after `moves` from the start position, with a table that already holds an
    /// exact +700 for the final position at depth 20, as an earlier visit in a game would have.
    fn repeated_position_with_a_stale_entry(moves: &str) -> (crate::model::Board, ZobristTable) {
        let service = Service::new();
        let mut game = crate::model::UciGame::new(service.fen.set_init_board());
        for mv in moves.split_whitespace() {
            game.do_move(mv);
        }
        let table = ZobristTable::with_capacity(100_000);
        let hash = crate::zobrist::gen_hash(&game.board);
        table.insert_entry(hash, crate::zobrist::TranspositionEntry {
            key: hash,
            eval: 700,
            depth: 20,
            entry_type: crate::zobrist::TranspositionType::Exact,
            best_move: 0,
            static_eval: crate::zobrist::NO_STATIC_EVAL,
        });
        (game.board, table)
    }

    fn search_with_table(board: &mut crate::model::Board, table: &ZobristTable, depth: i32) -> i16 {
        search_window_with_table(board, table, depth, -30_000, 30_000)
    }

    /// One non-PV node at ply 1 on a caller-owned table, over the window `alpha`..`beta` relative
    /// to the side to move.
    fn search_window_with_table(board: &mut crate::model::Board, table: &ZobristTable, depth: i32,
        alpha: i16, beta: i16) -> i16 {
        search_window_with_table_shaped(board, table, depth, alpha, beta, |_| {})
    }

    /// [`search_window_with_table`] with the configuration shaped by the caller. The node gets
    /// its accumulator computed from the position, as `get_moves` hands it one.
    fn search_window_with_table_shaped(board: &mut crate::model::Board, table: &ZobristTable,
        depth: i32, alpha: i16, beta: i16, shape: impl Fn(&mut Config)) -> i16 {
        let service = Service::new();
        let mut config = Config::new();
        config.pre_sort_moves = false;
        shape(&mut config);
        let state = fresh_engine_state();
        let history_table = [[[0i32; 64]; 64]; 2];
        let context = crate::model::SearchContext {
            zobrist_table: table,
            stop_flag: &state.stop_flag,
            pondering: &state.pondering,
            pv_nodes: &crate::model::NO_PV_NODES,
            killer_moves: [None; 2],
            history_table: &history_table,
            counter_move: None,
            start_time: std::time::Instant::now(),
            target_time: None,
            root_moves_total: 0,
            root_moves_searched: 0,
            root_depth: depth,
        };
        let mut stats = Stats::new();
        let mut pv = [None; 128];
        let mut killer_moves = [[None; 2]; 128];
        let mut history = [[[0i32; 64]; 64]; 2];
        let mut counter_moves = [[None; 64]; 64];
        let no_move = Turn::new(0, 0, 0, 0, false, 0);
        let mut acc_stack = crate::nnue_service::AccStack::new();
        if config.use_nnue && service.eval.nnue_net.loaded {
            acc_stack[1] = crate::nnue_service::NNUEService::compute_accumulator(board, &service.eval.nnue_net);
        }
        service.search.minimax(
            board, &no_move, depth, alpha, beta, &mut stats, &config, &service, &context,
            false, false, false, None, &mut pv, 1, &mut killer_moves, &mut history,
            &mut crate::model::CorrectionTables::new(), &mut counter_moves,
            &mut crate::model::new_search_buffers(), &mut acc_stack,
        ).1
    }

    #[test]
    fn test_a_threefold_is_a_draw_whatever_the_table_says() {
        // The table holds the score of an earlier visit, before the position repeated. The node
        // must not answer from it - not in the main search, and not in the Quiescence Search.
        for depth in [5, 1, 0] {
            let (mut board, table) = repeated_position_with_a_stale_entry(THREEFOLD_AFTER_NF3);
            assert_eq!(board.game_status, crate::model::GameStatus::Draw, "the fixture must be a threefold");
            assert_eq!(search_with_table(&mut board, &table, depth), 0,
                "depth {depth}: a threefold scored from the table");
        }
    }

    #[test]
    fn test_a_twofold_is_still_searched() {
        // One repetition short of the threefold the node is a normal position, and the table
        // entry answers as it always did.
        let (mut board, table) = repeated_position_with_a_stale_entry("g1f3 g8f6 f3g1 f6g8 g1f3");
        assert_eq!(board.game_status, crate::model::GameStatus::Normal);
        assert_eq!(search_with_table(&mut board, &table, 5), 700);
    }

    // Matt-Magie step 54: every capture stands where the lazy Static Exchange Evaluation sees it.
    // ---------------------------------------------------------------------------------------

    #[test]
    fn a_queen_taking_a_defended_pawn_is_sent_through_the_static_exchange_evaluation() {
        // Qxd5 loses the queen to exd5 and gives no check. The main search demotes a losing
        // capture only while its rank lies between these two bounds.
        let service = Service::new();
        let mut board = service.fen.set_fen("4k3/8/4p3/3p4/8/8/8/3QK3 w - - 0 1");
        let config = Config::new();
        let table = ZobristTable::with_capacity(1);
        let state = fresh_engine_state();
        let history = [[[0i32; 64]; 64]; 2];
        let context = crate::model::SearchContext {
            zobrist_table: &table,
            stop_flag: &state.stop_flag,
            pondering: &state.pondering,
            pv_nodes: &crate::model::NO_PV_NODES,
            killer_moves: [None; 2],
            history_table: &history,
            counter_move: None,
            start_time: std::time::Instant::now(),
            target_time: None,
            root_moves_total: 0,
            root_moves_searched: 0,
            root_depth: 0,
        };
        let mut moves = crate::model::MoveList::new();
        service.move_gen.generate_valid_moves_list(&mut board, &mut Stats::new(), &config, &context, true, &mut moves);
        let qxd5 = moves.as_slice().iter().find(|t| t.from == 3 && t.to == 35).expect("Qxd5 is legal");
        assert!(!qxd5.gives_check);
        assert!(service.search.see(&board, qxd5, &config, &service.move_gen) < 0, "the fixture's capture must lose");
        assert!(qxd5.rank >= super::SEE_PENDING_FLOOR && qxd5.rank < super::SEE_PENDING_CEILING,
            "Qxd5 bypasses the exchange evaluation (rank {})", qxd5.rank >> crate::model::RANK_TIEBREAK_BITS);
    }

    // The static evaluation in the Transposition Table entry (`task.md` 25.3, Matt-Magie step 51; on this
    // branch step 77).
    // ---------------------------------------------------------------------------------------

    /// A quiet middlegame, once with White and once with Black to move, so a sign error between
    /// the absolute evaluation in the entry and the relative one of the search cannot hide.
    const STATIC_EVAL_FENS: [&str; 2] = [
        "r1bqk1nr/pppp1ppp/2n5/2b1p3/2B1P3/2P2N2/PP1P1PPP/RNBQK2R w KQkq - 0 4",
        "r1bqk1nr/pppp1ppp/2n5/2b1p3/2B1P3/2P2N2/PP1P1PPP/RNBQK2R b KQkq - 0 4",
    ];

    /// The full static evaluation of `board`, White-positive: open window, so no lazy return.
    fn full_static_eval(board: &crate::model::Board) -> i16 {
        full_static_eval_with(board, &Config::new())
    }

    fn full_static_eval_with(board: &crate::model::Board, config: &Config) -> i16 {
        let service = Service::new();
        service.eval.calc_eval_known_check_with_acc(board, config, &service.move_gen,
            &service.pawn_table, -i16::MAX, i16::MAX, 0, false, None)
    }

    fn stored_static_eval(table: &ZobristTable, board: &crate::model::Board) -> i16 {
        table.get_entry(crate::zobrist::gen_hash(board)).expect("the node stores an entry").static_eval
    }

    #[test]
    fn a_node_stores_its_full_static_evaluation_white_positive() {
        let service = Service::new();
        for fen in STATIC_EVAL_FENS {
            for depth in [0, 1, 3] {
                let mut board = service.fen.set_fen(fen);
                let table = ZobristTable::with_capacity(100_000);
                search_with_table(&mut board, &table, depth);
                assert_eq!(stored_static_eval(&table, &board), full_static_eval(&board),
                    "{fen}, depth {depth}");
            }
        }
    }

    #[test]
    fn a_lazy_stand_pat_is_never_stored() {
        // With the network every evaluation is full; only the classical fallback returns lazily.
        let service = Service::new();
        let mut config = Config::new();
        config.use_nnue = false;
        for fen in STATIC_EVAL_FENS {
            let mut board = service.fen.set_fen(fen);
            // A window a thousand centipawns below the position: the stand pat returns lazily
            // and is stored as a lower bound.
            let (alpha, beta) = (-1001, -1000);
            let (abs_alpha, abs_beta) = super::SearchService::absolute_window(board.white_to_move, alpha, beta);
            let lazy = service.eval.calc_eval_known_check_with_acc(&board, &config, &service.move_gen,
                &service.pawn_table, abs_alpha, abs_beta, config.lazy_eval_margin_qs, false, None);
            assert_ne!(lazy, full_static_eval_with(&board, &config), "{fen}: the fixture needs a lazy return");
            let table = ZobristTable::with_capacity(100_000);
            search_window_with_table_shaped(&mut board, &table, 0, alpha, beta, |c| c.use_nnue = false);
            let entry = table.get_entry(crate::zobrist::gen_hash(&board)).expect("the stand pat stores");
            assert_eq!(entry.entry_type, crate::zobrist::TranspositionType::LowerBound);
            assert_eq!(entry.static_eval, crate::zobrist::NO_STATIC_EVAL, "{fen}: a lazy value was stored");
        }
    }

    #[test]
    fn a_stored_static_evaluation_is_read_instead_of_computed() {
        let service = Service::new();
        for fen in STATIC_EVAL_FENS {
            for depth in [0, 1] {
                // Unaided, the node fails low against a window 100 centipawns above the side to
                // move...
                let mut board = service.fen.set_fen(fen);
                let white = board.white_to_move;
                let relative = |absolute: i16| if white { absolute } else { -absolute };
                let (alpha, beta) = (relative(full_static_eval(&board)) + 100, relative(full_static_eval(&board)) + 101);
                let unaided = search_window_with_table(&mut board, &ZobristTable::with_capacity(100_000), depth, alpha, beta);
                assert!(unaided <= alpha, "{fen}, depth {depth}: the fixture must fail low, got {unaided}");

                // ... and fails high once the entry claims the side to move is 900 up. The entry
                // is too shallow to cut and its bound is no bound at all; only its evaluation
                // can change the answer.
                let hash = crate::zobrist::gen_hash(&board);
                let table = ZobristTable::with_capacity(100_000);
                table.insert_entry(hash, crate::zobrist::TranspositionEntry {
                    key: hash,
                    eval: if depth == 0 { 30_000 } else { 0 },
                    depth: if depth == 0 { 0 } else { -2 },
                    entry_type: crate::zobrist::TranspositionType::UpperBound,
                    best_move: 0,
                    static_eval: relative(900),
                });
                let served = search_window_with_table(&mut board, &table, depth, alpha, beta);
                assert!(served >= beta, "{fen}, depth {depth}: the stored evaluation was not read, got {served}");
            }
        }
    }

    // Principal Variation Search at the root (`Config::root_pvs`).
    // ---------------------------------------------------------------------------------------

    /// Runs one fixed-depth root pass for the side to move in `fen` and reports the result and
    /// the searched tree. No seed, so no aspiration window: every root move runs once.
    fn search_root(fen: &str, depth: i32, shape: impl Fn(&mut Config))
        -> (crate::model::SearchResult, usize) {
        let service = Service::new();
        let mut board = service.fen.set_fen(fen);
        let white = board.white_to_move;
        let mut config = Config::for_tests();
        shape(&mut config);
        let mut stats = Stats::new();

        let result = service.search.get_moves(
            &mut board, depth, white, &mut stats, &config, &service,
            &fresh_engine_state(), std::time::Instant::now(), None, None,
        );
        (result, stats.calculated_nodes)
    }

    #[test]
    fn test_the_first_root_move_keeps_the_full_window_in_both_colours() {
        use super::SearchService;

        // White negates for its Black child, Black hands its White child the window as it is.
        assert_eq!(SearchService::root_child_window(true, -30, 40, false), (-40, 30));
        assert_eq!(SearchService::root_child_window(false, -30, 40, false), (-30, 40));

        // The full window of a pass without a seed: `i16::MIN` saturates to `-i16::MAX`.
        assert_eq!(SearchService::root_child_window(true, i16::MIN, i16::MAX, false),
                   (-i16::MAX, i16::MAX));
        assert_eq!(SearchService::root_child_window(false, i16::MIN, i16::MAX, false),
                   (i16::MIN, i16::MAX));
    }

    #[test]
    fn test_a_later_root_move_is_searched_on_a_null_window_at_the_bound_it_has_to_beat() {
        use super::SearchService;
        use crate::model::MATE_SCORE;

        // White has to beat `current_alpha`: absolute (10, 11), seen from the Black child.
        assert_eq!(SearchService::root_child_window(true, 10, 50, true), (-11, -10));
        // Black has to beat `current_beta`: absolute (19, 20), which is the White child's own.
        assert_eq!(SearchService::root_child_window(false, -50, 20, true), (19, 20));

        // At a mate score, for the side that holds it.
        assert_eq!(SearchService::root_child_window(true, MATE_SCORE - 3, i16::MAX, true),
                   (-(MATE_SCORE - 2), -(MATE_SCORE - 3)));
        assert_eq!(SearchService::root_child_window(false, i16::MIN, -(MATE_SCORE - 3), true),
                   (-(MATE_SCORE - 2), -(MATE_SCORE - 3)));

        // At the edges of the type the arithmetic saturates instead of overflowing; the windows
        // are empty there and the child's Mate Distance Pruning returns at once.
        assert_eq!(SearchService::root_child_window(true, i16::MAX, i16::MAX, true),
                   (-i16::MAX, -i16::MAX));
        assert_eq!(SearchService::root_child_window(true, i16::MIN, i16::MAX, true),
                   (i16::MAX, i16::MAX));
        assert_eq!(SearchService::root_child_window(false, i16::MIN, i16::MIN, true),
                   (i16::MIN, i16::MIN));
    }

    #[test]
    fn test_only_a_root_move_that_beats_the_bound_is_searched_again() {
        use super::SearchService;
        use crate::model::MATE_SCORE;

        // White, bound `current_alpha` = 10: below, at, above, and beyond `current_beta`.
        assert!(!SearchService::root_scout_beats_bound(true, 9, 10, 50));
        assert!(!SearchService::root_scout_beats_bound(true, 10, 10, 50));
        assert!(SearchService::root_scout_beats_bound(true, 11, 10, 50));
        assert!(SearchService::root_scout_beats_bound(true, 60, 10, 50),
                "a fail-high against the aspiration window is searched again too");

        // Black, bound `current_beta` = 20.
        assert!(!SearchService::root_scout_beats_bound(false, 21, -50, 20));
        assert!(!SearchService::root_scout_beats_bound(false, 20, -50, 20));
        assert!(SearchService::root_scout_beats_bound(false, 19, -50, 20));
        assert!(SearchService::root_scout_beats_bound(false, -60, -50, 20));

        // A shorter mate beats a longer one, for either side.
        assert!(SearchService::root_scout_beats_bound(true, MATE_SCORE - 3, MATE_SCORE - 5, i16::MAX));
        assert!(SearchService::root_scout_beats_bound(false, -(MATE_SCORE - 3), i16::MIN, -(MATE_SCORE - 5)));
    }

    #[test]
    fn test_a_proven_root_fail_high_survives_an_interrupted_re_search() {
        use super::SearchService;

        // The first move, or a completed re-search: the full-window score.
        assert_eq!(SearchService::root_move_score(None, Some(42)), Some(42));
        assert_eq!(SearchService::root_move_score(Some(17), Some(42)), Some(42));
        // A null-window search that failed low, or failed high and lost its re-search to the
        // clock: the bound it proved.
        assert_eq!(SearchService::root_move_score(Some(17), None), Some(17));
        // Interrupted before anything was proven.
        assert_eq!(SearchService::root_move_score(None, None), None);
    }

    /// Kiwipete, once with White and once with Black to move.
    const ROOT_PVS_WHITE_FEN: &str = "r3k2r/p1ppqpb1/bn2pnp1/3PN3/1p2P3/2N2Q1p/PPPBBPPP/R3K2R w KQkq - 0 1";
    const ROOT_PVS_BLACK_FEN: &str = "r3k2r/p1ppqpb1/bn2pnp1/3PN3/1p2P3/2N2Q1p/PPPBBPPP/R3K2R b KQkq - 0 1";

    #[test]
    fn test_root_pvs_searches_a_different_tree_in_both_colours() {
        // Inequality only: a narrower window and more pruning under the later root moves do not
        // make the direction a property.
        for fen in [ROOT_PVS_WHITE_FEN, ROOT_PVS_BLACK_FEN] {
            let (on_result, on) = search_root(fen, 6, |c| c.root_pvs = true);
            let (off_result, off) = search_root(fen, 6, |c| c.root_pvs = false);
            assert_ne!(on, off, "root PVS must move the tree for {}", fen);
            assert!(on_result.variants.first().and_then(|v| v.best_move).is_some(),
                    "root PVS must return a move for {}", fen);
            assert!(off_result.variants.first().and_then(|v| v.best_move).is_some());
        }
    }

    #[test]
    fn test_root_pvs_finds_the_same_mate_for_black_at_the_root() {
        // The mate in three of `test_mate_scores_are_colour_symmetric`, Black to move: a mate is
        // an exact score, so the null windows and their re-searches must reach the same one.
        const BLACK_MATES: &str = "1k1r4/pp1b1R2/3q2pp/4p3/2B5/4Q3/PPP2B2/2K5 b - - 0 1";
        let (on, _) = search_root(BLACK_MATES, 5, |c| c.root_pvs = true);
        let (off, _) = search_root(BLACK_MATES, 5, |c| c.root_pvs = false);

        assert_eq!(on.get_eval(), off.get_eval(), "the mate score must not depend on root PVS");
        let parser = crate::uci_parser_service::UciParserService {};
        assert_eq!("mate 3", parser.format_score(-on.get_eval()));
        assert_eq!(on.get_best_move_algebraic(), off.get_best_move_algebraic());
    }

    // Matt-Magie step 83 on master, ported in step 85: ProbCut.

    /// White to move, a rook takes an undefended queen. The static evaluation is about a rook and
    /// a half down, so neither Reverse Futility Pruning nor Null Move Pruning reaches `beta` 0, and
    /// the capture clears every ProbCut threshold.
    const PROBCUT_WIN_FEN: &str = "4k3/8/8/3q4/8/8/3R4/4K3 w - - 0 1";
    /// The rook takes the undefended queen as above, but the reply `Bxh4+` takes the other rook
    /// back: the Static Exchange of the capture is a queen, what the searches find is far less.
    /// (A knight on `h4` until v0.54.0-NNUE; the rnd516w01 network reads that node at -740, which
    /// leaves no margin both above the searches and within the Static Exchange.)
    const PROBCUT_COUNTER_FEN: &str = "4k3/8/5b2/3q4/7R/8/3R4/4K3 w - - 0 1";
    /// The same material with the queen out of the rook's reach and no capture on the board.
    const PROBCUT_QUIET_FEN: &str = "4k3/8/8/q7/8/8/3R4/4K3 w - - 0 1";

    /// One node at ply 1 over the null window below `beta` 0, on a fresh table. Returns the score,
    /// the moves played and whether the node itself left a table entry.
    fn probcut_node(fen: &str, depth: i32, is_pv: bool, in_check: bool, excluded: Option<Turn>,
        shape: impl Fn(&mut Config)) -> (i16, usize, bool) {
        probcut_node_below(fen, depth, 0, is_pv, in_check, excluded, None, shape)
    }

    /// [`probcut_node`] over the null window below `beta`.
    /// `seed` is a table entry `(eval, depth)` for the node, stored before the search.
    fn probcut_node_below(fen: &str, depth: i32, beta: i16, is_pv: bool, in_check: bool,
        excluded: Option<Turn>, seed: Option<(i16, i8)>, shape: impl Fn(&mut Config)) -> (i16, usize, bool) {
        let service = Service::new();
        let mut board = service.fen.set_fen(fen);
        let mut config = Config::new();
        config.pre_sort_moves = false;
        // The positions and margins below were chosen against the classical evaluation, as on
        // master; `probcut_node_nnue` runs one with the network.
        config.use_nnue = false;
        shape(&mut config);
        let table = ZobristTable::with_capacity(100_000);
        let state = fresh_engine_state();
        let history_table = [[[0i32; 64]; 64]; 2];
        let context = crate::model::SearchContext {
            zobrist_table: &table,
            stop_flag: &state.stop_flag,
            pondering: &state.pondering,
            pv_nodes: &crate::model::NO_PV_NODES,
            killer_moves: [None; 2],
            history_table: &history_table,
            counter_move: None,
            start_time: std::time::Instant::now(),
            target_time: None,
            root_moves_total: 0,
            root_moves_searched: 0,
            root_depth: depth,
        };
        let mut stats = Stats::new();
        let previous = Turn::new(0, 0, 0, 0, in_check, 0);
        let hash = crate::zobrist::gen_hash(&board);
        if let Some((eval, entry_depth)) = seed {
            table.insert_entry(hash, crate::zobrist::TranspositionEntry {
                key: hash,
                eval,
                depth: entry_depth,
                entry_type: crate::zobrist::TranspositionType::UpperBound,
                best_move: 0,
                static_eval: crate::zobrist::NO_STATIC_EVAL,
            });
        }
        // The null window for a PV node too: a full window would put `beta` beyond the mate bound,
        // which refuses ProbCut on its own and would hide the PV gate.
        let alpha = beta - 1;
        let mut acc_stack = crate::nnue_service::AccStack::new();
        if config.use_nnue && service.eval.nnue_net.loaded {
            acc_stack[1] = crate::nnue_service::NNUEService::compute_accumulator(&board, &service.eval.nnue_net);
        }
        let (_, score) = service.search.minimax(
            &mut board, &previous, depth, alpha, beta, &mut stats, &config, &service, &context,
            is_pv, false, false, excluded, &mut [None; 128], 1, &mut [[None; 2]; 128],
            &mut [[[0i32; 64]; 64]; 2],
            &mut crate::model::CorrectionTables::new(), &mut [[None; 64]; 64],
            &mut crate::model::new_search_buffers(), &mut acc_stack,
        );
        (score, stats.calculated_nodes, table.get_entry(hash).is_some())
    }

    fn probcut_on(c: &mut Config) {
        c.enable_probcut = true;
    }

    fn probcut_off(c: &mut Config) {
        c.enable_probcut = false;
    }

    #[test]
    fn test_probcut_cuts_a_node_with_a_clearly_winning_capture() {
        let (on_score, on_nodes, _) = probcut_node(PROBCUT_WIN_FEN, 6, false, false, None, probcut_on);
        let (off_score, off_nodes, _) = probcut_node(PROBCUT_WIN_FEN, 6, false, false, None, probcut_off);
        assert_eq!(on_score, 0, "the cut returns beta");
        assert_eq!(off_score, 0, "the full search fails high as well");
        assert!(on_nodes < off_nodes,
            "ProbCut ends the node after a Quiescence Search and a reduced search: {} vs {} moves",
            on_nodes, off_nodes);
    }

    #[test]
    fn test_a_probcut_cut_stores_nothing_for_the_node() {
        let (_, _, stored_on) = probcut_node(PROBCUT_WIN_FEN, 6, false, false, None, probcut_on);
        let (_, _, stored_off) = probcut_node(PROBCUT_WIN_FEN, 6, false, false, None, probcut_off);
        assert!(stored_off, "control: the searched node stores its result");
        assert!(!stored_on, "a ProbCut cut returns before the node's table write");
    }

    #[test]
    fn test_probcut_is_inert_where_its_gates_refuse() {
        let excluded = Some(Turn::new(51, 27, 24, 0, false, 0));
        for (name, depth, is_pv, in_check, exclude) in [
            ("PV node", 6, true, false, None),
            ("in check", 6, false, true, None),
            ("below the minimum depth", 4, false, false, None),
            ("singular verification", 6, false, false, excluded),
        ] {
            let on = probcut_node(PROBCUT_WIN_FEN, depth, is_pv, in_check, exclude, probcut_on);
            let off = probcut_node(PROBCUT_WIN_FEN, depth, is_pv, in_check, exclude, probcut_off);
            assert_eq!(on, off, "{}: ProbCut must not change the node", name);
        }
    }

    #[test]
    fn test_probcut_changes_nothing_without_a_capture() {
        let on = probcut_node(PROBCUT_QUIET_FEN, 6, false, false, None, probcut_on);
        let off = probcut_node(PROBCUT_QUIET_FEN, 6, false, false, None, probcut_off);
        assert_eq!(on, off);
    }

    #[test]
    fn test_probcut_respects_the_raised_bound() {
        // A margin above anything the capture wins: the SEE threshold refuses it, no cut.
        let wide = |c: &mut Config| {
            c.enable_probcut = true;
            c.probcut_margin = 1000;
        };
        let (_, wide_nodes, stored) = probcut_node(PROBCUT_WIN_FEN, 6, false, false, None, wide);
        let (_, off_nodes, _) = probcut_node(PROBCUT_WIN_FEN, 6, false, false, None, probcut_off);
        assert!(stored, "without a cut the node stores as usual");
        assert!(wide_nodes >= off_nodes, "no cut at a margin the capture cannot clear");

        // A margin the Static Exchange clears but the searches do not: the capture is tried and
        // the node is searched as without ProbCut, because neither search reaches the raised bound.
        // With the network, as this branch plays: under rnd516w01 the static evaluation was -486
        // and the searches after `Rxd5` read between +140 and +204 against `beta` 0. Margin 300
        // clears the Static Exchange (threshold 786 against a queen) but not the searches; under
        // r5rnd1gw02 (v0.55.0-NNUE) every margin from 200 to 550 does, and from 600 the Static
        // Exchange refuses the capture and the node count equals the one without ProbCut. (Master
        // uses the classical evaluation, `beta` -150 and margin 200; this branch's classical
        // evaluation scores the rook against the bishop at about +700 and leaves no room for it.)
        let margin_300 = |c: &mut Config| {
            c.use_nnue = true;
            c.enable_probcut = true;
            c.probcut_margin = 300;
        };
        let network_off = |c: &mut Config| {
            c.use_nnue = true;
            c.enable_probcut = false;
        };
        let (on_score, on_nodes, stored) = probcut_node_below(PROBCUT_COUNTER_FEN, 6, 0, false, false, None, None, margin_300);
        let (off_score, off_nodes, _) = probcut_node_below(PROBCUT_COUNTER_FEN, 6, 0, false, false, None, None, network_off);
        assert!(stored, "no cut below the raised bound, the node stores");
        assert_eq!(on_score, off_score);
        // The tried capture shows in the node count, in either direction: its probes cost nodes,
        // and the entries they leave reorder the node. rnd516w01 searched more (the old assertion,
        // `on > off`), r5rnd1gw02 searches fewer, 35 against 39. A refused capture changes nothing.
        assert_ne!(on_nodes, off_nodes, "the capture was tried: {} vs {} moves", on_nodes, off_nodes);
    }

    /// `Nxd5` wins the queen, and a Quiescence Search agrees, but `...Re1#` follows: only the
    /// reduced search sees the back-rank mate.
    const PROBCUT_BACK_RANK_FEN: &str = "4r1k1/5ppp/8/3q4/8/2N5/5PPP/6K1 w - - 0 1";

    #[test]
    fn test_probcut_needs_the_reduced_search_to_hold() {
        let (on_score, on_nodes, stored) = probcut_node_below(PROBCUT_BACK_RANK_FEN, 6, -1000, false, false, None, None, probcut_on);
        let (off_score, off_nodes, _) = probcut_node_below(PROBCUT_BACK_RANK_FEN, 6, -1000, false, false, None, None, probcut_off);
        assert!(stored, "the mate refutes the capture: no cut, the node stores");
        assert_eq!(on_score, off_score);
        assert!(on_nodes > off_nodes, "the capture was tried: {} vs {} moves", on_nodes, off_nodes);
    }

    #[test]
    fn test_probcut_defers_to_a_table_entry_that_already_answers() {
        // An entry as deep as the reduced search (6 - 4 = 2) that scores below the raised bound:
        // the reduced search would only repeat it, so ProbCut does not run.
        let deep = Some((-500, 2));
        let on = probcut_node_below(PROBCUT_WIN_FEN, 6, 0, false, false, None, deep, probcut_on);
        let off = probcut_node_below(PROBCUT_WIN_FEN, 6, 0, false, false, None, deep, probcut_off);
        assert_eq!(on, off);
        // One ply shallower, the entry does not answer the question and the capture cuts.
        let shallow = Some((-500, 1));
        let (_, on_nodes, stored) = probcut_node_below(PROBCUT_WIN_FEN, 6, 0, false, false, None, shallow, probcut_on);
        let (_, off_nodes, _) = probcut_node_below(PROBCUT_WIN_FEN, 6, 0, false, false, None, shallow, probcut_off);
        assert!(on_nodes < off_nodes, "a shallower entry leaves ProbCut free to cut: {} vs {}", on_nodes, off_nodes);
        assert!(stored, "the seeded entry is still there: a cut writes nothing over it");
    }

    #[test]
    fn test_probcut_ships_on_and_is_inert_off() {
        assert!(Config::new().enable_probcut, "on at margin 140 since the census of step 85");
        let default_tree = search_nodes(CHECK_RICH_FEN, 7, |c| {
            c.use_zobrist = true;
            c.enable_probcut = false;
        });
        let off_tree = search_nodes(CHECK_RICH_FEN, 7, |c| {
            c.use_zobrist = true;
            c.enable_probcut = false;
            c.probcut_margin = 1;
            c.probcut_reduction = 1;
            c.probcut_min_depth = 2;
        });
        assert_eq!(default_tree, off_tree, "the ProbCut values do nothing while the rule is off");
        let on_tree = search_nodes(CHECK_RICH_FEN, 7, |c| {
            c.use_zobrist = true;
            c.enable_probcut = true;
        });
        assert_ne!(on_tree, off_tree, "the rule changes the tree");
    }

    /// The same cut with the network evaluating: the ProbCut children get their accumulators.
    #[test]
    fn test_probcut_cuts_with_the_network() {
        let on = |c: &mut Config| {
            c.use_nnue = true;
            c.enable_probcut = true;
        };
        let off = |c: &mut Config| {
            c.use_nnue = true;
            c.enable_probcut = false;
        };
        let (on_score, on_nodes, stored_on) = probcut_node_below(PROBCUT_WIN_FEN, 6, 0, false, false, None, None, on);
        let (off_score, off_nodes, _) = probcut_node_below(PROBCUT_WIN_FEN, 6, 0, false, false, None, None, off);
        assert_eq!((on_score, off_score), (0, 0));
        assert!(on_nodes < off_nodes && !stored_on, "{} vs {} moves", on_nodes, off_nodes);
    }

    // Matt-Magie step 89 on master, ported in step 90: the clustered table under a real search.

    /// Best move and score of a `get_moves` search on a table with `ways` slots per key.
    fn search_on_ways(fen: &str, depth: i32, ways: usize) -> (String, i16) {
        let service = Service::new();
        let mut board = service.fen.set_fen(fen);
        let mut config = Config::for_tests();
        config.use_zobrist = true;
        let state = fresh_engine_state();
        state.zobrist_table.read().unwrap().set_ways(ways);
        let mut stats = Stats::new();
        let result = service.search.get_moves(
            &mut board, depth, true, &mut stats, &config, &service, &state,
            std::time::Instant::now(), None, None,
        );
        (result.get_best_move_algebraic(), result.get_eval())
    }

    #[test]
    fn test_the_clustered_table_finds_the_smothered_mate() {
        let (one_move, one_score) = search_on_ways(SMOTHERED_MATE_FEN, 6, 1);
        let (four_move, four_score) = search_on_ways(SMOTHERED_MATE_FEN, 6, crate::zobrist::CLUSTER_SLOTS);
        assert_eq!(four_move, one_move);
        assert_eq!(four_score, one_score, "the mate score does not depend on where the table keeps entries");
    }

    // `task.md` 8.1: table cutoffs and the principal variation (`Config::tt_cut_pv_guard`).
    // ---------------------------------------------------------------------------------------

    const PV_GUARD_FENS: [&str; 2] = [
        "r1bq1rk1/pp2bppp/2n1pn2/3p4/2PP4/2N1PN2/PP3PPP/R2QKB1R w KQ - 0 9",
        "2r2rk1/1bqnbppp/p2ppn2/1p6/3NP3/1BN1BP2/PPPQ2PP/2KR3R w - - 0 13",
    ];

    /// Iterative deepening to `max_depth` on one engine state, the table on and each iteration
    /// seeded with the last score, as `game_handler` runs it. Returns the length of the reported
    /// line at every depth and the nodes of the whole run.
    fn iterate_pv_lengths(fen: &str, max_depth: i32, guard: bool) -> (Vec<usize>, usize) {
        let service = Service::new();
        let mut board = service.fen.set_fen(fen);
        let white = board.white_to_move;
        let mut config = Config::for_tests();
        config.use_zobrist = true;
        config.tt_cut_pv_guard = guard;
        let state = fresh_engine_state();
        let mut prev = None;
        let mut lengths = Vec::new();
        let mut nodes = 0;
        for depth in 2..=max_depth {
            let mut stats = Stats::new();
            let result = service.search.get_moves(&mut board, depth, white, &mut stats, &config,
                &service, &state, std::time::Instant::now(), None, prev);
            prev = Some(result.get_eval());
            lengths.push(result.get_pv_move_row().len());
            nodes += stats.calculated_nodes;
        }
        (lengths, nodes)
    }

    #[test]
    fn test_the_tt_cut_pv_guard_reports_the_line_to_the_horizon() {
        for fen in PV_GUARD_FENS {
            let (cut, _) = iterate_pv_lengths(fen, 9, false);
            let (guarded, _) = iterate_pv_lengths(fen, 9, true);
            for (i, &len) in guarded.iter().enumerate() {
                let depth = i + 2;
                assert!(len >= depth - 1,
                        "{}: with the guard the line at depth {} has {} moves ({:?})", fen, depth, len, guarded);
            }
            assert!(cut.iter().sum::<usize>() < guarded.iter().sum::<usize>(),
                    "{}: without the guard table cutoffs shorten the line ({:?} vs {:?})", fen, cut, guarded);
        }
    }

    #[test]
    fn test_the_tt_cut_pv_guard_leaves_the_cutoffs_off_the_variation() {
        // Only the few PV nodes lose their cutoffs, so the tree grows a little and not by the
        // table's whole saving, which is a multiple of the tree.
        for fen in PV_GUARD_FENS {
            let (_, cut) = iterate_pv_lengths(fen, 9, false);
            let (_, guarded) = iterate_pv_lengths(fen, 9, true);
            assert!(guarded < cut * 3 / 2, "{}: {} nodes guarded against {} unguarded", fen, guarded, cut);
        }
    }

    #[test]
    fn test_without_the_tt_cut_pv_guard_the_tree_is_unchanged() {
        // The switch costs one flag test where an entry is deep enough: off, the tree is the
        // default tree node for node.
        for fen in PV_GUARD_FENS {
            let default_run = iterate_pv_lengths(fen, 8, Config::for_tests().tt_cut_pv_guard);
            let off = iterate_pv_lengths(fen, 8, false);
            assert_eq!(default_run, off, "{}", fen);
        }
    }

    // `task.md` 8.2: MultiPV (`Config::multi_pv`, `SearchService::get_further_lines`).
    // ---------------------------------------------------------------------------------------

    /// One root search of `fen` at `depth` with `excluded` left out, and its node count.
    fn search_excluding(fen: &str, depth: i32, excluded: &[Turn]) -> (crate::model::SearchResult, usize) {
        let service = Service::new();
        let mut board = service.fen.set_fen(fen);
        let white = board.white_to_move;
        let config = Config::for_tests();
        let mut stats = Stats::new();
        let result = service.search.get_moves_excluding(&mut board, depth, white, &mut stats, &config,
            &service, &fresh_engine_state(), std::time::Instant::now(), None, None, excluded);
        (result, stats.calculated_nodes)
    }

    #[test]
    fn test_nothing_excluded_is_the_search_of_get_moves() {
        let (result, nodes) = search_excluding(PV_GUARD_FENS[0], 6, &[]);
        let (expected, expected_nodes) = search_root(PV_GUARD_FENS[0], 6, |_| {});
        assert_eq!(nodes, expected_nodes);
        assert_eq!(result.get_best_move_row(), expected.get_best_move_row());
        assert_eq!(result.get_eval(), expected.get_eval());
    }

    #[test]
    fn test_an_excluded_root_move_is_never_chosen() {
        let (first, _) = search_excluding(PV_GUARD_FENS[0], 6, &[]);
        let best = first.variants[0].best_move.unwrap();
        let (second, _) = search_excluding(PV_GUARD_FENS[0], 6, &[best]);
        assert!(second.variants.iter().all(|v| v.best_move != Some(best)),
                "{} was excluded and still reported", best.to_algebraic());
        assert!(second.variants[0].best_move.is_some());
    }

    /// Runs one iteration with `lines` MultiPV lines: line 1 and what `get_further_lines` adds.
    fn multi_pv_iteration(fen: &str, depth: i32, lines: usize)
        -> (crate::model::SearchResult, Vec<crate::model::SearchResult>) {
        let service = Service::new();
        let mut board = service.fen.set_fen(fen);
        let white = board.white_to_move;
        let config = Config::for_tests();
        let state = fresh_engine_state();
        let mut stats = Stats::new();
        let first = service.search.get_moves(&mut board, depth, white, &mut stats, &config,
            &service, &state, std::time::Instant::now(), None, None);
        let mut reported = 0;
        let table = state.zobrist_table.read().unwrap().clone();
        let shared = crate::model::SearchShared::of(&state, &table);
        let further = service.search.get_further_lines(&mut board, depth, lines, &first, &[],
            &config, &service, &shared, &mut state.search_tables.lock().unwrap(),
            std::time::Instant::now(), None,
            &mut |_, _, complete| if complete { reported += 1 }, None, &crate::model::NodeSharing::Alone);
        assert_eq!(reported, further.len(), "every returned line was reported as it completed");
        assert_eq!(service.fen.get_fen(&board), fen, "the lines leave the board as they found it");
        (first, further.into_iter().map(|(result, _)| result).collect())
    }

    #[test]
    fn test_further_lines_are_distinct_and_complete() {
        // A further line may score a few centipawns above line 1: line 1 proved the other root
        // moves worse only on a null window, and the line's own search runs on a different table.
        // That is search instability, not an error, so the score order is not asserted here;
        // `game_handler::report_further_lines` keeps line 1 at rank 1 because it is the move played.
        for fen in PV_GUARD_FENS {
            let (first, further) = multi_pv_iteration(fen, 6, 4);
            assert_eq!(further.len(), 3, "{}", fen);
            let mut firsts = vec![first.variants[0].best_move.unwrap()];
            for line in &further {
                assert!(line.completed);
                let mv = line.variants[0].best_move.unwrap();
                assert!(!firsts.contains(&mv), "{}: {} reported twice", fen, mv.to_algebraic());
                assert_eq!(line.get_pv_move_row().first(), Some(&mv), "the line starts with its move");
                firsts.push(mv);
            }
        }
    }

    #[test]
    fn test_multi_pv_never_reports_more_lines_than_legal_moves() {
        // White has two legal moves, Ka2 and Kb1.
        let (_, further) = multi_pv_iteration("7r/8/8/8/8/2k5/8/K7 w - - 0 1", 5, 5);
        assert_eq!(further.len(), 1);
    }

    // UCI `go nodes` (`Stats::node_limit`).
    // ---------------------------------------------------------------------------------------

    #[test]
    fn test_a_node_limit_stops_the_search_where_the_clock_would() {
        let service = Service::new();
        let mut board = service.fen.set_fen(PV_GUARD_FENS[0]);
        let white = board.white_to_move;
        let config = Config::for_tests();
        let state = fresh_engine_state();
        let mut stats = Stats { node_limit: Some(5000), ..Stats::new() };
        let result = service.search.get_moves(&mut board, 30, white, &mut stats, &config, &service,
            &state, std::time::Instant::now(), None, None);
        assert!(!result.completed, "a depth-30 search cannot finish in 5000 positions");
        assert!(stats.calculated_nodes >= 5000 && stats.calculated_nodes < 5000 + 2048,
                "checked every 1024 positions, stopped after {}", stats.calculated_nodes);
    }

    #[test]
    fn test_without_a_node_limit_nothing_stops_early() {
        let mut stats = Stats::new();
        stats.calculated_nodes = usize::MAX;
        assert!(!stats.past_node_limit());
        stats.node_limit = Some(10);
        stats.calculated_nodes = 9;
        assert!(!stats.past_node_limit());
        stats.calculated_nodes = 10;
        assert!(stats.past_node_limit());
    }
}
