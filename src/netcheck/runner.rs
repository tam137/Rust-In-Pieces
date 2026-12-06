//! Evaluates networks on a test set: reads it in chunks, evaluates every position with every network
//! in parallel and sums the losses per network and group.

use std::io::BufRead;

use rayon::prelude::*;

use super::groups::{GROUP_COUNT, groups_of};
use super::metrics::Sums;
use super::record::parse_line;
use crate::fen_service::FenService;
use crate::nnue_service::{NNUENetwork, NNUEService};

/// Lines read and evaluated in one parallel step.
const CHUNK_LINES: usize = 1 << 16;

/// A network under test and the name it is reported under.
pub struct NamedNet {
    pub name: String,
    pub net: NNUENetwork,
}

/// The sums of one network, one entry per group of `GROUP_NAMES`.
pub type GroupSums = [Sums; GROUP_COUNT];

/// Result of a run: per network its group sums, in the order the networks were given, and the
/// number of lines skipped as malformed.
pub struct Outcome {
    pub sums: Vec<GroupSums>,
    pub skipped: u64,
}

/// The network's evaluation from White's point of view, in centipawns: what the search reads,
/// turned to the side the labels are given from.
pub fn eval_white(fen: &str, net: &NNUENetwork) -> i32 {
    NNUEService::evaluate(&FenService.set_fen(fen), net) as i32
}

/// Evaluates up to `limit` records (all with `None`) of `reader` with every network.
pub fn run(reader: impl BufRead, nets: &[NamedNet], limit: Option<u64>) -> std::io::Result<Outcome> {
    let mut total = vec![[Sums::default(); GROUP_COUNT]; nets.len()];
    let mut skipped = 0u64;
    let mut taken = 0u64;
    let mut lines = reader.lines();
    let mut chunk = Vec::with_capacity(CHUNK_LINES);
    loop {
        chunk.clear();
        while chunk.len() < CHUNK_LINES && limit.is_none_or(|l| taken < l) {
            match lines.next() {
                Some(line) => {
                    chunk.push(line?);
                    taken += 1;
                }
                None => break,
            }
        }
        if chunk.is_empty() {
            break;
        }
        let (part, bad) = evaluate_chunk(&chunk, nets);
        skipped += bad;
        for (t, p) in total.iter_mut().zip(&part) {
            for (a, b) in t.iter_mut().zip(p) {
                a.merge(b);
            }
        }
    }
    Ok(Outcome { sums: total, skipped })
}

/// The sums of one chunk and the number of lines that did not parse.
fn evaluate_chunk(lines: &[String], nets: &[NamedNet]) -> (Vec<GroupSums>, u64) {
    let empty = || (vec![[Sums::default(); GROUP_COUNT]; nets.len()], 0u64);
    lines
        .par_iter()
        .fold(empty, |(mut sums, mut bad), line| {
            match parse_line(line) {
                Some(rec) => {
                    let board = FenService.set_fen(rec.fen);
                    let groups = groups_of(&board, rec.score, rec.result);
                    for (net_sums, named) in sums.iter_mut().zip(nets) {
                        let eval = NNUEService::evaluate(&board, &named.net) as i32;
                        for &g in &groups {
                            net_sums[g].add(eval, rec.score, rec.result);
                        }
                    }
                }
                None if line.trim().is_empty() || line.starts_with('#') => {}
                None => bad += 1,
            }
            (sums, bad)
        })
        .reduce(empty, |(mut a, bad_a), (b, bad_b)| {
            for (x, y) in a.iter_mut().zip(&b) {
                for (u, v) in x.iter_mut().zip(y) {
                    u.merge(v);
                }
            }
            (a, bad_a + bad_b)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::netcheck::metrics::tests::SAMPLE_FENS;

    fn embedded() -> NNUENetwork {
        NNUENetwork::load_embedded().unwrap()
    }

    /// The position with colours swapped and the board flipped vertically.
    fn colour_flipped(fen: &str) -> String {
        let parts: Vec<&str> = fen.split_whitespace().collect();
        let placement: Vec<String> = parts[0]
            .split('/')
            .rev()
            .map(|rank| rank.chars().map(|c| if c.is_ascii_uppercase() { c.to_ascii_lowercase() } else { c.to_ascii_uppercase() }).collect())
            .collect();
        let side = if parts[1] == "w" { "b" } else { "w" };
        format!("{} {} - - 0 1", placement.join("/"), side)
    }

    #[test]
    fn the_evaluation_is_the_engines_from_whites_view() {
        let net = embedded();
        for fen in SAMPLE_FENS {
            let board = FenService.set_fen(fen);
            assert_eq!(eval_white(fen, &net), NNUEService::evaluate(&board, &net) as i32, "{fen}");
        }
    }

    #[test]
    fn swapping_the_colours_negates_the_white_view() {
        let net = embedded();
        for fen in SAMPLE_FENS {
            assert_eq!(eval_white(&colour_flipped(fen), &net), -eval_white(fen, &net), "{fen}");
        }
    }

    #[test]
    fn a_run_sums_every_parsed_line_once_and_counts_bad_ones() {
        let net = NamedNet { name: "embedded".into(), net: embedded() };
        let mut text = String::from("# header\n\n");
        for fen in SAMPLE_FENS {
            text.push_str(&format!("{fen} | {} | 0.5\n", eval_white(fen, &net.net)));
        }
        text.push_str("garbage | 1 | 0.5\n");
        let out = run(text.as_bytes(), std::slice::from_ref(&net), None).unwrap();
        let all = out.sums[0][0].report().unwrap();
        assert_eq!(all.n, SAMPLE_FENS.len() as u64);
        assert_eq!(all.mae_cp, 0.0, "labels equal to the network's own evaluation");
        assert_eq!(out.skipped, 1);
        let buckets: u64 =
            (1..=crate::nnue_service::NNUE_OUTPUT_BUCKETS).map(|g| out.sums[0][g].n).sum();
        assert_eq!(buckets, all.n);
    }

    #[test]
    fn a_limit_stops_after_that_many_lines_across_chunks() {
        let net = NamedNet { name: "embedded".into(), net: embedded() };
        let line = format!("{} | 0 | 0.5\n", SAMPLE_FENS[0]);
        let text = line.repeat(CHUNK_LINES + 10);
        let out = run(text.as_bytes(), std::slice::from_ref(&net), Some(CHUNK_LINES as u64 + 3)).unwrap();
        assert_eq!(out.sums[0][0].n, CHUNK_LINES as u64 + 3);
    }
}
