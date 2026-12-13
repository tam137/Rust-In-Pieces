use std::fs::File;
use std::io::Read;
use crate::model::{
    Board, MoveInformation, Turn, WHITE_PAWN, WHITE_ROOK, WHITE_KNIGHT, WHITE_BISHOP, WHITE_QUEEN, WHITE_KING,
    BLACK_PAWN, BLACK_ROOK, BLACK_KNIGHT, BLACK_BISHOP, BLACK_QUEEN, BLACK_KING,
};

pub const NNUE_INPUT_SIZE: usize = 768;   // 64 squares * 6 piece types * 2 colors
/// Hidden layer neurons per perspective: 512 since v0.60.0-NNUE, or 256 with the Cargo feature
/// `hidden256` (the width of every release before; for comparison builds).
pub const NNUE_HIDDEN_SIZE: usize = if cfg!(feature = "hidden256") { 256 } else { 512 };
/// King position buckets: 10, or 16 with the Cargo feature `king-buckets-16` (roadmap 9.7), each of
/// them inside one of the 10. See [`NNUE_INPUT_BUCKET_MAP`].
pub const NNUE_INPUT_BUCKETS: usize = if cfg!(feature = "king-buckets-16") { 16 } else { 10 };
/// Output buckets: 8 by piece count, `(pieces - 2) / 4`; 12 with the Cargo feature `queen-buckets`,
/// which moves the positions of buckets 2-5 (10-25 pieces) with a queen on the board to 8-11
/// (roadmap 9.2; boundaries from the census of 9.1). See [`output_bucket`].
/// With `endgame-buckets` (roadmap 9.2b, which includes `queen-buckets`) 16: bucket 1 (6-9 pieces)
/// is split by material type as well.
pub const NNUE_OUTPUT_BUCKETS: usize = if cfg!(feature = "endgame-buckets") {
    16
} else if cfg!(feature = "queen-buckets") {
    12
} else {
    8
};
/// Buckets by piece count alone; the first split one and the first of the queen buckets.
const PIECE_COUNT_BUCKETS: usize = 8;
const FIRST_QUEEN_SPLIT_BUCKET: usize = 2;
const LAST_QUEEN_SPLIT_BUCKET: usize = 5;

#[cfg(all(feature = "hidden256", feature = "queen-buckets"))]
compile_error!("the features hidden256 and queen-buckets cannot be combined");
#[cfg(all(feature = "king-buckets-16", any(feature = "hidden256", feature = "queen-buckets")))]
compile_error!("the feature king-buckets-16 cannot be combined with hidden256 or queen-buckets yet");
#[cfg(all(feature = "layer-stack", any(feature = "hidden256", feature = "queen-buckets")))]
compile_error!("the feature layer-stack cannot be combined with hidden256 or queen-buckets");
#[cfg(all(feature = "stack-l1-8", feature = "king-buckets-16"))]
compile_error!("the features stack-l1-8 and king-buckets-16 cannot be combined");

/// Roadmap 9.5: with the Cargo feature `layer-stack` every output bucket has a stack of its own,
/// `2 x NNUE_HIDDEN_SIZE -> NNUE_STACK_L1 -> SCReLU -> NNUE_STACK_L2 -> SCReLU -> 1`, instead of one
/// output neuron. The first layer is integer like the output neuron it replaces, the rest is f32.
pub const NNUE_LAYER_STACK: bool = cfg!(feature = "layer-stack");
/// Neurons of the first stack layer, per output bucket (the trainer's `STACK_L1`): 16, or 8 with
/// the feature `stack-l1-8` (step 130 b).
pub const NNUE_STACK_L1: usize = if cfg!(feature = "stack-l1-8") { 8 } else { 16 };
/// Neurons of the second stack layer, per output bucket (the trainer's `STACK_L2`).
pub const NNUE_STACK_L2: usize = 32;
/// Integer rows of the output side: one per bucket, or one per first-layer neuron of every stack.
pub const NNUE_OUTPUT_ROWS: usize = if NNUE_LAYER_STACK { NNUE_OUTPUT_BUCKETS * NNUE_STACK_L1 } else { NNUE_OUTPUT_BUCKETS };

/// The bucket 1 (6-9 pieces) is split into by `endgame-buckets`, by material type.
const ENDGAME_SPLIT_BUCKET: usize = 1;
const ENDGAME_ROOKS: usize = 12;
const ENDGAME_MINORS: usize = 13;
const ENDGAME_PAWNS: usize = 14;
const ENDGAME_QUEENS: usize = 15;

/// The output bucket of a position with `pieces` pieces (kings and pawns included) and whether a
/// queen, a rook or a minor piece of either side is on the board; only the features
/// `queen-buckets` and `endgame-buckets` look at the material. The trainer has the same function;
/// `nnue_training/output_bucket_fens.txt` holds the buckets both must give.
#[inline(always)]
pub const fn output_bucket(pieces: u32, queens: bool, rooks: bool, minors: bool) -> usize {
    let by_count = (pieces.saturating_sub(2) / 4) as usize;
    let by_count = if by_count < PIECE_COUNT_BUCKETS { by_count } else { PIECE_COUNT_BUCKETS - 1 };
    if cfg!(feature = "endgame-buckets") && by_count == ENDGAME_SPLIT_BUCKET {
        return if queens {
            ENDGAME_QUEENS
        } else if rooks && minors {
            ENDGAME_SPLIT_BUCKET
        } else if rooks {
            ENDGAME_ROOKS
        } else if minors {
            ENDGAME_MINORS
        } else {
            ENDGAME_PAWNS
        };
    }
    if cfg!(feature = "queen-buckets")
        && queens
        && by_count >= FIRST_QUEEN_SPLIT_BUCKET
        && by_count <= LAST_QUEEN_SPLIT_BUCKET
    {
        PIECE_COUNT_BUCKETS + by_count - FIRST_QUEEN_SPLIT_BUCKET
    } else {
        by_count
    }
}

pub const NNUE_QA: i32 = 255;
pub const NNUE_QB: i32 = 64;
pub const NNUE_SCALE: i32 = 400;

/// Largest output weight magnitude for which `clamp(v) * w`, `v` clamped to `[0, NNUE_QA]`, fits
/// an `i16` (255 * 128 = 32640). Nets beyond it are refused at load time, so the forward pass can
/// take that product in 16 bits. bullet clips the output layer to +-1.98, which quantises to +-127.
const MAX_OUTPUT_WEIGHT: u16 = (i16::MAX as i32 / NNUE_QA) as u16;

/// Neurons per 32-bit partial sum of the SCReLU dot product (see `NNUEService::screlu_dot`).
const SCRELU_CHUNK: usize = 256;
const _: () = assert!(NNUE_HIDDEN_SIZE % SCRELU_CHUNK == 0, "the hidden size must be a multiple of 256");
const _: () = assert!(
    (NNUE_QA as i64) * (NNUE_QA as i64) * (MAX_OUTPUT_WEIGHT as i64) * (SCRELU_CHUNK as i64) <= i32::MAX as i64,
    "one chunk of the SCReLU dot product must fit 32 bits"
);

#[cfg(not(feature = "king-buckets-16"))]
const NNUE_INPUT_BUCKET_MAP: [usize; 64] = [
    0, 1, 2, 3, 3, 2, 1, 0,  // Rank 1
    4, 4, 5, 5, 5, 5, 4, 4,  // Rank 2
    6, 6, 6, 6, 6, 6, 6, 6,  // Rank 3
    7, 7, 7, 7, 7, 7, 7, 7,  // Rank 4
    8, 8, 8, 8, 8, 8, 8, 8,  // Rank 5
    8, 8, 8, 8, 8, 8, 8, 8,  // Rank 6
    9, 9, 9, 9, 9, 9, 9, 9,  // Rank 7
    9, 9, 9, 9, 9, 9, 9, 9,  // Rank 8
];
/// Roadmap 9.7: rank 2 by file pair, ranks 3 and 4 by wing, ranks 5 and 6 apart, ranks 7-8 by wing;
/// every bucket lies inside one of the 10 above (`nnue_training/king_buckets.txt`, row `k16`).
#[cfg(feature = "king-buckets-16")]
const NNUE_INPUT_BUCKET_MAP: [usize; 64] = [
     0,  1,  2,  3,  3,  2,  1,  0,  // Rank 1
     4,  5,  6,  7,  7,  6,  5,  4,  // Rank 2
     8,  8,  9,  9,  9,  9,  8,  8,  // Rank 3
    10, 10, 11, 11, 11, 11, 10, 10,  // Rank 4
    12, 12, 12, 12, 12, 12, 12, 12,  // Rank 5
    13, 13, 13, 13, 13, 13, 13, 13,  // Rank 6
    14, 14, 15, 15, 15, 15, 14, 14,  // Rank 7
    14, 14, 15, 15, 15, 15, 14, 14,  // Rank 8
];

/// `T` on a 64-byte boundary. Every row of the network is `2 * NNUE_HIDDEN_SIZE` bytes, a multiple
/// of 64, so a cache-line aligned array of rows starts each row on a line of its own (eight lines
/// at 256 neurons instead of nine), and no vector load splits a line.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
#[repr(C, align(64))]
pub struct CacheAligned<T>(pub T);

impl<T> std::ops::Deref for CacheAligned<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T> std::ops::DerefMut for CacheAligned<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

/// A zeroed, cache-line aligned `T` on the heap, built in place: the feature transformer is 3.9 MB
/// and must never pass through the stack.
fn zeroed_aligned_box<T: Copy>() -> Box<CacheAligned<T>> {
    // SAFETY: only instantiated with arrays of `i16`, for which all-zero bytes are a valid value.
    unsafe { Box::<CacheAligned<T>>::new_zeroed().assume_init() }
}

/// The f32 part of one output bucket's stack (roadmap 9.5): the first layer's biases and the two
/// layers after it, weights by output neuron.
#[derive(Clone, Debug, PartialEq)]
pub struct LayerStack {
    pub l1_biases: [f32; NNUE_STACK_L1],
    /// By input neuron (the file stores them by output neuron), so the layer runs as one vector
    /// update of all `NNUE_STACK_L2` neurons per input.
    pub l2_weights: [[f32; NNUE_STACK_L2]; NNUE_STACK_L1],
    pub l2_biases: [f32; NNUE_STACK_L2],
    pub l3_weights: [f32; NNUE_STACK_L2],
    pub l3_bias: f32,
}

impl LayerStack {
    const ZERO: Self = Self {
        l1_biases: [0.0; NNUE_STACK_L1],
        l2_weights: [[0.0; NNUE_STACK_L2]; NNUE_STACK_L1],
        l2_biases: [0.0; NNUE_STACK_L2],
        l3_weights: [0.0; NNUE_STACK_L2],
        l3_bias: 0.0,
    };

    /// Floats per stack in the file.
    const FLOATS: usize = NNUE_STACK_L1 + NNUE_STACK_L2 * NNUE_STACK_L1 + NNUE_STACK_L2 + NNUE_STACK_L2 + 1;
}

/// Hidden neurons per group of the 8-bit sparse first stack layer: four u8 activations form one
/// 32-bit lane, the unit `maddubs` multiplies against four i8 weights of a row.
const STACK_GROUP: usize = 4;
/// Groups over both perspectives.
const STACK_GROUPS: usize = 2 * NNUE_HIDDEN_SIZE / STACK_GROUP;
/// The first stack layer's activation is `clamp(v, 0, QA)^2 >> STACK_ACTIVATION_SHIFT`, rounded:
/// `255^2 / 512` keeps it at most 127, so `maddubs` (two products of `127 * 128` summed in 16 bits)
/// cannot saturate.
const STACK_ACTIVATION_SHIFT: u32 = 9;
const _: () = assert!(
    ((NNUE_QA * NNUE_QA + (1 << (STACK_ACTIVATION_SHIFT - 1))) >> STACK_ACTIVATION_SHIFT) <= 127,
    "the 8-bit stack activation must stay below 128"
);

/// One group of four hidden neurons' first-stack-layer weights for all `NNUE_STACK_L1` rows of a
/// bucket as i8, row by row `[row 0: n0 n1 n2 n3, row 1: ..]` (roadmap 9.5b B3): a nonzero group of
/// activations adds this one cache line to all rows at once.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(not(feature = "stack-l1-8"), repr(C, align(64)))]
#[cfg_attr(feature = "stack-l1-8", repr(C, align(32)))]
pub struct StackColumn(pub [i8; STACK_GROUP * NNUE_STACK_L1]);

impl StackColumn {
    const ZERO: Self = Self([0; STACK_GROUP * NNUE_STACK_L1]);
}

/// AVX2 registers per [`StackColumn`]: eight rows of four i8 weights fill one 256-bit register, so
/// one for 8 rows and two for 16.
#[cfg(feature = "layer-stack")]
const STACK_REGS: usize = NNUE_STACK_L1 / 8;
#[cfg(feature = "layer-stack")]
const _: () = assert!(NNUE_STACK_L1.is_multiple_of(8) && STACK_GROUP == 4, "registers of eight rows of four");
#[cfg(feature = "layer-stack")]
const _: () = assert!(size_of::<StackColumn>() == 32 * STACK_REGS, "a column is exactly its registers");

/// For every 8-bit mask, the positions of its set bits in ascending order, padded with zeros: the
/// AVX2 first stack layer appends a block's nonzero groups with one 16-byte store.
#[cfg(all(feature = "layer-stack", target_arch = "x86_64", any(test, target_feature = "avx2")))]
static STACK_NONZERO_LANES: [[u16; 8]; 256] = {
    let mut table = [[0u16; 8]; 256];
    let mut mask = 0;
    while mask < 256 {
        let (mut bit, mut next) = (0, 0);
        while bit < 8 {
            if mask >> bit & 1 == 1 {
                table[mask][next] = bit as u16;
                next += 1;
            }
            bit += 1;
        }
        mask += 1;
    }
    table
};

/// Whether the first stack layer may use AVX-512 VNNI on 256-bit registers (`vpdpbusd` on `ymm`):
/// only in AVX2 builds, and only when this CPU reports both `avx512vnni` and `avx512vl`.
fn stack_vnni_available() -> bool {
    #[cfg(all(feature = "layer-stack", target_arch = "x86_64", target_feature = "avx2"))]
    {
        std::arch::is_x86_feature_detected!("avx512vnni") && std::arch::is_x86_feature_detected!("avx512vl")
    }
    #[cfg(not(all(feature = "layer-stack", target_arch = "x86_64", target_feature = "avx2")))]
    {
        false
    }
}

/// The first stack layer's activation of one accumulator value, `round(clamp(v, 0, QA)^2 / 512)`.
#[cfg(all(feature = "layer-stack", any(test, not(all(target_arch = "x86_64", target_feature = "avx2")))))]
#[inline(always)]
fn stack_activation(value: i16) -> u8 {
    let clamped = value.clamp(0, NNUE_QA as i16) as u32;
    ((clamped * clamped + (1 << (STACK_ACTIVATION_SHIFT - 1))) >> STACK_ACTIVATION_SHIFT) as u8
}

/// The trainer's SCReLU on a float: `clamp(x, 0, 1)^2`.
#[cfg(all(feature = "layer-stack", any(test, not(all(target_arch = "x86_64", target_feature = "avx2", target_feature = "fma")))))]
#[inline(always)]
fn screlu_f32(x: f32) -> f32 {
    let clamped = x.clamp(0.0, 1.0);
    clamped * clamped
}

/// The f32 tensors of all stacks as the trainer writes them, one tensor after the other over all
/// buckets: `l1b` (`NNUE_STACK_L1` per bucket), `l2w` (`NNUE_STACK_L2` rows of `NNUE_STACK_L1`),
/// `l2b`, `l3w`, `l3b`. A non-finite value is refused.
fn read_layer_stacks(bytes: &[u8]) -> Result<Vec<LayerStack>, String> {
    let mut floats = bytes.as_chunks::<4>().0.iter().map(|&b| f32::from_le_bytes(b));
    let mut next = || -> Result<f32, String> {
        let value = floats.next().ok_or("Unexpected end of the layer stacks")?;
        if value.is_finite() { Ok(value) } else { Err(format!("NNUE layer stack value {value} is not finite")) }
    };
    let mut stacks = vec![LayerStack::ZERO; NNUE_OUTPUT_BUCKETS];
    for stack in stacks.iter_mut() {
        for b in stack.l1_biases.iter_mut() { *b = next()?; }
    }
    for stack in stacks.iter_mut() {
        for output in 0..NNUE_STACK_L2 {
            for input in 0..NNUE_STACK_L1 { stack.l2_weights[input][output] = next()?; }
        }
    }
    for stack in stacks.iter_mut() {
        for b in stack.l2_biases.iter_mut() { *b = next()?; }
    }
    for stack in stacks.iter_mut() {
        for w in stack.l3_weights.iter_mut() { *w = next()?; }
    }
    for stack in stacks.iter_mut() {
        stack.l3_bias = next()?;
    }
    Ok(stacks)
}

