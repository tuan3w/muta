# muta — the fastest Python mutation tester

AST-driven Python mutation testing built in Rust. Parse once, mutate in memory, run tests in parallel workers, cache verdicts incrementally.

## Why muta?

Mutation testing answers a question no coverage tool can: **if you changed the code, would your tests notice?** muta injects small bugs (mutants) into your source and re-runs your test suite against each. Surviving mutants are holes in your test suite.

| Tool | Approach | Speed |
|------|----------|-------|
| mutmut | Python AST, sequential | ~31 mut/s (baseline) |
| cosmic-ray | Python AST, sequential | similar |
| **muta** | **Rust + tree-sitter, parallel workers, direct-exec** | **~413 mut/s aggregate (11.5x vs muta 0.2.5)** |

Measured on the shipped `bench/` workload — 187 mutants across 11 source files
(Python 3.14, `--jobs 16 --timeout 5 --no-cache`): **5.10s → 0.33–0.45s**,
**11.5x** vs muta 0.2.5 (rescore, n=3, interleaved with pristine; verdicts
identical, mutant for mutant). In the old run, 5.09s of the wall time was a
single mutant that genuinely loops forever (a real mutation-testing finding:
the suite has no guard against it); the worker now detects the numeric-state
growth of such loops and verdicts it `timeout` in ~0.25s instead of burning
the full per-mutant limit. Via:

1. **AST parsing in Rust** — tree-sitter parses once per file; operators are byte-range replacements computed up front.
2. **Direct-exec fast path** — ~94% of mutants are applied by splicing bytes into the module's code object and re-executing, skipping pytest collection entirely (canary-guarded for soundness; wildcard-import test modules included).
3. **Persistent workers** — one pytest process per chunk serves many mutants; interpreter + pytest startup is paid once per chunk, not per mutant.
4. **Incremental cache** — verdicts keyed by (file content hash, test-set fingerprint, edit); reruns only execute what changed.
5. **Hang detection** — numeric-state growth in the worker trace verdicts infinite-loop mutants in ~0.25s instead of the full `--timeout`, without mis-verdicting slow-but-finite tests.

## Installation

