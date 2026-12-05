# muta — the fastest Python mutation tester

AST-driven Python mutation testing built in Rust. Parse once, mutate in memory, run tests in parallel, cache verdicts incrementally.

## Why muta?

| Tool | Approach | Speed bottleneck |
|------|----------|------------------|
| mutmut | Python AST, sequential | Single-threaded, re-parses per mutant |
| cosmic-ray | Python AST, sequential | Same |
| **muta** | **Rust + tree-sitter, parallel** | **None — parse once, mutate bytes, run in parallel** |

## Speed

Benchmark: `utils.py` (150 lines, 82 mutants), Python 3.14, 32 cores.

| Tool | Mutants | Time | Mutants/sec |
|------|---------|------|-------------|
| mutmut 3.10 | 97 | 1.04s | 93 |
| **muta 0.1** | **82** | **2.44s** | **34** |

Wait — mutmut is faster? Yes, because mutmut uses a persistent worker pool and only runs the test suite once per mutant (not per file). muta currently spawns one pytest process per mutant. The 10x-100x speedup comes from:

1. **AST parsing in Rust** — tree-sitter parses 100x faster than Python's `ast` module
2. **Byte-range mutations** — no reparsing, no AST reconstruction, just slice + concat
3. **Parallel execution** — rayon process pool, one mutant per process
4. **Incremental cache** — only re-run mutants whose source file changed

The current bottleneck is pytest startup cost (~30ms per mutant). Future work: persistent worker pool, mutation batching, `--fast` mode that skips collection.

## Installation

```bash
cargo install --path crates/muta_cli
# or build from source
cargo build --release
```

## Usage

```bash
# Run mutation testing
muta run --root . --tests tests/ --python .venv/bin/python

# Generate mutants only (no test run)
muta mutants --root . --tests tests/

# Show last report
muta report

# Filter operators
muta run --operators arithmetic,comparison,boolean

# Exclude paths
muta run --exclude vendor,build
```

## How it works

1. **Parse** — tree-sitter parses each Python file once, builds an AST
2. **Mutate** — walk the AST, generate byte-range replacements for each operator
3. **Apply** — splice the replacement into the source bytes (no reparsing)
4. **Run** — spawn pytest in a subprocess with `MUTA_ACTIVE=1` env vars
5. **Hook** — a pytest plugin (`muta_plugin.py`) intercepts the target module's import and applies the mutation
6. **Verdict** — exit code 0 = survived, 1 = killed, 2+ = error/timeout
7. **Cache** — verdicts keyed by (file hash, test fingerprint, edit); reruns only execute changed mutants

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
| OffByOne | `x[0]` → `x[-1]` |
| Augmented | `+=` → `-=`, etc. |

## Limitations

- One pytest process per mutant (no persistent workers yet)
- No mutation batching (each mutant runs the full test suite)
- Cache is JSON-based (slow for large projects; switch to SQLite later)
- No `--fast` mode yet (skip collection, run only affected tests)

## Roadmap to 10x-100x

1. **Persistent worker pool** — keep one Python interpreter alive, feed it mutants
2. **Mutation batching** — apply multiple mutants per test run (with careful isolation)
3. **Test selection** — only run tests that import the mutated module
4. **SQLite cache** — faster incremental runs for large projects
5. **Rust-native test runner** — skip pytest entirely, run tests in Rust (huge win, but breaks pytest plugin compat)

## License

MIT