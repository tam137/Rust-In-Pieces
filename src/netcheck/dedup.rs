//! Cleaning a test set of training positions (Matt-Magie step 114, N2).
//!
//! A training set (`.data`) holds bullet's 32-byte `ChessBoard` records: an occupancy bitboard and
//! one 4-bit piece code per occupied square, **from the side to move's point of view** (for Black
//! to move the board is flipped vertically and the colours are swapped). Side to move, castling
//! rights and the en passant square are not stored. A position is therefore identified by that
//! side-to-move board alone: two lines of the test set that differ only in castling or en passant
//! rights, or that are colour-flipped mirror images, share a key - which is also how the trainer
//! sees them.
//!
//! The key is a 64-bit hash of the occupancy and the 16 piece bytes. With about 3e7 test keys and
//! up to a few 1e9 distinct training positions, the chance that any test position is removed by a
//! hash collision is about `3e7 * 3e9 / 2^64`, below 1e-2 in total.

use std::collections::HashMap;
use std::io::Read;

use rayon::prelude::*;

/// Size of one bulletformat `ChessBoard` record.
pub const RECORD_BYTES: usize = 32;

/// Records hashed in one parallel step when a training set is scanned.
const SCAN_RECORDS: usize = 1 << 20;

/// The side-to-move board of a FEN, as bullet's text-to-binary conversion builds it: occupancy and
/// piece codes (`colour << 3 | piece`, piece in the order P N B R Q K, colour 0 for the side to
/// move), in ascending square order. `None` for a malformed placement.
pub fn stm_board(fen: &str) -> Option<(u64, [u8; 16])> {
    let mut parts = fen.split_whitespace();
    let placement = parts.next()?;
    let black = match parts.next()? {
        "w" => false,
        "b" => true,
        _ => return None,
    };
    let ranks: Vec<&str> = placement.split('/').collect();
    if ranks.len() != 8 {
        return None;
    }
    // Square -> piece code, in the side to move's orientation.
    let mut codes = [0xFFu8; 64];
    for (row, text) in ranks.iter().enumerate() {
        let rank = 7 - row; // the FEN starts at rank 8
        let mut file = 0usize;
        for ch in text.chars() {
            if let Some(d) = ch.to_digit(10) {
                file += d as usize;
                continue;
            }
            let index = "PNBRQKpnbrqk".find(ch)?;
            if file >= 8 {
                return None;
            }
            let mut code = ((index / 6) << 3 | (index % 6)) as u8;
            let mut square = rank * 8 + file;
            if black {
                code ^= 8;
                square ^= 56;
            }
            codes[square] = code;
            file += 1;
        }
        if file != 8 {
            return None;
        }
    }
    let mut occ = 0u64;
    let mut pcs = [0u8; 16];
    let mut idx = 0usize;
    for (square, &code) in codes.iter().enumerate() {
        if code == 0xFF {
            continue;
        }
        if idx >= 32 {
            return None;
        }
        occ |= 1 << square;
        pcs[idx / 2] |= code << (4 * (idx & 1));
        idx += 1;
    }
    Some((occ, pcs))
}

/// The key of a side-to-move board.
pub fn board_key(occ: u64, pcs: &[u8; 16]) -> u64 {
    let lo = u64::from_le_bytes(pcs[..8].try_into().unwrap());
    let hi = u64::from_le_bytes(pcs[8..].try_into().unwrap());
    let mut h = mix(occ ^ 0x9E37_79B9_7F4A_7C15);
    h = mix(h ^ lo);
    mix(h ^ hi.rotate_left(29))
}

/// The key of a test-set FEN; `None` if the placement is malformed.
pub fn fen_key(fen: &str) -> Option<u64> {
    stm_board(fen).map(|(occ, pcs)| board_key(occ, &pcs))
}

/// The key of one 32-byte training record.
pub fn record_key(record: &[u8]) -> u64 {
    let occ = u64::from_le_bytes(record[..8].try_into().unwrap());
    let pcs: [u8; 16] = record[8..24].try_into().unwrap();
    board_key(occ, &pcs)
}

/// splitmix64's finaliser.
fn mix(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// The keys of the test set, with how often each occurs and whether a training set holds it.
#[derive(Default)]
pub struct TestKeys {
    entries: HashMap<u64, Entry>,
    lines: u64,
}

#[derive(Default, Clone, Copy)]
struct Entry {
    count: u32,
    in_training: bool,
    written: bool,
}

/// What `scan` found in one training set.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct ScanResult {
    pub records: u64,
    /// Records whose position is in the test set.
    pub hit_records: u64,
    /// Test keys this set holds that no earlier set did.
    pub new_test_keys: u64,
}

