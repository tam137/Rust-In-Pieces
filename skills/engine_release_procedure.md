---
name: Engine Release Procedure
description: Automated Release, Build, and Testing Procedure for Suprah Chess Engine. Use when instructed to release a new version.
---

# Suprah Chess Engine Release Procedure

This document outlines the mandatory procedure for building, testing, and releasing a new version of the Suprah chess engine.

## 1. Automated Release & Build Policy
- **Build Directive:** Standard manual compilation commands like `cargo build` or `cargo build --release` are strictly forbidden for releasing the engine.
- **Mandatory Script:** You MUST compile, version-bump, and deploy the engine solely using the automated pipeline script: `./build_and_release.sh`.
- **Git Branch Policy:** Do NOT create, checkout, or work on any new Git branches unless explicitly requested or commanded by the user. Git tags (e.g. `v0.21.0`) are excluded from this rule and must be created during release finalization. All work, commits, and releases must happen directly on the active branch by default.


## 2. Mandatory Release Sequence & Procedure
Whenever a release is explicitly requested by the USER (applicable for both **Patch** and **Minor** releases), the AI MUST execute the following steps in this exact chronological order:
1. **Run Unit Tests & Code Quality Audit:** Execute active unit tests first: `cargo test`. Whenever running asynchronous test commands during a release procedure, the AI MUST explicitly wait for background test execution to finish completely and verify 100% clean success (`test result: ok`) BEFORE proceeding to execute `./build_and_release.sh`. In addition to all tests passing (being green), the entire codebase MUST be completely free of compiler warnings. Crucially, all modified or newly introduced code MUST strictly comply with the standards defined in the [Code Quality and Performance Audit](code_quality_and_performance_audit.md) skill (including zero-warning enforcement without suppression attributes, complete unit test coverage, zero heap allocations on search/eval hot paths, and elimination of redundant code).
2. **Mandatory Cross-Version Smoke Gauntlet for Search and Evaluation Changes:** If the release touches
   `src/search_service.rs`, `src/eval_service.rs`, `src/move_gen_service.rs` or any search
   parameter default, the candidate MUST play a gauntlet against **at least the two preceding
   releases** before the pipeline is run:
   ```bash
   # <mm>/<name>.trn, mode = gauntlet, challenger listed first
   engines = <candidate>, <previous release>, <release before that>
   time_control = 1000          # ALWAYS 1s + 100ms. Never longer.
   increment = 100
   rounds = 50                  # 100 games per pairing. Never more.
   concurrency = <floor(nproc * 0.75) - 1>   # per host. 5 on 8 cores, 14 on 20.
   openings = openings_wide.txt
   ```

   > [!IMPORTANT]
   > **This gauntlet is a smoke test, not a measurement.** Its only job is to catch a candidate
   > that is grossly broken — the class of defect a self-A/B cannot see.

   > [!WARNING]
   > **Give the candidate a version string no opponent carries, before it plays.** The engine
   > answers `id name` with `env!("CARGO_PKG_VERSION")`, and `build_and_release.sh` is what bumps
   > that — so a candidate built from the working tree still calls itself by the *released*
   > version it is being measured against, and Matt-Magie writes both sides of that pairing into
   > the PGN under one name. The pairing is then unreadable and the run is wasted. Tag the
   > candidate the way section 5 of the [Matchplay Measurement Procedure](matchplay_measurement_procedure.md)
   > tags an A/B variant (`sed -i` the version to `X.Y.Z-rc`, build, `git checkout -- Cargo.toml`),
   > and verify with `id name` before starting. Cost the first time this was missed, 2026-09-09:
   > one discarded gauntlet at 152 of 200 games.

   Evaluate **per pairing**, never by the scoreboard rating: the Matt-Magie scoreboard is an
   iterative Bradley-Terry model normalised to a pool average of 2000, so a rating depends on
   which engines happen to be in the PGN and two ratings from different pools are not comparable.
   A candidate that scores below roughly 45% against a predecessor MUST NOT be released.

