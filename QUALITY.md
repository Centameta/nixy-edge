# Quality checks and scorecard

One command runs every check:

```sh
python3 scripts/quality.py            # all eight checks (about 30 minutes cold, mostly coverage)
python3 scripts/quality.py --list     # names and kinds
python3 scripts/quality.py --only unsafe panics   # a subset
```

The `Quality` workflow (`.github/workflows/quality.yml`) runs the same command on
every pull request that changes code and on every push to `main`. Results land in
`target/quality/report.json` and the job summary.

**What these checks are not.** Passing them does not make nixy-edge certified,
compliant with any standard, or safe for real vehicles or hardware. They catch
regressions early so agents can check their own work. Simulator results are
modelled scenarios, not hardware measurements.

## Rules

- A **gate** check must pass every time.
- A **ratchet** check may not get worse than `quality/baseline.json`. Existing
  low scores never block work; only new serious problems and scores that get
  worse do.
- After an improvement, run `python3 scripts/quality.py --update-baseline` and
  commit `quality/baseline.json`. It only records improvements.
- Never raise a score by deleting or weakening tests, adding `#[allow]` to hide a
  lint, or ignoring an advisory without a reason. Lowering a baseline or a
  target means editing the file by hand and saying why in the pull request.

## Scorecard

Starting scores measured on Dec 28, 2026 at commit `257ee3d` (`main`). `main` then gained M3-2 (#59), which added 5 panic sites and some tests, so the baselines were re-set from `c87becc` plus this PR: panics 28, coverage 83.2%. The January passes lowered the baselines further: panics 28 -> 17 (#139) -> 7 (#140), coverage 83.2% -> 90.6% (#141) and complexity 5 -> 2 (#142). `Current` is `main` at `accd6e35` (Jan 2, 2027); its `Quality` run passed all eight checks.

| # | Check | Kind | Start | Current | Target | Why this target |
|---|---|---|---|---|---|---|
| 1 | `tests`: fmt, clippy `-D warnings`, all workspace tests | gate | 257 pass, 0 fail, 0 warnings | 723 pass, 0 fail (Quality run on `accd6e35`) | 100% pass, 0 warnings | Already clean; keep it that way |
| 2 | `coverage`: line coverage of own code (`cargo llvm-cov`, `third_party/` excluded) | ratchet, 0.5 slack | 82.2% | 90.6% | Never below baseline - 0.5; aim for 85% | `xtask/src/slice.rs` is 92.8% (was 48.3% before #141); weakest file is `apps/labwired-node/src/simulation.rs` (0%, 0/81 lines; exercised by the slice bench, not unit tests) |
| 3 | `dependencies`: `cargo deny` advisories, licenses, bans, sources | gate | 3 known advisories, licenses and sources clean | 0 new; 4 accepted with reasons in `deny.toml` | 0 accepted | All come through zenoh, vendored LabWired, or crates/ota; see below |
| 4 | `secrets`: `gitleaks` on history and files | gate | 0 (5 false positives in LabWired fixtures allowlisted) | 0 | 0 | Any real key is a stop-and-rotate problem |
| 5 | `unsafe`: unsafe sites in own code, each with `// SAFETY:` | ratchet + gate on comments | 2 (firmware flash reads/writes) | 3 (M4-13 added the Embassy Boot boot jump) | Stay at 3 | Workspace forbids unsafe; the firmware needs volatile flash access and `BootLoader::load` needs one boot-jump call |
| 6 | `panics`: `unwrap`/`expect`/`panic!`/`todo!` in non-test code | ratchet | 23 (16 in `fleet-server`) | 7 (28 -> 17 in #139, 17 -> 7 in #140; target 15 met) | 15 | Network-facing services should return errors, not abort |
| 7 | `complexity`: functions over clippy's cognitive complexity 25 or 100 lines | ratchet | 5 | 2 (5 -> 2 in #142; target 3 met) | 3 | Met by splitting `erc.rs` checks and the gateway's main loop (#142) |
| 8 | `simulator`: two `cargo xtask circuit-check` runs give byte-identical `waveform.csv` and `uart.log`; RC time constant vs `tau = R*C = 1 ms` | gate | identical; tau 1005.2 us, error 0.52% | same | identical, error <= 2% | 4x headroom over today; LabWired's own assertion only checks +-20% |

Also measured, not gated (run by hand):

- **Mutation testing** of `wire-protocol` with `cargo mutants -p wire-protocol`:
  82.7% on Dec 28, 2026 (67 of 81 buildable mutants caught; 14 survived, for
  example in the UART hex decoding). Run it monthly or when the protocol
  changes; surviving mutants point to missing tests.
- **Unmaintained crates** (reported by `cargo audit`, not blocked): `bincode`
  1.3, `bare-metal` 0.2, `chrono` 0.4 and others through dependencies. Replace
  when a direct dependency allows it.

### Accepted advisories (check 3)

| Advisory | Crate | Path | Why accepted for now | Fix |
|---|---|---|---|---|
| RUSTSEC-2026-0041 (high) | `lz4_flex` 0.10 | `zenoh-transport` 1.10.2 | The vulnerable decompress code compiles only with zenoh's `transport_compression` feature, which is off | Upgrade when zenoh moves to `lz4_flex` >= 0.11.6 |
| RUSTSEC-2026-0344 (high) | `ruzstd` 0.5 | `object` 0.32, vendored `labwired-loader` | Only a crafted compressed firmware ELF can trigger it (memory exhaustion in a local tool) | A LabWired release with `object` >= 0.36 (0.28.0 still has 0.32) |
| RUSTSEC-2026-0387 | `crypto-bigint` 0.5 | `p256`, vendored `labwired-core` | Models a crypto peripheral in simulation; no real secrets | A LabWired release with a newer `p256` (0.28.0 still has 0.13) |

## Not used, and why

- **MISRA C / C++**: nixy-edge has no C or C++ of its own (only inside
  `third_party/labwired`). MISRA rules do not apply to Rust, and MISRA's licence
  does not allow copying rule text into the repository.
- **Miri**: the only unsafe code is volatile access to STM32 flash addresses
  and the bootloader's one `BootLoader::load` boot-jump call, which Miri cannot
  run.
- **Coverage-guided fuzzing** (`cargo fuzz`): needs nightly Rust. The
  `wire-protocol/tests/robustness.rs` tests cover the decoders with 20,000
  fixed-seed random and mutated inputs each instead. Revisit for the gateway's
  UART and Zenoh input paths.

## Tools

`cargo-deny` 0.22.3, `cargo-llvm-cov` 0.9.4 (needs `rustup component add
llvm-tools-preview`), `gitleaks` v8.21.2
(`go install github.com/zricethezav/gitleaks/v8@v8.21.2`), Python 3.11+. All free.
