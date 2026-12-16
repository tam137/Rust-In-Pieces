//! Configuration of the NNUE trainer: the fixed network layout the engine expects, the
//! command-line interface and the size check of the quantised output.
//!
//! Everything here is independent of bullet, so it is unit tested without a GPU.

/// Piece-square inputs per king bucket: 64 squares x 6 piece types x 2 colours.
pub const INPUT_SIZE: usize = 768;

/// The 10 king buckets of every network so far, on the half board (files a-d, rank 1 first); the
/// board is mirrored when the king stands on files e-h. Must match `src/nnue_service.rs` and
/// `king_buckets.txt` (row `current`).
#[rustfmt::skip]
pub const KING_LAYOUT_10: [usize; 32] = [
    0, 1, 2, 3,
    4, 4, 5, 5,
    6, 6, 6, 6,
    7, 7, 7, 7,
    8, 8, 8, 8,
    8, 8, 8, 8,
    9, 9, 9, 9,
    9, 9, 9, 9,
];

/// Roadmap 9.7: 16 king buckets, each inside one bucket of [`KING_LAYOUT_10`] - rank 2 by file pair,
/// ranks 3 and 4 by wing, rank 5 and rank 6 apart, ranks 7-8 by wing (row `k16` of
/// `king_buckets.txt`; split chosen by the census of r9mix, smallest bucket 0.61 % of all kings).
#[rustfmt::skip]
pub const KING_LAYOUT_16: [usize; 32] = [
     0,  1,  2,  3,
     4,  5,  6,  7,
     8,  8,  9,  9,
    10, 10, 11, 11,
    12, 12, 12, 12,
    13, 13, 13, 13,
    14, 14, 15, 15,
    14, 14, 15, 15,
];

/// The king buckets this build trains: [`KING_LAYOUT_10`], or [`KING_LAYOUT_16`] with the feature
/// `king-buckets-16`.
#[cfg(not(feature = "king-buckets-16"))]
pub const BUCKET_LAYOUT: [usize; 32] = KING_LAYOUT_10;
#[cfg(feature = "king-buckets-16")]
pub const BUCKET_LAYOUT: [usize; 32] = KING_LAYOUT_16;

/// Number of distinct king buckets in [`BUCKET_LAYOUT`].
pub const INPUT_BUCKETS: usize = if cfg!(feature = "king-buckets-16") { 16 } else { 10 };

#[cfg(all(feature = "king-buckets-16", feature = "queen-buckets"))]
compile_error!("the features king-buckets-16 and queen-buckets cannot be combined yet");
#[cfg(all(feature = "layer-stack", feature = "queen-buckets"))]
compile_error!("the features layer-stack and queen-buckets cannot be combined");

/// Roadmap 9.5: with the feature `layer-stack` every output bucket has a stack of its own,
/// `2 x HIDDEN -> STACK_L1 -> SCReLU -> STACK_L2 -> SCReLU -> 1`, instead of one output neuron.
pub const LAYER_STACK: bool = cfg!(feature = "layer-stack");
/// Neurons of the first stack layer (`l1`), per output bucket: 16, or 8 with the feature
/// `stack-l1-8`.
pub const STACK_L1: usize = if cfg!(feature = "stack-l1-8") { 8 } else { 16 };
/// With `stack-l1-8`, the bound on the first stack layer's float weights: `QB * 0.98` rounds to at
/// most 63 in the file, so the engine may add two `maddubs` products (each at most `2 * 127 * 63`)
/// in 16 bits without overflow. `None` leaves the layer unbounded, as in the 16-neuron networks.
pub const STACK_L1_WEIGHT_CLIP: Option<f32> = if cfg!(feature = "stack-l1-8") { Some(0.98) } else { None };
/// Neurons of the second stack layer (`l2`), per output bucket.
pub const STACK_L2: usize = 32;

/// Output buckets: 8 by piece count, `(pieces - 2) / 4`; 12 with the feature `queen-buckets`
/// (roadmap 9.2), see [`output_bucket`]. Must match `src/nnue_service.rs`.
/// With `endgame-buckets` (roadmap 9.2b) 16.
pub const OUTPUT_BUCKETS: usize = if cfg!(feature = "endgame-buckets") {
    16
} else if cfg!(feature = "queen-buckets") {
    12
} else {
    8
};

/// The output bucket of a position with `pieces` pieces (kings and pawns included) and, with the
/// feature `queen-buckets`, whether a queen of either side is on the board: buckets 2-5 (10-25
/// pieces, the only ones where both halves hold at least 2 % of the training data) move to 8-11
/// with a queen. Identical to the engine's `nnue_service::output_bucket`; both are checked against
/// `output_bucket_fens.txt`.
///
/// With `endgame-buckets` bucket 1 (6-9 pieces) is split by material type: rooks and minor pieces
/// stay 1, rooks only 12, minor pieces only 13, pawns only 14, any queen 15.
pub const fn output_bucket(pieces: u32, queens: bool, rooks: bool, minors: bool) -> usize {
    let by_count = (pieces.saturating_sub(2) / 4) as usize;
    let by_count = if by_count < 8 { by_count } else { 7 };
    if cfg!(feature = "endgame-buckets") && by_count == 1 {
        return if queens {
            15
        } else if rooks && minors {
            1
        } else if rooks {
            12
        } else if minors {
            13
        } else {
            14
        };
    }
    if cfg!(feature = "queen-buckets") && queens && by_count >= 2 && by_count <= 5 {
        8 + by_count - 2
    } else {
        by_count
    }
}