#[derive(Clone)]
pub struct NNUENetwork {
    pub ft_weights: Box<CacheAligned<[[[i16; NNUE_HIDDEN_SIZE]; NNUE_INPUT_SIZE]; NNUE_INPUT_BUCKETS]>>,
    pub ft_biases: Box<CacheAligned<[i16; NNUE_HIDDEN_SIZE]>>,
    /// Per output bucket, the side to move's half `[0]` and the other side's `[1]`; the file stores
    /// them in that order, so this is the file's layout split at `NNUE_HIDDEN_SIZE`. With
    /// `layer-stack` one row per first-layer neuron, bucket `b`'s at `b * NNUE_STACK_L1 ..`.
    pub output_weights: Box<CacheAligned<[[[i16; NNUE_HIDDEN_SIZE]; 2]; NNUE_OUTPUT_ROWS]>>,
    /// Unused with `layer-stack`, whose biases are in [`Self::stacks`].
    pub output_biases: Box<[i16; NNUE_OUTPUT_BUCKETS]>,
    /// With `layer-stack`, the floating-point rest of every bucket's stack; empty otherwise.
    pub stacks: Vec<LayerStack>,
    /// With `layer-stack`, `output_weights` as i8 by group of four hidden neurons for the sparse
    /// first layer, index `(bucket * 2 + half) * NNUE_HIDDEN_SIZE / 4 + group`; empty otherwise. Derived from
    /// `output_weights` by [`Self::rebuild_stack_columns`].
    pub stack_columns: Vec<StackColumn>,
    /// With `layer-stack` on a CPU with AVX-512 VNNI (step 130 C1), the first stack layer sums with
    /// `vpdpbusd` instead of `maddubs` + `madd` - the same integers. Chosen once per network.
    pub stack_vnni: bool,
    pub loaded: bool,
}

impl NNUENetwork {
    #[cfg(feature = "hidden256")]
    pub const EMBEDDED_NET_BYTES: &'static [u8] = include_bytes!("../eval_models/quantised256.bin");
    #[cfg(all(feature = "queen-buckets", not(feature = "endgame-buckets")))]
    pub const EMBEDDED_NET_BYTES: &'static [u8] = include_bytes!("../eval_models/quantised_qb.bin");
    #[cfg(feature = "endgame-buckets")]
    pub const EMBEDDED_NET_BYTES: &'static [u8] = include_bytes!("../eval_models/quantised_eb.bin");
    #[cfg(all(feature = "king-buckets-16", not(feature = "layer-stack")))]
    pub const EMBEDDED_NET_BYTES: &'static [u8] = include_bytes!("../eval_models/quantised_kb.bin");
    #[cfg(all(feature = "layer-stack", not(any(feature = "king-buckets-16", feature = "stack-l1-8"))))]
    pub const EMBEDDED_NET_BYTES: &'static [u8] = include_bytes!("../eval_models/quantised_ls.bin");
    #[cfg(feature = "stack-l1-8")]
    pub const EMBEDDED_NET_BYTES: &'static [u8] = include_bytes!("../eval_models/quantised_ls8.bin");
    #[cfg(all(feature = "layer-stack", feature = "king-buckets-16"))]
    pub const EMBEDDED_NET_BYTES: &'static [u8] = include_bytes!("../eval_models/quantised_kls.bin");
    #[cfg(not(any(feature = "hidden256", feature = "queen-buckets", feature = "king-buckets-16", feature = "layer-stack")))]
    pub const EMBEDDED_NET_BYTES: &'static [u8] = include_bytes!("../eval_models/quantised.bin");

    pub fn new_empty() -> Self {
        Self {
            ft_weights: zeroed_aligned_box(),
            ft_biases: zeroed_aligned_box(),
            output_weights: zeroed_aligned_box(),
            output_biases: Box::new([0i16; NNUE_OUTPUT_BUCKETS]),
            stacks: if NNUE_LAYER_STACK { vec![LayerStack::ZERO; NNUE_OUTPUT_BUCKETS] } else { Vec::new() },
            stack_columns: if NNUE_LAYER_STACK {
                vec![StackColumn::ZERO; NNUE_OUTPUT_BUCKETS * STACK_GROUPS]
            } else {
                Vec::new()
            },
            stack_vnni: NNUE_LAYER_STACK && stack_vnni_available(),
            loaded: false,
        }
    }

    /// Rebuilds [`Self::stack_columns`] from `output_weights`; a no-op without `layer-stack`. The
    /// loader has checked that every weight fits in an i8.
    pub fn rebuild_stack_columns(&mut self) {
        if !NNUE_LAYER_STACK {
            return;
        }
        let groups = NNUE_HIDDEN_SIZE / STACK_GROUP;
        for bucket in 0..NNUE_OUTPUT_BUCKETS {
            for half in 0..2 {
                for group in 0..groups {
                    let column = &mut self.stack_columns[(bucket * 2 + half) * groups + group].0;
                    for row in 0..NNUE_STACK_L1 {
                        let weights = &self.output_weights[bucket * NNUE_STACK_L1 + row][half];
                        for k in 0..STACK_GROUP {
                            column[STACK_GROUP * row + k] = weights[STACK_GROUP * group + k] as i8;
                        }
                    }
                }
            }
        }
    }

    pub fn load_embedded() -> Result<Self, String> {
        Self::load_from_bytes(Self::EMBEDDED_NET_BYTES)
    }

    pub fn load_from_bytes(bytes: &[u8]) -> Result<Self, String> {
        let output_bias_bytes = if NNUE_LAYER_STACK {
            NNUE_OUTPUT_BUCKETS * LayerStack::FLOATS * 4
        } else {
            NNUE_OUTPUT_BUCKETS * 2
        };
        let expected_data_size = NNUE_INPUT_BUCKETS * NNUE_INPUT_SIZE * NNUE_HIDDEN_SIZE * 2
            + NNUE_HIDDEN_SIZE * 2
            + NNUE_OUTPUT_ROWS * 2 * NNUE_HIDDEN_SIZE * 2
            + output_bias_bytes;
        // The trainer pads the file to a multiple of 64 bytes (`expected_quantised_bytes`).
        let expected_file_size = expected_data_size.next_multiple_of(64);

        if bytes.len() != expected_file_size {
            return Err(format!(
                "NNUE byte size mismatch! Got {} bytes, expected {} bytes",
                bytes.len(),
                expected_file_size
            ));
        }

        let mut net = Self::new_empty();
        let mut offset = 0;

        let mut read_i16_slice = |buf: &mut [i16]| -> Result<(), String> {
            let byte_len = buf.len() * 2;
            if offset + byte_len > bytes.len() {
                return Err("Unexpected end of NNUE buffer".to_string());
            }
            for (i, item) in buf.iter_mut().enumerate() {
                let idx = offset + i * 2;
                *item = i16::from_le_bytes([bytes[idx], bytes[idx + 1]]);
            }
            offset += byte_len;
            Ok(())
        };

        for bucket in 0..NNUE_INPUT_BUCKETS {
            for i in 0..NNUE_INPUT_SIZE {
                read_i16_slice(&mut net.ft_weights[bucket][i])
                    .map_err(|e| format!("Failed to read feature transformer weights: {}", e))?;
            }
        }

        read_i16_slice(&mut net.ft_biases.0)
            .map_err(|e| format!("Failed to read feature transformer biases: {}", e))?;

        for row in 0..NNUE_OUTPUT_ROWS {
            for half in 0..2 {
                read_i16_slice(&mut net.output_weights[row][half])
                    .map_err(|e| format!("Failed to read output weights of row {}: {}", row, e))?;
            }
        }

        if NNUE_LAYER_STACK {
            net.stacks = read_layer_stacks(&bytes[expected_data_size - output_bias_bytes..expected_data_size])?;
        } else {
            read_i16_slice(net.output_biases.as_mut_slice())
                .map_err(|e| format!("Failed to read output biases: {}", e))?;
        }

        if let Some(&w) = net.output_weights.iter().flatten().flatten().find(|w| w.unsigned_abs() > MAX_OUTPUT_WEIGHT) {
            return Err(format!(
                "NNUE output weight {} is outside +-{}: the SCReLU product clamp(v) * w would overflow 16 bits",
                w, MAX_OUTPUT_WEIGHT
            ));
        }

        if NNUE_LAYER_STACK
            && let Some(&w) = net.output_weights.iter().flatten().flatten().find(|w| i8::try_from(**w).is_err())
        {
            return Err(format!("NNUE first stack layer weight {w} does not fit the 8-bit layer (-128..=127)"));
        }

        net.rebuild_stack_columns();
        net.loaded = true;
        Ok(net)
    }

    pub fn load_from_file(path: &str) -> Result<Self, String> {
        let mut file = File::open(path).map_err(|e| format!("Failed to open NNUE file '{}': {}", path, e))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(|e| format!("Failed to read NNUE file '{}': {}", path, e))?;
        Self::load_from_bytes(&bytes)
    }
}

/// Default value of the `NnueModelPath` option. It selects the embedded network, as does an empty path.
pub const DEFAULT_MODEL_PATH: &str = "eval_models/quantised.bin";

/// Training-run name of the embedded network, kept next to it in `eval_models/quantised.name`.
#[cfg(feature = "hidden256")]
const EMBEDDED_NET_NAME: &str = include_str!("../eval_models/quantised256.name");
#[cfg(all(feature = "queen-buckets", not(feature = "endgame-buckets")))]
const EMBEDDED_NET_NAME: &str = include_str!("../eval_models/quantised_qb.name");
#[cfg(feature = "endgame-buckets")]
const EMBEDDED_NET_NAME: &str = include_str!("../eval_models/quantised_eb.name");
#[cfg(all(feature = "king-buckets-16", not(feature = "layer-stack")))]
const EMBEDDED_NET_NAME: &str = include_str!("../eval_models/quantised_kb.name");
#[cfg(all(feature = "layer-stack", not(any(feature = "king-buckets-16", feature = "stack-l1-8"))))]
const EMBEDDED_NET_NAME: &str = include_str!("../eval_models/quantised_ls.name");
#[cfg(feature = "stack-l1-8")]
const EMBEDDED_NET_NAME: &str = include_str!("../eval_models/quantised_ls8.name");
#[cfg(all(feature = "layer-stack", feature = "king-buckets-16"))]
const EMBEDDED_NET_NAME: &str = include_str!("../eval_models/quantised_kls.name");
#[cfg(not(any(feature = "hidden256", feature = "queen-buckets", feature = "king-buckets-16", feature = "layer-stack")))]
const EMBEDDED_NET_NAME: &str = include_str!("../eval_models/quantised.name");

/// True when `model_path` selects the embedded network rather than a file.
pub fn uses_embedded_net(model_path: &str) -> bool {
    model_path.is_empty() || model_path == DEFAULT_MODEL_PATH
}

/// Training-run name and FNV-1a fingerprint of the embedded network.
pub fn embedded_net() -> (&'static str, u32) {
    (EMBEDDED_NET_NAME.trim(), net_fingerprint(NNUENetwork::EMBEDDED_NET_BYTES))
}

/// 32-bit FNV-1a over the network file: tells two networks apart even when their names match.
pub fn net_fingerprint(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0x811c_9dc5u32, |hash, &byte| (hash ^ byte as u32).wrapping_mul(0x0100_0193))
}

/// One line naming the network that `model_path` selects, for the UCI `info string` after `uci` and
/// after `setoption name NnueModelPath`: name, origin and fingerprint.
pub fn describe_net(model_path: &str) -> String {
    if uses_embedded_net(model_path) {
        return format!("NNUE net {} (embedded, fnv {:08x})",
            EMBEDDED_NET_NAME.trim(), net_fingerprint(NNUENetwork::EMBEDDED_NET_BYTES));
    }
    // The path as given: a trainer checkpoint is always `quantised.bin`, its folder names the run.
    match std::fs::read(model_path) {
        Ok(bytes) => format!("NNUE net {} (file, fnv {:08x})", model_path, net_fingerprint(&bytes)),
        Err(e) => format!("NNUE net {} (file not readable: {})", model_path, e),
    }
}

/// Both perspectives, each a whole number of cache lines from a boundary, so every slot of the search's
/// stack starts on one too.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
#[repr(C, align(64))]
pub struct NNUEAccumulator {
    pub white: [i16; NNUE_HIDDEN_SIZE],
    pub black: [i16; NNUE_HIDDEN_SIZE],
    pub computed: bool,
}

impl NNUEAccumulator {
    pub fn new() -> Self {
        Self {
            white: [0; NNUE_HIDDEN_SIZE],
            black: [0; NNUE_HIDDEN_SIZE],
            computed: false,
        }
    }
}

struct KingBucket {
    index: usize,
    mirrored: bool,
}

#[inline(always)]
fn get_king_bucket(king_square: usize, perspective: usize) -> KingBucket {
    let transformed_sq = if perspective == 1 { king_square ^ 56 } else { king_square };
    KingBucket {
        index: NNUE_INPUT_BUCKET_MAP[transformed_sq],
        mirrored: (transformed_sq % 8) >= 4,
    }
}

#[inline(always)]
fn get_feature_index(
    perspective: usize,
    piece_type: usize,
    piece_color: usize,
    square: usize,
    king_bucket: &KingBucket,
) -> (usize, usize) {
    let color_stride = 64 * 6;
    let piece_stride = 64;

    let (mapped_color, transformed_square) = if perspective == 1 {
        let mc = piece_color ^ 1;
        let ts = if king_bucket.mirrored { square ^ 63 } else { square ^ 56 };
        (mc, ts)
    } else {
        let mc = piece_color;
        let ts = if king_bucket.mirrored { square ^ 7 } else { square };
        (mc, ts)
    };

    let input_idx = mapped_color * color_stride + piece_type * piece_stride + transformed_square;
    (king_bucket.index, input_idx)
}

#[inline(always)]
fn add_weights(acc: &mut [i16; NNUE_HIDDEN_SIZE], weights: &[i16; NNUE_HIDDEN_SIZE]) {
    for i in 0..NNUE_HIDDEN_SIZE {
        acc[i] += weights[i];
    }
}

#[inline(always)]
fn sub_weights(acc: &mut [i16; NNUE_HIDDEN_SIZE], weights: &[i16; NNUE_HIDDEN_SIZE]) {
    for i in 0..NNUE_HIDDEN_SIZE {
        acc[i] -= weights[i];
    }
}

/// The feature transformer row of `piece` on `sq` for one perspective. Forced inline: as a closure
/// body it was compiled out of line, one call per changed feature ahead of every vector loop.
#[inline(always)]
fn feature_weights<'a>(
    net: &'a NNUENetwork,
    perspective: usize,
    piece: u8,
    sq: usize,
    king_bucket: &KingBucket,
) -> &'a [i16; NNUE_HIDDEN_SIZE] {
    let (pt, pc) = piece_to_type_and_color(piece);
    let (bucket, idx) = get_feature_index(perspective, pt, pc, sq, king_bucket);
    &net.ft_weights[bucket][idx]
}