/// What `write_clean` did.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct CleanResult {
    pub lines: u64,
    pub malformed: u64,
    pub in_training: u64,
    pub repeated: u64,
    pub written: u64,
}

impl TestKeys {
    /// Counts one test position.
    pub fn add(&mut self, key: u64) {
        self.entries.entry(key).or_default().count += 1;
        self.lines += 1;
    }

    pub fn lines(&self) -> u64 {
        self.lines
    }

    pub fn distinct(&self) -> u64 {
        self.entries.len() as u64
    }

    /// Distinct test positions some scanned training set holds.
    pub fn in_training(&self) -> u64 {
        self.entries.values().filter(|e| e.in_training).count() as u64
    }

    /// How many distinct positions occur 1, 2, 3-4, 5-8, 9-16 and more than 16 times.
    pub fn repeat_histogram(&self) -> [u64; 6] {
        let mut h = [0u64; 6];
        for e in self.entries.values() {
            let slot = match e.count {
                1 => 0,
                2 => 1,
                3..=4 => 2,
                5..=8 => 3,
                9..=16 => 4,
                _ => 5,
            };
            h[slot] += 1;
        }
        h
    }

    /// Reads a training set of 32-byte records and marks every test key it holds.
    pub fn scan(&mut self, mut reader: impl Read) -> std::io::Result<ScanResult> {
        let mut result = ScanResult::default();
        let mut buf = vec![0u8; SCAN_RECORDS * RECORD_BYTES];
        loop {
            let filled = fill(&mut reader, &mut buf)?;
            if filled % RECORD_BYTES != 0 {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidData,
                    "training set size is not a multiple of 32 bytes"));
            }
            if filled == 0 {
                break;
            }
            let entries = &self.entries;
            let hits: Vec<u64> = buf[..filled]
                .par_chunks(RECORD_BYTES)
                .map(record_key)
                .filter(|k| entries.contains_key(k))
                .collect();
            result.records += (filled / RECORD_BYTES) as u64;
            result.hit_records += hits.len() as u64;
            for key in hits {
                let entry = self.entries.get_mut(&key).expect("filtered on presence");
                if !entry.in_training {
                    entry.in_training = true;
                    result.new_test_keys += 1;
                }
            }
            if filled < buf.len() {
                break;
            }
        }
        Ok(result)
    }

    /// Copies the test lines to `out`, without the positions a training set holds and keeping only
    /// the first line of a repeated position. `lines` must be the test set that was `add`ed.
    pub fn write_clean(
        &mut self,
        lines: impl Iterator<Item = std::io::Result<String>>,
        out: &mut impl std::io::Write,
    ) -> std::io::Result<CleanResult> {
        let mut r = CleanResult::default();
        for line in lines {
            let line = line?;
            r.lines += 1;
            let Some(key) = super::record::parse_line(&line).and_then(|rec| fen_key(rec.fen)) else {
                r.malformed += 1;
                continue;
            };
            let Some(entry) = self.entries.get_mut(&key) else {
                r.malformed += 1;
                continue;
            };
            if entry.in_training {
                r.in_training += 1;
            } else if entry.written {
                r.repeated += 1;
            } else {
                entry.written = true;
                writeln!(out, "{}", line.trim_end())?;
                r.written += 1;
            }
        }
        Ok(r)
    }
}

