# NNUE Training Plan

Plan for training this engine's own NNUE networks, data generation and training included, on a
single workstation. Status: preparation. This document is the public plan; the step-by-step log
lives with the match manager (`<mm>`), which is resolved once per session as described in
`AGENTS.md`.

## 1. Goal

A network trained here end to end. The first network (**N1**) reproduces the properties of the
current one exactly - architecture, quantisation, file size and output scale - so the whole
pipeline is proven and the engine loads it without a code change. After that the layout is free:
the expected playing strength decides. Every network is accepted only by an SPRT [0, 5] against the
current NNUE release, with the usual [0, 10] guard and a control match at a longer time control
(`skills/matchplay_measurement_procedure.md`, `scripts/gate.py`).

## 2. The current network

`eval_models/quantised.bin` was trained for the engine SleepMind and is used with permission. It
was trained with the Rust trainer [bullet](https://github.com/jw1912/bullet). The specification
below is read from `src/nnue_service.rs` and from that engine's published training configuration.

| Property | Value |
| :--- | :--- |
| Inputs | 768 = 64 squares x 6 piece types x 2 colours, **10 king buckets**, horizontally mirrored (king on files e-h mirrors the board), bullet `ChessBucketsMirrored` |
| Bucket layout (half board, 32 squares, rank 1 first) | `0 1 2 3 / 4 4 5 5 / 6 6 6 6 / 7 7 7 7 / 8 8 8 8 / 8 8 8 8 / 9 9 9 9 / 9 9 9 9` |
| Hidden layer | **256** per perspective, **SCReLU**, two perspectives (side to move first) |
| Output | one value, **8 output buckets** by piece count, `(pieces - 2) / 4` (bullet `MaterialCount<8>`) |
| Factoriser | `l0f` (768 x hidden), merged into all 10 buckets when the net is saved |
| Quantisation | `l0w`, `l0b` x255 (QA); `l1w` x64 (QB, transposed); `l1b` x255*64 |
| Output scale | `NNUE_SCALE = 400` in the engine, `eval_scale = 400` in training |
| File | i16 little endian, `l0w l0b l1w l1b`, padded to 64 bytes: **3,940,928 bytes** |
| Optimiser | AdamW, `l0w` and `l0f` clipped to +-0.99 |
| Learning rate | cosine decay from 0.001 to 0.001 * 0.3^5 |
| Batches | 16,384 positions, 6,104 batches per superbatch (about 100 M positions) |
| WDL proportion | probably 0.5 (unconfirmed) |
| Superbatches, data size | unknown |

The scale is the one property that must not move silently: every search margin in centipawns
(RFP, futility, razoring, ProbCut, aspiration) is calibrated on it.

## 3. Host

16 hardware threads, x86-64 with AVX2 and AVX-512; 12 threads may be used for compute (data
generation, matches, tuning). No discrete GPU: an integrated RDNA3 GPU (gfx1103).

**ROCm on an unlisted RDNA3 iGPU** (verified 2026-11-10, ROCm 7.1 from the distribution's packages:
`rocminfo hipcc libamdhip64-dev libhipblas-dev librocblas-dev`, user in the groups `render` and
`video`). The distribution's rocBLAS ships no gfx1103 kernels; without an override a plain HIP
kernel runs but hipBLAS fails. What works: **build device code for `--offload-arch=gfx1100` and run
with `HSA_OVERRIDE_GFX_VERSION=11.0.0`**. A test kernel and an SGEMM 1024^3 against a CPU reference
were correct (max. error 2.8e-4) at about 1.1 TFLOP/s. bullet's HIP kernels have to be built for
gfx1100 the same way. bullet's CPU backend is meant for tests and small networks only.

The x86 release builds set no `target-cpu`, so they use SSE2 only, and `src/nnue_service.rs` has no
explicit SIMD paths. This matters for how wide a network can be (section 5).

## 4. Stages

### Stage 0 - Tools and compatibility
1. ROCm installed and verified (section 3).
2. **Done (2026-11-11):** bullet cloned outside the repository and pinned to
   `4e9317ffb07ee01b3ae5202d083526fc1d90fa2f` (2025-12-16), the revision the current network was
   trained with; later revisions replaced the HIP backend and changed the trainer API.
   `bullet-utils` built for the CPU. bullet's HIP kernels take their target from `GCN_ARCH_NAME`;
   built for gfx1100 and run with the override from section 3, a small example network trains on
   the iGPU at about 1.6 M positions per second.
3. **Done (2026-11-11):** trainer crate in this directory (section 7): architecture N1 as in
   section 2, command-line arguments for data, superbatches, start superbatch, resuming, name,
   WDL proportion, hidden size and scale; bullet pinned by revision and `Cargo.lock`. A smoke run
   on the iGPU writes a 3,940,928-byte network and resumes from a checkpoint.
4. Mini run on a few million positions from a throwaway data set (generated with SleepMind's
   existing generator, only to test the chain, then deleted): 1-2 superbatches; measure positions
   per second on the iGPU, memory and stability over at least an hour. The file must have
   3,940,928 bytes and load through `NNUENetwork::load_from_bytes`.
5. **Done (2026-11-11):** compatibility tests in the engine (`src/nnue_compat_tests.rs`, section
   8), green for the current network and for a trained test network.
6. Data and networks live in the match manager's working directory (`<mm>/nnue_data/`,
   `<mm>/nnue_nets/`), never in the repository.