/// [`output_bucket`] of a bullet `ChessBoard` record: occupancy and its 4-bit pieces in
/// occupancy order (colour << 3 | type, type 0..5 = P N B R Q K, for both colours).
pub fn record_bucket(occ: u64, pcs: &[u8; 16]) -> usize {
    let pieces = occ.count_ones();
    let mut types = 0u8;
    for i in 0..pieces as usize {
        types |= 1 << ((pcs[i / 2] >> (4 * (i & 1))) & 0b111);
    }
    output_bucket(pieces, types & 1 << 4 != 0, types & 1 << 3 != 0, types & 0b110 != 0)
}

/// Quantisation of the feature transformer (weights and biases).
pub const QA: i16 = 255;
/// Quantisation of the output weights.
pub const QB: i16 = 64;

/// Hidden neurons per perspective of the network the engine loads by default (512 since
/// v0.60.0-NNUE; 256 with the engine's Cargo feature `hidden256`).
pub const DEFAULT_HIDDEN: usize = 512;
/// Centipawns per sigmoid unit; every search margin of the engine is calibrated on 400.
pub const DEFAULT_EVAL_SCALE: f32 = 400.0;
/// Share of the game result in the training target.
pub const DEFAULT_WDL: f32 = 0.5;
/// Positions per batch.
pub const BATCH_SIZE: usize = 16_384;
/// Batches per superbatch: 6104 x 16384 is about 100 M positions.
pub const DEFAULT_BATCHES_PER_SUPERBATCH: usize = 6104;
/// Initial learning rate of the cosine schedule.
pub const INITIAL_LR: f32 = 0.001;
/// Factor from the initial to the final learning rate (0.3^5).
pub const FINAL_LR_FACTOR: f32 = 0.002_43; // 0.3^5
/// File sizes of quantised networks are padded to this many bytes.
pub const FILE_ALIGNMENT: usize = 64;

/// Number of king buckets used by a layout: the largest bucket index plus one.
pub fn bucket_count(layout: &[usize]) -> usize {
    layout.iter().max().map_or(0, |&max| max + 1)
}

/// Size in bytes of `quantised.bin` for a given hidden size: i16 values
/// `l0w l0b l1w l1b`, padded to [`FILE_ALIGNMENT`].
pub fn expected_quantised_bytes(hidden: usize) -> usize {
    quantised_bytes(hidden, INPUT_BUCKETS)
}

/// Size in bytes of a quantised network with `input_buckets` king buckets and this build's output
/// buckets.
pub fn quantised_bytes(hidden: usize, input_buckets: usize) -> usize {
    (input_buckets * INPUT_SIZE * hidden * size_of::<i16>() // l0w (factoriser merged in)
        + tail_bytes(hidden))
    .next_multiple_of(FILE_ALIGNMENT)
}

/// Bytes after the feature-transformer weights, without the file padding: `l0b` and the output
/// side. One output neuron per bucket: `l1w l1b` as i16. With `layer-stack` (roadmap 9.5): `l1w`
/// as i16 (bucket-major, `STACK_L1` rows of `2 x hidden` per bucket), then `l1b l2w l2b l3w l3b`
/// as f32, every weight matrix row-major by output neuron.
pub fn tail_bytes(hidden: usize) -> usize {
    let l0b = hidden * size_of::<i16>();
    if LAYER_STACK {
        let l1w = OUTPUT_BUCKETS * STACK_L1 * 2 * hidden * size_of::<i16>();
        let floats = OUTPUT_BUCKETS * (STACK_L1 + STACK_L2 * STACK_L1 + STACK_L2 + STACK_L2 + 1);
        l0b + l1w + floats * size_of::<f32>()
    } else {
        l0b + (OUTPUT_BUCKETS * 2 * hidden + OUTPUT_BUCKETS) * size_of::<i16>()
    }
}

/// Roadmap 9.7: the 10-bucket network `bytes` as a 16-bucket one ([`KING_LAYOUT_16`]): every new
/// king bucket gets the feature-transformer weights of the old bucket it lies in, everything after
/// them (biases and output layer) is kept. A king square selects the same weights in both, so the
/// 16-bucket network evaluates every position exactly as the original.
pub fn expand_king_buckets(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let hidden = (1..=8192)
        .find(|&h| quantised_bytes(h, 10) == bytes.len())
        .ok_or_else(|| format!("{} bytes is no 10-king-bucket network size", bytes.len()))?;
    let block = INPUT_SIZE * hidden * size_of::<i16>();
    let tail = tail_bytes(hidden);
    let mut out = Vec::with_capacity(quantised_bytes(hidden, 16));
    for bucket in 0..16 {
        let square = KING_LAYOUT_16.iter().position(|&b| b == bucket).expect("every bucket is used");
        let parent = KING_LAYOUT_10[square];
        out.extend_from_slice(&bytes[parent * block..(parent + 1) * block]);
    }
    out.extend_from_slice(&bytes[10 * block..10 * block + tail]);
    out.resize(quantised_bytes(hidden, 16), 0);
    Ok(out)
}

