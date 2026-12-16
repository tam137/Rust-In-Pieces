//! Trains a Suprah NNUE network with bullet.
//!
//! Architecture (N1, the layout the engine loads):
//! `(768 x 10 king buckets, horizontally mirrored -> HIDDEN) x 2 -> 1 x 8 output buckets`,
//! SCReLU, with a 768 x HIDDEN factoriser that is merged into every king bucket on save.
//! With the feature `layer-stack` (roadmap 9.5) every output bucket selects a stack
//! `2 x HIDDEN -> 16 -> SCReLU -> 32 -> SCReLU -> 1` instead of one output neuron.
//! Quantisation and file layout match `src/nnue_service.rs`.

#[cfg(not(any(feature = "hip", feature = "cpu")))]
compile_error!("select a backend: --features hip (AMD GPU) or --features cpu (tests only)");

use bullet::{
    game::{
        inputs::{ChessBucketsMirrored, get_num_buckets},
        outputs::{MaterialCount, OutputBuckets},
    },
    nn::{
        InitSettings, Shape,
        optimiser::{AdamW, AdamWParams},
    },
    trainer::{
        save::SavedFormat,
        schedule::{TrainingSchedule, TrainingSteps, lr, wdl},
        settings::LocalSettings,
    },
    value::{ValueTrainer, ValueTrainerBuilder, loader::DirectSequentialDataLoader},
};
use suprah_nnue_trainer::{
    BATCH_SIZE, BUCKET_LAYOUT, Command, Config, EvalRequest, INPUT_BUCKETS, INPUT_SIZE,
    LAYER_STACK, OUTPUT_BUCKETS, PadRequest, QA, QB, STACK_L1, STACK_L1_WEIGHT_CLIP, STACK_L2, USAGE, expected_quantised_bytes, format_reference_line,
    pad_network, parse_args, record_bucket, reference_fens,
};
use bullet::game::formats::bulletformat::ChessBoard;

/// Output buckets with the queen axis of roadmap 9.2, and with `endgame-buckets` the endgame types
/// of 9.2b (`suprah_nnue_trainer::output_bucket`).
#[derive(Clone, Copy, Default)]
pub struct QueenBuckets;

impl OutputBuckets<ChessBoard> for QueenBuckets {
    const BUCKETS: usize = OUTPUT_BUCKETS;

    fn bucket(&self, pos: &ChessBoard) -> u8 {
        record_bucket(pos.occ(), &pos.pcs) as u8
    }
}

/// The output buckets of this build: bullet's `MaterialCount<8>` as for every network so far, or
/// [`QueenBuckets`] with the feature `queen-buckets` (and `endgame-buckets`, which it includes).
#[cfg(not(feature = "queen-buckets"))]
type Outputs = MaterialCount<OUTPUT_BUCKETS>;
#[cfg(feature = "queen-buckets")]
type Outputs = QueenBuckets;

/// Bound of the feature-transformer weights; tighter than bullet's default because the
/// factoriser is added to every bucket.
const FT_WEIGHT_CLIP: f32 = 0.99;

/// Threads of the CPU backend (feature `cpu`); one, because single-position evaluation
/// (`--eval-fens`) expects one output per device. The GPU backends ignore it.
#[cfg(feature = "cpu")]
const CPU_BACKEND_THREADS: usize = 1;

const NUM_INPUT_BUCKETS: usize = get_num_buckets(&BUCKET_LAYOUT);
const _: () = assert!(NUM_INPUT_BUCKETS == INPUT_BUCKETS);

/// The trainer for the N1 architecture with `hidden` neurons per perspective.
type Trainer = ValueTrainer<
    <AdamW as bullet::nn::optimiser::OptimiserType>::Optimiser,
    ChessBucketsMirrored,
    Outputs,
>;

