### Domain: `analytics-simulation`
- All three PDD layers apply: universal invariants (`proptest`, `Hypothesis`, `Z3`), plus an empirical out-of-sample walk-forward backtest (plus mutation tests limited to the diff when `[project] mutation_testing = true`).
- Every random or Monte Carlo run takes an explicit, logged seed, so counterexamples and benchmarks reproduce exactly.
- No lookahead: feature pipelines and walk-forward splits keep future observations out of training and calibration windows.
- Report out-of-sample error and empirical interval coverage alongside the unit tests, and reject `NaN`/`Inf` outputs at the boundaries.