### Stage A - Data generation mode
**Done (2026-11-11), since 2026-11-24 its own binary `rip-datagen`** (`src/bin/rip-datagen.rs`,
`src/datagen/`), which replaced the feature build `suprah datagen` and `scripts/run_datagen.sh`;
usage in section 9. Decisions: win adjudication at 2000 cp over 4 plies,
draw adjudication from move 40 at |score| <= 10 cp over 8 plies, move limit 400, no Syzygy yet,
one single-threaded generator per core (threads of one process since `rip-datagen`), 2^20 hash
entries, tables cleared per game.

- A binary of its own; the engine binary is unchanged.
- Self-play with a node limit per move given as an argument; start value **5,000 soft nodes**
  (the search stops after the iteration in which the limit is reached instead of inside it), one
  thread, small hash, tables cleared per game. 5,000 matches the data of the current network, so N1
  tests only the pipeline and the amount of data.
- More nodes give better labels but proportionally fewer positions per day; where the trade turns
  is only measurable. Later (stage F): two networks from about 100 M positions each, 5,000 against
  15,000-20,000 nodes **at equal compute**, decided by an SPRT.
- Openings: **no opening book.** The match manager's opening lists (about 1,800 lines) are far too
  few for 100 M games and stay reserved for measurements, so an SPRT does not partly measure
  memorisation. Instead 8-12 random legal plies from the start position, each ply random with
  probability 50 % and otherwise the search move; drop the game if |eval| > 400 cp after them; the
  random plies are not recorded, early positions are filtered by move number (duplicates). A large
  EPD book (also Chess960 start positions) for data generation only is an option for later.
- Optional Syzygy tablebases (3-5 pieces) for exact endgame results.
- Check the draw adjudication: the throwaway data set has 61 % draws (21 % / 18 % wins).
- End: mate, stalemate, the match manager's draw rules; adjudication of a win at |eval| >= 2000 cp
  and of a draw at |eval| <= 10 cp from move 40, each over several moves.
- Record `fen | eval | wdl`, **score and result from White's point of view** (bullet's text
  format), then `bullet-utils convert / interleave / shuffle`.
- Filter: side to move in check, best move a capture or promotion, mate scores.
- Seed per thread, derived from a random base seed; counters for games, dropped games, filtered
  positions, positions per second.
- Tests: sign with Black to move, result mapping, filters, determinism for a fixed seed.
- Threads, log and manifest in the binary itself (formerly a start script under `scripts/`).
- Labels: from the NNUE engine with its embedded network. `master` carried the same generator
  from 2026-11-17 for HCE-labelled comparison data; since `rip-datagen` (2026-11-24) the generator
  lives on this branch only and always scores with the embedded network.

### Stage B - Trial run
**Done (2026-11-11):** one process, 16,000 games, 1,224,181 positions at about 560 positions per
second. 37 % of the started games were dropped after the opening (cheap, about 10 plies each),
27 % of the searched positions filtered. Games: 41.5 % White wins, 19.6 % draws, 39.0 % Black wins,
75 plies on average; 11 % of the positions have six pieces or fewer. The score agrees in sign with
a material lead of three pawns or more in 98.3 % of the cases, and the mean result rises
monotonically with the score (0.08 below -600 cp, 0.92 above +600 cp). The maximum-likelihood
sigmoid scale is 417, close to 400, so the scale stays. `bullet-utils convert` accepts the file;
text takes 64 bytes per position.