/// Everything one training run needs.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    /// Shuffled bullet data files (binary `.data`); read in sequence, repeated as needed.
    pub data: Vec<String>,
    /// Last superbatch of the run.
    pub superbatches: usize,
    /// First superbatch (greater than 1 when resuming).
    pub start_superbatch: usize,
    pub batches_per_superbatch: usize,
    /// Checkpoint directory to resume from (weights and optimiser state).
    pub resume: Option<String>,
    /// Weights file to start from (weights only, fresh optimiser state).
    pub load_weights: Option<String>,
    /// Network id; checkpoints are written to `<output_dir>/<name>-<superbatch>/`.
    pub name: String,
    pub output_dir: String,
    pub wdl: f32,
    pub hidden: usize,
    pub eval_scale: f32,
    /// CPU threads of the data loader.
    pub threads: usize,
    /// Save a checkpoint every this many superbatches (and always at the end).
    pub save_rate: usize,
    /// Step 131: weight `lambda` of the sparsity penalty, `lambda` times the mean SCReLU activation of
    /// the first stack layer's `2 x hidden` inputs, added to the loss. Zero (the default) builds no
    /// penalty, so the graph is exactly the one without the option. Needs `layer-stack`.
    pub stack_sparsity: f32,
    /// Step 139: learning rate at the start of the cosine schedule; the schedule ends at this value
    /// times `FINAL_LR_FACTOR`. Lower than `INITIAL_LR` for fine-tuning a trained network.
    pub initial_lr: f32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            data: Vec::new(),
            superbatches: 0,
            start_superbatch: 1,
            batches_per_superbatch: DEFAULT_BATCHES_PER_SUPERBATCH,
            resume: None,
            load_weights: None,
            name: "suprah".to_string(),
            output_dir: "checkpoints".to_string(),
            wdl: DEFAULT_WDL,
            hidden: DEFAULT_HIDDEN,
            eval_scale: DEFAULT_EVAL_SCALE,
            threads: 4,
            save_rate: 10,
            stack_sparsity: 0.0,
            initial_lr: INITIAL_LR,
        }
    }
}

impl Config {
    /// Directory of the checkpoint written after the last superbatch.
    pub fn final_checkpoint_dir(&self) -> String {
        format!("{}/{}-{}", self.output_dir, self.name, self.superbatches)
    }

    /// Learning rate at the end of the cosine schedule.
    pub fn final_lr(&self) -> f32 {
        self.initial_lr * FINAL_LR_FACTOR
    }
}

/// Result of parsing the command line.
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    Train(Config),
    /// Print the trainer's evaluation of reference positions for a checkpoint; no training.
    Evaluate(EvalRequest),
    /// Widen a quantised network with zero neurons (`pad <in> <out> --to <N>`); no training.
    Pad(PadRequest),
    /// Expand a 10-king-bucket network to 16 identical-evaluating buckets (`expand-kings <in> <out>`).
    ExpandKings { input: String, output: String },
    /// Print the size of `quantised.bin` for a hidden size (`expected-size <N>`); no training.
    ExpectedSize(usize),
    Help,
}

/// Widening of a quantised network (`pad`).
#[derive(Debug, Clone, PartialEq)]
pub struct PadRequest {
    pub input: String,
    pub output: String,
    /// Hidden neurons per perspective of the output; the input's width follows from its size.
    pub to: usize,
}

/// Hidden size of a quantised network of `bytes` bytes, if any width gives exactly that size.
/// Every neuron adds more than [`FILE_ALIGNMENT`] bytes, so the width is unique.
pub fn hidden_size_of(bytes: usize) -> Option<usize> {
    (1..=8192).find(|&hidden| expected_quantised_bytes(hidden) == bytes)
}

/// The network `bytes` widened to `to` hidden neurons per perspective: every row of the feature
/// transformer, its bias row and every output row (per bucket and perspective) keeps its values
/// and gains zeros. The new neurons have zero weights and bias, so SCReLU gives 0 and their output
/// weights add nothing: the wider network evaluates every position exactly as the original.
/// The output biases are kept; the file is padded to [`FILE_ALIGNMENT`] as the trainer saves it.
pub fn pad_network(bytes: &[u8], to: usize) -> Result<Vec<u8>, String> {
    if LAYER_STACK {
        return Err("pad does not support layer-stack networks".to_string());
    }
    let from = hidden_size_of(bytes.len())
        .ok_or_else(|| format!("{} bytes is no quantised network size", bytes.len()))?;
    if to < from {
        return Err(format!("cannot narrow a network from {from} to {to} hidden neurons"));
    }
    let values: Vec<i16> = bytes
        .chunks_exact(2)
        .map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    let rows = INPUT_BUCKETS * INPUT_SIZE + 1 + OUTPUT_BUCKETS * 2;
    let mut padded = Vec::with_capacity(expected_quantised_bytes(to) / 2);
    for row in values[..rows * from].chunks_exact(from) {
        padded.extend_from_slice(row);
        padded.resize(padded.len() + to - from, 0);
    }
    padded.extend_from_slice(&values[rows * from..rows * from + OUTPUT_BUCKETS]);
    let mut out: Vec<u8> = padded.iter().flat_map(|v| v.to_le_bytes()).collect();
    out.resize(expected_quantised_bytes(to), 0);
    Ok(out)
}

