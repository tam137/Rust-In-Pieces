use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::sync::atomic::Ordering;


use crate::config::Config;
use crate::model::{EngineState, TimeInfo, TimeMode, SearchResult, UciGame, Stats};
use crate::service::Service;
use crate::book::Book;
use crate::zobrist;

use crate::model::RIP_COULDN_SEND_TO_LOG_BUFFER_QUEUE;


pub fn game_loop(engine_state: Arc<EngineState>, config: &Config, rx_game_command: Receiver<String>) {
    // Shared with the helper threads of a `go` (Lazy SMP, Matt-Magie step 133).
    let shared_service = Arc::new(Service::new());
    let service = &*shared_service;
    // The search tables of the helper threads, `Threads - 1` of them. Like the main thread's in
    // `EngineState` they last from one `go` to the next and are cleared by `ucinewgame`.
    let mut helper_tables: Vec<crate::model::SearchTables> = Vec::new();
    let uci_parser = &service.uci_parser;
    let stdout = &service.stdout;
    let mut game = UciGame::new(service.fen.set_init_board());
    let mut book = Book::new();
    let logger = engine_state.log_sender.clone();
    let mut active_config = config.clone();

    while let Ok(command) = rx_game_command.recv() {
        if command.trim() == "ucinewgame" {
            game = UciGame::new(service.fen.set_init_board());
            engine_state.stop_flag.store(false, Ordering::SeqCst);
            engine_state.pv_nodes.lock().unwrap().clear();
            engine_state.pv_nodes_len.store(0, Ordering::SeqCst);
            service.pawn_table.clear();
            engine_state.zobrist_table.read().unwrap().clear();
            // Killers, history and counter moves persist across the iterative deepening loop
            // and across the moves of a game (`task.md` 23.1); a new game is where they go.
            engine_state.search_tables.lock().unwrap().reset();
            helper_tables.iter_mut().for_each(crate::model::SearchTables::reset);
            logger.send("Start new Game".to_string()).expect(RIP_COULDN_SEND_TO_LOG_BUFFER_QUEUE);
            continue;
        }

                else if command.starts_with("setoption") {
                    let parts: Vec<&str> = command.split_whitespace().collect();
                    if let Some(name_idx) = parts.iter().position(|&r| r.to_lowercase() == "name") {
                        if let Some(val_idx) = parts.iter().position(|&r| r.to_lowercase() == "value") {
                            let param_name = parts[name_idx+1..val_idx].join(" ");
                            let val_str = parts[val_idx+1..].join(" ");
                            let effect = active_config.apply_uci_option(&param_name, &val_str);
                            if effect == crate::config::UciOptionEffect::Unknown {
                                logger.send(format!("Unknown option ignored: {} = {}\n", param_name, val_str)).ok();
                            } else {
                                logger.send(format!("Received option: {} = {}\n", param_name, val_str)).ok();
                            }
                            // The three options that invalidate a loaded book. `Config` does not
                            // own the book, so it reports the effect and the reaction lives here.
                            match effect {
                                crate::config::UciOptionEffect::BookFileChanged => {
                                    book.clear_polyglot_cache();
                                    // Load eagerly: a book that was named and cannot be read has to
                                    // fail here, at the handshake, and not silently turn into a
                                    // searched move in the middle of a game.
                                    book.preload_or_exit(&active_config, Some(&logger));
                                }
                                crate::config::UciOptionEffect::BookEnabledChanged => {
                                    // The book may have been named before it was switched on.
                                    book.preload_or_exit(&active_config, Some(&logger));
                                }
                                crate::config::UciOptionEffect::SyzygyPathChanged => {
                                    // Matt-Magie step 121: the tables are global to the process.
                                    match crate::syzygy::init(&active_config.syzygy_path) {
                                        Ok(0) if active_config.syzygy_path.is_empty() => {
                                            stdout.write("info string Syzygy tables off");
                                        }
                                        Ok(pieces) => stdout.write(&format!(
                                            "info string Syzygy tables up to {} pieces from {}",
                                            pieces, active_config.syzygy_path)),
                                        Err(e) => stdout.write(&format!("info string {}", e)),
                                    }
                                }
                                crate::config::UciOptionEffect::BookCacheChanged => {
                                    if !active_config.cache_book_in_ram {
                                        book.clear_polyglot_cache();
                                    }
                                }
                                crate::config::UciOptionEffect::Stored
                                | crate::config::UciOptionEffect::Unknown => {}
                            }
                        }
                    }
                }

                else if command.starts_with("board") {
                    let fen = command[6..].to_string();
                    game = UciGame::new(service.fen.set_fen(&fen));
                }

                else if let Some(moves_str) = command.strip_prefix("moves") {
                    if command.len() <= 5 {
                        continue;
                    }
                    replay_moves(&mut game, moves_str);
                }

                else if command == "infinite" {
                    crate::search_diag::new_search_generation();
                    // One table for the whole `go` and all of its threads, whatever `setoption
                    // Hash` does meanwhile.
                    let go_table = engine_state.zobrist_table.read().unwrap().clone();
                    go_table.new_search();
                    go_table.set_ways(active_config.tt_cluster_size);
                    // Matt-Magie step 92: halve the history once for this `go`, not once per iteration.
                    if active_config.history_age_per_go {
                        engine_state.search_tables.lock().unwrap().age();
                    }
                    let shared = crate::model::SearchShared::of(&engine_state, &go_table);
                    helper_tables.resize_with(active_config.threads.saturating_sub(1), crate::model::SearchTables::new);
                    let helpers = crate::smp::Helpers::start(std::mem::take(&mut helper_tables), &game.board,
                        &active_config, &shared_service, &engine_state, &go_table);
                    let mut best_result: Option<SearchResult> = None;
                    // Score of the last completed iteration, used to seed the aspiration window.
                    let mut prev_score: Option<i16> = None;
                    // Nodes and time are reported since `go`, over all threads, as in a timed
                    // search; this path used to report each iteration on its own.
                    let go_start_time = std::time::Instant::now();
                    let mut go_nodes: usize = 0;
                    for depth in 2..100 {
                        if engine_state.stop_flag.load(Ordering::SeqCst) {
                            break;
                        }

                        logger.send(format!("Start Level {}", depth)).expect(RIP_COULDN_SEND_TO_LOG_BUFFER_QUEUE);

                        let is_white = game.board.white_to_move;
                        let mut stats = Stats::default();
                        let search_result = service.search.search(&mut game.board, depth, is_white, &mut stats,
                            &active_config, service, &shared, &mut engine_state.search_tables.lock().unwrap(),
                            std::time::Instant::now(), None, prev_score, &[]);
                        go_nodes += stats.calculated_nodes;

                        if search_result.completed {
                            prev_score = Some(search_result.get_eval());
                            best_result = Some(search_result.clone());
                            service.stdout.write(&service.uci_parser.get_info_str(
                                &search_result, &since_go(&stats, go_nodes + helpers.nodes(), go_start_time)));

                            let mut stats_calc = stats.clone();
                            stats_calc.calculate();
                            let cp = if is_white { search_result.get_eval() } else { -search_result.get_eval() };
                            let score_str = service.uci_parser.format_score(cp);
                            let nps = if stats_calc.calc_time_ms > 0 {
                                (stats_calc.calculated_nodes as u64 * 1000) / (stats_calc.calc_time_ms as u64)
                            } else {
                                stats_calc.calculated_nodes as u64 * 1000
                            };
                            logger.send(format!(
                                "Depth {:2} completed | score {:>8} | time {:>4}ms | nodes {:>8} | nps {:>8} | pv {}",
                                search_result.calculated_depth,
                                score_str,
                                stats_calc.calc_time_ms,
                                stats_calc.calculated_nodes,
                                nps,
                                search_result.get_best_move_row()
                            )).ok();
                        }

                        if engine_state.stop_flag.load(Ordering::SeqCst) { break; }
                    }
                    helper_tables = helpers.finish(&logger);
                    if let Some(res) = best_result {
                        stdout.write(&format!("bestmove {}", res.get_best_move_algebraic()));
                        game.do_move(&res.get_best_move_algebraic());
                    } else {
                        // A `stop` that arrives before the first iteration is done used to be
                        // left without an answer, and a GUI waits for one after every `go`.
                        match first_ordered_move(service, &game.board, &active_config, &engine_state) {
                            Some(mv_str) => {
                                stdout.write(&format!("bestmove {}", mv_str));
                                game.do_move(&mv_str);
                            }
                            None => stdout.write("bestmove 0000"),
                        }
                    }
                }

                else if command.starts_with("go") {
                    logger.send("Incoming go command".to_string()).ok();

                    let white = game.white_to_move();        
                    let game_fen = service.fen.get_fen(&game.board);
                    let book_ply = game.made_moves_str.split_whitespace().count();
                    let book_move = book.get_book_move(&game.board, &game_fen, book_ply, &active_config, Some(&logger));
                    let book_move = if book_move.is_empty()
                        || is_playable_book_move(service, &game.board, &book_move, &active_config, &engine_state) {
                        book_move
                    } else {
                        logger.send(format!("book move {} rejected: illegal here or a threefold", book_move)).ok();
                        String::new()
                    };
                    let time_info = uci_parser.parse_go(command.as_str());

                    if book_move.is_empty() {

                        let mut stats = Stats::default();
                        let history_table = [[[0i32; 64]; 64]; 2];
                        let current_zobrist_table_1 = engine_state.zobrist_table.read().unwrap().clone();
                        let context = crate::model::SearchContext {
                            zobrist_table: &current_zobrist_table_1,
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
                        let mut valid_moves = crate::model::MoveList::new();
                        service.move_gen.generate_valid_moves_list(&mut game.board, &mut stats, &active_config, &context, true, &mut valid_moves);

                        if valid_moves.len == 0 {
                            logger.send("No valid moves found at root! Game over.".to_string()).ok();
                            wait_while_pondering(&engine_state);
                            stdout.write("bestmove 0000");
                            continue;
                        }

                        if valid_moves.len == 1 {
                            let mv_str = valid_moves.moves[0].to_algebraic();
                            wait_while_pondering(&engine_state);
                            stdout.write(&format!("bestmove {}", mv_str));
                            game.do_move(&mv_str);
                            logger.send(format!("Only one legal move found. Playing bestmove: {}", mv_str)).ok();
                            continue;
                        }

                        // Matt-Magie step 121: a position the Syzygy tables cover is played from them,
                        // by distance to zeroing - it keeps the result and respects the fifty-move
                        // rule, which a search cannot see.
                        if let Some(mv_str) = tablebase_root_move(&game.board, &valid_moves) {
                            wait_while_pondering(&engine_state);
                            stdout.write(&mv_str.0);
                            stdout.write(&format!("bestmove {}", mv_str.1));
                            game.do_move(&mv_str.1);
                            logger.send(format!("Tablebase move: {}", mv_str.1)).ok();
                            continue;
                        }

                        let my_thinking_time = if time_info.time_mode == TimeMode::None || time_info.time_mode == TimeMode::Depth {
                            i32::MAX as u64
                        } else {
                            calculate_thinking_time(&time_info, white, game.board.move_count, &active_config)
                        };

                        logger.send(format!("My thinking time is: {}", my_thinking_time)).ok();

                        engine_state.pv_nodes.lock().unwrap().clear();
                        engine_state.pv_nodes_len.store(0, Ordering::SeqCst);

                        let go_start_time = std::time::Instant::now();
                        crate::search_diag::new_search_generation();
                        // One table for the whole `go` and all of its threads, whatever `setoption
                        // Hash` does meanwhile.
                        let go_table = engine_state.zobrist_table.read().unwrap().clone();
                        go_table.new_search();
                        go_table.set_ways(active_config.tt_cluster_size);
                        // Matt-Magie step 92: halve the history once for this `go`, not once per iteration.
                        if active_config.history_age_per_go {
                            engine_state.search_tables.lock().unwrap().age();
                        }
                        let shared = crate::model::SearchShared::of(&engine_state, &go_table);
                        // Lazy SMP (Matt-Magie step 133): the helpers start here, once the book,
                        // a forced move and the tablebases have had their say, and search until
                        // this thread, which alone decides when and what to play, is done.
                        helper_tables.resize_with(active_config.threads.saturating_sub(1), crate::model::SearchTables::new);
                        let helpers = crate::smp::Helpers::start(std::mem::take(&mut helper_tables), &game.board,
                            &active_config, &shared_service, &engine_state, &go_table);
                        let mut best_result: Option<SearchResult> = None;
                        let max_depth = active_config.max_depth;
                        // Score of the last completed iteration, used to seed the aspiration window.
                        let mut prev_score: Option<i16> = None;
                        // `MultiPV` (`task.md` 8.2): the score of every line at the last completed
                        // depth, by rank, to seed each line's aspiration window at the next.
                        let lines = active_config.multi_pv.min(valid_moves.len);
                        // The lines of the last depth that reported, by rank: they fill the ranks a
                        // depth the clock cuts short leaves empty. And the nodes since `go`, so that a
                        // line's `nodes`, `time` and `nps` never fall from one line to the next.
                        let mut ranked_lines: Vec<SearchResult> = Vec::new();
                        // The main thread's own nodes since `go`; the helpers count theirs in
                        // `helpers.nodes()`, and both together are what is reported and limited.
                        let mut go_nodes: usize = 0;


                        for depth in 2..=max_depth {
                            if engine_state.stop_flag.load(Ordering::SeqCst) {
                                break;
                            }

                            logger.send(format!("Start search on level {}", depth)).expect(RIP_COULDN_SEND_TO_LOG_BUFFER_QUEUE);

                            let mut stats = Stats {
                                node_limit: node_budget(time_info.nodes, go_nodes),
                                node_sharing: helpers.node_sharing(),
                                ..Stats::default()
                            };
                            let is_white = game.board.white_to_move;

                            let search_result = service.search.search(
                                &mut game.board,
                                depth,
                                is_white,
                                &mut stats,
                                &active_config,
                                service,
                                &shared,
                                &mut engine_state.search_tables.lock().unwrap(),
                                go_start_time,
                                Some(my_thinking_time as i32),
                                prev_score,
                                &[],
                            );
                            go_nodes += stats.calculated_nodes;

                            if search_result.completed {
                                // With `MultiPV` every line of this depth is searched, each as soon as
                                // it completes reported with the whole ranking (`task.md` 8.2). The
                                // best-scoring line of the depth is the one played and the one the
                                // next depth starts from; with one line it is the search itself.
                                let top = if lines > 1 {
                                    let previous = std::mem::take(&mut ranked_lines);
                                    let mut this_depth = vec![search_result.clone()];
                                    report_lines(service, &rank_lines(&this_depth, &previous, lines),
                                        &since_go(&stats, go_nodes + helpers.nodes(), go_start_time));
                                    let seeds: Vec<Option<i16>> = previous.iter().map(|line| Some(line.get_eval())).collect();
                                    let budget = node_budget(time_info.nodes, go_nodes);
                                    service.search.get_further_lines(
                                        &mut game.board, depth, lines, &search_result, &seeds,
                                        &active_config, service, &shared,
                                        &mut engine_state.search_tables.lock().unwrap(), go_start_time,
                                        Some(my_thinking_time as i32), &mut |line, line_stats, complete| {
                                            go_nodes += line_stats.calculated_nodes;
                                            if complete {
                                                this_depth.push(line.clone());
                                                report_lines(service, &rank_lines(&this_depth, &previous, lines),
                                                    &since_go(line_stats, go_nodes + helpers.nodes(), go_start_time));
                                            }
                                        }, budget, &helpers.node_sharing());
                                    ranked_lines = rank_lines(&this_depth, &previous, lines);
                                    let mut top = ranked_lines[0].clone();
                                    top.stats = search_result.stats.clone();
                                    top
                                } else {
                                    service.stdout.write(&service.uci_parser.get_info_str(
                                        &search_result, &since_go(&stats, go_nodes + helpers.nodes(), go_start_time)));
                                    search_result.clone()
                                };
                                prev_score = Some(top.get_eval());
                                best_result = Some(top.clone());

                                let mut stats_calc = stats.clone();
                                stats_calc.calculate();
                                let cp = if is_white { top.get_eval() } else { -top.get_eval() };
                                let score_str = service.uci_parser.format_score(cp);
                                let nps = if stats_calc.calc_time_ms > 0 {
                                    (stats_calc.calculated_nodes as u64 * 1000) / (stats_calc.calc_time_ms as u64)
                                } else {
                                    stats_calc.calculated_nodes as u64 * 1000
                                };
                                logger.send(format!(
                                    "Depth {:2} completed | score {:>8} | time {:>4}ms | nodes {:>8} | nps {:>8} | pv {}",
                                    top.calculated_depth,
                                    score_str,
                                    stats_calc.calc_time_ms,
                                    stats_calc.calculated_nodes,
                                    nps,
                                    top.get_best_move_row()
                                )).ok();

                                let mut pv_guard = engine_state.pv_nodes.lock().unwrap();
                                pv_guard.clear();
                                let mut old_board = game.board.clone();
                                for turn in legal_prefix(service, &game.board, &top.get_pv_move_row(), &active_config, &engine_state) {
                                    let hash = zobrist::gen_hash(&old_board);
                                    pv_guard.insert(hash, turn);
                                    old_board.do_move(&turn);
                                }
                                engine_state.pv_nodes_len.store(top.calculated_depth, Ordering::SeqCst);
                            } else if let Some(previous_best) = best_result.as_ref()
                                .and_then(|previous| previous.variants.first())
                                .and_then(|variant| variant.best_move)
                            {
                                if proven_better_while_interrupted(&previous_best, &search_result) {
                                    logger.send(format!(
                                        "interrupted depth {} already proved {} over {}",
                                        depth,
                                        search_result.get_best_move_algebraic(),
                                        previous_best.to_algebraic()
                                    )).ok();
                                    // The move played is reported before `bestmove`, so the last
                                    // `info` always names it (`task.md` 8.2).
                                    report_lines(service, &interrupted_ranking(&search_result, &ranked_lines, lines),
                                        &since_go(&stats, go_nodes + helpers.nodes(), go_start_time));
                                    best_result = Some(search_result.clone());
                                }
                            }

                            if time_info.time_mode == TimeMode::Depth && depth >= time_info.depth {
                                break;
                            }

                            if let Some(ref res) = best_result {
                                if mate_within_horizon(res.get_eval(), res.calculated_depth) {
                                    logger.send("found mate. stopping search".to_string()).ok();
                                    break;
                                }
                            }
                        }

                        // Before anything is answered, and before the wait for `ponderhit`: no
                        // helper outlives the search it belongs to.
                        helper_tables = helpers.finish(&logger);

                        if let Some(res) = best_result {
                            let reply = ponder_move(service, &game.board, &res, &active_config, &engine_state);
                            wait_while_pondering(&engine_state);
                            stdout.write(&bestmove_line(&res.get_best_move_algebraic(), reply.as_deref()));
                            game.do_move(&res.get_best_move_algebraic());
                            logger.send(format!(
                                "final move: bestmove {} (total time: {}ms)",
                                res.get_best_move_algebraic(),
                                go_start_time.elapsed().as_millis()
                            )).ok();

                        } else {
                            let mut stats = Stats::default();
                            let history_table = [[[0i32; 64]; 64]; 2];
                            let current_zobrist_table_2 = engine_state.zobrist_table.read().unwrap().clone();
                            let context = crate::model::SearchContext {
                                zobrist_table: &current_zobrist_table_2,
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
                            let mut valid_moves = crate::model::MoveList::new();
                            service.move_gen.generate_valid_moves_list(&mut game.board, &mut stats, &active_config, &context, true, &mut valid_moves);
                            wait_while_pondering(&engine_state);
                            if let Some(first_move) = valid_moves.as_slice().first() {
                                let mv_str = first_move.to_algebraic();
                                stdout.write(&format!("bestmove {}", mv_str));
                                game.do_move(&mv_str);
                            } else {
                                stdout.write("bestmove 0000");
                            }
                        }
                    } else {
                        logger.send(format!("found Book move: {} for position {}", book_move, game_fen))
                            .expect(RIP_COULDN_SEND_TO_LOG_BUFFER_QUEUE);
                        game.do_move(&book_move);
                        wait_while_pondering(&engine_state);
                        stdout.write(&format!("bestmove {}", book_move));
                    }
                }
    }
}


/// Whether an iteration the clock interrupted has already proven a root move better than the one
/// the last completed iteration chose, so that it is played instead.
///
/// Only completed iterations used to count, and the last one, nearly always cut by the clock, was
/// thrown away whole: 37.8% of all search time at 1s + 150ms. `get_moves` stops its root loop only
/// between moves, so every variant of an interrupted pass is a move searched to the new depth, and
/// a variant is recorded only when it beats every move before it. The previous best is ordered
/// first; when it is among the variants it was searched in this pass, and another move on top beat
/// it. That proves something only inside the pass's window: below `alpha` for White, or above
/// `beta` for Black, every score is a fail-low bound, and two bounds compared say nothing.
fn proven_better_while_interrupted(previous_best: &crate::model::Turn, result: &SearchResult) -> bool {
    let top = match result.variants.first() {
        Some(top) => top,
        None => return false,
    };
    if top.best_move.as_ref() == Some(previous_best) {
        return false;
    }
    if !result.variants.iter().any(|variant| variant.best_move.as_ref() == Some(previous_best)) {
        return false;
    }
    if result.is_white_move {
        top.eval > result.window_alpha
    } else {
        top.eval < result.window_beta
    }
}

/// The tablebase move of the root, if the Syzygy tables cover it: the `info` line to report and the
/// move in coordinate notation. The fifty-move counter is the number of plies since the last
/// capture or pawn move the game history holds (0 for a position set up from a FEN).
fn tablebase_root_move(board: &crate::model::Board, legal: &crate::model::MoveList) -> Option<(String, String)> {
    if !crate::syzygy::covers(board) {
        return None;
    }
    let rule50 = board.history_len.saturating_sub(board.irreversible_floor + 1) as u32;
    let root = crate::syzygy::probe_root(board, rule50)?;
    let square = |sq: u8| format!("{}{}", (b'a' + sq % 8) as char, (b'1' + sq / 8) as char);
    let promotion = match root.promotion { 1 => "q", 2 => "r", 3 => "b", 4 => "n", _ => "" };
    let wanted = format!("{}{}{}", square(root.from), square(root.to), promotion);
    let mv = legal.moves[..legal.len].iter().map(|t| t.to_algebraic()).find(|m| *m == wanted)?;
    let score = match root.wdl.signum() {
        1 => crate::syzygy::TB_WIN_SCORE - 1,
        -1 => -(crate::syzygy::TB_WIN_SCORE - 1),
        _ => 0,
    };
    Some((format!("info depth 1 score cp {} nodes 0 tbhits 1 pv {}", score, mv), mv))
}

/// The `MultiPV` ranking (`task.md` 8.2): the lines of the depth being searched, `current`, best
/// first for the side to move, each with its `multipv` set. Line 1 of the depth is listed first in
/// `current`, so it keeps its rank on a tie. The ranks the depth has not searched yet, or that the
/// clock cut, are filled from `previous`, the ranking of the last depth that reported, in its order
/// and with its own depth, skipping every move already shown: no move ever appears twice, at any
/// moment of the search.
fn rank_lines(current: &[SearchResult], previous: &[SearchResult], lines: usize) -> Vec<SearchResult> {
    let mut ranked: Vec<SearchResult> = current.to_vec();
    if let Some(white) = current.first().map(|line| line.is_white_move) {
        ranked.sort_by_key(|line| if white { -(line.get_eval() as i32) } else { line.get_eval() as i32 });
    }
    for line in previous {
        if ranked.len() >= lines {
            break;
        }
        let first_move = line.variants.first().and_then(|v| v.best_move);
        let shown = ranked.iter().any(|r| r.variants.first().and_then(|v| v.best_move) == first_move);
        if first_move.is_some() && !shown {
            ranked.push(line.clone());
        }
    }
    ranked.truncate(lines);
    for (rank, line) in ranked.iter_mut().enumerate() {
        line.multipv = (rank + 1) as u8;
    }
    ranked
}

/// What is written when an interrupted iteration proved a move better than the last completed
/// one and that move is played (`proven_better_while_interrupted`): the move at rank 1 with its
/// interrupted depth and its score marked `lowerbound`, since the depth did not finish, followed
/// under `MultiPV` by the last ranking without that move. With one line `multipv` stays unset.
fn interrupted_ranking(interrupted: &SearchResult, ranked: &[SearchResult], lines: usize) -> Vec<SearchResult> {
    let mut proven = interrupted.clone();
    proven.lower_bound = true;
    if lines <= 1 {
        proven.multipv = 0;
        return vec![proven];
    }
    rank_lines(&[proven], ranked, lines)
}

/// Writes a `MultiPV` ranking, one `info ... multipv <n>` per line, all with the same `stats`.
fn report_lines(service: &Service, ranked: &[SearchResult], stats: &Stats) {
    for line in ranked {
        service.stdout.write(&service.uci_parser.get_info_str(line, stats));
    }
}

/// What UCI `go nodes <limit>` leaves after `used` visited positions, `None` without a limit.
fn node_budget(limit: usize, used: usize) -> Option<usize> {
    (limit > 0).then(|| limit.saturating_sub(used))
}

/// `stats` with the nodes and the time since `go`, as UCI defines both, for an `info` line: a
/// search's own statistics count only that search's nodes, and their time is when its best move
/// last changed, so `nodes`, `time` and `nps` read per iteration and fell from one line to the next.
fn since_go(stats: &Stats, go_nodes: usize, go_start_time: std::time::Instant) -> Stats {
    let mut since = stats.clone();
    since.calculated_nodes = go_nodes;
    since.calc_time_ms = go_start_time.elapsed().as_millis() as usize;
    since
}

/// Whether a mate score has been proven inside the completed depth, which is when iterative
/// deepening may stop for it.
///
/// Any mate score used to stop the search. Once a mate had been seen, the table carried mate
/// scores for the whole mating net, so on the following moves a depth-2 or depth-3 iteration
/// already read a mate through a table cutoff and ended the search there - and the move a
/// 2-ply search prefers among moves that all read "mate" is rarely the one that makes progress.
/// The stored distance does not shrink, nothing forced progress, and won endings went round in
/// circles into a threefold. A mate in `n` plies is proven once `n` plies have been searched.
fn mate_within_horizon(eval: i16, completed_depth: i32) -> bool {
    let score = eval.saturating_abs();
    score > crate::model::MATE_SCORE_THRESHOLD
        && (crate::model::MATE_SCORE - score) as i32 <= completed_depth
}

/// Plays the moves of a `position ... moves` list onto the game.
///
/// A threefold inside the list leaves `Draw` on the board, after which the root generates no move
/// and the engine answered `bestmove 0000`. The game goes on until someone claims the draw, so the
/// root is searched like any other position.
fn replay_moves(game: &mut UciGame, moves_str: &str) {
    for mv in moves_str.split_whitespace() {
        game.do_move(mv);
    }
    game.board.game_status = crate::model::GameStatus::Normal;
}

/// Whether `book_move` may be played on `board`: it has to be one of the legal moves, and it may
/// not complete a threefold. The book knows neither - a key collision or a corrupt user book can
/// name any move, and the embedded book repeats the Najdorf Poisoned Pawn line into a draw.
fn is_playable_book_move(service: &Service, board: &crate::model::Board, book_move: &str, config: &Config, engine_state: &EngineState) -> bool {
    if !crate::notation_util::NotationUtil::is_long_algebraic(book_move) {
        return false;
    }
    match find_legal_move(service, board, book_move, config, engine_state) {
        Some(turn) => {
            let mut probe = board.clone();
            probe.do_move(&turn);
            probe.game_status != crate::model::GameStatus::Draw
        }
        None => false,
    }
}

/// The move the move ordering puts first on `board`, for a search that was stopped before it had
/// a result; `None` when there is no legal move.
fn first_ordered_move(service: &Service, board: &crate::model::Board, config: &Config, engine_state: &EngineState) -> Option<String> {
    let mut stats = Stats::default();
    let history_table = [[[0i32; 64]; 64]; 2];
    let zobrist_table = engine_state.zobrist_table.read().unwrap().clone();
    let context = crate::model::SearchContext {
        zobrist_table: &zobrist_table,
        stop_flag: &engine_state.stop_flag,
        pondering: &crate::model::NEVER_PONDERING,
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
    let mut probe = board.clone();
    let mut legal = crate::model::MoveList::new();
    service.move_gen.generate_valid_moves_list(&mut probe, &mut stats, config, &context, true, &mut legal);
    legal.as_slice().first().map(|turn| turn.to_algebraic())
}

/// The legal move of `board` that is written `notation`, if there is one.
pub(crate) fn find_legal_move(service: &Service, board: &crate::model::Board, notation: &str, config: &Config, engine_state: &EngineState) -> Option<crate::model::Turn> {
    let mut stats = Stats::default();
    let history_table = [[[0i32; 64]; 64]; 2];
    let zobrist_table = engine_state.zobrist_table.read().unwrap().clone();
    let context = crate::model::SearchContext {
        zobrist_table: &zobrist_table,
        stop_flag: &engine_state.stop_flag,
        pondering: &crate::model::NEVER_PONDERING,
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
    let mut probe = board.clone();
    let mut legal = crate::model::MoveList::new();
    service.move_gen.generate_valid_moves_list(&mut probe, &mut stats, config, &context, false, &mut legal);
    legal.as_slice().iter().find(|turn| turn.to_algebraic() == notation).copied()
}

/// The moves of `line` up to the first one that is not legal where it is played, from `board` on.
///
/// A principal variation can end in a move nobody generated: where the search stops on a
/// transposition table entry it takes the entry's move unseen (`SearchService::minimax`), and an
/// entry found under a colliding key names a move of another position. The variation is replayed
/// to tell the next iteration which positions lie on it, and replaying such a move would run a
/// board that never was. With several search threads writing the table this is no longer a
/// matter of one key in 2^64 alone, so the replay stops there (Lazy SMP, Matt-Magie step 133).
pub(crate) fn legal_prefix(service: &Service, board: &crate::model::Board, line: &[crate::model::Turn], config: &Config, engine_state: &EngineState) -> Vec<crate::model::Turn> {
    let mut position = board.clone();
    let mut legal = Vec::with_capacity(line.len());
    for turn in line {
        if find_legal_move(service, &position, &turn.to_algebraic(), config, engine_state).is_none() {
            break;
        }
        position.do_move(turn);
        legal.push(*turn);
    }
    legal
}

/// The reply the engine expects to `result`'s move, for `bestmove <move> ponder <reply>`, when the
/// option `Ponder` is on (Matt-Magie step 72, D2a): the second move of the principal variation,
/// provided the variation starts with the move played and the reply is legal after it. A GUI
/// that ponders searches the position after that reply on the opponent's time.
fn ponder_move(service: &Service, board: &crate::model::Board, result: &SearchResult, config: &Config, engine_state: &EngineState) -> Option<String> {
    if !config.ponder {
        return None;
    }
    let best = result.variants.first()?.best_move?;
    let pv = result.get_pv_move_row();
    let (first, reply) = (pv.first()?, pv.get(1)?);
    if *first != best {
        return None;
    }
    let mut after = board.clone();
    after.do_move(&best);
    let reply = reply.to_algebraic();
    find_legal_move(service, &after, &reply, config, engine_state).map(|_| reply)
}

fn bestmove_line(best: &str, ponder: Option<&str>) -> String {
    match ponder {
        Some(reply) => format!("bestmove {} ponder {}", best, reply),
        None => format!("bestmove {}", best),
    }
}

/// Holds the answer back while the engine ponders. A ponder search must not write `bestmove`
/// before `ponderhit` or `stop`, even when it has nothing left to search: a GUI would read the
/// move as the answer to a move that has not been played. Returns at once when not pondering.
fn wait_while_pondering(engine_state: &EngineState) {
    while engine_state.pondering.load(Ordering::SeqCst) && !engine_state.stop_flag.load(Ordering::SeqCst) {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

fn calculate_thinking_time(time_info: &TimeInfo, white: bool, move_count: i32, config: &Config) -> u64 {
    let mut my_time = if white { time_info.wtime } else { time_info.btime };
    my_time = my_time.saturating_sub(config.move_overhead as i32);

    let thinking_time = match time_info.time_mode {
        TimeMode::None => 2000,
        
        TimeMode::Movetime => {
            (my_time - 50).max(10)
        }
        
        TimeMode::MoveToGo => {
            let my_thinking_time = (my_time / (time_info.moves_to_go + 1)) + (if white { time_info.winc } else { time_info.binc });
            
            if my_thinking_time > my_time { // when increment is bigger then current time left
                (my_time - 1000).max(10)
            } else {
                my_thinking_time.max(10)
            }
        }
        
        TimeMode::HourGlas => {
            let my_thinking_time = if move_count < 40 {
                (my_time as f64 * (0.02 + (move_count as f64 / 1000.0))) as i32
            } else {
                my_time / 20
            } + if white { time_info.winc } else { time_info.binc };

            if my_thinking_time > my_time { // when increment is bigger then current time left
                (my_time - 1000).max(10)
            } else {
                my_thinking_time.max(10)
            }
            
        }
        
        TimeMode::Depth => {
            0
        }
    };

    let thinking_time = thinking_time.max(10);
    if (thinking_time as u64) < config.min_thinking_time { config.min_thinking_time } else { thinking_time as u64}
}


#[cfg(test)]
mod tests {
    use crate::model::{TimeInfo, TimeMode};
    use super::calculate_thinking_time;
    use crate::config::Config;

    /// 1. Nf3 Nf6 2. Ng1 Ng8 twice and 5. Nf3: the position after 1. Nf3 for the third time.
    const THREEFOLD_AFTER_NF3: &str = "g1f3 g8f6 f3g1 f6g8 g1f3 g8f6 f3g1 f6g8 g1f3";

    fn engine_state() -> std::sync::Arc<crate::model::EngineState> {
        let (tx_log, _rx_log) = std::sync::mpsc::channel();
        std::sync::Arc::new(crate::model::EngineState {
            stop_flag: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            pondering: std::sync::atomic::AtomicBool::new(false),
            debug_flag: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            zobrist_table: std::sync::RwLock::new(std::sync::Arc::new(crate::zobrist::ZobristTable::with_capacity(1024))),
            pv_nodes: std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            pv_nodes_len: std::sync::Arc::new(std::sync::atomic::AtomicI32::new(0)),
            logger: std::sync::Arc::new(std::sync::RwLock::new(std::sync::Arc::new(|_| {}))),
            log_sender: tx_log,
            search_tables: std::sync::Mutex::new(crate::model::SearchTables::new()),
        })
    }

    fn pass(white: bool, window: (i16, i16), variants: &[((u8, u8), i16)]) -> crate::model::SearchResult {
        let mut result = crate::model::SearchResult::default();
        result.is_white_move = white;
        result.window_alpha = window.0;
        result.window_beta = window.1;
        for &((from, to), eval) in variants {
            result.add_variant(crate::model::Variant {
                eval,
                best_move: Some(crate::model::Turn::new(from, to, 0, 0, false, 0)),
                move_row: std::collections::VecDeque::new(),
            });
        }
        result
    }

    /// A `MultiPV` line for `rank_lines`: its depth, first move and score.
    fn line(depth: i32, mv: (u8, u8), eval: i16) -> crate::model::SearchResult {
        let mut result = pass(true, (i16::MIN, i16::MAX), &[(mv, eval)]);
        result.calculated_depth = depth;
        result
    }

    fn first_moves(lines: &[crate::model::SearchResult]) -> Vec<(i32, u8, Option<(u8, u8)>)> {
        lines.iter().map(|l| (l.calculated_depth, l.multipv,
            l.variants[0].best_move.map(|t| (t.from, t.to)))).collect()
    }

    #[test]
    fn test_rank_lines_sorts_every_line_of_the_depth_line_one_included() {
        // Line 1 is the depth's normal search; a further line that scores higher takes rank 1.
        let (a, b, c) = ((12, 28), (6, 21), (11, 27));
        let ranked = super::rank_lines(&[line(8, a, 30), line(8, b, 10), line(8, c, 20)], &[], 3);
        assert_eq!(first_moves(&ranked), vec![(8, 1, Some(a)), (8, 2, Some(c)), (8, 3, Some(b))]);
        let ranked = super::rank_lines(&[line(8, a, 49), line(8, b, 50)], &[], 2);
        assert_eq!(first_moves(&ranked), vec![(8, 1, Some(b)), (8, 2, Some(a))]);
        // On a tie line 1 keeps its rank.
        let ranked = super::rank_lines(&[line(8, a, 50), line(8, b, 50)], &[], 2);
        assert_eq!(first_moves(&ranked), vec![(8, 1, Some(a)), (8, 2, Some(b))]);
    }

    #[test]
    fn test_rank_lines_sorts_for_black_by_the_lower_score() {
        let (a, b) = ((52, 36), (57, 42));
        let mut first = line(8, a, -20);
        first.is_white_move = false;
        let mut second = line(8, b, -35);
        second.is_white_move = false;
        let ranked = super::rank_lines(&[first, second], &[], 2);
        assert_eq!(first_moves(&ranked), vec![(8, 1, Some(b)), (8, 2, Some(a))]);
    }

    #[test]
    fn test_rank_lines_fills_a_cut_depth_from_the_last_one_without_repeating_a_move() {
        // Depth 9 was cut after rank 2: b moved up from rank 3 at depth 8 to rank 2 at depth 9.
        // Rank 3 is filled with c from depth 8, not with b, which depth 9 already shows.
        let (a, b, c) = ((12, 28), (6, 21), (11, 27));
        let depth8 = super::rank_lines(&[line(8, a, 30), line(8, c, 20), line(8, b, 10)], &[], 3);
        let depth9 = super::rank_lines(&[line(9, a, 31), line(9, b, 25)], &depth8, 3);
        assert_eq!(first_moves(&depth9), vec![(9, 1, Some(a)), (9, 2, Some(b)), (8, 3, Some(c))]);
    }

    #[test]
    fn test_the_ranking_reported_with_line_one_never_repeats_a_move() {
        // While a depth runs only its line 1 is known. The new best move b was rank 2 at the last
        // depth: the ranking written at that moment shows b once, then a and c from the last depth.
        let (a, b, c) = ((12, 28), (6, 21), (11, 27));
        let depth8 = super::rank_lines(&[line(8, a, 30), line(8, b, 20), line(8, c, 10)], &[], 3);
        let interim = super::rank_lines(&[line(9, b, 33)], &depth8, 3);
        assert_eq!(first_moves(&interim), vec![(9, 1, Some(b)), (8, 2, Some(a)), (8, 3, Some(c))]);
    }

    #[test]
    fn test_a_move_proven_while_interrupted_is_reported_at_rank_one_as_a_lower_bound() {
        let (a, b, c) = ((12, 28), (11, 27), (6, 21));
        // One line: just the move played, without `multipv`.
        let single = super::interrupted_ranking(&line(16, b, 54), &[], 1);
        assert_eq!(first_moves(&single), vec![(16, 0, Some(b))]);
        assert!(single[0].lower_bound);
        // MultiPV: the proven move on top, the last ranking below it without that move.
        let depth15 = super::rank_lines(&[line(15, a, 53), line(15, b, 40), line(15, c, 30)], &[], 3);
        let ranked = super::interrupted_ranking(&line(16, b, 54), &depth15, 3);
        assert_eq!(first_moves(&ranked), vec![(16, 1, Some(b)), (15, 2, Some(a)), (15, 3, Some(c))]);
        assert!(ranked[0].lower_bound && !ranked[1].lower_bound && !ranked[2].lower_bound);
    }

    #[test]
    fn test_rank_lines_never_reports_more_lines_than_asked_or_known() {
        let (a, b) = ((12, 28), (6, 21));
        let ranked = super::rank_lines(&[line(5, a, 30), line(5, b, 10)], &[], 4);
        assert_eq!(ranked.len(), 2);
        let ranked = super::rank_lines(&[line(5, a, 30), line(5, b, 10)], &[], 1);
        assert_eq!(first_moves(&ranked), vec![(5, 1, Some(a))]);
    }

    #[test]
    fn test_go_nodes_leaves_the_rest_of_its_budget() {
        assert_eq!(super::node_budget(0, 123), None, "no `go nodes`, no limit");
        assert_eq!(super::node_budget(1000, 0), Some(1000));
        assert_eq!(super::node_budget(1000, 400), Some(600));
        assert_eq!(super::node_budget(1000, 1500), Some(0), "spent: the next search stops at once");
    }

    #[test]
    fn test_multi_pv_info_counts_nodes_and_time_since_go() {
        let mut stats = crate::model::Stats::default();
        stats.calculated_nodes = 7;
        stats.calc_time_ms = 3;
        let start = std::time::Instant::now() - std::time::Duration::from_millis(250);
        let since = super::since_go(&stats, 1000, start);
        assert_eq!(since.calculated_nodes, 1000);
        assert!(since.calc_time_ms >= 250);
    }

    #[test]
    fn test_an_interrupted_iteration_keeps_a_move_it_has_proven_better() {
        use super::proven_better_while_interrupted as proven;
        let previous = crate::model::Turn::new(12, 28, 0, 0, false, 0);
        let (a, b, c) = ((12, 28), (6, 21), (11, 27));

        // White: the previous best was searched first, a later move beat it inside the window.
        assert!(proven(&previous, &pass(true, (10, 30), &[(b, 35), (a, 20)])));
        // Black, on the absolute scale: lower is better, and the edge that counts is `beta`.
        assert!(proven(&previous, &pass(false, (-30, -10), &[(b, -35), (a, -20)])));

        // The previous best is still on top.
        assert!(!proven(&previous, &pass(true, (10, 30), &[(a, 25), (b, 15)])));
        // The previous best was not searched in this pass, so nothing was beaten.
        assert!(!proven(&previous, &pass(true, (10, 30), &[(b, 35), (c, 20)])));
        // Every score failed low: two upper bounds compared with each other prove nothing.
        assert!(!proven(&previous, &pass(true, (50, 70), &[(b, 40), (a, 30)])));
        assert!(!proven(&previous, &pass(false, (-70, -50), &[(b, -40), (a, -30)])));
        // Nothing finished at all.
        assert!(!proven(&previous, &pass(true, (10, 30), &[])));
    }

    #[test]
    fn test_a_mate_stops_the_search_only_inside_the_completed_depth() {
        use crate::model::MATE_SCORE;
        // Mate in five plies, for either side: proven at depth 5, not at depth 4 or 2.
        for sign in [1i16, -1] {
            assert!(!super::mate_within_horizon(sign * (MATE_SCORE - 5), 2));
            assert!(!super::mate_within_horizon(sign * (MATE_SCORE - 5), 4));
            assert!(super::mate_within_horizon(sign * (MATE_SCORE - 5), 5));
            assert!(super::mate_within_horizon(sign * (MATE_SCORE - 1), 2));
        }
        assert!(!super::mate_within_horizon(950, 30), "a centipawn score is not a mate");
    }

    #[test]
    fn test_a_replayed_threefold_leaves_the_root_searchable() {
        let service = crate::service::Service::new();
        let mut game = crate::model::UciGame::new(service.fen.set_init_board());
        super::replay_moves(&mut game, THREEFOLD_AFTER_NF3);
        assert_eq!(game.board.game_status, crate::model::GameStatus::Normal,
            "the root must not keep the draw flag of the replayed list");
    }

    #[test]
    fn test_a_book_move_must_be_legal_and_must_not_repeat() {
        let service = crate::service::Service::new();
        let config = Config::new();
        let state = engine_state();
        let start = service.fen.set_init_board();
        assert!(super::is_playable_book_move(&service, &start, "e2e4", &config, &state));
        assert!(!super::is_playable_book_move(&service, &start, "e2e5", &config, &state), "illegal");
        assert!(!super::is_playable_book_move(&service, &start, "0000", &config, &state), "not a move");

        // One ply short of the threefold: the book move that completes it is refused, any other
        // legal move is not.
        let mut game = crate::model::UciGame::new(service.fen.set_init_board());
        super::replay_moves(&mut game, "g1f3 g8f6 f3g1 f6g8 g1f3 g8f6 f3g1 f6g8");
        assert!(!super::is_playable_book_move(&service, &game.board, "g1f3", &config, &state),
            "g1f3 repeats the position after 1. Nf3 a third time");
        assert!(super::is_playable_book_move(&service, &game.board, "e2e4", &config, &state));
    }

    /// `engine_state()` with the receiver of its log lines kept alive, which `game_loop` writes to.
    fn logging_engine_state() -> (std::sync::Arc<crate::model::EngineState>, std::sync::mpsc::Receiver<String>) {
        let (tx_log, rx_log) = std::sync::mpsc::channel();
        let state = std::sync::Arc::into_inner(engine_state()).expect("a fresh state has one owner");
        (std::sync::Arc::new(crate::model::EngineState { log_sender: tx_log, ..state }), rx_log)
    }

    /// Runs `game_loop` on its own thread with the given internal commands queued; the loop ends
    /// once it has worked through them, because the sender is dropped.
    fn run_game_loop(state: &std::sync::Arc<crate::model::EngineState>, config: Config, commands: &[&str]) -> std::thread::JoinHandle<()> {
        let (tx, rx) = std::sync::mpsc::channel();
        for command in commands {
            tx.send(command.to_string()).unwrap();
        }
        drop(tx);
        let state = state.clone();
        std::thread::spawn(move || super::game_loop(state, &config, rx))
    }

    /// Waits up to `limit` for the thread to end; whether it did.
    fn ends_within(handle: &std::thread::JoinHandle<()>, limit: std::time::Duration) -> bool {
        let start = std::time::Instant::now();
        while !handle.is_finished() && start.elapsed() < limit {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        handle.is_finished()
    }

    #[test]
    fn test_wait_while_pondering_returns_on_ponderhit_or_stop_only() {
        use std::sync::atomic::Ordering;
        use std::time::Duration;
        let state = engine_state();
        super::wait_while_pondering(&state); // not pondering: returns at once

        for release in ["ponderhit", "stop"] {
            state.stop_flag.store(false, Ordering::SeqCst);
            state.pondering.store(true, Ordering::SeqCst);
            let waiting = state.clone();
            let handle = std::thread::spawn(move || super::wait_while_pondering(&waiting));
            assert!(!ends_within(&handle, Duration::from_millis(100)), "returned before {}", release);
            match release {
                "ponderhit" => state.pondering.store(false, Ordering::SeqCst),
                _ => state.stop_flag.store(true, Ordering::SeqCst),
            }
            assert!(ends_within(&handle, Duration::from_secs(2)), "still waiting after {}", release);
        }
    }

    /// Lazy SMP (Matt-Magie step 133): the variation is followed only as far as its moves are legal.
    #[test]
    fn test_legal_prefix_ends_at_the_first_move_that_cannot_be_played() {
        let service = crate::service::Service::new();
        let state = engine_state();
        let config = Config::new();
        let start = service.fen.set_init_board();
        let mut board = start.clone();
        let mut line = Vec::new();
        for notation in ["e2e4", "e7e5", "g1f3", "b8c6"] {
            let turn = super::find_legal_move(&service, &board, notation, &config, &state).unwrap();
            board.do_move(&turn);
            line.push(turn);
        }
        let notations = |turns: &[crate::model::Turn]| turns.iter().map(|t| t.to_algebraic()).collect::<Vec<_>>();
        assert_eq!(notations(&super::legal_prefix(&service, &start, &line, &config, &state)),
            ["e2e4", "e7e5", "g1f3", "b8c6"], "a legal line is kept whole");

        // The third move as a colliding table entry would name it: a rook through its own pawn.
        let mut broken = line.clone();
        broken[2] = crate::model::Turn::new(0, 32, 0, 0, false, 0);
        assert_eq!(notations(&super::legal_prefix(&service, &start, &broken, &config, &state)), ["e2e4", "e7e5"]);
        broken[0] = crate::model::Turn::new(0, 32, 0, 0, false, 0);
        assert!(super::legal_prefix(&service, &start, &broken, &config, &state).is_empty());
        assert!(super::legal_prefix(&service, &start, &[], &config, &state).is_empty());
    }

    /// `go infinite` stopped before its first iteration still has to name a move.
    #[test]
    fn test_first_ordered_move_is_a_legal_move_or_none() {
        let service = crate::service::Service::new();
        let state = engine_state();
        let config = Config::new();
        let start = service.fen.set_init_board();
        let first = super::first_ordered_move(&service, &start, &config, &state).expect("the start position has moves");
        assert!(super::find_legal_move(&service, &start, &first, &config, &state).is_some(), "{} is not legal", first);
        let mated = service.fen.set_fen("R5k1/5ppp/8/8/8/8/5PPP/6K1 b - - 0 1");
        assert_eq!(super::first_ordered_move(&service, &mated, &config, &state), None);
    }

    #[test]
    fn test_bestmove_line_carries_the_ponder_move_only_when_given() {
        assert_eq!(super::bestmove_line("e2e4", None), "bestmove e2e4");
        assert_eq!(super::bestmove_line("e2e4", Some("e7e5")), "bestmove e2e4 ponder e7e5");
    }

    #[test]
    fn test_ponder_move_is_the_legal_second_move_of_the_pv() {
        let service = crate::service::Service::new();
        let state = engine_state();
        let start = service.fen.set_init_board();
        let mut after_e4 = start.clone();
        let e2e4 = super::find_legal_move(&service, &start, "e2e4", &Config::new(), &state).unwrap();
        after_e4.do_move(&e2e4);
        let e7e5 = super::find_legal_move(&service, &after_e4, "e7e5", &Config::new(), &state).unwrap();
        let d2d4 = super::find_legal_move(&service, &start, "d2d4", &Config::new(), &state).unwrap();
        let result = |best: crate::model::Turn, row: &[crate::model::Turn]| {
            let mut result = crate::model::SearchResult::default();
            result.add_variant(crate::model::Variant {
                eval: 0,
                best_move: Some(best),
                move_row: row.iter().map(|turn| Some(*turn)).collect(),
            });
            result
        };
        let mut on = Config::new();
        on.ponder = true;
        let ponder = |res: &crate::model::SearchResult, config: &Config| super::ponder_move(&service, &start, res, config, &state);

        assert_eq!(ponder(&result(e2e4, &[e2e4, e7e5]), &on).as_deref(), Some("e7e5"));
        assert_eq!(ponder(&result(e2e4, &[e2e4, e7e5]), &Config::new()), None, "option off");
        assert_eq!(ponder(&result(e2e4, &[e2e4]), &on), None, "no second move");
        assert_eq!(ponder(&result(e2e4, &[d2d4, e7e5]), &on), None, "the PV is not that of the move played");
        // e2e4 again is White's move, not a reply.
        assert_eq!(ponder(&result(e2e4, &[e2e4, e2e4]), &on), None, "illegal reply");
    }

    /// A `stop` that arrives before the game thread picks up its `go` is no longer lost: the UCI
    /// thread arms the flags, and the game thread does not clear `stop_flag` again.
    #[test]
    fn test_a_stop_read_before_the_search_starts_ends_it_at_once() {
        use std::sync::atomic::Ordering;
        let (state, _log) = logging_engine_state();
        state.stop_flag.store(true, Ordering::SeqCst);
        let mut config = Config::new();
        config.use_book = false;
        let handle = run_game_loop(&state, config, &["go wtime 300000 btime 300000"]);
        assert!(ends_within(&handle, std::time::Duration::from_secs(2)),
            "the search ran on its clock (6 s) instead of reading the stop");
    }

    /// A ponder search answers only after `ponderhit` or `stop`: when its depth is reached, when
    /// there is one legal move and when the book has the move.
    #[test]
    fn test_a_ponder_search_holds_its_bestmove_until_ponderhit_or_stop() {
        use std::sync::atomic::Ordering;
        use std::time::Duration;
        // Black to move, the king on h8 has g8 only.
        const ONE_LEGAL_MOVE: &str = "board 7k/8/6KQ/8/8/8/8/8 b - - 0 1";
        const MIDDLEGAME: &str = "board r1bqk2r/pppp1ppp/2n1pn2/8/1b2P3/3P1N2/PPPN1PPP/R1BQKB1R w KQkq - 3 5";
        let cases: [(&str, &[&str], bool); 4] = [
            ("depth reached", &[MIDDLEGAME, "go ponder depth 3"], false),
            ("one legal move", &[ONE_LEGAL_MOVE, "go ponder wtime 1000 btime 1000"], false),
            ("book move", &["board rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1", "go ponder wtime 1000 btime 1000"], true),
            ("stop instead of ponderhit", &[MIDDLEGAME, "go ponder depth 3"], false),
        ];
        for (name, commands, book) in cases {
            let (state, _log) = logging_engine_state();
            state.pondering.store(true, Ordering::SeqCst); // as the UCI thread arms `go ponder`
            let mut config = Config::new();
            config.use_book = book;
            let handle = run_game_loop(&state, config, commands);
            assert!(!ends_within(&handle, Duration::from_millis(500)), "{}: bestmove before ponderhit", name);
            if name.starts_with("stop") {
                state.stop_flag.store(true, Ordering::SeqCst);
            }
            state.pondering.store(false, Ordering::SeqCst);
            assert!(ends_within(&handle, Duration::from_secs(10)), "{}: no bestmove after ponderhit", name);
        }
    }

    /// Matt-Magie step 92: with `history_age_per_go` a `go` halves the history once, however many
    /// iterations it runs, and a ponder search followed by `ponderhit` is still one `go`. The
    /// sentinel sits on a1-h8 for White, a move no search from the start position can credit.
    #[test]
    fn test_a_go_halves_the_history_once_per_iteration_or_once_per_go() {
        use std::sync::atomic::Ordering;
        use std::time::Duration;
        const START: &str = "board rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";
        let white = crate::model::history_side(true);
        // `go depth 4` runs iterations 2, 3 and 4; `go ponder depth 3` runs 2 and 3.
        let cases: [(&str, bool, bool, i32); 4] = [
            ("go depth 4", false, false, 125),
            ("go depth 4", true, false, 500),
            ("go ponder depth 3", false, true, 250),
            ("go ponder depth 3", true, true, 500),
        ];
        for (go, per_go, ponder, expected) in cases {
            let (state, _log) = logging_engine_state();
            state.search_tables.lock().unwrap().history_table[white][0][63] = 1000;
            state.pondering.store(ponder, Ordering::SeqCst);
            let mut config = Config::new();
            config.use_book = false;
            config.history_age_per_go = per_go;
            let handle = run_game_loop(&state, config, &[START, go]);
            if ponder {
                std::thread::sleep(Duration::from_millis(300));
                state.pondering.store(false, Ordering::SeqCst); // ponderhit
            }
            assert!(ends_within(&handle, Duration::from_secs(20)), "{}: no bestmove", go);
            assert_eq!(state.search_tables.lock().unwrap().history_table[white][0][63], expected,
                "{} with history_age_per_go = {}", go, per_go);
        }
    }

    #[test]
    fn calculate_thinking_time_test() {
        let config = Config::new();

        let time_info = TimeInfo{
            wtime: 20000, btime: 10000, winc: 0, binc: 0, moves_to_go: 9, time_mode: TimeMode::MoveToGo, depth: 0, ponder: false, nodes: 0
        };
        let thinking_time = calculate_thinking_time(&time_info, true, 0, &config);
        assert_eq!(2000, thinking_time);

        let time_info = TimeInfo{
            wtime: 20000, btime: 10000, winc: 0, binc: 0, moves_to_go: 9, time_mode: TimeMode::MoveToGo, depth: 0, ponder: false, nodes: 0
        };
        let thinking_time = calculate_thinking_time(&time_info, false, 0, &config);
        assert_eq!(1000, thinking_time);

        let time_info = TimeInfo{
            wtime: 20000, btime: 10000, winc: 0, binc: 0, moves_to_go: 0, time_mode: TimeMode::HourGlas, depth: 0, ponder: false, nodes: 0
        };
        let thinking_time = calculate_thinking_time(&time_info, true, 10, &config);
        assert_eq!(600, thinking_time);

        let time_info = TimeInfo{
            wtime: 20000, btime: 10000, winc: 0, binc: 0, moves_to_go: 0, time_mode: TimeMode::HourGlas, depth: 0, ponder: false, nodes: 0
        };
        let thinking_time = calculate_thinking_time(&time_info, false, 20, &config);
        assert_eq!(400, thinking_time);
    }


}