/// `out = parent - removed + added` for one perspective in one pass (Matt-Magie step 79, N1). The
/// terms are taken in the order the separate passes took them - every removed feature subtracted,
/// then every added one added - so each value is the one they produced.
#[inline(always)]
fn apply_delta(
    out: &mut [i16; NNUE_HIDDEN_SIZE],
    parent: &[i16; NNUE_HIDDEN_SIZE],
    perspective: usize,
    removed: &[(u8, usize)],
    added: &[(u8, usize)],
    king_bucket: &KingBucket,
    net: &NNUENetwork,
) {
    let weights = |&(piece, sq): &(u8, usize)| feature_weights(net, perspective, piece, sq, king_bucket);
    match (removed, added) {
        ([r0], [a0]) => {
            let (r0, a0) = (weights(r0), weights(a0));
            for i in 0..NNUE_HIDDEN_SIZE {
                out[i] = parent[i] - r0[i] + a0[i];
            }
        }
        ([r0, r1], [a0]) => {
            let (r0, r1, a0) = (weights(r0), weights(r1), weights(a0));
            for i in 0..NNUE_HIDDEN_SIZE {
                out[i] = parent[i] - r0[i] - r1[i] + a0[i];
            }
        }
        ([r0, r1], [a0, a1]) => {
            let (r0, r1, a0, a1) = (weights(r0), weights(r1), weights(a0), weights(a1));
            for i in 0..NNUE_HIDDEN_SIZE {
                out[i] = parent[i] - r0[i] - r1[i] + a0[i] + a1[i];
            }
        }
        _ => {
            *out = *parent;
            for feature in removed {
                sub_weights(out, weights(feature));
            }
            for feature in added {
                add_weights(out, weights(feature));
            }
        }
    }
}

/// Feature piece type and colour per board piece code (`10..=15` White, `20..=25` Black, units
/// pawn, rook, knight, bishop, queen, king), indexed by the code: one load instead of a division.
const PIECE_FEATURES: [(u8, u8); 32] = {
    let mut table = [(0u8, 0u8); 32];
    let types = [0u8, 3, 1, 2, 4, 5];
    let mut unit = 0;
    while unit < 6 {
        table[10 + unit] = (types[unit], 0);
        table[20 + unit] = (types[unit], 1);
        unit += 1;
    }
    table
};

#[inline(always)]
pub fn piece_to_type_and_color(piece: u8) -> (usize, usize) {
    let (piece_type, color) = PIECE_FEATURES[(piece & 31) as usize];
    (piece_type as usize, color as usize)
}

/// The twelve piece bitboards in board order, with the piece type and colour the features use.
const FEATURE_PIECES: [(usize, usize, usize); 12] = [
    (WHITE_PAWN, 0, 0), (WHITE_KNIGHT, 1, 0), (WHITE_BISHOP, 2, 0),
    (WHITE_ROOK, 3, 0), (WHITE_QUEEN, 4, 0), (WHITE_KING, 5, 0),
    (BLACK_PAWN, 0, 1), (BLACK_KNIGHT, 1, 1), (BLACK_BISHOP, 2, 1),
    (BLACK_ROOK, 3, 1), (BLACK_QUEEN, 4, 1), (BLACK_KING, 5, 1),
];

/// One cached perspective of the Finny table: the accumulator last built for this king bucket and
/// the piece bitboards it was built for.
#[derive(Copy, Clone)]
struct FinnyEntry {
    acc: [i16; NNUE_HIDDEN_SIZE],
    pieces: [u64; 12],
    valid: bool,
}

/// The Finny table (Matt-Magie step 82; Stockfish's accumulator caches, SleepMind's `c042109`): per
/// perspective and king bucket, mirrored or not, the accumulator last built there. A king that
/// crosses a bucket boundary no longer rebuilds its perspective from every piece but from the cached
/// one, adding and removing only the pieces that changed since. `i16` sums wrap and are exact in
/// any order, so the result is the full rebuild bit for bit.
pub struct FinnyTable {
    entries: [[[FinnyEntry; 2]; NNUE_INPUT_BUCKETS]; 2],
}

impl FinnyTable {
    pub fn new() -> Self {
        let empty = FinnyEntry { acc: [0; NNUE_HIDDEN_SIZE], pieces: [0; 12], valid: false };
        Self { entries: [[[empty; 2]; NNUE_INPUT_BUCKETS]; 2] }
    }
}

/// The search's accumulator per ply and the Finny table that serves its king-bucket rebuilds. A
/// slot reads and writes as `acc_stack[ply]`.
pub struct AccStack {
    slots: [NNUEAccumulator; crate::search_service::MAX_PLY],
    pub finny: FinnyTable,
}

impl AccStack {
    /// The stack lives on the search thread's stack: about 164 KB at 256 neurons and 315 KB at 512,
    /// well inside the thread's 2 MB. On the heap it measured 0.5 % slower (Matt-Magie step 103).
    pub fn new() -> Self {
        Self { slots: [NNUEAccumulator::new(); crate::search_service::MAX_PLY], finny: FinnyTable::new() }
    }

    /// The child at `child_idx` after `turn`, from the slot at `ply_idx` (step 79, N1), its
    /// king-bucket rebuilds served by the Finny table. The two slots differ except at the ply
    /// ceiling, where the clamped index makes them one; the parent is then copied first.
    #[inline(always)]
    pub fn update_child(&mut self, ply_idx: usize, child_idx: usize, board: &Board, turn: &Turn,
        move_info: &MoveInformation, net: &NNUENetwork) {
        if child_idx > ply_idx {
            let (lower, upper) = self.slots.split_at_mut(child_idx);
            NNUEService::update_accumulator_into(&lower[ply_idx], &mut upper[0], board, turn, move_info, net,
                &mut self.finny);
        } else {
            let parent = self.slots[ply_idx];
            NNUEService::update_accumulator_into(&parent, &mut self.slots[child_idx], board, turn, move_info, net,
                &mut self.finny);
        }
    }
}

impl std::ops::Index<usize> for AccStack {
    type Output = NNUEAccumulator;
    fn index(&self, ply: usize) -> &NNUEAccumulator {
        &self.slots[ply]
    }
}

impl std::ops::IndexMut<usize> for AccStack {
    fn index_mut(&mut self, ply: usize) -> &mut NNUEAccumulator {
        &mut self.slots[ply]
    }
}

pub struct NNUEService;

impl NNUEService {
    pub fn compute_accumulator(board: &Board, net: &NNUENetwork) -> NNUEAccumulator {
        let start = crate::nnue_prof::cycles();
        let acc = Self::compute_accumulator_inner(board, net);
        crate::nnue_prof::record_full(start);
        acc
    }

    fn compute_accumulator_inner(board: &Board, net: &NNUENetwork) -> NNUEAccumulator {
        let mut acc = NNUEAccumulator::new();
        if !net.loaded {
            return acc;
        }

        let white_king_sq = board.bitboards[WHITE_KING].trailing_zeros() as usize;
        let black_king_sq = board.bitboards[BLACK_KING].trailing_zeros() as usize;

        if white_king_sq >= 64 || black_king_sq >= 64 {
            return acc;
        }

        let white_bucket = get_king_bucket(white_king_sq, 0);
        let black_bucket = get_king_bucket(black_king_sq, 1);

        acc.white.copy_from_slice(&net.ft_biases.0);
        acc.black.copy_from_slice(&net.ft_biases.0);

        let pieces_list = [
            (board.bitboards[WHITE_PAWN], 0, 0),
            (board.bitboards[WHITE_KNIGHT], 1, 0),
            (board.bitboards[WHITE_BISHOP], 2, 0),
            (board.bitboards[WHITE_ROOK], 3, 0),
            (board.bitboards[WHITE_QUEEN], 4, 0),
            (board.bitboards[WHITE_KING], 5, 0),
            (board.bitboards[BLACK_PAWN], 0, 1),
            (board.bitboards[BLACK_KNIGHT], 1, 1),
            (board.bitboards[BLACK_BISHOP], 2, 1),
            (board.bitboards[BLACK_ROOK], 3, 1),
            (board.bitboards[BLACK_QUEEN], 4, 1),
            (board.bitboards[BLACK_KING], 5, 1),
        ];

        for (mut bb, piece_type, piece_color) in pieces_list {
            while bb != 0 {
                let sq = bb.trailing_zeros() as usize;
                bb &= bb - 1;

                let (w_bucket, w_input) = get_feature_index(0, piece_type, piece_color, sq, &white_bucket);
                let w_weights = &net.ft_weights[w_bucket][w_input];
                for i in 0..NNUE_HIDDEN_SIZE {
                    acc.white[i] += w_weights[i];
                }

                let (b_bucket, b_input) = get_feature_index(1, piece_type, piece_color, sq, &black_bucket);
                let b_weights = &net.ft_weights[b_bucket][b_input];
                for i in 0..NNUE_HIDDEN_SIZE {
                    acc.black[i] += b_weights[i];
                }
            }
        }

        acc.computed = true;
        acc
    }

    pub fn get_output_bucket(board: &Board) -> usize {
        let bb = &board.bitboards;
        output_bucket(
            board.occupied.count_ones(),
            bb[WHITE_QUEEN] | bb[BLACK_QUEEN] != 0,
            bb[WHITE_ROOK] | bb[BLACK_ROOK] != 0,
            bb[WHITE_KNIGHT] | bb[BLACK_KNIGHT] | bb[WHITE_BISHOP] | bb[BLACK_BISHOP] != 0,
        )
    }

    /// `sum(clamp(v)^2 * w)`, taken as `(clamp(v) * w) * clamp(v)`: the first product in 16 bits,
    /// exact because the loader refuses any `|w| > MAX_OUTPUT_WEIGHT`, the second widened to 32.
    /// That is the shape of `pmaddwd` / `smlal`, eight or more lanes of i16 per instruction instead
    /// of two 32-bit multiplies per neuron, and its value is the exact formula's bit for bit.
    ///
    /// The 32-bit lanes hold at most `255^2 * 128 * 256 = 2_130_739_200 < i32::MAX` per 256 neurons;
    /// their wrapping sums are exact modulo 2^32 and therefore exact. With 256 neurons that is the
    /// whole row and the result stays in 32 bits, the code of every release up to v0.55.0-NNUE (any edit of this
    /// hot path moved the search speed by 1-2 % through code layout alone, Matt-Magie step 103).
    #[cfg(feature = "hidden256")]
    fn screlu_dot(acc: &[i16; NNUE_HIDDEN_SIZE], weights: &[i16; NNUE_HIDDEN_SIZE]) -> i32 {
        let mut sum: i32 = 0;
        for i in 0..NNUE_HIDDEN_SIZE {
            let clamped = acc[i].clamp(0, NNUE_QA as i16);
            let product = clamped.wrapping_mul(weights[i]);
            sum = sum.wrapping_add(product as i32 * clamped as i32);
        }
        sum
    }

    /// The 512-neuron network (the default since v0.60.0-NNUE): the same products in 64 bits, one
    /// perspective of 512 saturated neurons already exceeds 32 bits. With AVX2 the 256-bit kernel
    /// [`Self::screlu_dot_avx2`] (the auto-vectorised loop runs at 128 bits only), otherwise
    /// [`Self::screlu_dot_scalar`]; both give the exact formula's value.
    #[cfg(not(any(feature = "hidden256", feature = "layer-stack")))]
    #[inline(always)]
    fn screlu_dot(acc: &[i16; NNUE_HIDDEN_SIZE], weights: &[i16; NNUE_HIDDEN_SIZE]) -> i64 {
        #[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
        {
            // SAFETY: the binary is built for AVX2.
            unsafe { Self::screlu_dot_avx2(acc, weights) }
        }
        #[cfg(not(all(target_arch = "x86_64", target_feature = "avx2")))]
        {
            Self::screlu_dot_scalar(acc, weights)
        }
    }

    /// The portable 512-neuron dot product: 32-bit chunks of `SCRELU_CHUNK` neurons, each exact as
    /// in the 256-neuron code, summed in 64 bits.
    #[cfg(all(not(any(feature = "hidden256", feature = "layer-stack")), any(test, not(all(target_arch = "x86_64", target_feature = "avx2")))))]
    fn screlu_dot_scalar(acc: &[i16; NNUE_HIDDEN_SIZE], weights: &[i16; NNUE_HIDDEN_SIZE]) -> i64 {
        let (acc_chunks, _) = acc.as_chunks::<SCRELU_CHUNK>();
        let (weight_chunks, _) = weights.as_chunks::<SCRELU_CHUNK>();
        let mut total: i64 = 0;
        for (acc, weights) in acc_chunks.iter().zip(weight_chunks) {
            let mut sum: i32 = 0;
            for i in 0..SCRELU_CHUNK {
                let clamped = acc[i].clamp(0, NNUE_QA as i16);
                let product = clamped.wrapping_mul(weights[i]);
                sum = sum.wrapping_add(product as i32 * clamped as i32);
            }
            total += sum as i64;
        }
        total
    }

    /// [`Self::screlu_dot_scalar`] with 256-bit AVX2: 32 neurons per step, `mullo(c, w)` (exact in
    /// 16 bits, see `MAX_OUTPUT_WEIGHT`) and `madd(.., c)` into two registers of eight 32-bit lanes.
    /// Every lane collects `NNUE_HIDDEN_SIZE / 8` products of at most `255^2 * 128` and so cannot
    /// overflow (asserted below); the lanes are summed in 64 bits. The value is the exact formula's.
    ///
    /// # Safety
    /// The CPU must support AVX2.
    #[cfg(all(not(any(feature = "hidden256", feature = "layer-stack")), target_arch = "x86_64", any(test, target_feature = "avx2")))]
    #[target_feature(enable = "avx2")]
    unsafe fn screlu_dot_avx2(acc: &[i16; NNUE_HIDDEN_SIZE], weights: &[i16; NNUE_HIDDEN_SIZE]) -> i64 {
        use std::arch::x86_64::*;
        const _: () = assert!(
            (NNUE_QA as i64) * (NNUE_QA as i64) * (MAX_OUTPUT_WEIGHT as i64) * (NNUE_HIDDEN_SIZE as i64 / 8) <= i32::MAX as i64,
            "one 32-bit lane must hold its share of the products"
        );
        let zero = _mm256_setzero_si256();
        let ceiling = _mm256_set1_epi16(NNUE_QA as i16);
        let term = |a: *const i16, w: *const i16| {
            // SAFETY: the caller passes pointers to 16 readable i16 each; unaligned loads.
            let (a, w) = unsafe { (_mm256_loadu_si256(a as *const __m256i), _mm256_loadu_si256(w as *const __m256i)) };
            let clamped = _mm256_min_epi16(_mm256_max_epi16(a, zero), ceiling);
            _mm256_madd_epi16(_mm256_mullo_epi16(clamped, w), clamped)
        };
        let (mut even, mut odd) = (zero, zero);
        for (a, w) in acc.as_chunks::<32>().0.iter().zip(weights.as_chunks::<32>().0) {
            // SAFETY: `a` and `w` are 32 i16 each: two halves of 16.
            unsafe {
                even = _mm256_add_epi32(even, term(a.as_ptr(), w.as_ptr()));
                odd = _mm256_add_epi32(odd, term(a.as_ptr().add(16), w.as_ptr().add(16)));
            }
        }
        let lanes = _mm256_add_epi32(even, odd);
        let wide = _mm256_add_epi64(
            _mm256_cvtepi32_epi64(_mm256_castsi256_si128(lanes)),
            _mm256_cvtepi32_epi64(_mm256_extracti128_si256::<1>(lanes)),
        );
        let half = _mm_add_epi64(_mm256_castsi256_si128(wide), _mm256_extracti128_si256::<1>(wide));
        _mm_cvtsi128_si64(half) + _mm_extract_epi64::<1>(half)
    }