| | |
|---|---|
| **crates.io** | [![crates.io](https://img.shields.io/crates/v/muta_cli.svg)](https://crates.io/crates/muta_cli) [![docs.rs](https://docs.rs/muta_cli/badge.svg)](https://docs.rs/muta_cli) |
| **GitHub Releases** | [prebuilt binaries](https://github.com/tuan3w/muta/releases) for Linux, macOS, Windows |

```bash
cargo install muta_cli        # from crates.io
# or download a prebuilt binary from the releases page, or build from source:
cargo build --release
```

The engine library is published separately as [`muta_engine`](https://crates.io/crates/muta_engine)
([docs.rs](https://docs.rs/muta_engine)) if you want to embed mutation testing in your own tool.

## Quickstart

```bash
cd your-project
muta run --tests tests/ --python .venv/bin/python
```

That's it. muta generates mutants, runs your tests against each, and prints a report:

```
  muta mutation report
  ----------------------------------------------
  verdict     count    share
  killed         28   82.4%
  survived        6   17.6%
  timeout         0    0.0%
  error           0    0.0%
  ----------------------------------------------
  score 82.35% (34 mutants)
  gen 0.00s  run 0.11s  total 0.11s

  survivors (mutants your tests did not kill):
  location                      line   col  operator
  pkg_math.py                     29    13  NumberLiteral
  ...
```

A **survivor** means your tests passed even with a bug injected — that's a test gap. `muta show` reveals exactly what changed:

```bash
muta show pkg_math.py:29
# pkg_math.py:29:13  NumberLiteral  bytes 512..513
#
#    28  def rate(x):
#    29 -     return x * 1.5
#    29 +     return x * 1
#    30      return x
```

## Commands

| Command | What it does |
|---------|--------------|
| `muta run` | Generate mutants, run tests against each, write report |
| `muta mutants` | List generated mutants without running tests |
| `muta report` | Print the last saved report (table) |
| `muta show <file:line[:col]>` | Show the mutated source diff for one mutant |

## Configuration

muta reads config from any of these, in increasing precedence:

1. **`muta.toml`** (native)
2. **`setup.cfg`** — `[mutmut]` or `[muta]` section (mutmut-compatible keys)
3. **`pyproject.toml`** — `[tool.muta]` section
4. **CLI flags** (highest)

```toml
# muta.toml
paths_to_mutate = ["src/"]
tests_dir = "tests/"
python = ".venv/bin/python"
timeout = 30
jobs = 8
```

```ini
# setup.cfg (drop-in for mutmut users)
[mutmut]
paths_to_mutate = src/
tests_dir = tests/
python = .venv/bin/python
```

```toml
# pyproject.toml
[tool.muta]
paths_to_mutate = ["src/"]
tests_dir = "tests/"
```

Keys: `paths_to_mutate`, `tests_dir`, `runner`, `python`, `timeout`, `jobs`/`concurrency`, `operators`, `exclude`, `no_exclude_tests`. mutmut's `runner` key is accepted but ignored (muta drives pytest itself).

## Common flags

```bash
muta run --tests tests/ --python .venv/bin/python   # point at your venv
muta run --operators arithmetic,comparison          # subset of operators
muta run --exclude vendor,build                     # skip paths
muta run --no-cache                                 # force full re-run
muta run --no-exclude-tests                         # also mutate test files
muta run --jobs 4 --timeout 10                      # parallelism + per-mutant timeout
muta report --json-only                             # raw JSON instead of table
```

Test files are excluded from mutation by default (they are the oracle, and pytest's assertion-rewriting hook bypasses the mutation loader). Use `--no-exclude-tests` to include them deliberately.

`--timeout` (also `timeout` in the config file) is a hard per-mutant limit, 30s by default. A mutant that exceeds it is verdicted `timeout`, its worker is killed and replaced, and the mutants queued behind it carry on. The same goes for a worker that dies (crash, `os._exit`, OOM kill): only the mutant it was running is marked `error`, with the exit status in its detail. The pytest plugin is embedded in the binary; `--hook-dir` is only for developing the plugin.

## Watching a run (humans and agents)

A long run is never a black box. Every `muta run` records what it is doing under `.muta/run/`, so anything, including an agent that did not start the run, can ask at any moment.

```bash
muta status                 # phase, done/total, counts, rate/eta, per-worker state, warnings
muta status --json-only     # same, machine-readable
muta events --tail 20       # last ledger lines (NDJSON)
muta events --verdict survived        # every survivor with detail
muta events --verdict error           # why mutants could not run
tail -f .muta/run/events.ndjson       # follow live
```

| File | Contents |
|------|----------|
| `.muta/run/status.json` | Snapshot rewritten atomically twice a second: `state` (`running`/`finished`/`failed`), `phase`, `done`/`total`, `counts`, `rate_per_sec`, `eta_secs`, `plan` (direct-exec vs pytest), `workers[]` (pid, `current` mutant and for how long, `idle_secs`, last stderr line), `recent`, `slowest`, `warnings` |
| `.muta/run/events.ndjson` | Append-only ledger: one line per mutant (`verdict`, `detail`, `ms`, `worker`, `direct`, `cached`) plus `phase`, `plan`, `worker_start`, `worker_end`, `run_start`, `run_end` |
| `.muta/run/workers/worker-N.log` | Each worker's stderr, written as it happens |

`muta status` does not trust the file blindly: a run recorded as `running` whose process is gone is reported as `crashed`, and a worker that has produced no verdict for longer than `--timeout` (minimum 10s) raises a warning naming the mutant it is stuck on.

`--progress` controls stderr during `run`: `auto` (default; a redrawn line on a terminal, one plain `[muta] run 120/340 …` line every 5s when piped), `json` (one status object per line, starting with `{`), or `off`. The `.muta/run/` files are written regardless.

## How it works

1. **Parse** — tree-sitter parses each Python file once.
2. **Mutate** — walk the AST, emit byte-range replacements per operator.
3. **Plan** — classify mutants into direct-exec (canary-verified) vs pytest paths.
4. **Run** — persistent pytest workers apply mutations via a `muta_plugin.py` hook that intercepts the target module's import; direct-exec mutants splice the edit into the code object and re-execute.
5. **Verdict** — exit 0 = survived, 1 = killed, 2 = error, 3 = timeout.
6. **Cache** — verdicts keyed by (file hash, test fingerprint, edit); reruns only execute changed mutants.

Soundness is non-negotiable: every direct-exec mutation is guarded by a trace canary that proves the mutated code actually ran, and a full regression suite covers verdict correctness, cache stability, bytecode-write isolation, and operator semantics.

## Mutation operators

| Operator | Description |
|----------|-------------|
| Arithmetic | `+` → `-`, `*` → `/`, etc. |
| Comparison | `<` → `>=`, `==` → `!=`, etc. |
| Boolean | `and` → `or`, `True` → `False`, etc. |
| NumberLiteral | `5` → `1`, `-5` → `5`, etc. |
| CallReturn | `foo()` → `None` |
| Decorator | Delete `@decorator` |
| ConditionNegation | `if x:` → `if not x:` |
| ReturnValue | `return x` → `return None` |
| OffByOne | `5` → `4`, etc. |
| Augmented | `+=` → `-=`, etc. |

## License

MIT