/// `pad`: reads a quantised network, widens it with zero neurons and writes it.
fn pad(request: &PadRequest) {
    let result = std::fs::read(&request.input)
        .map_err(|e| format!("cannot read {}: {e}", request.input))
        .and_then(|bytes| pad_network(&bytes, request.to))
        .and_then(|padded| {
            std::fs::write(&request.output, &padded)
                .map(|()| padded.len())
                .map_err(|e| format!("cannot write {}: {e}", request.output))
        });
    match result {
        Ok(bytes) => println!("{} -> {} ({} hidden, {bytes} bytes)", request.input, request.output, request.to),
        Err(message) => {
            eprintln!("error: {message}");
            std::process::exit(1);
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cfg = match parse_args(&args) {
        Ok(Command::Train(cfg)) => cfg,
        Ok(Command::Evaluate(request)) => {
            evaluate(&request);
            return;
        }
        Ok(Command::Pad(request)) => {
            pad(&request);
            return;
        }
        Ok(Command::ExpandKings { input, output }) => {
            let result = std::fs::read(&input)
                .map_err(|e| format!("cannot read {input}: {e}"))
                .and_then(|bytes| suprah_nnue_trainer::expand_king_buckets(&bytes))
                .and_then(|expanded| {
                    std::fs::write(&output, &expanded).map_err(|e| format!("cannot write {output}: {e}"))?;
                    Ok(expanded.len())
                });
            match result {
                Ok(len) => println!("expanded {input} to 16 king buckets: {output} ({len} bytes)"),
                Err(e) => {
                    eprintln!("expand-kings: {e}");
                    std::process::exit(1);
                }
            }
            return;
        }
        Ok(Command::ExpectedSize(hidden)) => {
            println!("{}", expected_quantised_bytes(hidden));
            return;
        }
        Ok(Command::Help) => {
            print!("{USAGE}");
            return;
        }
        Err(message) => {
            eprintln!("error: {message}\n\n{USAGE}");
            std::process::exit(2);
        }
    };

    print_config(&cfg);
    if let Err(e) = std::fs::create_dir_all(&cfg.output_dir) {
        eprintln!("error: cannot create {}: {e}", cfg.output_dir);
        std::process::exit(1);
    }

    train(&cfg);

    if let Err(message) = check_final_net(&cfg) {
        eprintln!("error: {message}");
        std::process::exit(1);
    }
}

/// The trainer for `hidden` neurons per perspective. `stack_sparsity` (step 131) adds that weight
/// times the mean SCReLU activation of the first stack layer's inputs to the loss; at zero no penalty
/// node is built, so the graph is exactly the plain `sigmoid(out)` squared error against the target.
fn build_trainer(hidden: usize, stack_sparsity: f32) -> Trainer {
    let builder = ValueTrainerBuilder::default();
    // The CPU backend runs as one device per thread and needs the count up front.
    #[cfg(feature = "cpu")]
    let builder = builder.use_threads(CPU_BACKEND_THREADS);

    let mut trainer = builder
        .dual_perspective()
        .optimiser(AdamW)
        .inputs(ChessBucketsMirrored::new(BUCKET_LAYOUT))
        .output_buckets(Outputs::default())
        .save_format(&save_format())
        .build_custom(|builder, (stm_inputs, ntm_inputs, output_buckets), targets| {
            let l0f =
                builder.new_weights("l0f", Shape::new(hidden, INPUT_SIZE), InitSettings::Zeroed);
            let expanded_factoriser = l0f.repeat(NUM_INPUT_BUCKETS);

            let mut l0 = builder.new_affine("l0", INPUT_SIZE * NUM_INPUT_BUCKETS, hidden);
            l0.weights = l0.weights + expanded_factoriser;

            let stm_hidden = l0.forward(stm_inputs).screlu();
            let ntm_hidden = l0.forward(ntm_inputs).screlu();
            let hidden_layer = stm_hidden.concat(ntm_hidden);

            let output = if LAYER_STACK {
                let l1 = builder.new_affine("l1", 2 * hidden, OUTPUT_BUCKETS * STACK_L1);
                let l2 = builder.new_affine("l2", STACK_L1, OUTPUT_BUCKETS * STACK_L2);
                let l3 = builder.new_affine("l3", STACK_L2, OUTPUT_BUCKETS);
                let first = l1.forward(hidden_layer).select(output_buckets).screlu();
                let second = l2.forward(first).select(output_buckets).screlu();
                l3.forward(second).select(output_buckets)
            } else {
                let l1 = builder.new_affine("l1", 2 * hidden, OUTPUT_BUCKETS);
                l1.forward(hidden_layer).select(output_buckets)
            };
            let loss = output.sigmoid().squared_error(targets);
            if stack_sparsity > 0.0 {
                // The SCReLU outputs lie in [0, 1], so this is an L1 penalty: a constant row of
                // `lambda / (2 * hidden)` times the stack inputs is lambda times their mean.
                let inputs = 2 * hidden;
                let mean = builder.new_constant(Shape::new(1, inputs), &vec![stack_sparsity / inputs as f32; inputs]);
                (output, loss + mean.matmul(hidden_layer))
            } else {
                (output, loss)
            }
        });

    let clip = AdamWParams {
        max_weight: FT_WEIGHT_CLIP,
        min_weight: -FT_WEIGHT_CLIP,
        ..Default::default()
    };
    trainer.optimiser.set_params_for_weight("l0w", clip);
    trainer.optimiser.set_params_for_weight("l0f", clip);
    if let Some(bound) = STACK_L1_WEIGHT_CLIP {
        let stack_clip = AdamWParams { max_weight: bound, min_weight: -bound, ..Default::default() };
        trainer.optimiser.set_params_for_weight("l1w", stack_clip);
    }
    trainer
}

/// The file layout the engine loads (`src/nnue_service.rs`): the feature transformer in i16 at
/// `QA`, then one output neuron per bucket in i16 (`QB`, bias `QA * QB`), or with `layer-stack` the
/// first stack layer in i16 (`QB`) and the rest of every stack in f32. `transpose` turns bullet's
/// column-major matrices into rows by output neuron; `select` takes bucket `b`'s rows
/// `b * N .. (b + 1) * N` of each stack layer.
fn save_format() -> Vec<SavedFormat> {
    let mut format = vec![
        SavedFormat::id("l0w")
            .transform(|store, weights| {
                let factoriser = store.get("l0f").values.repeat(NUM_INPUT_BUCKETS);
                weights
                    .into_iter()
                    .zip(factoriser)
                    .map(|(w, f)| w + f)
                    .collect()
            })
            .round()
            .quantise::<i16>(QA),
        SavedFormat::id("l0b").round().quantise::<i16>(QA),
        SavedFormat::id("l1w")
            .round()
            .quantise::<i16>(QB)
            .transpose(),
    ];
    if LAYER_STACK {
        format.extend([
            SavedFormat::id("l1b"),
            SavedFormat::id("l2w").transpose(),
            SavedFormat::id("l2b"),
            SavedFormat::id("l3w").transpose(),
            SavedFormat::id("l3b"),
        ]);
    } else {
        format.push(SavedFormat::id("l1b").round().quantise::<i16>(QA * QB));
    }
    format
}

/// Prints the floating-point evaluation of every reference FEN for a checkpoint.
fn evaluate(request: &EvalRequest) {
    let text = std::fs::read_to_string(&request.fens).unwrap_or_else(|e| {
        eprintln!("error: {}: {e}", request.fens);
        std::process::exit(1);
    });
    let mut trainer = build_trainer(request.hidden, 0.0);
    trainer.load_from_checkpoint(&request.checkpoint);
    for fen in reference_fens(&text) {
        let raw = trainer.eval(fen);
        println!("{}", format_reference_line(fen, raw, request.eval_scale));
    }
}

fn train(cfg: &Config) {
    let mut trainer = build_trainer(cfg.hidden, cfg.stack_sparsity);

    if let Some(dir) = &cfg.resume {
        trainer.load_from_checkpoint(dir);
    }
    if let Some(file) = &cfg.load_weights
        && let Err(e) = trainer.optimiser.load_weights_from_file(file)
    {
        eprintln!("error: cannot load weights from {file}: {e:?}");
        std::process::exit(1);
    }

    let schedule = TrainingSchedule {
        net_id: cfg.name.clone(),
        eval_scale: cfg.eval_scale,
        steps: TrainingSteps {
            batch_size: BATCH_SIZE,
            batches_per_superbatch: cfg.batches_per_superbatch,
            start_superbatch: cfg.start_superbatch,
            end_superbatch: cfg.superbatches,
        },
        wdl_scheduler: wdl::ConstantWDL { value: cfg.wdl },
        lr_scheduler: lr::CosineDecayLR {
            initial_lr: cfg.initial_lr,
            final_lr: cfg.final_lr(),
            final_superbatch: cfg.superbatches,
        },
        save_rate: cfg.save_rate,
    };

    let settings = LocalSettings {
        threads: cfg.threads,
        test_set: None,
        output_directory: &cfg.output_dir,
        batch_queue_size: 32,
    };

    let data: Vec<&str> = cfg.data.iter().map(String::as_str).collect();
    let loader = DirectSequentialDataLoader::new(&data);

    trainer.run(&schedule, &settings, &loader);
}

/// The quantised file of the last checkpoint must have exactly the size the engine expects.
fn check_final_net(cfg: &Config) -> Result<(), String> {
    let path = format!("{}/quantised.bin", cfg.final_checkpoint_dir());
    let actual = std::fs::metadata(&path)
        .map_err(|e| format!("{path}: {e}"))?
        .len() as usize;
    let expected = expected_quantised_bytes(cfg.hidden);
    if actual != expected {
        return Err(format!("{path}: {actual} bytes, expected {expected}"));
    }
    println!("Final network {path}: {actual} bytes, size as expected.");
    Ok(())
}

fn print_config(cfg: &Config) {
    println!("=== Suprah NNUE trainer ===");
    println!("Data            : {}", cfg.data.join(", "));
    println!(
        "Superbatches    : {} to {} ({} batches of {BATCH_SIZE})",
        cfg.start_superbatch, cfg.superbatches, cfg.batches_per_superbatch
    );
    if LAYER_STACK {
        println!(
            "Layout          : (768x{INPUT_BUCKETS} mirrored -> {})x2 -> ({STACK_L1} -> {STACK_L2} -> 1)x{OUTPUT_BUCKETS}, SCReLU",
            cfg.hidden
        );
    } else {
        println!(
            "Layout          : (768x{INPUT_BUCKETS} mirrored -> {})x2 -> 1x{OUTPUT_BUCKETS}, SCReLU",
            cfg.hidden
        );
    }
    println!("WDL / scale     : {} / {}", cfg.wdl, cfg.eval_scale);
    if cfg.stack_sparsity > 0.0 {
        println!("Stack sparsity  : {} x mean SCReLU activation of the stack inputs", cfg.stack_sparsity);
    }
    println!(
        "Learning rate   : cosine {} -> {:e}",
        cfg.initial_lr,
        cfg.final_lr()
    );
    println!(
        "Output          : {}/{}-<superbatch>/ every {} superbatches",
        cfg.output_dir, cfg.name, cfg.save_rate
    );
    if let Some(dir) = &cfg.resume {
        println!("Resume from     : {dir}");
    }
    if let Some(file) = &cfg.load_weights {
        println!("Load weights    : {file}");
    }
    println!();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    /// Step 131: the sparsity penalty enters only the loss. A graph with the penalty loads the weights
    /// of one without it and evaluates every position the same, up to float rounding.
    #[test]
    #[cfg(feature = "layer-stack")]
    fn the_stack_sparsity_penalty_leaves_the_network_output_unchanged() {
        let dir = std::env::temp_dir().join(format!("suprah-sparsity-{}", std::process::id()));
        let dir = dir.to_str().unwrap().to_string();
        let plain = build_trainer(32, 0.0);
        plain.save_to_checkpoint(&dir);
        let mut penalised = build_trainer(32, 1e-3);
        penalised.load_from_checkpoint(&dir);
        let mut plain = plain;
        for fen in [
            "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1",
            "r3k2r/pppq1ppp/2npbn2/2b1p3/2B1P3/2NPBN2/PPPQ1PPP/R3K2R w KQkq - 4 8",
            "8/5k2/8/3K4/8/8/5P2/8 b - - 0 50",
        ] {
            // A second consumer of the stack inputs can change how the graph fuses its operations,
            // so the sums may round differently in the last bits.
            let (a, b) = (plain.eval(fen), penalised.eval(fen));
            assert!((a - b).abs() <= 1e-5 * a.abs().max(1.0), "{fen}: {a} against {b}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Roadmap 9.2: the trainer gives every position of the list shared with the engine the bucket
    /// the list names for this build (column 2: 8 buckets, column 3: `queen-buckets`); the engine's
    /// `nnue_service` test reads the same list. With 8 buckets it also equals `MaterialCount<8>`.
    #[test]
    fn the_output_buckets_match_the_list_shared_with_the_engine() {
        let column = if cfg!(feature = "endgame-buckets") {
            3
        } else if cfg!(feature = "queen-buckets") {
            2
        } else {
            1
        };
        let mut checked = 0;
        for line in include_str!("../output_bucket_fens.txt").lines() {
            if line.starts_with('#') || line.trim().is_empty() {
                continue;
            }
            let fields: Vec<&str> = line.split('|').map(str::trim).collect();
            let pos = ChessBoard::from_str(&format!("{} | 0 | 0.5", fields[0])).unwrap();
            let expected: u8 = fields[column].parse().unwrap();
            assert_eq!(Outputs::default().bucket(&pos), expected, "{line}");
            assert_eq!(QueenBuckets.bucket(&pos), expected, "{line}");
            if !cfg!(feature = "queen-buckets") {
                assert_eq!(MaterialCount::<8>.bucket(&pos), expected, "{line}");
            }
            checked += 1;
        }
        assert!(checked >= 60, "only {checked} positions");
    }
}
