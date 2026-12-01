//! One line of a test set in bullet's text format, as `rip-datagen` writes it:
//! `<fen> | <score> | <result>`, the score in centipawns and the result (1.0 / 0.5 / 0.0), both
//! from White's point of view.

/// A parsed line; `fen` borrows from the line.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Record<'a> {
    pub fen: &'a str,
    /// Search score in centipawns, White's point of view.
    pub score: i32,
    /// Game result for White: 1.0, 0.5 or 0.0.
    pub result: f64,
}

/// Parses one line; `None` for a blank line, a comment (`#`) or anything malformed, so that a
/// truncated last line of an aborted batch is skipped rather than fatal.
pub fn parse_line(line: &str) -> Option<Record<'_>> {
    let line = line.trim_end();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let mut fields = line.split(" | ");
    let fen = fields.next()?.trim();
    let score = fields.next()?.trim().parse::<i32>().ok()?;
    let result = match fields.next()?.trim() {
        "1.0" | "1" => 1.0,
        "0.5" => 0.5,
        "0.0" | "0" => 0.0,
        _ => return None,
    };
    if fields.next().is_some() || !fen_is_well_formed(fen) {
        return None;
    }
    Some(Record { fen, score, result })
}

/// The fields `FenService::set_fen` indexes without checking: placement with eight ranks, side to
/// move, castling rights and en passant square.
fn fen_is_well_formed(fen: &str) -> bool {
    let parts: Vec<&str> = fen.split_whitespace().collect();
    parts.len() >= 4
        && parts[0].split('/').count() == 8
        && parts[0].chars().all(|c| c == '/' || c.is_ascii_digit() || "PNBRQKpnbrqk".contains(c))
        && (parts[1] == "w" || parts[1] == "b")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_datagen_line_is_read_from_whites_view() {
        let line = "rn2kbnr/pp1b1ppp/2p3q1/3p4/3PP3/1Q3N2/PP1N1PPP/R1B1KB1R b KQkq - 2 8 | 334 | 1.0";
        let r = parse_line(line).unwrap();
        assert_eq!(r.fen, "rn2kbnr/pp1b1ppp/2p3q1/3p4/3PP3/1Q3N2/PP1N1PPP/R1B1KB1R b KQkq - 2 8");
        assert_eq!(r.score, 334);
        assert_eq!(r.result, 1.0);
    }

    #[test]
    fn negative_scores_and_all_results_are_read() {
        let fen = "4k3/8/8/8/8/8/8/3QK3 w - - 0 1";
        assert_eq!(parse_line(&format!("{fen} | -57 | 0.0")).unwrap().score, -57);
        assert_eq!(parse_line(&format!("{fen} | 0 | 0.5")).unwrap().result, 0.5);
        assert_eq!(parse_line(&format!("{fen} | 0 | 0.0\n")).unwrap().result, 0.0);
    }

    #[test]
    fn blank_comment_and_malformed_lines_are_skipped() {
        for line in [
            "",
            "   ",
            "# comment",
            "4k3/8/8/8/8/8/8/3QK3 w - - 0 1 | 12",
            "4k3/8/8/8/8/8/8/3QK3 w - - 0 1 | x | 0.5",
            "4k3/8/8/8/8/8/8/3QK3 w - - 0 1 | 12 | 0.7",
            "4k3/8/8/8/8/8/8/3QK3 w - - 0 1 | 12 | 0.5 | 3",
            "4k3/8/8 w - - 0 1 | 12 | 0.5",
            "4k3/8/8/8/8/8/8/3QK3 | 12 | 0.5",
            "4k3/8/8/8/8/8/8/3QK3 x - - 0 1 | 12 | 0.5",
            "4k3/8/8/8/8/8/8/3QK3 w - - 0 1 | 12 | 0.",
        ] {
            assert_eq!(parse_line(line), None, "{line:?}");
        }
    }
}