3. **Mandatory A/B Matchplay & Strength Measurement for Critikal Changes:** For complex modifications intended or expected to shift engine playing strength (e.g. new search pruning/extension heuristics, evaluation features, SPSA parameter tunings, or major architectural migrations), an **A/B tournament / match** against the baseline engine version MUST be executed and analyzed prior to release.
   - **Procedure & Execution:** All execution details (match setup, stopped SPRT gating vs. fixed-N effect size estimation, opening pool setup with openng book, hardware concurrency caps, health auditing via `scripts/match_health.py`, and paired Elo calculation via `scripts/pairing_elo.py`) MUST strictly follow the standardized [Matchplay Measurement Procedure](matchplay_measurement_procedure.md) skill.
   - **Longer-control check:** values found by SPSA and changed search-parameter defaults MUST also pass the control match at a longer time control (section 4 of the [Matchplay Measurement Procedure](matchplay_measurement_procedure.md)) before the pipeline runs: a paired 95% interval entirely below 0 blocks the release.

4. **Run Build & Release Pipeline:** Proceed to run the release script: `./build_and_release.sh`.

> [!NOTE]
> **Performance / Perft Tests (`cargo test -- --ignored`)**: By default, long-running perft and ignored performance tests are **OMITTED** during the standard release procedure to save time. Do NOT run `cargo test -- --ignored` or document `perft.md` unless the USER explicitly requests or demands perft benchmarking beforehand.

> [!NOTE]
> **LCT II Tactical Tests**: By default, Louguet Chess Test II (LCT II) tests are **NOT** executed during the standard release procedure. Do not run or document LCT II tests unless the USER explicitly requests or mentions LCT II testing beforehand. If the USER explicitly requests LCT II testing, refer to the dedicated [LCT2 Evaluation Procedure](lct2_evaluation_procedure.md) skill to run and document LCT II results.

## 3. Pipeline Workflow
The `./build_and_release.sh` script automates version bumping (`Cargo.toml`), updating `CHANGELOG.md`, compiling optimized production binaries (both HCE and NNUE), deploying them to `<mm>/engines/`, and handling rollback on test/build failures.

## 4. Release Versioning Classification
- **Mandatory Engine Naming Scheme (`id name` in UCI)**:
  - For NNUE variants/releases (`use_nnue == true`), the engine MUST report its UCI name as `RIP V<version>-NNUE` (e.g., `RIP V0.23.12-NNUE`).
  - For standard/HCE variants/releases (`use_nnue == false`), the engine MUST report its UCI name as `Rust-In-Pieces V<version>` (e.g., `Rust-In-Pieces V0.23.12`).
- **Patch Release (x.y.z -> x.y.z+1):** Used for bug fixes, performance micro-optimizations, configuration adjustments, or minor refactorings. Run standard script: `./build_and_release.sh`.
- **Minor Release (x.y.z -> x.y+1.0):** Used for major feature implementations (e.g. History Heuristics, Transposition Tables), significant architectural migrations (e.g. Bitboard architecture, Heap-Free stack search), or any changes expected to dramatically shift engine playing strength. Run with environment override: `OVERRIDE_VERSION="x.y+1.0" ./build_and_release.sh`.

## 5. Post-Deployment
- **Mandatory Post-Deployment Sequence:** Immediately after the automated pipeline script `./build_and_release.sh` runs successfully, the AI MUST execute the following steps in order:
  1. **Enrich Changelog:** Manually open `CHANGELOG.md` and replace the autogenerated stub with a **short bullet list for the release** — a handful of concise, factual bullets covering what changed, the key measured number if there is one (with a pointer to `task.md` for the full write-up), and any new default or known limitation. **Do NOT write a detailed technical analysis, a multi-section write-up, or restate the full measurement methodology** — that belongs in `task.md`, not the changelog. `CHANGELOG.md` is a scannable release list, not a report. **Do NOT include absolute file path hyperlinks (e.g. `[config.rs](file:///...)`) in the changelog**; reference files and configurations only as plain text (e.g. `config.rs` or `src/config.rs`).
  2. **Changelog Review & Proposed Git Commands:** Present the enriched `CHANGELOG.md` to the USER. Do NOT automatically execute `git commit` or `git push` commands afterwards unless the USER explicitly asks/instructs the AI to perform the release commit/push. If explicitly requested by the USER, execute:
     ```bash
     git add Cargo.toml CHANGELOG.md skills/engine_release_procedure.md
     git commit -m "Release vX.Y.Z: <Detailed description of release changes>"
     git tag -a "vX.Y.Z" -m "Release version vX.Y.Z"
     git push origin master vX.Y.Z
     ```
     Push the branch and the one release tag by name, **never `--tags`**: the local repository holds tags that
     must not reach the remote. Check with `git ls-remote --tags origin` that nothing else arrived.