/// Evaluation of reference positions with a trained checkpoint (`--eval-fens`).
#[derive(Debug, Clone, PartialEq)]
pub struct EvalRequest {
    /// Checkpoint directory (`--resume`).
    pub checkpoint: String,
    /// File with one FEN per line; empty lines and lines starting with `#` are skipped.
    pub fens: String,
    pub hidden: usize,
    pub eval_scale: f32,
}

/// FENs of a reference file: trimmed, without empty lines and `#` comments.
pub fn reference_fens(text: &str) -> Vec<&str> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect()
}

/// One output line: the FEN and the score in centipawns from the side to move's point of view.
pub fn format_reference_line(fen: &str, raw_output: f32, eval_scale: f32) -> String {
    format!("{fen} | {:.2}", raw_output * eval_scale)
}

/// Parses the arguments after the program name. Unknown options, missing or malformed values
/// and inconsistent settings are errors; nothing is silently replaced by a default.
pub fn parse_args(args: &[String]) -> Result<Command, String> {
    match args.first().map(String::as_str) {
        Some("pad") => return parse_pad(&args[1..]).map(Command::Pad),
        Some("expand-kings") => {
            return match &args[1..] {
                [input, output] if !input.starts_with('-') && !output.starts_with('-') => {
                    Ok(Command::ExpandKings { input: input.clone(), output: output.clone() })
                }
                _ => Err("usage: expand-kings <input 10-bucket quantised.bin> <output>".to_string()),
            };
        }
        Some("expected-size") => {
            return match &args[1..] {
                [hidden] => match number::<usize>("expected-size", hidden)? {
                    0 => Err("expected-size: the hidden size must be at least 1".to_string()),
                    hidden => Ok(Command::ExpectedSize(hidden)),
                },
                _ => Err("usage: expected-size <hidden>".to_string()),
            };
        }
        _ => {}
    }
    let mut cfg = Config::default();
    let mut eval_fens = None;
    let mut iter = args.iter();

    while let Some(option) = iter.next() {
        if matches!(option.as_str(), "-h" | "--help") {
            return Ok(Command::Help);
        }
        let value = iter
            .next()
            .ok_or_else(|| format!("option {option} needs a value"))?;
        match option.as_str() {
            "-d" | "--data" => cfg.data.push(value.clone()),
            "-s" | "--superbatches" => cfg.superbatches = number(option, value)?,
            "--start" => cfg.start_superbatch = number(option, value)?,
            "--batches-per-superbatch" => cfg.batches_per_superbatch = number(option, value)?,
            "--resume" => cfg.resume = Some(value.clone()),
            "--load-weights" => cfg.load_weights = Some(value.clone()),
            "-n" | "--name" => cfg.name = value.clone(),
            "-o" | "--output-dir" => cfg.output_dir = value.clone(),
            "--wdl" => cfg.wdl = number(option, value)?,
            "--hidden" => cfg.hidden = number(option, value)?,
            "--scale" => cfg.eval_scale = number(option, value)?,
            "-t" | "--threads" => cfg.threads = number(option, value)?,
            "--save-rate" => cfg.save_rate = number(option, value)?,
            "--stack-sparsity" => cfg.stack_sparsity = number(option, value)?,
            "--lr" => cfg.initial_lr = number(option, value)?,
            "--eval-fens" => eval_fens = Some(value.clone()),
            _ => return Err(format!("unknown option {option}")),
        }
    }

    if let Some(fens) = eval_fens {
        return evaluation_request(cfg, fens).map(Command::Evaluate);
    }

    validate(&cfg)?;
    Ok(Command::Train(cfg))
}

fn parse_pad(args: &[String]) -> Result<PadRequest, String> {
    const PAD_USAGE: &str = "usage: pad <input quantised.bin> <output> --to <hidden>";
    let mut files = Vec::new();
    let mut to = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--to" {
            let value = iter.next().ok_or("option --to needs a value")?;
            to = Some(number::<usize>(arg, value)?);
        } else if arg.starts_with('-') {
            return Err(format!("pad: unknown option {arg}"));
        } else {
            files.push(arg.clone());
        }
    }
    match (files.as_slice(), to) {
        ([input, output], Some(to)) if to > 0 => Ok(PadRequest {
            input: input.clone(),
            output: output.clone(),
            to,
        }),
        _ => Err(PAD_USAGE.to_string()),
    }
}

fn evaluation_request(cfg: Config, fens: String) -> Result<EvalRequest, String> {
    let checkpoint = cfg
        .resume
        .ok_or("--eval-fens needs the checkpoint to evaluate (--resume)")?;
    if cfg.load_weights.is_some() {
        return Err(
            "--eval-fens takes the checkpoint from --resume, not --load-weights".to_string(),
        );
    }
    if cfg.hidden == 0 || cfg.eval_scale <= 0.0 {
        return Err("--hidden must be at least 1 and --scale positive".to_string());
    }
    Ok(EvalRequest {
        checkpoint,
        fens,
        hidden: cfg.hidden,
        eval_scale: cfg.eval_scale,
    })
}

fn number<T: std::str::FromStr>(option: &str, value: &str) -> Result<T, String> {
    value
        .parse()
        .map_err(|_| format!("option {option}: invalid value {value:?}"))
}

