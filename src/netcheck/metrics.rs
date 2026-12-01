//! Losses of one network on one group of positions, as running sums so that threads can merge them.
//!
//! All quantities are taken from White's point of view. With `sig(x) = 1 / (1 + exp(-x / 400))`,
//! `p = sig(eval)` the network's prediction and `s = sig(score)` the search's:
//! - `mae_cp`: mean `|eval - score|` in centipawns;
//! - `score_mse`: mean `(p - s)^2`, the trainer's loss at WDL 0.0;
//! - `result_xent`: mean cross-entropy of `p` against the game result;
//! - `wdl_mse[i]`: mean `(p - (l * result + (1 - l) * s))^2` for `l` in `WDL_LAMBDAS`, the trainer's
//!   loss at that WDL share;
//! - `corr`: Pearson correlation of `p` and `s`.

use super::EVAL_SCALE;

/// WDL shares the mixed loss is reported for: the plateau of the WDL series (0.0, 0.2) and the
/// trainer's old default (0.5).
pub const WDL_LAMBDAS: [f64; 3] = [0.0, 0.2, 0.5];

/// Probabilities are kept this far from 0 and 1 in the cross-entropy.
const XENT_EPS: f64 = 1e-6;

pub fn sigmoid(cp: f64) -> f64 {
    1.0 / (1.0 + (-cp / EVAL_SCALE).exp())
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Sums {
    pub n: u64,
    abs_err_cp: f64,
    score_sq: f64,
    xent: f64,
    wdl_sq: [f64; WDL_LAMBDAS.len()],
    p: f64,
    s: f64,
    pp: f64,
    ss: f64,
    ps: f64,
}

/// The means of `Sums`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Report {
    pub n: u64,
    pub mae_cp: f64,
    pub score_mse: f64,
    pub result_xent: f64,
    pub wdl_mse: [f64; WDL_LAMBDAS.len()],
    pub corr: f64,
}

impl Sums {
    /// Adds one position: the network's `eval`, the search `score` (both centipawns) and the
    /// game `result` (1.0 / 0.5 / 0.0).
    pub fn add(&mut self, eval: i32, score: i32, result: f64) {
        let p = sigmoid(eval as f64);
        let s = sigmoid(score as f64);
        let pc = p.clamp(XENT_EPS, 1.0 - XENT_EPS);
        self.n += 1;
        self.abs_err_cp += (eval - score).abs() as f64;
        self.score_sq += (p - s) * (p - s);
        self.xent -= result * pc.ln() + (1.0 - result) * (1.0 - pc).ln();
        for (sum, lambda) in self.wdl_sq.iter_mut().zip(WDL_LAMBDAS) {
            let target = lambda * result + (1.0 - lambda) * s;
            *sum += (p - target) * (p - target);
        }
        self.p += p;
        self.s += s;
        self.pp += p * p;
        self.ss += s * s;
        self.ps += p * s;
    }

    pub fn merge(&mut self, other: &Sums) {
        self.n += other.n;
        self.abs_err_cp += other.abs_err_cp;
        self.score_sq += other.score_sq;
        self.xent += other.xent;
        for (a, b) in self.wdl_sq.iter_mut().zip(other.wdl_sq) {
            *a += b;
        }
        self.p += other.p;
        self.s += other.s;
        self.pp += other.pp;
        self.ss += other.ss;
        self.ps += other.ps;
    }

