//! `rip-netcheck`: offline evaluation of NNUE networks on a held-out test set (Matt-Magie step 114,
//! roadmap `task.md` section 9, M1).
//!
//! The networks are evaluated with the engine's own inference (`NNUEService::evaluate`), so a
//! score here is bit for bit what the search sees. The width is fixed at compile time: a binary
//! built with `--features hidden256` reads 256-neuron networks, the default build 512-neuron ones,
//! and the loader refuses a file of the other width.
//!
//! - `record`: one line of the test set, `fen | score | result`, both from White's point of view;
//! - `groups`: the material configurations a position is counted under;
//! - `metrics`: the losses, summed per group and merged across threads.

pub mod dedup;
pub mod groups;
pub mod metrics;
pub mod record;
pub mod runner;

/// Centipawn scale of the sigmoid that turns a score into a win probability; the trainer's
/// `--scale` (400) and the scale of every network in `nnue_nets/`.
pub const EVAL_SCALE: f64 = 400.0;