/// Reads until `buf` is full or the input ends; the number of bytes read.
fn fill(reader: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..])? {
            0 => break,
            n => filled += n,
        }
    }
    Ok(filled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bulletformat::ChessBoard;
    use crate::netcheck::metrics::tests::SAMPLE_FENS;

    const MORE_FENS: [&str; 4] = [
        "rnbqkbnr/pppppppp/8/8/4P3/8/PPPP1PPP/RNBQKBNR b KQkq e3 0 1",
        "rn2kbnr/pp1b1ppp/2pq4/3pp3/3PP3/2P5/PPQN1PPP/R1B1KBNR w KQkq e6 0 6",
        "8/2k5/8/8/8/8/5K2/7R b - - 10 60",
        "r1bq1rk1/ppp2ppp/2n2n2/3pp3/1bPP4/2N1PN2/PP1BBPPP/R2QK2R b KQ - 3 7",
    ];

    fn bullet(fen: &str) -> ChessBoard {
        format!("{fen} | 0 | 0.5").parse().unwrap()
    }

    /// The record's bytes as bullet writes them to a `.data` file.
    fn bytes(board: &ChessBoard) -> [u8; RECORD_BYTES] {
        // SAFETY: `ChessBoard` is `repr(C)`, 32 bytes, plain integers without padding.
        unsafe { std::mem::transmute::<ChessBoard, [u8; RECORD_BYTES]>(*board) }
    }

    #[test]
    fn the_side_to_move_board_is_bullets() {
        for fen in SAMPLE_FENS.iter().chain(&MORE_FENS) {
            let b = bullet(fen);
            assert_eq!(stm_board(fen), Some((b.occ, b.pcs)), "{fen}");
        }
    }

    #[test]
    fn a_fen_and_its_training_record_have_the_same_key() {
        for fen in SAMPLE_FENS.iter().chain(&MORE_FENS) {
            assert_eq!(fen_key(fen), Some(record_key(&bytes(&bullet(fen)))), "{fen}");
        }
    }

    #[test]
    fn counters_castling_and_en_passant_do_not_change_the_key() {
        let a = fen_key("rnbqkbnr/pppppppp/8/8/4P3/8/PPPP1PPP/RNBQKBNR b KQkq e3 0 1");
        let b = fen_key("rnbqkbnr/pppppppp/8/8/4P3/8/PPPP1PPP/RNBQKBNR b - - 7 40");
        assert_eq!(a, b);
        assert_ne!(a, fen_key("rnbqkbnr/pppppppp/8/8/4P3/8/PPPP1PPP/RNBQKBNR w KQkq - 0 1"));
    }

    #[test]
    fn a_colour_flipped_mirror_shares_the_key() {
        assert_eq!(fen_key("4k3/8/8/8/8/8/4P3/R3K3 w - - 0 1"), fen_key("r3k3/4p3/8/8/8/8/8/4K3 b - - 0 1"));
    }

    #[test]
    fn malformed_placements_have_no_key() {
        for fen in ["8/8/8 w - - 0 1", "4k3/8/8/8/8/8/8/3QK3 x - - 0 1", "4k3/8/8/8/8/8/8/3QK2 w - - 0 1",
            "4k3/8/8/8/8/8/8/3QKX2 w - - 0 1", "4k3/9/8/8/8/8/8/3QK3 w - - 0 1"] {
            assert_eq!(fen_key(fen), None, "{fen}");
        }
    }

    fn test_lines() -> Vec<String> {
        let mut lines: Vec<String> = SAMPLE_FENS.iter().map(|f| format!("{f} | 10 | 0.5")).collect();
        lines.push(format!("{} | 99 | 1.0", SAMPLE_FENS[2])); // a repeat of line 3
        lines.push("broken line".into());
        lines
    }

    fn keys_of(lines: &[String]) -> TestKeys {
        let mut keys = TestKeys::default();
        for l in lines {
            if let Some(k) = super::super::record::parse_line(l).and_then(|r| fen_key(r.fen)) {
                keys.add(k);
            }
        }
        keys
    }

    #[test]
    fn a_scan_marks_the_test_positions_a_training_set_holds() {
        let lines = test_lines();
        let mut keys = keys_of(&lines);
        assert_eq!((keys.lines(), keys.distinct()), (7, 6));
        assert_eq!(keys.repeat_histogram(), [5, 1, 0, 0, 0, 0]);

        let mut training = Vec::new();
        for fen in [SAMPLE_FENS[0], SAMPLE_FENS[2], SAMPLE_FENS[2], MORE_FENS[0]] {
            training.extend_from_slice(&bytes(&bullet(fen)));
        }
        let scan = keys.scan(training.as_slice()).unwrap();
        assert_eq!(scan, ScanResult { records: 4, hit_records: 3, new_test_keys: 2 });
        assert_eq!(keys.in_training(), 2);
        // The same set again finds nothing new.
        assert_eq!(keys.scan(training.as_slice()).unwrap().new_test_keys, 0);

        let mut out = Vec::new();
        let r = keys.write_clean(lines.into_iter().map(Ok), &mut out).unwrap();
        assert_eq!(r, CleanResult { lines: 8, malformed: 1, in_training: 3, repeated: 0, written: 4 });
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text.lines().count(), 4);
        assert!(!text.contains(SAMPLE_FENS[0]) && !text.contains(SAMPLE_FENS[2]));
    }

    #[test]
    fn a_repeated_position_is_written_once() {
        let lines = test_lines();
        let mut keys = keys_of(&lines);
        let mut out = Vec::new();
        let r = keys.write_clean(lines.into_iter().map(Ok), &mut out).unwrap();
        assert_eq!((r.written, r.repeated, r.in_training), (6, 1, 0));
    }

    #[test]
    fn a_truncated_training_set_is_an_error() {
        let mut keys = TestKeys::default();
        assert!(keys.scan([0u8; 33].as_slice()).is_err());
        assert_eq!(keys.scan([0u8; 0].as_slice()).unwrap().records, 0);
    }
}