About 1 M positions on one process: throughput, share filtered, game length, result
distribution, disk use; decode a sample back (legal FEN, sign, result). Fit the eval-to-result
sigmoid on the sample; if the fit is far from 400 it is recorded, the scale stays 400 for N1.

### Stage C - Data
**Interim result (2026-11-12):** a network from the first 100 M positions (1.3 M games) with WDL
0.5 lost badly (16-18 % in a 200-game gauntlet against the current release); the same data with
WDL 0.0 reached 40.5 % / 30.0 %. On fresh positions the WDL-0.5 network matched the search score
far worse (mean error 153 cp against 86 cp for the current network) and fit its own training games
much better than fresh ones. Next: positions from more games - `datagen --sample 0.33` writes a
third of the recordable positions of each game (same games for the same seed, so the output is a
subset of the full data), and the first batch is thinned the same way.

**Running (from 2026-11-11):** twelve processes give about 5,100 positions per second (18 M per
hour). A first batch of about 100 M positions is followed by an interim network, the compatibility
tests and a short gauntlet against the current NNUE release; only if the pipeline holds in play
does generation continue to about 400 M.

First round 300-500 M positions (at least 100 M for a test network), up to 12 processes, only while
no measurement runs on the same cores.

### Stage D - Training
Configuration as in section 2, WDL 0.5, scale 400; first about one to two passes over the data,
longer while the loss still falls; checkpoints every few superbatches. Checks: size, loading, the
compatibility tests, reference positions against the old network.

### Stage E - Acceptance
Candidate with the new network embedded and otherwise identical; census, `scripts/gate.py` against
the current NNUE release. If a network ships, the NNUE search margins and the LMR divisor are
re-checked afterwards.

### Stage F - Iterate
New data with the new network, old plus new data; only then wider networks.

## 5. Network choice

Width is a trade: more neurons evaluate more precisely but cost time per node (accumulator updates
and the output grow linearly with the width) and need more data. Two limits apply here: the data
twelve threads can produce, and inference without a SIMD target. Reference point: SleepMind went
from 256 to 768 neurons and measured +39 Elo at 60s + 0.6s, together with about 1.5 B positions,
WDL 0.5 and scale 295 - not the width alone.

| Net | Layout | Data (rough) | Inference cost | Purpose |
| :--- | :--- | :--- | :--- | :--- |
| **N1** | (768x10 mirrored -> 256)x2 -> 1x8, SCReLU, scale 400 | 300-500 M | as today | baseline; proves the chain, no code change |
| **N2** | the same with **512** hidden | >= 1 B | about 2x accumulator and output | the expected main gain once inference is faster |
| N3 | 768 or 1024 hidden | >= 1.5-2 B | about 3-4x | only if N2 clearly gains |
| later | a second layer, more output buckets | much more | code and data | separate plan |

N1 comes first and unchanged: a pipeline error (sign, mirroring, scale) is otherwise
indistinguishable from a poor choice of network. Two engine steps come before N2, independent of
training:

- **I1 - SIMD in inference:** `target-cpu` (for example `x86-64-v3`) for the x86 builds or explicit
  AVX2 paths for the accumulator and the SCReLU output; ARM builds have NEON anyway. Tree-identical,
  nodes per second measured, own SPRT; the target has to match every machine the builds run on.
- **I2 - Cost before training:** builds with 512 and 768 hidden and random weights, nodes per
  second against 256, so the Elo a wider net has to recover is known before it is trained.
  Needs `NNUE_HIDDEN_SIZE` per build and a size check on load; measured after I1.

## 6. Risks

- Format or perspective errors make a network worthless without an obvious symptom: stage 0 and
  stage B are mandatory before compute goes into data.
- The iGPU path is unofficial; if it fails, training needs a separate plan (for example a CPU
  trainer using AVX-512) before data is produced.
- Too little data gives a weaker first network: add data before changing the architecture.
- Data generation shares cores with measurements and must not run beside an SPRT.
- Nothing in this repository names hosts, absolute paths or credentials.

## 7. Trainer

`nnue_training/` is a Cargo workspace of its own, so the engine build never compiles bullet or a
GPU backend. Exactly one backend feature has to be selected:

```bash
cd nnue_training
cargo test --features cpu                                     # unit tests, no GPU needed
HIP_PATH=/usr GCN_ARCH_NAME=gfx1100 cargo build --release --features hip
```

**Output buckets with a queen axis (roadmap 9.2, experimental).** The feature `queen-buckets`
(trainer and engine alike) uses 12 output buckets instead of 8: buckets 2-5 (10-25 pieces) move to
8-11 when a queen of either side is on the board; the boundaries come from
`scripts/bucket_census.py` (9.1). Build it beside the normal trainer, for example
`cargo build --release --features hip,queen-buckets --target-dir target/hip-qb`, and train with
`TRAINER` pointing there. The engine embeds `eval_models/quantised_qb.bin` with
`--features queen-buckets`. Trainer and engine take the bucket from the same function and are both
tested against `output_bucket_fens.txt`; `scripts/split_output_buckets.py` turns an 8-bucket network
into an equivalent 12-bucket one (buckets 8-11 copy 2-5), which `rip-netcheck --features
queen-buckets` must score exactly as the original.

**Endgame types in bucket 1 (roadmap 9.2b, experimental).** The feature `endgame-buckets` (it includes
`queen-buckets`) splits bucket 1 (6-9 pieces) by material type: rooks and minor pieces stay 1, rooks only
go to 12, minor pieces only to 13, pawns only to 14, any queen to 15 - 16 buckets. Bucket 0 (2-5 pieces)
stays one bucket: with Syzygy tables the engine reads those positions from the tables and `rip-datagen`
1.2.0 records none. The engine embeds `eval_models/quantised_eb.bin`; `split_output_buckets.py --buckets 16`
makes the equivalent network for the end-to-end check.

**Only one GPU process at a time.** On the RDNA3 iGPU a second compute process (even a short
evaluation) next to a running training hung the GPU scheduler; the driver reset the GPU and the
training aborted with `hipErrorLaunchFailure` (2026-11-11). Evaluations beside a training run use a
CPU build: `cargo build --release --features cpu --target-dir target/cpu`.

`HIP_PATH` is the ROCm prefix (`/usr` for the distribution's packages) and `GCN_ARCH_NAME` the
device-code target; on the RDNA3 iGPU of section 3 the binary runs with
`HSA_OVERRIDE_GFX_VERSION=11.0.0`.

Data goes in as shuffled bullet binary files (`bullet-utils convert --from text`, `interleave`,
`shuffle`). A run of eight superbatches of about 100 M positions each:

```bash
HSA_OVERRIDE_GFX_VERSION=11.0.0 target/release/suprah-nnue-trainer \
    --data <mm>/nnue_data/n1.data --superbatches 8 --name n1 --output-dir <mm>/nnue_nets
```

Checkpoints land in `<output-dir>/<name>-<superbatch>/` (`quantised.bin` for the engine,
`raw.bin`, `optimiser_state/`); `--resume <checkpoint> --start <next superbatch>` continues a run.
**Fine-tuning** a trained network on new data starts from its weights with a fresh optimiser and
a lower learning rate: `--load-weights <checkpoint>/optimiser_state/weights.bin --lr 2.5e-4` (the
cosine schedule then runs from 2.5e-4 to 2.5e-4 * 0.3^5; `raw.bin` is not the format
`--load-weights` reads). Without `--lr` the schedule is unchanged.
After the last superbatch the trainer checks that `quantised.bin` has the size the engine expects
for the chosen hidden size and exits with an error otherwise. `--help` lists all options. The
defaults are N1: 256 hidden neurons, scale 400, WDL 0.5, cosine learning rate from 0.001 to
0.001 * 0.3^5. A different hidden size or scale trains, but the engine loads it only after the
code change of section 5. Since v0.60.0-NNUE the engine loads 512 hidden neurons (the trainer's
default too); the Cargo feature `hidden256` builds it with 256 and embeds
`eval_models/quantised256.bin` instead, for comparisons with older networks.

`suprah-nnue-trainer pad <in> <out> --to <N>` widens a quantised network with zero neurons: every
row keeps its values and gains zeros, so the wider network evaluates every position exactly as the
original. It measures what the wider layer costs in search speed with an unchanged tree.
`suprah-nnue-trainer expected-size <N>` prints the file size for `N` hidden neurons.

### Helper scripts

`nnue_training/scripts/` wraps the steps above; every script prints its usage when called without
arguments, and paths come in as arguments or environment variables.

| Script | Purpose |
| :--- | :--- |
| `build_set.sh <set> <data dir> <source>... [--note TEXT]` | `bullet-utils convert` per part file, `interleave`, `shuffle` into `<set>.data`, then the set manifest (section 10). Needs `BULLET_UTILS`. |
| `train_resilient.sh <name> <wdl> <superbatches> <data> [save]` | Runs the trainer and resumes from the newest checkpoint after a crash (up to `MAX_TRIES`, default 10); keeps only the final checkpoint afterwards. Starts the two helpers below. `TRAINER`, `OUT_DIR`, `HIDDEN` (default 512, passed as `--hidden`), `NET_BYTES` (default from `expected-size`), `GPU_WATCH=0`, `CACHE_TRIM=0`. Tested by `test_train_resilient.sh` with a fake trainer. |
| `gpu_watch.sh <name> <pid> [interval] [out dir]` | Read-only log of the trainer's GPU queue evictions (KFD `evicted_ms`), GTT/VRAM use, memory and page-migration counters; a report per GPU reset. |
| `cache_trim.py <file> <pid> <log> [interval]` | Drops the training file's page cache every 20 s (`posix_fadvise(DONTNEED)`). |

**GPU resets on the RDNA3 iGPU (2026-11-13 to 2026-11-17).** Training runs died with
`hipErrorLaunchFailure` after the driver reset the GPU, in bursts of several per hour. The kernel
log showed the same sequence every time: the GPU's scheduler firmware (MES) did not answer while
the driver evicted the trainer's compute queue (`MES failed to respond to msg=REMOVE_QUEUE`,
`Failed to evict queue`). `gpu_watch.sh` showed what triggers the evictions: with the training file
filling the page cache, the kernel kept compacting memory and migrating pages, and every 5-second
interval with an eviction (26 of 26) also had page migrations. Dropping the file's page cache with
`cache_trim.py` kept several GB free: page migrations stopped, evictions fell from 26 to 1 and
resets from 4 in 21 minutes to none, at unchanged throughput. Setting
`vm.compaction_proactiveness=0` alone was not enough; it stops only the background compaction.