fn validate(cfg: &Config) -> Result<(), String> {
    if cfg.data.is_empty() {
        return Err("no training data given (--data)".to_string());
    }
    if cfg.superbatches == 0 {
        return Err("--superbatches must be at least 1".to_string());
    }
    if cfg.start_superbatch == 0 || cfg.start_superbatch > cfg.superbatches {
        return Err("--start must lie between 1 and --superbatches".to_string());
    }
    if !(0.0..=1.0).contains(&cfg.wdl) {
        return Err("--wdl must lie in [0, 1]".to_string());
    }
    if cfg.eval_scale <= 0.0 {
        return Err("--scale must be positive".to_string());
    }
    if cfg.hidden == 0 || cfg.batches_per_superbatch == 0 || cfg.threads == 0 || cfg.save_rate == 0
    {
        return Err(
            "--hidden, --batches-per-superbatch, --threads and --save-rate must be at least 1"
                .to_string(),
        );
    }
    if cfg.resume.is_some() && cfg.load_weights.is_some() {
        return Err("--resume and --load-weights exclude each other".to_string());
    }
    if !(cfg.stack_sparsity.is_finite() && cfg.stack_sparsity >= 0.0) {
        return Err("--stack-sparsity must be a finite number >= 0".to_string());
    }
    if !(cfg.initial_lr.is_finite() && cfg.initial_lr > 0.0) {
        return Err("--lr must be a finite number > 0".to_string());
    }
    if cfg.stack_sparsity > 0.0 && !LAYER_STACK {
        return Err("--stack-sparsity acts on the layer stack and needs the feature layer-stack".to_string());
    }
    Ok(())
}

/// Command-line help.
pub const USAGE: &str = "\
Suprah NNUE trainer (bullet)

Usage: suprah-nnue-trainer --data <FILE> --superbatches <N> [OPTIONS]
       suprah-nnue-trainer pad <IN> <OUT> --to <N>   Widen a quantised network with zero neurons
                                                      (evaluates exactly as IN; no training)
       suprah-nnue-trainer expand-kings <IN> <OUT>  Expand a 10-king-bucket network to the 16 buckets
                                                      of 9.7 (evaluates exactly as IN; no training)
       suprah-nnue-trainer expected-size <N>         Print the size of quantised.bin for N neurons