    pub fn refresh_perspective(
        board: &Board,
        net: &NNUENetwork,
        perspective: usize,
        out: &mut [i16; NNUE_HIDDEN_SIZE],
    ) {
        if !net.loaded {
            return;
        }

        let king_sq = if perspective == 0 {
            board.bitboards[WHITE_KING].trailing_zeros() as usize
        } else {
            board.bitboards[BLACK_KING].trailing_zeros() as usize
        };

        if king_sq >= 64 {
            return;
        }

        let king_bucket = get_king_bucket(king_sq, perspective);
        out.copy_from_slice(&net.ft_biases.0);

        let pieces_list = [
            (board.bitboards[WHITE_PAWN], 0, 0),
            (board.bitboards[WHITE_KNIGHT], 1, 0),
            (board.bitboards[WHITE_BISHOP], 2, 0),
            (board.bitboards[WHITE_ROOK], 3, 0),
            (board.bitboards[WHITE_QUEEN], 4, 0),
            (board.bitboards[WHITE_KING], 5, 0),
            (board.bitboards[BLACK_PAWN], 0, 1),
            (board.bitboards[BLACK_KNIGHT], 1, 1),
            (board.bitboards[BLACK_BISHOP], 2, 1),
            (board.bitboards[BLACK_ROOK], 3, 1),
            (board.bitboards[BLACK_QUEEN], 4, 1),
            (board.bitboards[BLACK_KING], 5, 1),
        ];

        for (mut bb, piece_type, piece_color) in pieces_list {
            while bb != 0 {
                let sq = bb.trailing_zeros() as usize;
                bb &= bb - 1;

                let (bucket, input_idx) = get_feature_index(perspective, piece_type, piece_color, sq, &king_bucket);
                let weights = &net.ft_weights[bucket][input_idx];
                for i in 0..NNUE_HIDDEN_SIZE {
                    out[i] += weights[i];
                }
            }
        }
    }

    /// [`Self::refresh_perspective`] from the Finny table: the cached accumulator of this king bucket,
    /// moved to the board by the pieces that differ, or a full rebuild that fills the entry the first
    /// time a bucket is used.
    pub fn refresh_perspective_cached(
        board: &Board,
        net: &NNUENetwork,
        perspective: usize,
        out: &mut [i16; NNUE_HIDDEN_SIZE],
        finny: &mut FinnyTable,
    ) {
        let king = if perspective == 0 { WHITE_KING } else { BLACK_KING };
        let king_sq = board.bitboards[king].trailing_zeros() as usize;
        if !net.loaded || king_sq >= 64 {
            Self::refresh_perspective(board, net, perspective, out);
            return;
        }
        let bucket = get_king_bucket(king_sq, perspective);
        let entry = &mut finny.entries[perspective][bucket.index][bucket.mirrored as usize];
        if !entry.valid {
            Self::refresh_perspective(board, net, perspective, &mut entry.acc);
            for (pieces, &(bb, _, _)) in entry.pieces.iter_mut().zip(FEATURE_PIECES.iter()) {
                *pieces = board.bitboards[bb];
            }
            entry.valid = true;
            crate::nnue_prof::record_finny(true, 0);
        } else {
            #[cfg(feature = "nnue-prof")]
            let mut changed = 0u64;
            for (pieces, &(bb, piece_type, color)) in entry.pieces.iter_mut().zip(FEATURE_PIECES.iter()) {
                #[cfg(feature = "nnue-prof")]
                {
                    changed += ((*pieces) ^ board.bitboards[bb]).count_ones() as u64;
                }
                let (old, new) = (*pieces, board.bitboards[bb]);
                let mut removed = old & !new;
                while removed != 0 {
                    let sq = removed.trailing_zeros() as usize;
                    removed &= removed - 1;
                    let (b, idx) = get_feature_index(perspective, piece_type, color, sq, &bucket);
                    sub_weights(&mut entry.acc, &net.ft_weights[b][idx]);
                }
                let mut added = new & !old;
                while added != 0 {
                    let sq = added.trailing_zeros() as usize;
                    added &= added - 1;
                    let (b, idx) = get_feature_index(perspective, piece_type, color, sq, &bucket);
                    add_weights(&mut entry.acc, &net.ft_weights[b][idx]);
                }
                *pieces = new;
            }
            #[cfg(feature = "nnue-prof")]
            crate::nnue_prof::record_finny(false, changed);
        }
        *out = entry.acc;
    }

    /// [`Self::update_accumulator_into`] returning the child by value, for the tests.
    #[cfg(test)]
    pub fn update_accumulator(
        parent: &NNUEAccumulator,
        board: &Board,
        turn: &Turn,
        move_info: &MoveInformation,
        net: &NNUENetwork,
    ) -> NNUEAccumulator {
        let mut out = NNUEAccumulator::new();
        Self::update_accumulator_into(parent, &mut out, board, turn, move_info, net, &mut FinnyTable::new());
        out
    }

    /// The child's accumulator after `turn`, written into `out` (Matt-Magie step 79, review item
    /// N1): each perspective in one pass, `parent - removed + added`, in the order the separate
    /// copy, subtract and add passes used, so the values are bit-identical to them - only the
    /// zeroing, the separate passes and the return by value are gone. A king that crosses a bucket
    /// boundary rebuilds its perspective from the board, as before.
    pub fn update_accumulator_into(
        parent: &NNUEAccumulator,
        out: &mut NNUEAccumulator,
        board: &Board,
        turn: &Turn,
        move_info: &MoveInformation,
        net: &NNUENetwork,
        finny: &mut FinnyTable,
    ) {
        let start = crate::nnue_prof::cycles();
        let mut refreshed = false;
        Self::update_accumulator_into_inner(parent, out, board, turn, move_info, net, finny, &mut refreshed);
        crate::nnue_prof::record_update(start, refreshed);
    }

    fn update_accumulator_into_inner(
        parent: &NNUEAccumulator,
        out: &mut NNUEAccumulator,
        board: &Board,
        turn: &Turn,
        move_info: &MoveInformation,
        net: &NNUENetwork,
        finny: &mut FinnyTable,
        refreshed: &mut bool,
    ) {
        if !net.loaded {
            *out = NNUEAccumulator::new();
            return;
        }
        if !parent.computed {
            *out = Self::compute_accumulator_inner(board, net);
            return;
        }

        let white_king_sq = board.bitboards[WHITE_KING].trailing_zeros() as usize;
        let black_king_sq = board.bitboards[BLACK_KING].trailing_zeros() as usize;

        if white_king_sq >= 64 || black_king_sq >= 64 {
            *out = Self::compute_accumulator_inner(board, net);
            return;
        }

        let moved_piece = move_info.moved_piece;
        let from = turn.from as usize;
        let to = turn.to as usize;

        let is_castling = (moved_piece == 15 || moved_piece == 25) && (to as i8 - from as i8).abs() == 2;
        let is_en_passant = (moved_piece == 10 || moved_piece == 20) && (to as i8 == move_info.en_passante);
        let is_promotion = turn.is_promotion();

        let (removed, removed_count, added, added_count) = if is_castling {
            let mut rem = [(0u8, 0usize); 2];
            let mut add = [(0u8, 0usize); 2];
            rem[0] = (moved_piece, from);
            add[0] = (moved_piece, to);
            let mut rc = 1;
            let mut ac = 1;

            let (rook_from, rook_to, rook_piece) = match to {
                6 => (7, 5, 11),    // White short
                2 => (0, 3, 11),    // White long
                62 => (63, 61, 21), // Black short
                58 => (56, 59, 21), // Black long
                _ => (0, 0, 0),
            };
            if rook_piece != 0 {
                rem[1] = (rook_piece, rook_from);
                add[1] = (rook_piece, rook_to);
                rc = 2;
                ac = 2;
            }
            (rem, rc, add, ac)
        } else if is_en_passant {
            let mut rem = [(0u8, 0usize); 2];
            let mut add = [(0u8, 0usize); 2];
            rem[0] = (moved_piece, from);
            add[0] = (moved_piece, to);
            let (victim_sq, victim_piece) = if moved_piece == 10 {
                (to - 8, 20)
            } else {
                (to + 8, 10)
            };
            rem[1] = (victim_piece, victim_sq);
            (rem, 2, add, 1)
        } else if is_promotion {
            let mut rem = [(0u8, 0usize); 2];
            let mut add = [(0u8, 0usize); 2];
            rem[0] = (moved_piece, from);
            add[0] = (turn.promotion, to);
            let rc = if move_info.capture != 0 {
                rem[1] = (move_info.capture, to);
                2
            } else {
                1
            };
            (rem, rc, add, 1)
        } else {
            let mut rem = [(0u8, 0usize); 2];
            let mut add = [(0u8, 0usize); 2];
            rem[0] = (moved_piece, from);
            add[0] = (moved_piece, to);
            let rc = if move_info.capture != 0 {
                rem[1] = (move_info.capture, to);
                2
            } else {
                1
            };
            (rem, rc, add, 1)
        };

        let removed = &removed[..removed_count];
        let added = &added[..added_count];

        // White perspective
        let white_bucket = get_king_bucket(white_king_sq, 0);
        let white_refresh = moved_piece == 15 && {
            let old_bucket = get_king_bucket(from, 0);
            old_bucket.index != white_bucket.index || old_bucket.mirrored != white_bucket.mirrored
        };
        if white_refresh {
            Self::refresh_perspective_cached(board, net, 0, &mut out.white, finny);
            *refreshed = true;
        } else {
            apply_delta(&mut out.white, &parent.white, 0, removed, added, &white_bucket, net);
        }

        // Black perspective
        let black_bucket = get_king_bucket(black_king_sq, 1);
        let black_refresh = moved_piece == 25 && {
            let old_bucket = get_king_bucket(from, 1);
            old_bucket.index != black_bucket.index || old_bucket.mirrored != black_bucket.mirrored
        };
        if black_refresh {
            Self::refresh_perspective_cached(board, net, 1, &mut out.black, finny);
            *refreshed = true;
        } else {
            apply_delta(&mut out.black, &parent.black, 1, removed, added, &black_bucket, net);
        }

        out.computed = true;
    }

    pub fn evaluate_with_accumulator(board: &Board, net: &NNUENetwork, acc: &NNUEAccumulator) -> i16 {
        let start = crate::nnue_prof::cycles();
        let eval = Self::evaluate_with_accumulator_inner(board, net, acc);
        crate::nnue_prof::record_eval(start);
        eval
    }

    fn evaluate_with_accumulator_inner(board: &Board, net: &NNUENetwork, acc: &NNUEAccumulator) -> i16 {
        if !net.loaded || !acc.computed {
            return 0;
        }

        let output_bucket = Self::get_output_bucket(board);
        let (us_acc, them_acc) = if board.white_to_move {
            (&acc.white, &acc.black)
        } else {
            (&acc.black, &acc.white)
        };

        #[cfg(feature = "layer-stack")]
        let final_eval = Self::stack_output(net, output_bucket, us_acc, them_acc);
        #[cfg(not(feature = "layer-stack"))]
        let final_eval = {
            let [us_weights, them_weights] = &net.output_weights[output_bucket];
            Self::output_layer(Self::screlu_dot(us_acc, us_weights),
                Self::screlu_dot(them_acc, them_weights), net.output_biases[output_bucket])
        };

        if board.white_to_move {
            final_eval
        } else {
            -final_eval
        }
    }

    /// The output neuron from the two dot products, in centipawns for the side to move. With 256
    /// neurons in 32 bits as in every release up to v0.55.0-NNUE; a saturated network (every neuron at `QA`,
    /// every weight at the bound) would overflow the sum of both perspectives, which no trained
    /// network comes near (it would be an evaluation beyond 200 000 cp).
    #[cfg(feature = "hidden256")]
    #[inline(always)]
    fn output_layer(us: i32, them: i32, bias: i16) -> i16 {
        let mut output = us + them;
        output /= NNUE_QA;
        output += bias as i32;
        let eval = (output * NNUE_SCALE) / (NNUE_QA * NNUE_QB);
        eval.clamp(i16::MIN as i32, i16::MAX as i32) as i16
    }

    /// The 512-neuron network in 64 bits throughout, free of overflow for any weights the loader accepts
    /// (test `a_saturated_network_evaluates_to_the_clamp_bound_without_overflow`). The bound is
    /// symmetric so that the negation for Black cannot overflow either.
    #[cfg(not(any(feature = "hidden256", feature = "layer-stack")))]
    #[inline(always)]
    fn output_layer(us: i64, them: i64, bias: i16) -> i16 {
        let mut output = us + them;
        output /= NNUE_QA as i64;
        output += bias as i64;
        let eval = (output * NNUE_SCALE as i64) / (NNUE_QA * NNUE_QB) as i64;
        eval.clamp(-(i16::MAX as i64), i16::MAX as i64) as i16
    }

    /// The first stack layer's integer dot products for every row of `bucket` (roadmap 9.5b B3):
    /// `sum a * w` over both perspectives with the 8-bit activations `a` of [`stack_activation`] and
    /// the i8 weights, in units of `QA^2 * QB / 512`. Exact in 32 bits: at most
    /// `2 * NNUE_HIDDEN_SIZE * 127 * 128` per row.
    #[cfg(feature = "layer-stack")]
    #[inline(always)]
    fn stack_first_layer(
        net: &NNUENetwork,
        bucket: usize,
        us: &[i16; NNUE_HIDDEN_SIZE],
        them: &[i16; NNUE_HIDDEN_SIZE],
    ) -> [i32; NNUE_STACK_L1] {
        let columns: &[StackColumn; STACK_GROUPS] =
            net.stack_columns[bucket * STACK_GROUPS..(bucket + 1) * STACK_GROUPS].try_into().unwrap();
        #[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
        {
            if net.stack_vnni {
                // SAFETY: `stack_vnni` is only set when the CPU reports AVX-512 VNNI and VL.
                unsafe { Self::stack_first_layer_vnni(us, them, columns) }
            } else {
                // SAFETY: the binary is built for AVX2.
                unsafe { Self::stack_first_layer_avx2(us, them, columns) }
            }
        }
        #[cfg(not(all(target_arch = "x86_64", target_feature = "avx2")))]
        {
            Self::stack_first_layer_scalar(us, them, columns)
        }
    }

    /// [`Self::stack_first_layer`] on the bucket's columns, portable: every group of four values
    /// with a nonzero activation adds its column to all rows.
    #[cfg(all(feature = "layer-stack", any(test, not(all(target_arch = "x86_64", target_feature = "avx2")))))]
    fn stack_first_layer_scalar(
        us: &[i16; NNUE_HIDDEN_SIZE],
        them: &[i16; NNUE_HIDDEN_SIZE],
        columns: &[StackColumn; STACK_GROUPS],
    ) -> [i32; NNUE_STACK_L1] {
        let mut sums = [0i32; NNUE_STACK_L1];
        let groups = us.as_chunks::<STACK_GROUP>().0.iter().chain(them.as_chunks::<STACK_GROUP>().0);
        for (group, column) in groups.zip(columns) {
            let a = group.map(stack_activation);
            if a == [0; STACK_GROUP] {
                continue;
            }
            for (sum, w) in sums.iter_mut().zip(column.0.as_chunks::<STACK_GROUP>().0) {
                *sum += (0..STACK_GROUP).map(|k| a[k] as i32 * w[k] as i32).sum::<i32>();
            }
        }
        sums
    }

    /// Pass 1 of the AVX2 and VNNI first stack layer, over blocks of 32 values: clamp, square and
    /// round by `mulhrs(c, c << 6) = (64 c^2 + 2^14) >> 15` (the scalar `(c^2 + 256) >> 9`), pack
    /// to u8 into `groups` (one i32 of four activations per group), and append the indices of the
    /// nonzero groups (positive 32-bit lanes, every byte is at most 127) to `nonzero` without
    /// branches through [`STACK_NONZERO_LANES`]. Returns their number. Writes all of `groups` and
    /// `nonzero` below the count, so neither buffer needs zeroing.
    ///
    /// # Safety
    /// The CPU must support AVX2; `groups` and `nonzero` must hold `STACK_GROUPS` values each.
    #[cfg(all(feature = "layer-stack", target_arch = "x86_64", any(test, target_feature = "avx2")))]
    #[target_feature(enable = "avx2")]
    #[inline]
    unsafe fn stack_nonzero_groups_avx2(
        us: &[i16; NNUE_HIDDEN_SIZE],
        them: &[i16; NNUE_HIDDEN_SIZE],
        groups: *mut i32,
        nonzero: *mut u16,
    ) -> usize {
        use std::arch::x86_64::*;
        const _: () = assert!(STACK_ACTIVATION_SHIFT == 9, "mulhrs by c << 6 divides by 512");
        const _: () = assert!(STACK_GROUPS <= u16::MAX as usize);
        let zero = _mm256_setzero_si256();
        let ceiling = _mm256_set1_epi16(NNUE_QA as i16);
        let square = |v: __m256i| {
            let c = _mm256_min_epi16(_mm256_max_epi16(v, zero), ceiling);
            _mm256_mulhrs_epi16(c, _mm256_slli_epi16::<6>(c))
        };
        let mut count = 0usize;
        let mut base = _mm_setzero_si128();
        let eight = _mm_set1_epi16(8);
        let blocks = us.as_chunks::<32>().0.iter().chain(them.as_chunks::<32>().0);
        for (block, values) in blocks.enumerate() {
            // SAFETY: `values` is 32 i16 = two unaligned 32-byte loads; block `block` covers groups
            // `8 * block ..` of the `STACK_GROUPS` in `groups`; `count <= 8 * block`, so the eight
            // indices stored at `count` stay inside `nonzero`; the table row is 16 bytes.
            unsafe {
                let (low, high) =
                    (_mm256_loadu_si256(values.as_ptr() as *const __m256i), _mm256_loadu_si256(values.as_ptr().add(16) as *const __m256i));
                // `packus` interleaves the 128-bit lanes of its inputs; the permute restores value order.
                let packed = _mm256_permute4x64_epi64::<0b11_01_10_00>(_mm256_packus_epi16(square(low), square(high)));
                _mm256_storeu_si256(groups.add(block * 8) as *mut __m256i, packed);
                let mask = _mm256_movemask_ps(_mm256_castsi256_ps(_mm256_cmpgt_epi32(packed, zero))) as usize;
                let lanes = _mm_loadu_si128(STACK_NONZERO_LANES[mask].as_ptr() as *const __m128i);
                _mm_storeu_si128(nonzero.add(count) as *mut __m128i, _mm_add_epi16(base, lanes));
                count += mask.count_ones() as usize;
            }
            base = _mm_add_epi16(base, eight);
        }

        count
    }