## 8. Compatibility tests

The engine checks every network against the trainer before it is embedded
(`src/nnue_compat_tests.rs`; the network is the embedded one or the file named by `NNUE_TEST_NET`):

| Test | Checks | Catches |
| :--- | :--- | :--- |
| colour flip | a position and its colour mirror give exactly the negated score | engine feature transform (holds for any weights) |
| horizontal mirror | a position without castling rights and its file mirror give exactly the same score | engine king-bucket mirroring (holds for any weights) |
| material sign | extra material is positive for its owner, both sides to move, output buckets 0-7; +300 cp where pawns or pieces remain, the sign only for bare-king endings (rare in the data) | networks trained with a wrong perspective, square order or output layout |
| output bucket | the engine's bucket equals bullet's `MaterialCount<8>` | bucket formula drift |
| trainer reference | the engine's quantised score of `nnue_training/reference_fens.txt` equals the trainer's floating-point score within 40 cp + 5 % (rounding the output weights to 1/64 alone moves scores by tens of centipawns; pipeline errors move them by hundreds) | any mismatch between trainer and engine: layout, quantisation, transposition, scale |

The reference comparison needs the trainer's output for the same checkpoint and is therefore
`#[ignore]`d by default:

```bash
nnue_training/target/cpu/release/suprah-nnue-trainer \
    --eval-fens nnue_training/reference_fens.txt --resume <checkpoint> > reference.txt
NNUE_TEST_NET=<checkpoint>/quantised.bin NNUE_TEST_REFERENCE=reference.txt \
    cargo test --release nnue_compat -- --include-ignored
```

Test networks trained on 5 M throwaway positions (1 B and 3 B positions seen) passed all of them;
the largest differences to the trainer were 23.4 and 22.4 cp. A reference with negated scores
fails, and a barely trained network fails the material test. The overtrained network valued
K+Q v K at +215 and K+R v K at +50 - the trainer gives the same numbers, so this is the data, not
the pipeline.

## 9. Data generation

`rip-datagen` is a binary of its own next to the engine. It plays self-play games with the search
and the network the engine embeds and writes them in bullet's text format; everything a run needs
comes from one configuration file.