## 6. Updating the Lichess bots

Since 2026-12-06 the two bots run on different hosts: the **HCE bot** on a separate ARM host (6.1), the
**NNUE bot** on the x86-64 measurement host itself (6.2).

- **Trigger (both):** the owner says "Lichess-Bot aktualisieren" (update the Lichess bot), naming HCE, NNUE or
  both, and the version if it is not the latest release. That is the explicit instruction to switch the bot.
  Without it, a build may be placed in the engine folder but `current-engine` is not touched.
- **Never** change a bot's configuration, its service, its start scripts or the scheduler as part of this
  procedure - those need their own explicit instruction.

### 6.1 HCE bot (ARM build on the bot host)

Engines are built on the bot host from a release tag; nothing is copied across architectures. Host, checkout and bot folders are environment
variables, never written into a committed file:

| Variable | Defined in | Meaning |
| :--- | :--- | :--- |
| `EOD_SERVER` | `~/costumenvs.sh` on the measurement host | SSH target of the bot host |
| `RIP_ARM_REPO` | `~/costumenvs.sh` on the bot host | the checkout used for ARM builds |
| `RIP_BOT_ENGINES_HCE` | `~/costumenvs.sh` on the bot host | engine folder of the HCE bot |
| `RIP_BOT_ENGINES_NNUE` | `~/costumenvs.sh` on the bot host | engine folder of the NNUE bot |

A non-interactive `ssh` does not read the shell profile, so every remote command starts with
`source ~/costumenvs.sh` - and, where it builds, `. "$HOME/.cargo/env"`, which puts `cargo` on the path.

- **Sequence:**
  ```bash
  source ~/costumenvs.sh
  ssh "$EOD_SERVER" 'source ~/costumenvs.sh && . "$HOME/.cargo/env" && cd "$RIP_ARM_REPO" && git fetch --tags origin \
      && git checkout --detach vX.Y.Z && nice -n 19 cargo build --release -j 4'
  ssh "$EOD_SERVER" 'source ~/costumenvs.sh && test ! -e "$RIP_BOT_ENGINES_HCE/suprah-X.Y.Z" \
      && cp "$RIP_ARM_REPO/target/release/suprah" "$RIP_BOT_ENGINES_HCE/suprah-X.Y.Z"'
  ```
  1. Build at low priority on half the cores: the bots keep playing during the build.
  2. Never overwrite an existing binary in the engine folder.
  3. Check the copy before switching: `id name` must read the release (`Rust-In-Pieces VX.Y.Z`, NNUE
     `RIP VX.Y.Z-NNUE`), and `position startpos` / `go depth 10` must return a `bestmove`.
  4. Switch: `ln -sfn "$RIP_BOT_ENGINES_HCE/suprah-X.Y.Z" "$(dirname "$RIP_BOT_ENGINES_HCE")/current-engine"`.
     The bot starts the engine per game, so it takes effect from the next game; no restart.
  5. Report the old and the new target of `current-engine`, so the switch can be undone with one `ln -sfn`.
- **Never** commit or push from the bot host's checkout.

### 6.2 NNUE bot (on the measurement host)