    /// [`Self::stack_first_layer_scalar`] with AVX2: pass 1 by [`Self::stack_nonzero_groups_avx2`],
    /// then over the nonzero groups two at a time in separate sums: four activations broadcast,
    /// `maddubs` against the i8 column (pairs summed in 16 bits, at most `2 * 127 * 128`, no
    /// saturation) and `madd` by 1, eight rows per register (one register for 8 rows, two for 16).
    ///
    /// # Safety
    /// The CPU must support AVX2.
    #[cfg(all(feature = "layer-stack", target_arch = "x86_64", any(test, target_feature = "avx2")))]
    #[target_feature(enable = "avx2")]
    unsafe fn stack_first_layer_avx2(
        us: &[i16; NNUE_HIDDEN_SIZE],
        them: &[i16; NNUE_HIDDEN_SIZE],
        columns: &[StackColumn; STACK_GROUPS],
    ) -> [i32; NNUE_STACK_L1] {
        use std::arch::x86_64::*;
        use std::mem::MaybeUninit;
        let mut groups = MaybeUninit::<[i32; STACK_GROUPS]>::uninit();
        let mut nonzero = MaybeUninit::<[u16; STACK_GROUPS]>::uninit();
        let (groups, nonzero) = (groups.as_mut_ptr() as *mut i32, nonzero.as_mut_ptr() as *mut u16);
        // SAFETY: AVX2 by this function's contract; both buffers hold `STACK_GROUPS` values.
        let count = unsafe { Self::stack_nonzero_groups_avx2(us, them, groups, nonzero) };
        let ones = _mm256_set1_epi16(1);
        // SAFETY: `i < count`, see `stack_column_registers`.
        let product = |i: usize| unsafe {
            let (a, w) = Self::stack_column_registers(groups, nonzero, columns, i);
            w.map(|w| _mm256_madd_epi16(_mm256_maddubs_epi16(a, w), ones))
        };
        let zero = _mm256_setzero_si256();
        let (mut sums_a, mut sums_b) = ([zero; STACK_REGS], [zero; STACK_REGS]);
        let mut i = 0;
        while i + 1 < count {
            let p = product(i);
            let q = product(i + 1);
            for r in 0..STACK_REGS {
                sums_a[r] = _mm256_add_epi32(sums_a[r], p[r]);
                sums_b[r] = _mm256_add_epi32(sums_b[r], q[r]);
            }
            i += 2;
        }
        if i < count {
            let p = product(i);
            for r in 0..STACK_REGS {
                sums_a[r] = _mm256_add_epi32(sums_a[r], p[r]);
            }
        }
        Self::store_stack_sums(sums_a, sums_b)
    }

    /// [`Self::stack_first_layer_avx2`] with AVX-512 VNNI on 256-bit registers (step 130 C1): pass 2
    /// adds each nonzero group by one `vpdpbusd`, which sums the four u8 x i8 products into 32 bits
    /// directly. `maddubs` never saturates here (see above), so the integers are the same.
    ///
    /// # Safety
    /// The CPU must support AVX2, AVX-512 VNNI and AVX-512 VL.
    #[cfg(all(feature = "layer-stack", target_arch = "x86_64", any(test, target_feature = "avx2")))]
    #[target_feature(enable = "avx2,avx512vnni,avx512vl")]
    unsafe fn stack_first_layer_vnni(
        us: &[i16; NNUE_HIDDEN_SIZE],
        them: &[i16; NNUE_HIDDEN_SIZE],
        columns: &[StackColumn; STACK_GROUPS],
    ) -> [i32; NNUE_STACK_L1] {
        use std::arch::x86_64::*;
        use std::mem::MaybeUninit;
        let mut groups = MaybeUninit::<[i32; STACK_GROUPS]>::uninit();
        let mut nonzero = MaybeUninit::<[u16; STACK_GROUPS]>::uninit();
        let (groups, nonzero) = (groups.as_mut_ptr() as *mut i32, nonzero.as_mut_ptr() as *mut u16);
        // SAFETY: AVX2 by this function's contract; both buffers hold `STACK_GROUPS` values.
        let count = unsafe { Self::stack_nonzero_groups_avx2(us, them, groups, nonzero) };
        let zero = _mm256_setzero_si256();
        let (mut sums_a, mut sums_b) = ([zero; STACK_REGS], [zero; STACK_REGS]);
        let mut i = 0;
        while i + 1 < count {
            // SAFETY: `i + 1 < count`, see `stack_column_registers`.
            let ((a, w), (b, v)) = unsafe {
                (Self::stack_column_registers(groups, nonzero, columns, i), Self::stack_column_registers(groups, nonzero, columns, i + 1))
            };
            for r in 0..STACK_REGS {
                sums_a[r] = _mm256_dpbusd_epi32(sums_a[r], a, w[r]);
                sums_b[r] = _mm256_dpbusd_epi32(sums_b[r], b, v[r]);
            }
            i += 2;
        }
        if i < count {
            // SAFETY: `i < count`.
            let (a, w) = unsafe { Self::stack_column_registers(groups, nonzero, columns, i) };
            for r in 0..STACK_REGS {
                sums_a[r] = _mm256_dpbusd_epi32(sums_a[r], a, w[r]);
            }
        }
        Self::store_stack_sums(sums_a, sums_b)
    }

    /// The `i`-th nonzero group of pass 1: its four activations broadcast to every 32-bit lane, and
    /// its column's `STACK_REGS` registers of eight rows of four i8 weights.
    ///
    /// # Safety
    /// AVX2; `i` is below the count pass 1 returned for `groups` and `nonzero`, so the index was
    /// written and is below `STACK_GROUPS`, its group was written, and a `StackColumn` is
    /// `STACK_REGS` 32-byte registers on a 32-byte boundary.
    #[cfg(all(feature = "layer-stack", target_arch = "x86_64", any(test, target_feature = "avx2")))]
    #[target_feature(enable = "avx2")]
    #[inline]
    unsafe fn stack_column_registers(
        groups: *const i32,
        nonzero: *const u16,
        columns: &[StackColumn; STACK_GROUPS],
        i: usize,
    ) -> (std::arch::x86_64::__m256i, [std::arch::x86_64::__m256i; STACK_REGS]) {
        use std::arch::x86_64::*;
        // SAFETY: the caller's contract.
        unsafe {
            let group = *nonzero.add(i) as usize;
            let a = _mm256_set1_epi32(*groups.add(group));
            let column = columns.get_unchecked(group).0.as_ptr() as *const __m256i;
            (a, std::array::from_fn(|r| _mm256_load_si256(column.add(r))))
        }
    }

    /// Adds the two interleaved sums of pass 2 and stores them as the rows' 32-bit totals.
    #[cfg(all(feature = "layer-stack", target_arch = "x86_64", any(test, target_feature = "avx2")))]
    #[target_feature(enable = "avx2")]
    #[inline]
    fn store_stack_sums(
        sums_a: [std::arch::x86_64::__m256i; STACK_REGS],
        sums_b: [std::arch::x86_64::__m256i; STACK_REGS],
    ) -> [i32; NNUE_STACK_L1] {
        use std::arch::x86_64::*;
        let mut sums = [0i32; NNUE_STACK_L1];
        for r in 0..STACK_REGS {
            // SAFETY: `sums` is `8 * STACK_REGS` i32 = `STACK_REGS` 32-byte stores.
            unsafe { _mm256_storeu_si256(sums.as_mut_ptr().add(8 * r) as *mut __m256i, _mm256_add_epi32(sums_a[r], sums_b[r])) };
        }
        sums
    }

    /// The factor from the first stack layer's integer sums to the trainer's floats.
    #[cfg(feature = "layer-stack")]
    const STACK_DOT_SCALE: f32 = (1 << STACK_ACTIVATION_SHIFT) as f32 / (NNUE_QA * NNUE_QA * NNUE_QB) as f32;

    /// The stack after the first layer's integer sums `dots`: scaling plus bias and SCReLU of the
    /// first layer, then `NNUE_STACK_L1 -> NNUE_STACK_L2 -> SCReLU -> 1` in f32, in the trainer's
    /// units. Portable; sums in input order. The x86-64-v3 builds use [`Self::stack_head_tail_avx2`].
    #[cfg(all(feature = "layer-stack", any(test, not(all(target_arch = "x86_64", target_feature = "avx2", target_feature = "fma")))))]
    fn stack_head_tail_scalar(stack: &LayerStack, dots: &[i32; NNUE_STACK_L1]) -> f32 {
        let first: [f32; NNUE_STACK_L1] =
            std::array::from_fn(|neuron| screlu_f32(dots[neuron] as f32 * Self::STACK_DOT_SCALE + stack.l1_biases[neuron]));
        let mut hidden = stack.l2_biases;
        for (x, weights) in first.iter().zip(&stack.l2_weights) {
            for (h, w) in hidden.iter_mut().zip(weights) {
                *h += w * x;
            }
        }
        let mut output = stack.l3_bias;
        for (w, h) in stack.l3_weights.iter().zip(hidden) {
            output += w * screlu_f32(h);
        }
        output
    }

    /// [`Self::stack_head_tail_scalar`] in AVX2 registers with FMA (step 132): the first layer's
    /// `NNUE_STACK_L1` neurons in one or two registers, the second layer's 32 neurons in four, one
    /// broadcast and four FMA per input, and the output as four FMA lanes summed at the end. The
    /// summation order differs from the scalar path, so results agree up to f32 rounding.
    ///
    /// # Safety
    /// The CPU must support AVX2 and FMA.
    #[cfg(all(feature = "layer-stack", target_arch = "x86_64", any(test, all(target_feature = "avx2", target_feature = "fma"))))]
    #[target_feature(enable = "avx2,fma")]
    unsafe fn stack_head_tail_avx2(stack: &LayerStack, dots: &[i32; NNUE_STACK_L1]) -> f32 {
        use std::arch::x86_64::*;
        const LANES: usize = 8;
        const HIDDEN_REGS: usize = NNUE_STACK_L2 / LANES;
        const _: () = assert!(NNUE_STACK_L1.is_multiple_of(LANES) && NNUE_STACK_L2.is_multiple_of(LANES));
        let (zero, one) = (_mm256_setzero_ps(), _mm256_set1_ps(1.0));
        let screlu = |x: __m256| {
            let c = _mm256_min_ps(_mm256_max_ps(x, zero), one);
            _mm256_mul_ps(c, c)
        };
        let scale = _mm256_set1_ps(Self::STACK_DOT_SCALE);
        let mut first = [0.0f32; NNUE_STACK_L1];
        for r in 0..NNUE_STACK_L1 / LANES {
            // SAFETY: `r * LANES + LANES <= NNUE_STACK_L1` for `dots`, `l1_biases` and `first`.
            unsafe {
                let sums = _mm256_cvtepi32_ps(_mm256_loadu_si256(dots.as_ptr().add(r * LANES) as *const __m256i));
                let biases = _mm256_loadu_ps(stack.l1_biases.as_ptr().add(r * LANES));
                _mm256_storeu_ps(first.as_mut_ptr().add(r * LANES), screlu(_mm256_fmadd_ps(sums, scale, biases)));
            }
        }
        // SAFETY: every load reads `LANES` floats at `j * LANES < NNUE_STACK_L2` of a row of
        // `NNUE_STACK_L2` floats.
        unsafe {
            let mut hidden: [__m256; HIDDEN_REGS] =
                std::array::from_fn(|j| _mm256_loadu_ps(stack.l2_biases.as_ptr().add(j * LANES)));
            for (x, weights) in first.iter().zip(&stack.l2_weights) {
                let x = _mm256_set1_ps(*x);
                for (j, h) in hidden.iter_mut().enumerate() {
                    *h = _mm256_fmadd_ps(_mm256_loadu_ps(weights.as_ptr().add(j * LANES)), x, *h);
                }
            }
            let mut output = zero;
            for (j, h) in hidden.into_iter().enumerate() {
                output = _mm256_fmadd_ps(_mm256_loadu_ps(stack.l3_weights.as_ptr().add(j * LANES)), screlu(h), output);
            }
            let half = _mm_add_ps(_mm256_castps256_ps128(output), _mm256_extractf128_ps::<1>(output));
            let pair = _mm_add_ps(half, _mm_movehl_ps(half, half));
            let single = _mm_add_ss(pair, _mm_shuffle_ps::<0b01>(pair, pair));
            _mm_cvtss_f32(single) + stack.l3_bias
        }
    }

    /// Roadmap 9.5: the stack of `bucket`, in centipawns for the side to move. The first layer takes
    /// the 8-bit integer dot products of [`Self::stack_first_layer`], scaled to the trainer's floats;
    /// the rest follows the trainer in f32. The result is truncated towards zero like the integer
    /// output layer and clamped symmetrically.
    #[cfg(feature = "layer-stack")]
    #[inline(always)]
    fn stack_output(net: &NNUENetwork, bucket: usize, us: &[i16; NNUE_HIDDEN_SIZE], them: &[i16; NNUE_HIDDEN_SIZE]) -> i16 {
        let stack = &net.stacks[bucket];
        let dots = Self::stack_first_layer(net, bucket, us, them);
        #[cfg(all(target_arch = "x86_64", target_feature = "avx2", target_feature = "fma"))]
        // SAFETY: the binary is built for AVX2 and FMA.
        let raw = unsafe { Self::stack_head_tail_avx2(stack, &dots) };
        #[cfg(not(all(target_arch = "x86_64", target_feature = "avx2", target_feature = "fma")))]
        let raw = Self::stack_head_tail_scalar(stack, &dots);

        let eval = raw * NNUE_SCALE as f32;
        eval.clamp(-(i16::MAX as f32), i16::MAX as f32) as i16
    }

