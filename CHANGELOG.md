# Changelog

All notable changes to muta are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.4.0] - 2026-12-23

### Performance
- Mutants that need pytest run only the tests that execute the mutated
  function, falling back to the full suite when tests depend on each other.
  With `--jobs 16`: cachetools 269.8s -> 20.1s, tomli 72.4s -> 20.1s,
  markupsafe 5.9s -> 1.4s. `--no-select` turns it off.
- Workers stay alive for the whole run and share one queue.
- Loop mutants no longer trace pytest and the standard library line by line.
- Without `--timeout`, a mutant's limit is 10x the unmutated suite + 5s once
  the suite has been timed (still at most 30s). An explicit `--timeout` is
  unchanged.

### Fixed
- A virtualenv inside the project was purged and re-imported, pytest
  included, for every mutant (markupsafe: 11.4s -> 1.4s).
- The literal `1` was "mutated" to `1`, a survivor no test could kill. These
  mutants are gone, so scores go up slightly.

### Changed
- `status.json` workers and `worker_start`/`worker_end` events no longer have
  `assigned`: workers take mutants from a shared queue.
- `muta_engine`: `RunConfig` loses `batch_size` and gains `select_tests` and
  `adaptive_timeout`; `Event::MutantStarted` replaces the `first` and `next`
  fields.

## [0.3.0] - 2026-12-22

### Performance
- **11.5x faster on the `bench/` workload** (187 mutants, `--jobs 16
  --timeout 5 --no-cache`): 5.10s → 0.33–0.45s, verdicts identical
  mutant-for-mutant (rescore n=3, interleaved with pristine). The wall time
  was one infinite-loop mutant burning the full timeout; workers now detect
  numeric-state growth in the trace and verdict hangs in ~0.25s. Dynamic
  worker dispatch, loop-mutants-first ordering, and pure-module direct-exec
  narrowing add the rest.

## [0.2.5] - 2026-12-10

### Added
- Per-crate READMEs (`muta_engine`, `muta_cli`) rendered on crates.io.

## [0.2.4] - 2026-12-10

### Added
- Wildcard-import test-module planning: mutants in modules imported via
  `from x import *` are now direct-exec planned (40/178 -> 176/187 planned).
- Per-chunk loop-mutant reordering: mutants inside loop bodies run last per
  worker, so a hanging mutant no longer strands its chunk-mates behind the
  timeout (post-timeout tail 442ms -> 242ms).
- crates.io metadata: keywords and categories on both crates.

### Fixed
- Mutant ids collided across files (`collect_mutants` restarts each file at 0);
  plans and cached outcomes could match the wrong mutant. Ids are now renumbered
  globally.
- `condition_negation` on `not x` deleted the operand instead of inserting the
  `not ` prefix, producing a false syntax error.
- Benchmark fixture: `test_compound` asserted a wrong value and `-x` killed
  every mutant at it, masking real behavior. Corrected baseline: 14.03s.

### Changed
- Direct-exec coverage 174/178 -> 176/187 planned; verdicts unchanged.
- Performance: 14.03s -> 10.12s on the benchmark workload (~1.4x); non-hanging
  mutants run at ~360 mut/s per core (~12x mutmut).

## [0.2.3] - 2026-12-08

### Changed
- One worker per 4 mutants up to `--jobs`, not a hard cap of 4. Large suites
  use all cores; small suites unaffected.

## [0.2.2] - 2026-12-08

### Fixed
- Stale `.pyc` files made every mutant survive; unexercised survivors are now
  marked. Workers are respawned and `--timeout` is enforced per mutant.

## [0.2.1] - 2026-12-08

### Fixed
- Stale `.pyc` made every mutant survive; mark unexercised survivors.

## [0.2.0] - 2026-12-08

### Added
- Run observability: `muta status`, `muta events`, `.muta/run` ledger, and
  `--progress` for live run monitoring.

[Unreleased]: https://github.com/tuan3w/muta/compare/v0.4.0...HEAD
[0.4.0]: https://github.com/tuan3w/muta/releases/tag/v0.4.0
[0.3.0]: https://github.com/tuan3w/muta/releases/tag/v0.3.0
[0.2.5]: https://github.com/tuan3w/muta/releases/tag/v0.2.5
[0.2.4]: https://github.com/tuan3w/muta/releases/tag/v0.2.4
[0.2.3]: https://github.com/tuan3w/muta/releases/tag/v0.2.3
[0.2.2]: https://github.com/tuan3w/muta/releases/tag/v0.2.2
[0.2.1]: https://github.com/tuan3w/muta/releases/tag/v0.2.1
[0.2.0]: https://github.com/tuan3w/muta/releases/tag/v0.2.0