Options:
  -d, --data <FILE>                 Shuffled bullet data file; repeat for several files
  -s, --superbatches <N>            Last superbatch of the run
      --start <N>                   First superbatch, > 1 when resuming [default: 1]
      --batches-per-superbatch <N>  Batches of 16384 positions per superbatch [default: 6104]
      --resume <DIR>                Checkpoint directory: weights and optimiser state
      --load-weights <FILE>         Weights only, fresh optimiser state
  -n, --name <NAME>                 Network id [default: suprah]
  -o, --output-dir <DIR>            Checkpoint directory, created if missing [default: checkpoints]
      --wdl <X>                     Share of the game result in the target [default: 0.5]
      --hidden <N>                  Hidden neurons per perspective [default: 512]
      --scale <X>                   Evaluation scale in centipawns [default: 400]
  -t, --threads <N>                 Data loader threads [default: 4]
      --save-rate <N>               Checkpoint every N superbatches [default: 10]
      --lr <X>                      Learning rate at the start of the cosine schedule, which ends
                                    at X times 0.3^5 (lower for fine-tuning) [default: 0.001]
      --stack-sparsity <X>          Add X times the mean SCReLU activation of the stack inputs to
                                    the loss (layer-stack only); 0 = no penalty [default: 0]
      --eval-fens <FILE>            Evaluate the FENs of FILE with the checkpoint given by
                                    --resume and print `fen | centipawns (side to move)`;
                                    no training (reference for the engine's NNUE tests)
  -h, --help                        Show this help

The engine loads networks with scale 400 and 512 hidden neurons, or 256 when built with the Cargo
feature `hidden256`; other values need engine changes.
";

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn train(list: &[&str]) -> Config {
        match parse_args(&args(list)) {
            Ok(Command::Train(cfg)) => cfg,
            other => panic!("expected a training config, got {other:?}"),
        }
    }

    #[test]
    fn layout_has_its_bucket_count() {
        assert_eq!(bucket_count(&BUCKET_LAYOUT), INPUT_BUCKETS);
        assert_eq!(bucket_count(&KING_LAYOUT_10), 10);
        assert_eq!(bucket_count(&KING_LAYOUT_16), 16);
    }

    /// Roadmap 9.7: both layouts equal the list shared with the engine (`king_buckets.txt`).
    #[test]
    fn king_layouts_match_the_list_shared_with_the_engine() {
        let text = include_str!("../king_buckets.txt");
        let row = |name: &str| -> Vec<usize> {
            let line = text.lines().find(|l| l.starts_with(&format!("{name} |"))).expect(name);
            line.split('|').nth(1).unwrap().split_whitespace().map(|v| v.parse().unwrap()).collect()
        };
        assert_eq!(row("current"), KING_LAYOUT_10.to_vec());
        assert_eq!(row("k16"), KING_LAYOUT_16.to_vec());
    }

    /// Every 16-layout bucket lies inside exactly one 10-layout bucket, and all 16 are used.
    #[test]
    fn the_16_king_buckets_refine_the_10() {
        for bucket in 0..16 {
            let parents: std::collections::BTreeSet<usize> =
                (0..32).filter(|&sq| KING_LAYOUT_16[sq] == bucket).map(|sq| KING_LAYOUT_10[sq]).collect();
            assert_eq!(parents.len(), 1, "bucket {bucket} spans {parents:?}");
        }
    }

    #[test]
    fn expanding_the_king_buckets_copies_each_parent_bucket() {
        let hidden = 32;
        let values = quantised_bytes(hidden, 10) / 2;
        let original: Vec<u8> = (0..values).flat_map(|i| ((i % 30_000) as i16 + 1).to_le_bytes()).collect();
        let expanded = expand_king_buckets(&original).unwrap();
        assert_eq!(expanded.len(), quantised_bytes(hidden, 16));
        let block = INPUT_SIZE * hidden;
        for square in 0..32 {
            let (new, old) = (KING_LAYOUT_16[square], KING_LAYOUT_10[square]);
            for i in [0, 1, block / 2, block - 1] {
                assert_eq!(i16_at(&expanded, new * block + i), i16_at(&original, old * block + i), "square {square}");
            }
        }
        let tail = tail_bytes(hidden) / 2;
        for i in 0..tail {
            assert_eq!(i16_at(&expanded, 16 * block + i), i16_at(&original, 10 * block + i), "tail {i}");
        }
        assert!(expanded[2 * (16 * block + tail)..].iter().all(|&b| b == 0), "file padding");
        assert!(expand_king_buckets(&[0u8; 100]).is_err());
    }

    #[test]
    fn expand_kings_is_parsed() {
        assert_eq!(
            parse_args(&args(&["expand-kings", "a.bin", "b.bin"])),
            Ok(Command::ExpandKings { input: "a.bin".into(), output: "b.bin".into() })
        );
        for bad in [&["expand-kings", "a.bin"][..], &["expand-kings", "a.bin", "b.bin", "c.bin"], &["expand-kings", "a.bin", "--x"]] {
            assert!(parse_args(&args(bad)).is_err(), "accepted {bad:?}");
        }
    }

    /// File size of a 256-neuron network: 8 buckets (every release up to v0.55.0-NNUE), or 12 with
    /// `queen-buckets`.
    const SIZE_256: usize = if cfg!(feature = "stack-l1-8") {
        4_008_768
    } else if LAYER_STACK && cfg!(feature = "king-buckets-16") {
        6_442_048
    } else if LAYER_STACK {
        4_082_752
    } else if cfg!(feature = "king-buckets-16") {
        6_300_224
    } else if cfg!(feature = "endgame-buckets") {
        3_949_120
    } else if cfg!(feature = "queen-buckets") {
        3_945_024
    } else {
        3_940_928
    };

    #[test]
    fn quantised_size_of_the_current_network() {
        assert_eq!(expected_quantised_bytes(256), SIZE_256);
        // 512 neurons: the engine's `quantised.bin`, or the 12-bucket `quantised_qb.bin`.
        let size_512 = if cfg!(feature = "stack-l1-8") {
            8_006_976
        } else if LAYER_STACK && cfg!(feature = "king-buckets-16") {
            12_865_088
        } else if LAYER_STACK {
            8_146_496
        } else if cfg!(feature = "king-buckets-16") {
            12_600_384
        } else if cfg!(feature = "endgame-buckets") {
            7_898_176
        } else if cfg!(feature = "queen-buckets") {
            7_889_984
        } else {
            7_881_792
        };
        assert_eq!(expected_quantised_bytes(512), size_512);
    }

    #[test]
    fn the_first_stack_layer_bound_fits_two_maddubs_products_in_16_bits() {
        if let Some(clip) = STACK_L1_WEIGHT_CLIP {
            let largest = (clip * QB as f32).round() as i32;
            assert!(largest <= 63, "{largest}");
            assert!(2 * (2 * 127 * largest) <= i16::MAX as i32);
        }
    }

    #[test]
    fn quantised_size_is_aligned_and_grows_with_width() {
        for hidden in [32, 256, 512, 768, 1024] {
            assert_eq!(expected_quantised_bytes(hidden) % FILE_ALIGNMENT, 0);
        }
        let raw_512 = 2 * (INPUT_BUCKETS * INPUT_SIZE * 512) + tail_bytes(512);
        assert!(expected_quantised_bytes(512) >= raw_512);
        assert!(expected_quantised_bytes(512) < raw_512 + FILE_ALIGNMENT);
    }

    #[test]
    fn minimal_arguments_use_the_n1_defaults() {
        let cfg = train(&["--data", "a.data", "--superbatches", "8"]);
        assert_eq!(cfg.data, vec!["a.data".to_string()]);
        assert_eq!(cfg.superbatches, 8);
        assert_eq!(cfg.start_superbatch, 1);
        assert_eq!(cfg.hidden, 512);
        assert_eq!(cfg.eval_scale, 400.0);
        assert_eq!(cfg.wdl, 0.5);
        assert_eq!(cfg.batches_per_superbatch, 6104);
    }

    #[test]
    fn all_options_are_parsed() {
        let cfg = train(&[
            "-d",
            "a.data",
            "--data",
            "b.data",
            "-s",
            "40",
            "--start",
            "11",
            "--resume",
            "ck/n1-10",
            "-n",
            "n1",
            "--output-dir",
            "nets",
            "--wdl",
            "0.3",
            "--hidden",
            "512",
            "--scale",
            "400",
            "-t",
            "6",
            "--save-rate",
            "5",
            "--batches-per-superbatch",
            "100",
        ]);
        assert_eq!(cfg.data, vec!["a.data".to_string(), "b.data".to_string()]);
        assert_eq!((cfg.superbatches, cfg.start_superbatch), (40, 11));
        assert_eq!(cfg.resume.as_deref(), Some("ck/n1-10"));
        assert_eq!((cfg.name.as_str(), cfg.output_dir.as_str()), ("n1", "nets"));
        assert_eq!(
            (cfg.wdl, cfg.hidden, cfg.threads, cfg.save_rate),
            (0.3, 512, 6, 5)
        );
        assert_eq!(cfg.batches_per_superbatch, 100);
        assert_eq!(cfg.final_checkpoint_dir(), "nets/n1-40");
    }

    #[test]
    fn eval_fens_needs_a_checkpoint_and_no_schedule() {
        let request = match parse_args(&args(&["--eval-fens", "ref.txt", "--resume", "ck/n1-8"])) {
            Ok(Command::Evaluate(request)) => request,
            other => panic!("expected an evaluation request, got {other:?}"),
        };
        assert_eq!(request.fens, "ref.txt");
        assert_eq!(request.checkpoint, "ck/n1-8");
        assert_eq!((request.hidden, request.eval_scale), (512, 400.0));
        assert!(parse_args(&args(&["--eval-fens", "ref.txt"])).is_err());
        assert!(
            parse_args(&args(&[
                "--eval-fens",
                "ref.txt",
                "--load-weights",
                "w.bin"
            ]))
            .is_err()
        );
    }

    #[test]
    fn reference_files_skip_comments_and_blank_lines() {
        let text =
            "# header\n\n  4k3/8/8/8/8/8/8/3QK3 w - - 0 1  \n# note\n8/8/8/8/8/8/8/K6k b - - 0 1\n";
        assert_eq!(
            reference_fens(text),
            vec![
                "4k3/8/8/8/8/8/8/3QK3 w - - 0 1",
                "8/8/8/8/8/8/8/K6k b - - 0 1"
            ]
        );
    }

    #[test]
    fn reference_lines_carry_centipawns_for_the_side_to_move() {
        assert_eq!(
            format_reference_line("8/8/8/8/8/8/8/K6k b - - 0 1", 0.25, 400.0),
            "8/8/8/8/8/8/8/K6k b - - 0 1 | 100.00"
        );
        assert_eq!(format_reference_line("x", -1.5, 400.0), "x | -600.00");
    }

    #[test]
    fn help_is_recognised() {
        assert_eq!(parse_args(&args(&["--help"])), Ok(Command::Help));
        assert_eq!(parse_args(&args(&["-h"])), Ok(Command::Help));
    }

    #[test]
    fn stack_sparsity_defaults_to_zero_and_is_parsed() {
        assert_eq!(train(&["--data", "a.data", "-s", "8"]).stack_sparsity, 0.0);
        let with = parse_args(&args(&["--data", "a.data", "-s", "8", "--stack-sparsity", "0.0003"]));
        if LAYER_STACK {
            match with {
                Ok(Command::Train(cfg)) => assert_eq!(cfg.stack_sparsity, 0.0003),
                other => panic!("expected a training config, got {other:?}"),
            }
        } else {
            assert!(with.is_err(), "the penalty acts on the stack inputs and needs layer-stack");
        }
    }

    #[test]
    fn a_negative_or_non_finite_stack_sparsity_is_rejected() {
        for value in ["-0.001", "NaN", "inf"] {
            assert!(
                parse_args(&args(&["--data", "a.data", "-s", "8", "--stack-sparsity", value])).is_err(),
                "{value}"
            );
        }
    }

    #[test]
    fn invalid_input_is_rejected() {
        let bad: [&[&str]; 10] = [
            &["--superbatches", "8"],                           // no data
            &["--data", "a.data"],                              // no superbatches
            &["--data", "a.data", "-s", "eight"],               // not a number
            &["--data", "a.data", "-s", "8", "--wdl", "1.5"],   // wdl outside [0, 1]
            &["--data", "a.data", "-s", "8", "--start", "9"],   // start after end
            &["--data", "a.data", "-s", "8", "--hidden", "0"],  // empty layer
            &["--data", "a.data", "-s", "8", "--unknown", "1"], // unknown option
            &["--data", "a.data", "-s"],                        // missing value
            &[
                "--data",
                "a.data",
                "-s",
                "8",
                "--resume",
                "x",
                "--load-weights",
                "y",
            ], // both
            &["--data", "a.data", "-s", "8", "--save-rate", "0"], // never saves
        ];
        for case in bad {
            assert!(parse_args(&args(case)).is_err(), "accepted {case:?}");
        }
    }

    /// A synthetic network of `hidden` neurons whose every value is distinct and non-zero.
    #[cfg(not(feature = "layer-stack"))]
    fn numbered_network(hidden: usize) -> Vec<u8> {
        let values = INPUT_BUCKETS * INPUT_SIZE * hidden + hidden + OUTPUT_BUCKETS * 2 * hidden + OUTPUT_BUCKETS;
        let mut bytes: Vec<u8> = (0..values)
            .flat_map(|i| ((i % 30_000) as i16 + 1).to_le_bytes())
            .collect();
        bytes.resize(expected_quantised_bytes(hidden), 0);
        bytes
    }

    fn i16_at(bytes: &[u8], index: usize) -> i16 {
        i16::from_le_bytes([bytes[2 * index], bytes[2 * index + 1]])
    }

    #[test]
    fn the_hidden_size_follows_from_the_file_size() {
        assert_eq!(hidden_size_of(SIZE_256), Some(256));
        assert_eq!(hidden_size_of(expected_quantised_bytes(512)), Some(512));
        assert_eq!(hidden_size_of(SIZE_256 + 64), None);
    }

    #[test]
    #[cfg(not(feature = "layer-stack"))]
    fn padding_keeps_every_value_and_adds_zero_neurons() {
        let (from, to) = (32, 64);
        let original = numbered_network(from);
        let padded = pad_network(&original, to).unwrap();
        assert_eq!(padded.len(), expected_quantised_bytes(to));
        let rows = INPUT_BUCKETS * INPUT_SIZE + 1 + OUTPUT_BUCKETS * 2;
        for row in 0..rows {
            for neuron in 0..to {
                let got = i16_at(&padded, row * to + neuron);
                if neuron < from {
                    assert_eq!(got, i16_at(&original, row * from + neuron), "row {row} neuron {neuron}");
                } else {
                    assert_eq!(got, 0, "row {row} neuron {neuron} must be zero");
                }
            }
        }
        for bucket in 0..OUTPUT_BUCKETS {
            assert_eq!(i16_at(&padded, rows * to + bucket), i16_at(&original, rows * from + bucket), "bias {bucket}");
        }
        assert!(padded[2 * (rows * to + OUTPUT_BUCKETS)..].iter().all(|&b| b == 0), "file padding");
    }

    #[test]
    #[cfg(not(feature = "layer-stack"))]
    fn padding_to_the_same_width_is_the_identity() {
        let original = numbered_network(32);
        assert_eq!(pad_network(&original, 32).unwrap(), original);
    }

    #[test]
    #[cfg(not(feature = "layer-stack"))]
    fn padding_refuses_unknown_sizes_and_narrowing() {
        assert!(pad_network(&[0u8; 100], 512).is_err());
        assert!(pad_network(&numbered_network(64), 32).is_err());
    }

    /// Roadmap 9.5: a layer-stack network cannot be widened with zero neurons this way.
    #[test]
    #[cfg(feature = "layer-stack")]
    fn padding_refuses_layer_stack_networks() {
        assert!(pad_network(&vec![0u8; expected_quantised_bytes(32)], 64).is_err());
    }

    /// The layer-stack tail: l0b and l1w in i16, the five small tensors in f32.
    #[test]
    fn the_tail_holds_the_output_side_of_this_build() {
        let l1 = if cfg!(feature = "stack-l1-8") { 8 } else { 16 };
        let expected = if LAYER_STACK {
            2 * 512 + 2 * OUTPUT_BUCKETS * l1 * 1024 + 4 * OUTPUT_BUCKETS * (l1 + 32 * l1 + 32 + 32 + 1)
        } else {
            2 * (512 + OUTPUT_BUCKETS * 1024 + OUTPUT_BUCKETS)
        };
        assert_eq!(tail_bytes(512), expected);
    }

    #[test]
    fn pad_and_expected_size_are_parsed() {
        assert_eq!(
            parse_args(&args(&["pad", "a.bin", "b.bin", "--to", "512"])),
            Ok(Command::Pad(PadRequest { input: "a.bin".into(), output: "b.bin".into(), to: 512 }))
        );
        assert_eq!(parse_args(&args(&["expected-size", "512"])), Ok(Command::ExpectedSize(512)));
        for bad in [
            &["pad", "a.bin", "--to", "512"][..],
            &["pad", "a.bin", "b.bin"],
            &["pad", "a.bin", "b.bin", "--to", "0"],
            &["pad", "a.bin", "b.bin", "--to", "512", "--x"],
            &["expected-size"],
            &["expected-size", "0"],
            &["expected-size", "wide"],
        ] {
            assert!(parse_args(&args(bad)).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn the_learning_rate_option_sets_both_ends_of_the_schedule() {
        assert_eq!(Config::default().initial_lr, INITIAL_LR);
        let Ok(Command::Train(cfg)) = parse_args(&args(&["--data", "a.data", "-s", "60", "--lr", "2.5e-4"])) else {
            panic!("--lr 2.5e-4 rejected");
        };
        assert_eq!(cfg.initial_lr, 2.5e-4);
        assert!((cfg.final_lr() - 2.5e-4 * 0.3f32.powi(5)).abs() < 1e-12);
    }

    #[test]
    fn a_learning_rate_that_is_not_a_positive_finite_number_is_rejected() {
        for value in ["0", "-0.001", "NaN", "inf", "fast"] {
            assert!(parse_args(&args(&["--data", "a.data", "-s", "8", "--lr", value])).is_err(), "{value}");
        }
    }

    #[test]
    fn final_learning_rate_matches_the_reference_schedule() {
        let expected = 0.001 * 0.3f32.powi(5);
        assert!((Config::default().final_lr() - expected).abs() < 1e-9);
    }
}