    pub fn evaluate(board: &Board, net: &NNUENetwork) -> i16 {
        if !net.loaded {
            return 0;
        }

        let acc = Self::compute_accumulator(board, net);
        Self::evaluate_with_accumulator(board, net, &acc)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fen_service::FenService;

    /// The file of the embedded network, for the tests that load it from disk.
    const EMBEDDED_NET_FILE: &str =
        if cfg!(feature = "hidden256") {
            "eval_models/quantised256.bin"
        } else if cfg!(feature = "stack-l1-8") {
            "eval_models/quantised_ls8.bin"
        } else if cfg!(feature = "layer-stack") && cfg!(feature = "king-buckets-16") {
            "eval_models/quantised_kls.bin"
        } else if cfg!(feature = "layer-stack") {
            "eval_models/quantised_ls.bin"
        } else if cfg!(feature = "king-buckets-16") {
            "eval_models/quantised_kb.bin"
        } else if cfg!(feature = "endgame-buckets") {
            "eval_models/quantised_eb.bin"
        } else if cfg!(feature = "queen-buckets") {
            "eval_models/quantised_qb.bin"
        } else {
            "eval_models/quantised.bin"
        };

    #[test]
    fn test_nnue_model_loading_and_evaluation() {
        let net_result = NNUENetwork::load_from_file(EMBEDDED_NET_FILE);
        assert!(net_result.is_ok(), "Failed to load quantised.bin: {:?}", net_result.err());
        let net = net_result.unwrap();
        assert!(net.loaded);

        let fen_service = FenService;
        let board = fen_service.set_fen(crate::model::INIT_BOARD_FEN);
        let eval = NNUEService::evaluate(&board, &net);
        // Startpos evaluation should be reasonable (close to 0 cp)
        assert!(eval.abs() < 200, "Startpos NNUE eval should be reasonable, got: {}", eval);
    }

    /// Byte offset of the output weights in a network file: after the feature transformer weights
    /// and biases.
    const OUTPUT_WEIGHTS_OFFSET: usize = (NNUE_INPUT_BUCKETS * NNUE_INPUT_SIZE * NNUE_HIDDEN_SIZE + NNUE_HIDDEN_SIZE) * 2;

    fn embedded_net_with_output_weight(value: i16) -> Vec<u8> {
        let mut bytes = NNUENetwork::EMBEDDED_NET_BYTES.to_vec();
        let at = OUTPUT_WEIGHTS_OFFSET + 2 * (3 * 2 * NNUE_HIDDEN_SIZE + 17);
        bytes[at..at + 2].copy_from_slice(&value.to_le_bytes());
        bytes
    }

    /// The SCReLU dot product as `clamp(v)^2 * w` in 64 bits, the formula the fast path must match.
    fn screlu_dot_reference(acc: &[i16; NNUE_HIDDEN_SIZE], weights: &[i16; NNUE_HIDDEN_SIZE]) -> i64 {
        let mut sum: i64 = 0;
        for i in 0..NNUE_HIDDEN_SIZE {
            let clamped = (acc[i] as i64).clamp(0, NNUE_QA as i64);
            sum += clamped * clamped * weights[i] as i64;
        }
        sum
    }

    /// The fast path multiplies `clamp(v) * w` in 16 bits, which is exact only while
    /// `255 * |w| <= i16::MAX`: a net with an output weight of 128 loads, one of 129 does not. The
    /// 8-bit first stack layer accepts 127 at most.
    #[test]
    fn a_net_whose_output_weights_overflow_the_16_bit_product_is_rejected() {
        let largest = if NNUE_LAYER_STACK { 127 } else { 128 };
        assert!(NNUENetwork::load_from_bytes(&embedded_net_with_output_weight(largest)).is_ok());
        assert!(NNUENetwork::load_from_bytes(&embedded_net_with_output_weight(-128)).is_ok());
        for bad in [129, -129, i16::MAX, i16::MIN] {
            let err = NNUENetwork::load_from_bytes(&embedded_net_with_output_weight(bad)).err()
                .unwrap_or_else(|| panic!("output weight {bad} must be rejected"));
            assert!(err.contains("output weight"), "unexpected error: {err}");
        }
    }

    /// Roadmap 9.5b B3: a first stack layer weight of 128 fits the 16-bit product but not the i8 of
    /// the 8-bit layer, so the stack build refuses it.
    #[test]
    #[cfg(feature = "layer-stack")]
    fn a_stack_weight_beyond_i8_is_rejected() {
        let err = NNUENetwork::load_from_bytes(&embedded_net_with_output_weight(128)).err()
            .expect("a stack weight of 128 must be rejected");
        assert!(err.contains("8-bit"), "unexpected error: {err}");
    }

    /// The 16-bit product SCReLU equals `clamp(v)^2 * w` in 64 bits for every accumulator value
    /// class - below 0, the clamp bounds, above 255, the i16 extremes - and the weight bounds.
    #[test]
    #[cfg(not(feature = "layer-stack"))]
    fn the_screlu_dot_equals_the_exact_reference() {
        let mut state = 0x5EED_5C2E_u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let edges_acc = [i16::MIN, -1, 0, 1, 254, 255, 256, i16::MAX];
        let edges_w = [-128i16, -127, -1, 0, 1, 127, 128];
        for round in 0..2000 {
            let mut acc = [0i16; NNUE_HIDDEN_SIZE];
            let mut weights = [0i16; NNUE_HIDDEN_SIZE];
            for i in 0..NNUE_HIDDEN_SIZE {
                let r = next();
                acc[i] = if round % 4 == 0 { edges_acc[(r % 8) as usize] } else { (r as i16) % 600 - 150 };
                weights[i] = if round % 3 == 0 { edges_w[((r >> 20) % 7) as usize] } else { ((r >> 32) % 257) as i16 - 128 };
            }
            let expected = screlu_dot_reference(&acc, &weights);
            assert_eq!(NNUEService::screlu_dot(&acc, &weights) as i64, expected, "round {round}");
            #[cfg(not(feature = "hidden256"))]
            check_screlu_dot_kernels(&acc, &weights, expected);
        }
        let full = [NNUE_QA as i16; NNUE_HIDDEN_SIZE];
        for w in [128i16, -128] {
            let expected = screlu_dot_reference(&full, &[w; NNUE_HIDDEN_SIZE]);
            assert_eq!(NNUEService::screlu_dot(&full, &[w; NNUE_HIDDEN_SIZE]) as i64, expected);
            #[cfg(not(feature = "hidden256"))]
            check_screlu_dot_kernels(&full, &[w; NNUE_HIDDEN_SIZE], expected);
        }
    }

    /// The portable and, where the CPU has it, the AVX2 dot product both give `expected`, whichever
    /// of them the build dispatches to.
    #[cfg(not(any(feature = "hidden256", feature = "layer-stack")))]
    fn check_screlu_dot_kernels(acc: &[i16; NNUE_HIDDEN_SIZE], weights: &[i16; NNUE_HIDDEN_SIZE], expected: i64) {
        assert_eq!(NNUEService::screlu_dot_scalar(acc, weights), expected, "scalar");
        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 is available on this CPU.
            assert_eq!(unsafe { NNUEService::screlu_dot_avx2(acc, weights) }, expected, "avx2");
        }
    }

    /// Only the 512-neuron build is hardened (see `output_layer`).
    /// The worst case of the output layer: every neuron of both perspectives saturated at `QA` and
    /// every output weight at the bound +-128. The dot products then exceed 32 bits (per perspective
    /// from 512 neurons on, both summed already at 256), so the sum, the bias and the scaling run in
    /// 64 bits and the result is clamped to `+-i16::MAX`, which negates for Black without overflow.
    #[test]
    #[cfg(not(any(feature = "hidden256", feature = "layer-stack")))]
    fn a_saturated_network_evaluates_to_the_clamp_bound_without_overflow() {
        let fen_service = FenService;
        let white = fen_service.set_fen(crate::model::INIT_BOARD_FEN);
        let black = fen_service.set_fen("rnbqkbnr/pppppppp/8/8/4P3/8/PPPP1PPP/RNBQKBNR b KQkq - 0 1");
        let mut acc = NNUEAccumulator::new();
        acc.white = [NNUE_QA as i16; NNUE_HIDDEN_SIZE];
        acc.black = [NNUE_QA as i16; NNUE_HIDDEN_SIZE];
        acc.computed = true;
        for weight in [128i16, -128] {
            let mut net = NNUENetwork::new_empty();
            for bucket in net.output_weights.iter_mut() {
                *bucket = [[weight; NNUE_HIDDEN_SIZE]; 2];
            }
            net.loaded = true;
            let sign = weight.signum();
            assert_eq!(NNUEService::evaluate_with_accumulator(&white, &net, &acc), sign * i16::MAX, "w {weight}");
            assert_eq!(NNUEService::evaluate_with_accumulator(&black, &net, &acc), -sign * i16::MAX, "b {weight}");
        }
    }

    /// Roadmap 9.5: the stacks' f32 tensors in the file order of the trainer - every `l1b`, every
    /// `l2w` row by row, every `l2b`, every `l3w`, every `l3b` - land in their bucket's fields.
    #[test]
    #[cfg(feature = "layer-stack")]
    fn the_layer_stacks_are_read_tensor_by_tensor() {
        let count = NNUE_OUTPUT_BUCKETS * LayerStack::FLOATS;
        let bytes: Vec<u8> = (0..count).flat_map(|i| (i as f32).to_le_bytes()).collect();
        let stacks = read_layer_stacks(&bytes).unwrap();
        let (b, l1, l2) = (NNUE_OUTPUT_BUCKETS, NNUE_STACK_L1, NNUE_STACK_L2);
        let bucket = 3;
        assert_eq!(stacks[bucket].l1_biases[5], (bucket * l1 + 5) as f32);
        let l2w = b * l1;
        assert_eq!(stacks[bucket].l2_weights[2][7], (l2w + bucket * l2 * l1 + 7 * l1 + 2) as f32);
        let l2b = l2w + b * l2 * l1;
        assert_eq!(stacks[bucket].l2_biases[9], (l2b + bucket * l2 + 9) as f32);
        let l3w = l2b + b * l2;
        assert_eq!(stacks[bucket].l3_weights[31], (l3w + bucket * l2 + 31) as f32);
        let l3b = l3w + b * l2;
        assert_eq!(stacks[bucket].l3_bias, (l3b + bucket) as f32);
        assert_eq!(l3b + b, count);

        let mut bad = bytes.clone();
        bad[40..44].copy_from_slice(&f32::NAN.to_le_bytes());
        assert!(read_layer_stacks(&bad).is_err(), "a NaN must be refused");
        assert!(read_layer_stacks(&bytes[..bytes.len() - 4]).is_err(), "a short tail must be refused");
    }

    /// A synthetic layer-stack network: small pseudo-random weights in every layer of every bucket.
    #[cfg(feature = "layer-stack")]
    fn random_layer_stack_network(seed: u64) -> NNUENetwork {
        let mut state = seed;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut net = NNUENetwork::new_empty();
        for row in net.output_weights.iter_mut() {
            for half in row.iter_mut() {
                for w in half.iter_mut() {
                    *w = (next() % 256) as i16 - 128;
                }
            }
        }
        let mut float = || ((next() % 2001) as f32 - 1000.0) / 1000.0;
        for stack in net.stacks.iter_mut() {
            stack.l1_biases.iter_mut().for_each(|b| *b = float() * 0.5);
            stack.l2_weights.iter_mut().flatten().for_each(|w| *w = float());
            stack.l2_biases.iter_mut().for_each(|b| *b = float() * 0.5);
            stack.l3_weights.iter_mut().for_each(|w| *w = float() * 2.0);
            stack.l3_bias = float();
        }
        net.rebuild_stack_columns();
        net.loaded = true;
        net
    }

    /// The 8-bit first-layer dot product of one row in 64 bits: `round(clamp(v)^2 / 512) * w`.
    #[cfg(feature = "layer-stack")]
    fn stack_dot_reference(acc: &[i16; NNUE_HIDDEN_SIZE], weights: &[i16; NNUE_HIDDEN_SIZE]) -> i64 {
        acc.iter().zip(weights).map(|(&v, &w)| stack_activation(v) as i64 * w as i64).sum()
    }

    /// The stack in f64 from the trainer's formula on the engine's 8-bit first-layer activations,
    /// in centipawns for the side to move.
    #[cfg(feature = "layer-stack")]
    fn stack_reference(net: &NNUENetwork, bucket: usize, us: &[i16; NNUE_HIDDEN_SIZE], them: &[i16; NNUE_HIDDEN_SIZE]) -> f64 {
        let screlu = |x: f64| x.clamp(0.0, 1.0).powi(2);
        let stack = &net.stacks[bucket];
        let first: Vec<f64> = (0..NNUE_STACK_L1).map(|n| {
            let [uw, tw] = &net.output_weights[bucket * NNUE_STACK_L1 + n];
            let dot = (stack_dot_reference(us, uw) + stack_dot_reference(them, tw)) << STACK_ACTIVATION_SHIFT;
            screlu(dot as f64 / (NNUE_QA * NNUE_QA * NNUE_QB) as f64 + stack.l1_biases[n] as f64)
        }).collect();
        let mut out = stack.l3_bias as f64;
        for n in 0..NNUE_STACK_L2 {
            let sum: f64 = stack.l2_biases[n] as f64
                + (0..NNUE_STACK_L1).map(|k| stack.l2_weights[k][n] as f64 * first[k]).sum::<f64>();
            out += stack.l3_weights[n] as f64 * screlu(sum);
        }
        out * NNUE_SCALE as f64
    }

    /// The engine's stack (integer first layer, f32 after it) agrees with the exact f64 formula to
    /// within one centipawn (truncation, plus f32 rounding) for every bucket and accumulators of every value class.
    /// Step 132: the AVX2/FMA stack after the first layer's integer sums (scaling, SCReLU, the two
    /// f32 layers) agrees with the scalar one up to f32 rounding of the free summation order, for
    /// every bucket and sums of every size: negative, inside the SCReLU range, saturated.
    #[test]
    #[cfg(all(feature = "layer-stack", target_arch = "x86_64"))]
    fn the_vector_stack_head_and_tail_match_the_scalar_one() {
        if !(is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma")) {
            return;
        }
        let mut state = 0xA076_1D64_78BD_642F_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let scale = 1.0 / NNUEService::STACK_DOT_SCALE;
        let mut checked = 0;
        for seed in 1..=4u64 {
            let net = random_layer_stack_network(seed * 0x2545_F491_4F6C_DD1D);
            for _ in 0..50 {
                // Sums from -1.5 to 1.5 in the first layer's float units, so the biases push some
                // neurons below 0 and some above the SCReLU ceiling of 1.
                let dots: [i32; NNUE_STACK_L1] = std::array::from_fn(|_| (((next() % 3001) as f32 / 1000.0 - 1.5) * scale) as i32);
                for stack in &net.stacks {
                    let scalar = NNUEService::stack_head_tail_scalar(stack, &dots);
                    // SAFETY: AVX2 and FMA were detected above.
                    let vector = unsafe { NNUEService::stack_head_tail_avx2(stack, &dots) };
                    assert!((scalar - vector).abs() <= 1e-5 * scalar.abs().max(1.0), "{dots:?}: scalar {scalar}, vector {vector}");
                    checked += 1;
                }
            }
        }
        assert_eq!(checked, 4 * 50 * NNUE_OUTPUT_BUCKETS);
    }

    #[test]
    #[cfg(feature = "layer-stack")]
    fn the_layer_stack_matches_the_exact_reference() {
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut checked = 0;
        for seed in 1..=4u64 {
            let net = random_layer_stack_network(seed * 0x1234_5678_9ABC);
            for _ in 0..20 {
                let mut us = [0i16; NNUE_HIDDEN_SIZE];
                let mut them = [0i16; NNUE_HIDDEN_SIZE];
                for v in us.iter_mut().chain(them.iter_mut()) {
                    *v = (next() % 400) as i16 - 100;
                }
                for bucket in 0..NNUE_OUTPUT_BUCKETS {
                    let exact = stack_reference(&net, bucket, &us, &them);
                    let engine = NNUEService::stack_output(&net, bucket, &us, &them) as f64;
                    let expected = exact.clamp(-(i16::MAX as f64), i16::MAX as f64);
                    // Truncation costs up to 1 cp; f32 rounding can push a value just above an
                    // integer below it (127.99997 -> 127 against 128.00005), hence the 0.01 cp margin.
                    assert!((engine - expected).abs() <= 1.01, "bucket {bucket}: engine {engine}, exact {exact}");
                    checked += 1;
                }
            }
        }
        assert_eq!(checked, 4 * 20 * NNUE_OUTPUT_BUCKETS);
    }