```bash
cargo build --release                 # builds target/release/suprah and target/release/rip-datagen
cd <mm>                               # or wherever the data shall live
<repo>/target/release/rip-datagen init       # writes rip-datagen.toml with every default, commented
$EDITOR rip-datagen.toml                     # source, data_dir, threads, games, nodes, book ...
<repo>/target/release/rip-datagen start      # one run = one batch, in the background
<repo>/target/release/rip-datagen status     # active run: pid, start, games, positions, speed
<repo>/target/release/rip-datagen stop       # stops after the games being played, waits for it
<repo>/target/release/rip-datagen run        # the same run in the foreground; Ctrl+C stops cleanly
<repo>/target/release/rip-datagen stats      # statistics over every batch, scrollable
<repo>/target/release/rip-datagen version    # generator version, engine version, commit and net
<repo>/target/release/rip-datagen help       # every command and option
```

- **One run per data directory.** A run holds `<data_dir>/rip-datagen.lock` (its pid) while it
  works; `start` and `run` refuse while a live run holds it, a lock left by a crashed run is taken
  over. `stop` writes `<data_dir>/rip-datagen.stop`, which the run treats like Ctrl+C - every
  thread finishes its game, the batch ends as `stopped` - so stopping works the same on every
  platform. `start` runs in a process group of its own (Windows: detached), survives the
  terminal and writes its terminal output to `<data_dir>/rip-datagen.out`.
- **Priority:** `nice` (0-19, default 19, Linux and macOS) lowers the run's scheduling priority
  before its threads start. With free cores it is as fast as ever; under load it yields to a bot
  or a match on the same machine. Windows ignores it.

- **Configuration** (`rip-datagen.toml`, flat TOML, `--config <file>` for another one): without it
  a run stops at once and points to `init`; `init` never overwrites. Every key is optional and
  takes its default, an unknown or repeated key is an error. Relative paths (`data_dir`, `book`)
  are resolved against the file's directory. `threads` defaults to three quarters of the hardware
  threads minus one; `games` is the total of recorded games, spread over the threads (`0` runs
  until Ctrl+C).
- **Seeds:** `seed = "random"` (default) draws a new base seed below 2^63 per run; an integer
  reproduces a run - same settings, base seed and thread count give the same files. Thread `i`
  plays with `mix64(base + i * gamma)` (SplitMix64), so runs with nearby base seeds share no thread
  seed; the old `base + i` gave two batches started at 1000 and 1005 seven identical processes.
- **Node limits:** `nodes` is a soft limit per move - iterative deepening stops after the iteration
  that reaches it. Since rip-datagen 1.1.0 `hard_nodes` stops an iteration that is still running at
  that many visited positions, and the move and score of the last finished iteration are played
  (default `0` = 32 times `nodes`). It is counted in visited positions, not time, so a seed still
  reproduces a run. Before it a single exploding iteration could hold a thread for over half an hour
  (and `stop` with it). `batch.log`, `stats` and `MANIFEST.json` count the stops (`hard_stops`); the
  manifest's `settings.hard_nodes` is the effective limit.
- **Syzygy tables** (rip-datagen 1.2.0): `syzygy_path` names the directories of the tables
  (`:`-separated, relative to the configuration file; empty = off, the default). With them the
  search probes the tables and a game ends at the first position they cover - always reached by a
  capture, so the fifty-move counter is fresh - with their result under the fifty-move rule (a
  cursed win or blessed loss is a draw). Covered positions and tablebase scores are never recorded.
  `MANIFEST.json` holds the covered piece count as `settings.syzygy_pieces` (not the path) and the
  games ended this way as `tb_adjudicated`. Batches with and without tables are different data;
  keep them in separate sets (r8 against r7).