    /// The means; `None` for an empty group.
    pub fn report(&self) -> Option<Report> {
        if self.n == 0 {
            return None;
        }
        let n = self.n as f64;
        let cov = self.ps / n - (self.p / n) * (self.s / n);
        let var_p = self.pp / n - (self.p / n).powi(2);
        let var_s = self.ss / n - (self.s / n).powi(2);
        let corr = if var_p > 0.0 && var_s > 0.0 { cov / (var_p * var_s).sqrt() } else { f64::NAN };
        Some(Report {
            n: self.n,
            mae_cp: self.abs_err_cp / n,
            score_mse: self.score_sq / n,
            result_xent: self.xent / n,
            wdl_mse: self.wdl_sq.map(|v| v / n),
            corr,
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A few positions of every phase, shared by the tests of this module tree.
    pub const SAMPLE_FENS: [&str; 6] = [
        "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1",
        "r3k2r/pppq1ppp/2npbn2/2b1p3/2B1P3/2NPBN2/PPPQ1PPP/R3K2R w KQkq - 4 8",
        "rn2kbnr/pp1b1ppp/2p3q1/3p4/3PP3/1Q3N2/PP1N1PPP/R1B1KB1R b KQkq - 2 8",
        "r3k3/4p3/8/8/8/8/4P3/R3K3 w - - 0 1",
        "4k3/8/8/8/8/8/8/3QK3 w - - 0 1",
        "8/8/4k3/8/8/4K3/4P3/8 b - - 0 1",
    ];

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-12
    }

    #[test]
    fn the_sigmoid_is_a_half_at_zero_and_symmetric() {
        assert!(close(sigmoid(0.0), 0.5));
        assert!(close(sigmoid(400.0) + sigmoid(-400.0), 1.0));
        assert!(close(sigmoid(400.0), 1.0 / (1.0 + (-1.0f64).exp())));
    }

    #[test]
    fn a_perfect_prediction_has_no_score_error() {
        let mut s = Sums::default();
        s.add(120, 120, 1.0);
        s.add(-40, -40, 0.0);
        let r = s.report().unwrap();
        assert_eq!(r.n, 2);
        assert!(close(r.mae_cp, 0.0));
        assert!(close(r.score_mse, 0.0));
        assert!(close(r.wdl_mse[0], 0.0));
        assert!(r.wdl_mse[1] > 0.0, "the result differs from the score, so WDL 0.2 does not vanish");
    }

    #[test]
    fn the_losses_match_a_hand_calculation() {
        let mut s = Sums::default();
        s.add(0, 400, 0.5);
        let r = s.report().unwrap();
        let target = sigmoid(400.0);
        assert!(close(r.mae_cp, 400.0));
        assert!(close(r.score_mse, (0.5 - target).powi(2)));
        assert!(close(r.result_xent, 2.0f64.ln()));
        assert!(close(r.wdl_mse[1], (0.5 - (0.2 * 0.5 + 0.8 * target)).powi(2)));
        assert!(close(r.wdl_mse[2], (0.5 - (0.25 + 0.5 * target)).powi(2)));
    }

    #[test]
    fn merging_equals_adding_in_one_place() {
        let data = [(30, 10, 1.0), (-200, -150, 0.0), (5, -20, 0.5), (900, 700, 1.0)];
        let mut whole = Sums::default();
        let (mut a, mut b) = (Sums::default(), Sums::default());
        for (i, &(e, sc, res)) in data.iter().enumerate() {
            whole.add(e, sc, res);
            if i % 2 == 0 { a.add(e, sc, res) } else { b.add(e, sc, res) }
        }
        a.merge(&b);
        let (x, y) = (whole.report().unwrap(), a.report().unwrap());
        assert_eq!(x.n, y.n);
        for (u, v) in [(x.mae_cp, y.mae_cp), (x.score_mse, y.score_mse), (x.result_xent, y.result_xent),
            (x.corr, y.corr)] {
            assert!((u - v).abs() < 1e-9);
        }
    }

    #[test]
    fn the_correlation_of_a_shifted_copy_is_near_one() {
        let mut s = Sums::default();
        for cp in [-300, -100, 0, 50, 200, 400] {
            s.add(cp + 5, cp, 0.5);
        }
        assert!(s.report().unwrap().corr > 0.999);
    }

    #[test]
    fn an_empty_group_has_no_report() {
        assert_eq!(Sums::default().report(), None);
    }
}