    /// Roadmap 9.5b B3: the sparse 8-bit first stack layer (only nonzero groups of four
    /// activations, i8 weights by group) gives exactly the row-by-row 8-bit dot products, scalar and
    /// AVX2 alike, for every bucket and accumulators of every value class; and it stays within
    /// rounding of the exact SCReLU products: `|512 a - c^2| <= 256` per value. Where the CPU has
    /// them, the AVX2 and the AVX-512 VNNI kernel are checked as well.
    #[test]
    #[cfg(feature = "layer-stack")]
    fn the_sparse_first_layer_equals_the_row_by_row_dot_products() {
        let mut state = 0xD1B5_4A32_D192_ED03_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let classes: [fn(u64) -> i16; 6] = [
            |r| (r % 400) as i16 - 100,                                   // mixed
            |r| if r % 5 == 0 { (r % 300) as i16 } else { -((r % 50) as i16) }, // 80 % zero
            |_| 0,                                                        // all zero
            |_| NNUE_QA as i16,                                           // saturated
            |r| if r % 2 == 0 { i16::MAX } else { i16::MIN },             // extremes
            |r| [-1, 0, 1, 15, 16, 254, 255, 256][(r % 8) as usize],      // clamp and rounding edges
        ];
        let mut checked = 0;
        for seed in 1..=3u64 {
            let net = random_layer_stack_network(seed * 0x5DEE_CE66_D1CE);
            for class in classes {
                for _ in 0..4 {
                    let mut us = [0i16; NNUE_HIDDEN_SIZE];
                    let mut them = [0i16; NNUE_HIDDEN_SIZE];
                    for v in us.iter_mut().chain(them.iter_mut()) {
                        *v = class(next());
                    }
                    for bucket in 0..NNUE_OUTPUT_BUCKETS {
                        let columns: &[StackColumn; STACK_GROUPS] =
                            net.stack_columns[bucket * STACK_GROUPS..(bucket + 1) * STACK_GROUPS].try_into().unwrap();
                        let expected: [i32; NNUE_STACK_L1] = std::array::from_fn(|n| {
                            let [uw, tw] = &net.output_weights[bucket * NNUE_STACK_L1 + n];
                            let dot = stack_dot_reference(&us, uw) + stack_dot_reference(&them, tw);
                            let exact = screlu_dot_reference(&us, uw) + screlu_dot_reference(&them, tw);
                            let weight_sum: i64 = uw.iter().chain(tw).map(|w| (*w as i64).abs()).sum();
                            assert!(((dot << STACK_ACTIVATION_SHIFT) - exact).abs() <= 256 * weight_sum, "rounding bound, row {n}");
                            dot as i32
                        });
                        assert_eq!(NNUEService::stack_first_layer(&net, bucket, &us, &them), expected, "bucket {bucket}");
                        assert_eq!(NNUEService::stack_first_layer_scalar(&us, &them, columns), expected, "scalar, bucket {bucket}");
                        #[cfg(target_arch = "x86_64")]
                        if std::arch::is_x86_feature_detected!("avx2") {
                            // SAFETY: AVX2 is available on this CPU.
                            let rows = unsafe { NNUEService::stack_first_layer_avx2(&us, &them, columns) };
                            assert_eq!(rows, expected, "avx2, bucket {bucket}");
                        }
                        #[cfg(target_arch = "x86_64")]
                        if std::arch::is_x86_feature_detected!("avx2")
                            && std::arch::is_x86_feature_detected!("avx512vnni")
                            && std::arch::is_x86_feature_detected!("avx512vl")
                        {
                            // SAFETY: AVX2, AVX-512 VNNI and VL are available on this CPU.
                            let rows = unsafe { NNUEService::stack_first_layer_vnni(&us, &them, columns) };
                            assert_eq!(rows, expected, "vnni, bucket {bucket}");
                        }
                        checked += 1;
                    }
                }
            }
        }
        assert_eq!(checked, 3 * 6 * 4 * NNUE_OUTPUT_BUCKETS);
    }

    /// The 8-bit activation rounds `c^2 / 512` to the nearest integer and tops out at 127.
    #[test]
    #[cfg(feature = "layer-stack")]
    fn the_stack_activation_rounds_the_square_to_seven_bits() {
        for v in i16::MIN..=i16::MAX {
            let c = (v.clamp(0, NNUE_QA as i16)) as f64;
            let a = stack_activation(v);
            assert!(a <= 127);
            assert!((a as f64 - c * c / 512.0).abs() <= 0.5, "v {v}: {a}");
        }
        assert_eq!((stack_activation(15), stack_activation(16), stack_activation(255)), (0, 1, 127));
    }

    /// Roadmap 9.5b B4: the portable f32 layers after the first, run as vector updates of all 32
    /// second-layer neurons, give bit for bit what the neuron-by-neuron loop gives: every neuron still
    /// sums its bias and then the products in input order.
    #[test]
    #[cfg(feature = "layer-stack")]
    fn the_vectorised_tail_equals_the_neuron_by_neuron_loop() {
        let mut state = 0x2545_F491_4F6C_DD1D_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for seed in 1..=4u64 {
            let net = random_layer_stack_network(seed * 0x9E37_79B9);
            for stack in &net.stacks {
                for _ in 0..50 {
                    let dots: [i32; NNUE_STACK_L1] =
                        std::array::from_fn(|_| ((next() % 1001) as f32 / 1000.0 / NNUEService::STACK_DOT_SCALE) as i32);
                    let first: [f32; NNUE_STACK_L1] = std::array::from_fn(|n| {
                        screlu_f32(dots[n] as f32 * NNUEService::STACK_DOT_SCALE + stack.l1_biases[n])
                    });
                    let mut expected = stack.l3_bias;
                    for neuron in 0..NNUE_STACK_L2 {
                        let mut sum = stack.l2_biases[neuron];
                        for (input, x) in first.iter().enumerate() {
                            sum += stack.l2_weights[input][neuron] * x;
                        }
                        expected += stack.l3_weights[neuron] * screlu_f32(sum);
                    }
                    assert_eq!(NNUEService::stack_head_tail_scalar(stack, &dots).to_bits(), expected.to_bits());
                }
            }
        }
    }

    /// Saturated accumulators and weights at the bound clamp every first-layer neuron at 1; an output
    /// far beyond the i16 range is clamped to `+-i16::MAX` and negates for Black without overflow.
    #[test]
    #[cfg(feature = "layer-stack")]
    fn a_saturated_layer_stack_evaluates_to_the_clamp_bound() {
        let fen_service = FenService;
        let white = fen_service.set_fen(crate::model::INIT_BOARD_FEN);
        let black = fen_service.set_fen("rnbqkbnr/pppppppp/8/8/4P3/8/PPPP1PPP/RNBQKBNR b KQkq - 0 1");
        let mut acc = NNUEAccumulator::new();
        acc.white = [NNUE_QA as i16; NNUE_HIDDEN_SIZE];
        acc.black = [NNUE_QA as i16; NNUE_HIDDEN_SIZE];
        acc.computed = true;
        for sign in [1i16, -1] {
            let mut net = NNUENetwork::new_empty();
            for row in net.output_weights.iter_mut() {
                *row = [[127 * sign; NNUE_HIDDEN_SIZE]; 2];
            }
            for stack in net.stacks.iter_mut() {
                stack.l2_weights = [[1.0; NNUE_STACK_L2]; NNUE_STACK_L1];
                stack.l3_weights = [1.0e6 * sign as f32; NNUE_STACK_L2];
            }
            net.rebuild_stack_columns();
            net.loaded = true;
            // With negative first-layer weights every neuron is 0, so only the bias decides.
            if sign < 0 {
                for stack in net.stacks.iter_mut() {
                    stack.l3_bias = -1.0e6;
                }
            }
            assert_eq!(NNUEService::evaluate_with_accumulator(&white, &net, &acc), sign * i16::MAX, "w {sign}");
            assert_eq!(NNUEService::evaluate_with_accumulator(&black, &net, &acc), -sign * i16::MAX, "b {sign}");
        }
    }

    /// The embedded layer-stack network loads with stacks for every bucket and finite values.
    #[test]
    #[cfg(feature = "layer-stack")]
    fn the_embedded_layer_stack_network_loads() {
        let net = NNUENetwork::load_embedded().unwrap();
        assert_eq!(net.stacks.len(), NNUE_OUTPUT_BUCKETS);
        assert!(net.stacks.iter().any(|s| *s != LayerStack::ZERO), "the stacks were not read");
        let mut short = NNUENetwork::EMBEDDED_NET_BYTES.to_vec();
        short.truncate(short.len() - 64);
        assert!(NNUENetwork::load_from_bytes(&short).is_err());
    }

    /// Every row the vector loops read starts on a cache line: the feature transformer
    /// rows, the biases, both output halves and both accumulator perspectives, also in the stack.
    #[test]
    fn the_network_rows_and_the_accumulators_are_cache_line_aligned() {
        let net = NNUENetwork::load_embedded().unwrap();
        let aligned = |p: *const i16| p as usize % 64 == 0;
        for bucket in [0, 7, NNUE_INPUT_BUCKETS - 1] {
            for input in [0, 1, 383, NNUE_INPUT_SIZE - 1] {
                assert!(aligned(net.ft_weights[bucket][input].as_ptr()), "ft row {bucket}/{input}");
            }
        }
        assert!(aligned(net.ft_biases.as_ptr()));
        for bucket in 0..NNUE_OUTPUT_BUCKETS {
            for half in 0..2 {
                assert!(aligned(net.output_weights[bucket][half].as_ptr()), "output {bucket}/{half}");
            }
        }
        let stack = Box::new(AccStack::new());
        for ply in [0, 1, 2, crate::search_service::MAX_PLY - 1] {
            assert!(aligned(stack[ply].white.as_ptr()) && aligned(stack[ply].black.as_ptr()), "ply {ply}");
        }
    }

    #[test]
    fn the_fingerprint_is_fnv1a() {
        assert_eq!(net_fingerprint(b""), 0x811c_9dc5);
        assert_eq!(net_fingerprint(b"a"), 0xe40c_292c);
        assert_eq!(net_fingerprint(b"foobar"), 0xbf9c_f968);
    }

    #[test]
    fn the_default_and_the_empty_path_select_the_embedded_net() {
        assert!(uses_embedded_net(DEFAULT_MODEL_PATH));
        assert!(uses_embedded_net(""));
        assert!(!uses_embedded_net("nets/other.bin"));
    }

    #[test]
    fn the_embedded_net_is_described_by_its_name_and_fingerprint() {
        let name = EMBEDDED_NET_NAME.trim();
        assert!(!name.is_empty() && !name.contains('\n'), "quantised.name must hold one name");
        let expected = format!("NNUE net {} (embedded, fnv {:08x})", name,
            net_fingerprint(NNUENetwork::EMBEDDED_NET_BYTES));
        assert_eq!(describe_net(DEFAULT_MODEL_PATH), expected);
        assert_eq!(describe_net(""), expected);
    }

    #[test]
    fn a_net_file_is_described_by_its_path_and_fingerprint() {
        let path = std::env::temp_dir().join(format!("rip_describe_net_{}.bin", std::process::id()));
        std::fs::write(&path, b"foobar").unwrap();
        let path = path.to_str().unwrap();
        let described = describe_net(path);
        std::fs::remove_file(path).unwrap();
        assert_eq!(described, format!("NNUE net {} (file, fnv bf9cf968)", path));
        assert!(describe_net("eval_models/non_existent_model_file.bin").starts_with(
            "NNUE net eval_models/non_existent_model_file.bin (file not readable: "));
    }

    #[test]
    fn test_nnue_model_loading_missing_file() {
        let missing_path = "eval_models/non_existent_model_file.bin";
        let net_result = NNUENetwork::load_from_file(missing_path);
        assert!(net_result.is_err());
        let err_msg = net_result.err().unwrap();
        assert!(
            err_msg.contains("Failed to open NNUE file 'eval_models/non_existent_model_file.bin'"),
            "Error message should mention missing file, got: {}",
            err_msg
        );
    }

    /// Matt-Magie step 79, N1: after every legal move of every position of random games - quiet
    /// moves, captures, castling, en passant, promotions, king moves across a bucket boundary - the
    /// child accumulator written in one pass equals the one computed from the board, bit for bit.
    #[test]
    fn the_one_pass_update_equals_a_full_computation_after_every_move() {
        let net = NNUENetwork::load_from_file(EMBEDDED_NET_FILE).unwrap();
        let (mut moves_checked, mut refreshes, mut castles, mut promotions, mut en_passant) = (0, 0, 0, 0, 0);
        // One Finny table across all positions (Matt-Magie step 82): its entries go stale between
        // unrelated positions, so every bucket rebuild after the first also checks a large difference.
        let mut finny = FinnyTable::new();
        for mut board in crate::eval_service::tests::random_positions(16, 120, 0x5EED_0079) {
            let parent = NNUEService::compute_accumulator(&board, &net);
            for turn in crate::move_gen_service::tests::generate_valid_moves_list(&mut board) {
                let mi = board.do_move(&turn);
                let mut child = NNUEAccumulator::new();
                child.white[0] = 12345; // a stale slot: every value has to be written
                NNUEService::update_accumulator_into(&parent, &mut child, &board, &turn, &mi, &net, &mut finny);
                assert_eq!(child, NNUEService::compute_accumulator(&board, &net),
                    "{} diverges", turn.to_algebraic());
                moves_checked += 1;
                let king = mi.moved_piece == 15 || mi.moved_piece == 25;
                if king && (turn.to as i8 - turn.from as i8).abs() == 2 { castles += 1; }
                if king { refreshes += 1; }
                if turn.is_promotion() { promotions += 1; }
                if (mi.moved_piece == 10 || mi.moved_piece == 20) && turn.to as i8 == mi.en_passante { en_passant += 1; }
                board.undo_move(&turn, mi);
            }
        }
        assert!(moves_checked > 1000, "only {moves_checked} moves checked");
        assert!(castles > 0 && promotions > 0 && refreshes > 0,
            "the sample must hold castling ({castles}), promotions ({promotions}) and king moves ({refreshes}); en passant {en_passant}");
    }

    /// Matt-Magie step 82: a rebuild from the Finny table equals the full rebuild bit for bit - the
    /// first use of a bucket, the same bucket again a few moves later (a small difference) and after
    /// an unrelated position (a large one), for both perspectives, castled kings included.
    #[test]
    fn a_finny_rebuild_equals_a_full_rebuild() {
        let net = NNUENetwork::load_from_file(EMBEDDED_NET_FILE).unwrap();
        let mut finny = FinnyTable::new();
        let (mut checks, mut first_uses) = (0, 0);
        for board in crate::eval_service::tests::random_positions(12, 120, 0x5EED_0082) {
            for perspective in [0, 1] {
                let king = if perspective == 0 { WHITE_KING } else { BLACK_KING };
                let bucket = get_king_bucket(board.bitboards[king].trailing_zeros() as usize, perspective);
                if !finny.entries[perspective][bucket.index][bucket.mirrored as usize].valid {
                    first_uses += 1;
                }
                let mut cached = [0i16; NNUE_HIDDEN_SIZE];
                let mut full = [0i16; NNUE_HIDDEN_SIZE];
                NNUEService::refresh_perspective_cached(&board, &net, perspective, &mut cached, &mut finny);
                NNUEService::refresh_perspective(&board, &net, perspective, &mut full);
                assert_eq!(cached, full, "perspective {perspective}");
                checks += 1;
            }
        }
        assert!(checks > 500 && first_uses > 4 && checks > first_uses * 20,
            "{checks} rebuilds, {first_uses} first uses of a bucket");
    }

    /// The largest differences a Finny entry can see, in both directions, on the same king squares:
    /// a full board after bare kings (30 features added) and bare kings after a full board (30
    /// removed), then a position that adds and removes at once.
    #[test]
    fn a_finny_rebuild_equals_a_full_rebuild_for_the_largest_differences() {
        let net = NNUENetwork::load_from_file(EMBEDDED_NET_FILE).unwrap();
        let fen = FenService;
        let sequence = [
            "4k3/8/8/8/8/8/8/4K3 w - - 0 1",
            "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w - - 0 1",
            "4k3/8/8/8/8/8/8/4K3 w - - 0 1",
            "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w - - 0 1",
            "1q2k1r1/2p2p1p/1n1p2b1/pP1Pp3/Q1B1P1n1/2N2N2/P4PPP/2R1K2R w - - 0 1",
            "4k3/8/8/8/8/8/8/4K3 w - - 0 1",
        ];
        let mut finny = FinnyTable::new();
        for fen_str in sequence {
            let board = fen.set_fen(fen_str);
            for perspective in [0, 1] {
                let mut cached = [0i16; NNUE_HIDDEN_SIZE];
                let mut full = [0i16; NNUE_HIDDEN_SIZE];
                NNUEService::refresh_perspective_cached(&board, &net, perspective, &mut cached, &mut finny);
                NNUEService::refresh_perspective(&board, &net, perspective, &mut full);
                assert_eq!(cached, full, "{fen_str}, perspective {perspective}");
            }
        }
    }