- **One run, one batch:** `<data_dir>/<YYYYMMDD-HHMMSS>_<base seed>/` with `part_<i>.txt` per thread
  (whole games only, `fen | score | result`, both from White's view), `batch.log` and
  `MANIFEST.json`. Ctrl+C lets every thread finish its game and ends the run with status
  `stopped`; a second Ctrl+C exits at once (the files still end with whole games, the manifest is
  the one of the last log interval and says `running`).
- **`batch.log`:** one line per event, `<time> <event> key=value ...`: `start` (versions, commit,
  net, source, threads, seeds), `config`, one `thread` line per thread with its seed, `progress`
  per thread every `log_interval` seconds with cumulative counters, `thread_done`, `stop`, `error`
  and `end`.
- **`stats`:** reads every `batch.log` below the configured `data_dir` (or `--dir`, `--since
  YYYY-MM-DD` for batches started from that day on): totals, results, throughput, output in the
  last hour / day / week / month and per active unit, groups by source, net and generator version,
  bars per day, week, month and hour of day, a weekday x hour heatmap and one row per batch. It
  goes through `$PAGER` (else `less -FRX`, `more` on Windows) when the output is a terminal;
  `--no-pager` prints it.
- **Openings:** by default 8-12 plies, each random with probability 50 % and otherwise searched.
  `book = "<polyglot>"` opens with book moves instead - weighted by the book and drawn from the
  seed, for `book_plies_min`-`book_plies_max` plies (fewer when the book has no move) - followed by
  `book_random_plies_min`-`book_random_plies_max` random-phase plies; the opening is never recorded.
  Use books that are not the source of the measurement openings.
- `DATAGEN_VERSION` (`src/datagen/mod.rs`) is raised whenever the same configuration and seed give
  different data; every log and manifest names it. A new embedded net always raises the minor version
  (1.3.0: net `r9mixh512w02` of v0.62.0-NNUE; 1.4.0: the layer-stack net `r10mixsh512w02sp3e-2`, built
  with `--features layer-stack`). A patch version marks a new build with the same data (1.4.1: built
  with `scripts/build_pgo.sh --bin rip-datagen`, byte-identical batches, faster). The text files go through `bullet-utils
  convert --from text`, `interleave` and `shuffle` before training (`scripts/build_set.sh`).

## 10. Provenance

Every data batch, training set and network gets a JSON manifest, so a network can always be traced
back to the data, settings and tools that made it (`scripts/nnue_manifest.py`, tests in
`scripts/test_nnue_manifest.py`):

```bash
scripts/nnue_manifest.py data <mm>/nnue_data/<batch> [--aborted]      # rip-datagen batch: seal it
scripts/nnue_manifest.py set <mm>/nnue_data/<set>.data --source <mm>/nnue_data/<batch> ... --tool "<how it was built>"
scripts/nnue_manifest.py net <checkpoint dir> --log <trainer log> --set <mm>/nnue_data/<set>.data --trainer-commit <hash>
scripts/nnue_manifest.py result <checkpoint dir> gauntlet "<result>"
scripts/nnue_manifest.py describe <checkpoint dir> "<what is special about this net>"
scripts/nnue_manifest.py register <mm>
scripts/nnue_manifest.py nets <mm> [--ref <engine>] [--all]
```

- **Data batch** (`<batch>/MANIFEST.json`): written by `rip-datagen` itself - at the start, every
  log interval and at the end - with generator and engine version, commit, net name and
  fingerprint, architecture, source, status (`running`, `done`, `stopped`), times, base and thread
  seeds, settings and the counters and line count per part. `data <batch>` then **seals** it: it
  checks every part's line count and adds its sha256; `--aborted` seals a killed batch (status
  still `running`) with the line counts taken from the files. `set` refuses an unsealed
  `rip-datagen` batch. For batches of the old `suprah datagen` (`part_<i>.log` per process), `data`
  still builds the manifest from the logs (`--engine-commit`, `--arch`, `--binary`); a batch derived
  from others names its sources and rule.
- **Training set** (`<set>.data.json`): source batches (with the hash of their manifests), record
  count, sha256 of the `.data` file and how it was built.
- **Network** (`<checkpoint>/MANIFEST.json`): training settings parsed from the trainer log, the
  training set's sha256, the hash of `quantised.bin`, and results appended as they come.
- `register` renders all manifests into one table (`<mm>/nnue_register.md`).
- `nets` prints a compact overview of all networks: checkpoint date, Elo with paired 95 % interval
  from the latest match against the reference engine (`--ref`, default the current NNUE release),
  training set, WDL, superbatch, hidden size and the one-sentence `summary` set by `describe` (or
  `net --summary`). Measured nets come first, strongest first; other matches and gauntlets are
  listed below each row, offline checks only with `--all`. Elo values are comparable only for the
  same reference and time control.

Games and dropped games come from each part's last log line; for a part that was stopped before
its target that is the last progress report. Positions are always counted from the files.