The NNUE bot runs on the measurement host as a service of its own, pinned to one reserved physical core,
while matches, data generation and training share the others. Its folder is written `<bot-dir>` here and
resolved once at session start (the host's own notes name it); it holds `engines/` and the symlink
`current-engine`, which the bot starts per game.

- **Build:** the release binary that `./build_and_release.sh` deployed to `<mm>/engines/suprah-X.Y.Z-nnue`
  (x86-64-v3, the measured build). Nothing is rebuilt for the bot.
- **Sequence:**
  1. Copy it to `<bot-dir>/engines/suprah-X.Y.Z-nnue`; never overwrite an existing binary there.
  2. Check the copy: `id name` reads `RIP VX.Y.Z-NNUE`, and `position startpos` / `go depth 10` returns a
     `bestmove`.
  3. Switch: `ln -sfn engines/suprah-X.Y.Z-nnue <bot-dir>/current-engine`. It takes effect from the next
     game; no restart.
  4. Report the old and the new target of `current-engine`, so the switch can be undone with one `ln -sfn`.
- **Stopping the bot** (a reboot, a long exclusive measurement) uses its stop script, which sends exactly
  one SIGINT so the running game is played to the end; a second SIGINT or a kill abandons the game.
- **Endgame tables:** the bot's engine options are part of its configuration; `SyzygyPath` is set there
  only on the owner's instruction, after a release whose engine supports the tables.

## 7. Publishing release binaries (GitHub release)

Public binaries for Windows and Linux are built by the workflow `.github/workflows/release-binaries.yml`,
never on a local machine: a local build is tuned to its host and may not run on other CPUs.

- **When:** automatically, on every push of a release tag (`vX.Y.Z` or `vX.Y.Z-NNUE`). **Pushing a release
  tag publishes a public GitHub release** once all builds and smoke tests pass, so push a tag only for a
  finished release with its enriched `CHANGELOG.md` section, and push it by name (never `--tags`: GitHub
  starts no workflow at all when more than three tags arrive in one push).
- **Both branches carry the workflow:** GitHub runs a tag push with the workflow file of the tagged commit.
  `.github/workflows/release-binaries.yml`, `scripts/uci_smoke_test.py` and `scripts/changelog_section.py`
  must therefore be identical on `master` and `feature/nnue-evaluation`; a change to any of them is ported in
  the same session (see the NNUE porting SOP).
- **CHANGELOG guard:** the first job runs `scripts/changelog_section.py` and stops the run before any build
  when the tag's section is missing, empty or still the stub `build_and_release.sh` writes
  (`- Release updates and improvements`). Fix: enrich the section, commit, move the tag to that commit
  (`git tag -f -a`, `git push -f origin <tag>`; nothing was published), or start a manual run once it is fixed.
- **Watch the run started by the tag push:**
  ```bash
  gh run watch "$(gh run list --workflow release-binaries.yml --limit 1 --json databaseId --jq '.[0].databaseId')"
  ```
- **Manual runs** (rebuild an older tag, or retry after a failure that has been fixed): only on the USER's
  request. `-f draft=true` creates a draft instead of publishing. A tag that already has a release (draft or
  published) fails at the last step; nothing is overwritten.
  ```bash
  gh workflow run release-binaries.yml -f tag=vX.Y.Z [-f draft=true]
  ```
- **What it does:** checks the `CHANGELOG.md` section, builds four binaries - Windows and Linux, each for `x86-64-v3` (AVX2 / BMI2) and generic
  `x86-64` (Windows with a static C runtime) - runs `scripts/uci_smoke_test.py` on every one of them on its own
  runner (exact `id name`, `readyok`, a `bestmove` at depth 10 and under `wtime`/`btime`/`movestogo`, clean
  `quit`), and publishes a release with the four files, `SHA256SUMS`, a file-selection table and the
  tag's `CHANGELOG.md` section. Any failing step stops the run before a release exists.
- **Files:** `rust-in-pieces-<version>-<windows|linux>-<x86-64-v3|x86-64>[.exe]`; for NNUE the version carries
  the suffix, e.g. `rust-in-pieces-0.52.0-nnue-windows-x86-64-v3.exe`.
- **Check the release:** four binaries plus `SHA256SUMS`; download one Linux binary, verify it against
  `SHA256SUMS` and run the smoke test on it locally.
- **Drafts:** a draft from a manual run is published by the USER. Never publish a draft on your own.
- `Cargo.lock` is not tracked, so the workflow resolves dependencies afresh within `Cargo.toml`'s ranges.