    /// Roadmap 9.7: the king bucket table of this build equals the half-board list shared with the
    /// trainer (`nnue_training/king_buckets.txt`, row `current` or `k16`), mirrored to files e-h.
    #[test]
    fn the_king_buckets_match_the_list_shared_with_the_trainer() {
        let name = if cfg!(feature = "king-buckets-16") { "k16 |" } else { "current |" };
        let text = include_str!("../nnue_training/king_buckets.txt");
        let line = text.lines().find(|l| l.starts_with(name)).expect(name);
        let half: Vec<usize> = line.split('|').nth(1).unwrap().split_whitespace().map(|v| v.parse().unwrap()).collect();
        assert_eq!(half.len(), 32);
        for sq in 0..64 {
            let file = sq % 8;
            let expected = half[(sq / 8) * 4 + if file < 4 { file } else { 7 - file }];
            assert_eq!(NNUE_INPUT_BUCKET_MAP[sq], expected, "square {sq}");
        }
        assert_eq!(NNUE_INPUT_BUCKET_MAP.iter().max().unwrap() + 1, NNUE_INPUT_BUCKETS);
    }

    /// The piece table returns what the `% 10` decoding returned for every piece code on the board.
    #[test]
    fn the_piece_table_decodes_every_piece_code() {
        let decode = |piece: u8| {
            let piece_type = match piece % 10 { 0 => 0, 1 => 3, 2 => 1, 3 => 2, 4 => 4, 5 => 5, _ => 0 };
            (piece_type, if piece >= 20 { 1 } else { 0 })
        };
        for piece in (10..=15).chain(20..=25) {
            assert_eq!(piece_to_type_and_color(piece), decode(piece), "piece {piece}");
        }
    }

    /// The output bucket from the occupancy equals the one from the twelve piece bitboards, after
    /// every move of random games, captures and promotions included.
    /// Roadmap 9.2: the engine gives every position of the list shared with the trainer
    /// (`nnue_training/output_bucket_fens.txt`) the bucket the list names for this build - column 2
    /// with 8 buckets, column 3 with `queen-buckets`. The trainer's test reads the same list.
    #[test]
    fn the_output_buckets_match_the_list_shared_with_the_trainer() {
        let text = include_str!("../nnue_training/output_bucket_fens.txt");
        let column = if cfg!(feature = "endgame-buckets") {
            3
        } else if cfg!(feature = "queen-buckets") {
            2
        } else {
            1
        };
        let mut checked = 0;
        for line in text.lines().filter(|l| !l.starts_with('#') && !l.trim().is_empty()) {
            let fields: Vec<&str> = line.split('|').map(str::trim).collect();
            let board = FenService.set_fen(fields[0]);
            let expected: usize = fields[column].parse().unwrap();
            assert_eq!(NNUEService::get_output_bucket(&board), expected, "{line}");
            checked += 1;
        }
        assert!(checked >= 60, "only {checked} positions");
    }

    #[test]
    fn the_output_bucket_counts_every_piece_on_the_board() {
        let reference = |board: &Board| {
            let count: i32 = board.bitboards.iter().map(|bb| bb.count_ones() as i32).sum();
            let by_count = ((count - 2) / 4).clamp(0, 7) as usize;
            let has = |t: usize| board.bitboards[t] | board.bitboards[t + 6] != 0;
            let (queens, rooks, minors) = (has(WHITE_QUEEN), has(WHITE_ROOK), has(WHITE_KNIGHT) || has(WHITE_BISHOP));
            if cfg!(feature = "endgame-buckets") && by_count == 1 {
                if queens { 15 } else if rooks && minors { 1 } else if rooks { 12 } else if minors { 13 } else { 14 }
            } else if cfg!(feature = "queen-buckets") && queens && (2..=5).contains(&by_count) {
                by_count + 6
            } else {
                by_count
            }
        };
        let mut checked = 0;
        for mut board in crate::eval_service::tests::random_positions(16, 120, 0x5EED_0B0C) {
            assert_eq!(NNUEService::get_output_bucket(&board), reference(&board));
            for turn in crate::move_gen_service::tests::generate_valid_moves_list(&mut board) {
                let mi = board.do_move(&turn);
                assert_eq!(NNUEService::get_output_bucket(&board), reference(&board), "{}", turn.to_algebraic());
                board.undo_move(&turn, mi);
                checked += 1;
            }
        }
        assert!(checked > 1000, "only {checked} moves checked");
    }

    #[test]
    fn test_incremental_accumulator_quiet_and_captures() {
        let net = NNUENetwork::load_from_file(EMBEDDED_NET_FILE).unwrap();
        let fen_service = FenService;
        let mut board = fen_service.set_fen("rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1");
        let parent_acc = NNUEService::compute_accumulator(&board, &net);

        // 1. e2-e4 (quiet pawn move)
        let turn1 = crate::notation_util::NotationUtil::get_turn_from_notation("e2e4");
        let mi1 = board.do_move(&turn1);
        let inc_acc1 = NNUEService::update_accumulator(&parent_acc, &board, &turn1, &mi1, &net);
        let comp_acc1 = NNUEService::compute_accumulator(&board, &net);
        assert_eq!(inc_acc1, comp_acc1, "Accumulator divergence on quiet pawn move e2e4");

        // 2. d7-d5 (quiet pawn move for Black)
        let turn2 = crate::notation_util::NotationUtil::get_turn_from_notation("d7d5");
        let mi2 = board.do_move(&turn2);
        let inc_acc2 = NNUEService::update_accumulator(&inc_acc1, &board, &turn2, &mi2, &net);
        let comp_acc2 = NNUEService::compute_accumulator(&board, &net);
        assert_eq!(inc_acc2, comp_acc2, "Accumulator divergence on quiet pawn move d7d5");

        // 3. e4 x d5 (capture)
        let turn3 = crate::notation_util::NotationUtil::get_turn_from_notation("e4d5");
        let mi3 = board.do_move(&turn3);
        let inc_acc3 = NNUEService::update_accumulator(&inc_acc2, &board, &turn3, &mi3, &net);
        let comp_acc3 = NNUEService::compute_accumulator(&board, &net);
        assert_eq!(inc_acc3, comp_acc3, "Accumulator divergence on capture e4xd5");
    }

    #[test]
    fn test_incremental_accumulator_en_passant() {
        let net = NNUENetwork::load_from_file(EMBEDDED_NET_FILE).unwrap();
        let fen_service = FenService;
        // Position where White can play en passant: White pawn on e5, Black plays d7-d5
        let mut board = fen_service.set_fen("rnbqkbnr/ppp1pppp/8/3pP3/8/8/PPPP1PPP/RNBQKBNR w KQkq d6 0 2");
        let parent_acc = NNUEService::compute_accumulator(&board, &net);

        let ep_turn = crate::notation_util::NotationUtil::get_turn_from_notation("e5d6");
        let mi = board.do_move(&ep_turn);
        let inc_acc = NNUEService::update_accumulator(&parent_acc, &board, &ep_turn, &mi, &net);
        let comp_acc = NNUEService::compute_accumulator(&board, &net);
        assert_eq!(inc_acc, comp_acc, "Accumulator divergence on En Passant e5xd6");
    }

    #[test]
    fn test_incremental_accumulator_castling() {
        let net = NNUENetwork::load_from_file(EMBEDDED_NET_FILE).unwrap();
        let fen_service = FenService;
        // White can castle short, Black can castle long
        let mut board = fen_service.set_fen("r3k2r/pppq1ppp/2np1n2/2b1p1B1/2B1P1b1/2NP1N2/PPPQ1PPP/R3K2R w KQkq - 4 7");
        let parent_acc = NNUEService::compute_accumulator(&board, &net);

        // White castles short: e1g1
        let castle_white = crate::notation_util::NotationUtil::get_turn_from_notation("e1g1");
        let mi_w = board.do_move(&castle_white);
        let inc_acc_w = NNUEService::update_accumulator(&parent_acc, &board, &castle_white, &mi_w, &net);
        let comp_acc_w = NNUEService::compute_accumulator(&board, &net);
        assert_eq!(inc_acc_w, comp_acc_w, "Accumulator divergence on White short castling");

        // Black castles long: e8c8
        let castle_black = crate::notation_util::NotationUtil::get_turn_from_notation("e8c8");
        let mi_b = board.do_move(&castle_black);
        let inc_acc_b = NNUEService::update_accumulator(&inc_acc_w, &board, &castle_black, &mi_b, &net);
        let comp_acc_b = NNUEService::compute_accumulator(&board, &net);
        assert_eq!(inc_acc_b, comp_acc_b, "Accumulator divergence on Black long castling");
    }

    #[test]
    fn test_incremental_accumulator_promotions() {
        let net = NNUENetwork::load_from_file(EMBEDDED_NET_FILE).unwrap();
        let fen_service = FenService;
        // White pawn on e7, can promote to Queen or capture and promote
        let mut board = fen_service.set_fen("r1bqk2r/ppppPppp/2n5/8/8/5N2/PPPP1PPP/RNBQKB1R w KQkq - 1 6");
        let parent_acc = NNUEService::compute_accumulator(&board, &net);

        // 1. Capture promotion: e7xd8q
        let promo_capture = crate::notation_util::NotationUtil::get_turn_from_notation("e7d8q");
        let mi = board.do_move(&promo_capture);
        let inc_acc = NNUEService::update_accumulator(&parent_acc, &board, &promo_capture, &mi, &net);
        let comp_acc = NNUEService::compute_accumulator(&board, &net);
        assert_eq!(inc_acc, comp_acc, "Accumulator divergence on promotion with capture e7xd8q");

        // Undo move and test underpromotion without capture
        board.undo_move(&promo_capture, mi);
        // Change position slightly to test quiet promotion
        let mut board2 = fen_service.set_fen("4k3/4P3/8/8/8/8/8/4K3 w - - 0 1");
        let parent_acc2 = NNUEService::compute_accumulator(&board2, &net);
        let promo_quiet = crate::notation_util::NotationUtil::get_turn_from_notation("e7e8n");
        let mi2 = board2.do_move(&promo_quiet);
        let inc_acc2 = NNUEService::update_accumulator(&parent_acc2, &board2, &promo_quiet, &mi2, &net);
        let comp_acc2 = NNUEService::compute_accumulator(&board2, &net);
        assert_eq!(inc_acc2, comp_acc2, "Accumulator divergence on quiet knight underpromotion e7e8n");
    }

    #[test]
    fn test_incremental_accumulator_king_moves_and_bucket_changes() {
        let net = NNUENetwork::load_from_file(EMBEDDED_NET_FILE).unwrap();
        let fen_service = FenService;
        // King walks across squares: e1 -> d1 (mirror change / bucket test), d1 -> c1, etc.
        let mut board = fen_service.set_fen("4k3/8/8/8/8/8/8/4K3 w - - 0 1");
        let parent_acc = NNUEService::compute_accumulator(&board, &net);

        let turn1 = crate::notation_util::NotationUtil::get_turn_from_notation("e1d1");
        let mi1 = board.do_move(&turn1);
        let inc_acc1 = NNUEService::update_accumulator(&parent_acc, &board, &turn1, &mi1, &net);
        let comp_acc1 = NNUEService::compute_accumulator(&board, &net);
        assert_eq!(inc_acc1, comp_acc1, "Accumulator divergence on King move e1-d1");

        let turn2 = crate::notation_util::NotationUtil::get_turn_from_notation("e8d8");
        let mi2 = board.do_move(&turn2);
        let inc_acc2 = NNUEService::update_accumulator(&inc_acc1, &board, &turn2, &mi2, &net);
        let comp_acc2 = NNUEService::compute_accumulator(&board, &net);
        assert_eq!(inc_acc2, comp_acc2, "Accumulator divergence on Black King move e8-d8");
    }

    #[test]
    fn test_incremental_accumulator_long_move_sequence() {
        let net = NNUENetwork::load_from_file(EMBEDDED_NET_FILE).unwrap();
        let fen_service = FenService;
        let mut board = fen_service.set_fen(crate::model::INIT_BOARD_FEN);
        let mut current_acc = NNUEService::compute_accumulator(&board, &net);

        // 20-ply standard opening sequence (Ruy Lopez: Morphy Defense)
        let moves = [
            "e2e4", "e7e5", "g1f3", "b8c6", "f1b5", "a7a6", "b5a4", "g8f6",
            "e1g1", "b7b5", "a4b3", "f8e7", "f1e1", "d7d6", "c2c3", "e8g8",
            "h2h3", "c6b8", "d2d4", "b8d7",
        ];

        for mv in moves {
            let turn = crate::notation_util::NotationUtil::get_turn_from_notation(mv);
            let mi = board.do_move(&turn);
            current_acc = NNUEService::update_accumulator(&current_acc, &board, &turn, &mi, &net);
            let comp_acc = NNUEService::compute_accumulator(&board, &net);
            assert_eq!(current_acc, comp_acc, "Accumulator divergence at move {}", mv);
        }
    }

    #[test]
    fn test_incremental_accumulator_kiwipete_tree() {
        let net = NNUENetwork::load_from_file(EMBEDDED_NET_FILE).unwrap();
        let service = crate::service::Service::new();
        let config = crate::config::Config::for_tests();
        let zobrist_table = crate::zobrist::ZobristTable::with_capacity(1);
        let stop_flag = std::sync::atomic::AtomicBool::new(false);
        let pondering = std::sync::atomic::AtomicBool::new(false);
        let pv_nodes = crate::model::PvNodes::new();
        let history_table = [[[0i32; 64]; 64]; 2];
        let context = crate::model::SearchContext {
            zobrist_table: &zobrist_table,
            stop_flag: &stop_flag,
            pondering: &pondering,
            pv_nodes: &pv_nodes,
            killer_moves: [None; 2],
            history_table: &history_table,
            counter_move: None,
            start_time: std::time::Instant::now(),
            target_time: None,
            root_moves_total: 0,
            root_moves_searched: 0,
            root_depth: 0,
        };

        let mut board = service.fen.set_fen("r3k2r/p1ppqpb1/bn2pnp1/3PN3/1p2P3/2N2Q1p/PPPBBPPP/R3K2R w KQkq - 0 1");
        let parent_acc = NNUEService::compute_accumulator(&board, &net);

        let mut moves = crate::model::MoveList::new();
        service.move_gen.generate_valid_moves_list(&mut board, &mut crate::model::Stats::new(), &config, &context, true, &mut moves);

        // Test all moves in Kiwipete (captures, quiet, en passant, castling)
        for i in 0..moves.len {
            let turn = moves.moves[i];
            let mi = board.do_move(&turn);
            let inc_acc = NNUEService::update_accumulator(&parent_acc, &board, &turn, &mi, &net);
            let comp_acc = NNUEService::compute_accumulator(&board, &net);
            assert_eq!(inc_acc, comp_acc, "Kiwipete depth 1 divergence on move {:?}", turn);

            // Also test depth 2 for the first 5 branches
            if i < 5 {
                let mut d2_moves = crate::model::MoveList::new();
                service.move_gen.generate_valid_moves_list(&mut board, &mut crate::model::Stats::new(), &config, &context, true, &mut d2_moves);
                for j in 0..d2_moves.len {
                    let d2_turn = d2_moves.moves[j];
                    let mi2 = board.do_move(&d2_turn);
                    let inc_acc2 = NNUEService::update_accumulator(&inc_acc, &board, &d2_turn, &mi2, &net);
                    let comp_acc2 = NNUEService::compute_accumulator(&board, &net);
                    assert_eq!(inc_acc2, comp_acc2, "Kiwipete depth 2 divergence on {:?} -> {:?}", turn, d2_turn);
                    board.undo_move(&d2_turn, mi2);
                }
            }

            board.undo_move(&turn, mi);
        }
    }
}


#[cfg(test)]
#[path = "nnue_compat_tests.rs"]
mod compat_tests;