## 11. Offline net evaluation (`rip-netcheck`)

`rip-netcheck` scores networks on a held-out test set without playing games (roadmap `task.md`
section 9, M1). It is a binary of the engine crate (`src/bin/rip-netcheck.rs`, code in
`src/netcheck/`) and evaluates with the engine's own inference, so its numbers are what the search
sees. The hidden size is fixed at compile time; a build refuses networks of another width:

```bash
cargo build --release --bin rip-netcheck                                        # 512 neurons
cargo build --release --bin rip-netcheck --features hidden256 --target-dir target/h256   # 256
cargo build --release --bin rip-netcheck --features queen-buckets --target-dir target/qb  # 12 buckets
rip-netcheck eval --data <test set> --net <run>/quantised.bin [--net ...] \
    [--limit N] [--threads 12] [--nice 19] [--groups] [--json out.json]
```

The test set is text as `rip-datagen` writes it (`fen | score | result`, White's point of view).
With `p` the network's and `s` the search's win probability (sigmoid, scale 400), each network gets:

| Column | Meaning |
| :--- | :--- |
| `mae_cp` | mean absolute difference to the search score in centipawns; sensitive to outliers |
| `score_mse1000` | mean `(p - s)^2` x 1000, the trainer's loss at WDL 0.0 |
| `result_xent` | cross-entropy of `p` against the game result |
| `wdl0.0`, `wdl0.2`, `wdl0.5` | the trainer's loss at that WDL share, x 1000 |
| `corr` | Pearson correlation of `p` and `s` |

`--groups` repeats the table per output bucket, per queen class (none / one side, that is a queen
against no queen / both) and for the material configurations of 9.4: opposite-coloured bishops,
rook endings (with a rook pawn), pawn endings, rook against minor pieces, and a score of 300 cp or
more in a drawn game. `--json` writes every group of every network.

**Cleaning the test set.** A test position that also occurs in a training set flatters that
network, so the test set is cleaned first:

```bash
rip-netcheck dedup --test <batch>/part_1.txt [--test ...] --train <set>.data [--train ...] \
    --out <clean test set> [--json <counts>]
```

A position is identified as in the training records: the board from the side to move's point of
view, without side to move, castling or en passant rights (a 64-bit hash of occupancy and piece
codes, checked against `bulletformat` in the tests). Every test line whose position some set holds
is dropped, and a repeated position keeps only its first line. `--json` records the counts per
set and how often the test positions repeat, a first measure of the duplicate rate (M2). A set
that is the exact concatenation of others (same bytes) need not be read twice.

**Validation (2026-12-02).** 28 networks on a 2 million position sample of a cleaned held-out
set (25.6 million positions), compared with the 69 network pairs whose Elo difference the register
measures significantly at the same width (5 direct duels, 64 pairs from separate matches against
one reference engine):

| Column | Pairs ranked correctly | Direct duels | Rank correlation with Elo |
| :--- | ---: | ---: | ---: |
| `wdl0.5` | 100 % | 5 / 5 | 0.995 |
| `wdl0.2` | 99 % | 5 / 5 | 0.984 |
| `score_mse1000` | 97 % | 5 / 5 | 0.951 |
| `mae_cp` | 96 % | 3 / 5 | 0.989 |
| `result_xent` | 90 % | 4 / 5 | 0.868 |

`wdl0.5` is therefore the ranking column: a candidate clearly behind on it need not go into an
SPRT. The score-only loss penalises networks trained with a high WDL share, `mae_cp` swaps the two
closest duels. Differences of 3-6 Elo are below the resolution of every column, so the
column filters candidates and never replaces a match. The full set gives the same rates and
group values within 0.1, so the sample is enough except for very small groups.

**Caveats.** The search scores come from the network that generated the test set, which favours
networks close to it; the result-based columns are free of that. In the validation the labelling
network appears in one duel only, and leaving it out changes no rate.

**Recording the results.** `scripts/nnue_manifest.py offline <report.json> [...]` stores the
overall row of every network of a `--json` report as an `m1` result in that network's manifest
(a rerun on the same test set replaces it; networks without a manifest are skipped), and
`nnue_manifest.py nets` shows `wdl0.5` x 1000 on the standard sample `m1_test_2m.txt` as column
`M1 wdl0.5` (lower is better).
