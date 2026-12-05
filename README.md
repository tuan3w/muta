# muta — the fastest Python mutation tester

AST-driven Python mutation testing built in Rust. Parse once, mutate in memory, run tests in parallel workers, cache verdicts incrementally.

## Why muta?

Mutation testing answers a question no coverage tool can: **if you changed the code, would your tests notice?** muta injects small bugs (mutants) into your source and re-runs your test suite against each. Surviving mutants are holes in your test suite.

| Tool | Approach | Speed |
|------|----------|-------|
| mutmut | Python AST, sequential | ~31 mut/s (baseline) |
| cosmic-ray | Python AST, sequential | similar |
| **muta** | **Rust + tree-sitter, parallel workers, direct-exec** | **~305 mut/s (11x)** |

Measured on a 34-mutant workload (Python 3.14, 20 cores): muta runs the full suite at **11.24x** the throughput of stock mutmut, via:

1. **AST parsing in Rust** — tree-sitter parses once per file; operators are byte-range replacements computed up front.
2. **Direct-exec fast path** — planned mutants are applied by splicing bytes into the module's code object and re-executing, skipping pytest collection entirely (canary-guarded for soundness).
3. **Persistent workers** — one pytest process per chunk serves many mutants; interpreter + pytest startup is paid once per chunk, not per mutant.
4. **Incremental cache** — verdicts keyed by (file content hash, test-set fingerprint, edit); reruns only execute what changed.

## Installation

Download a prebuilt binary for your platform from the
[releases page](https://github.com/tuan3w/muta/releases), or build from source:

```bash
cargo install --path crates/muta_cli
# or
cargo build --release
```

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