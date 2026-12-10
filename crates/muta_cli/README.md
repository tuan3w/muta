# muta_cli

CLI for muta: the fastest Python mutation tester. AST-driven Python mutation testing
built in Rust — parse once, mutate in memory, run tests in parallel workers, cache
verdicts incrementally.

## Install

```bash
cargo install muta_cli
```

Or download a prebuilt binary from the
[releases page](https://github.com/tuan3w/muta/releases).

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
  ----------------------------------------------
  score 82.35% (34 mutants)
```

A **survivor** means your tests passed even with a bug injected — that's a test gap.
`muta show` reveals exactly what changed:

```bash
muta show pkg_math.py:29
```

## Commands

| Command | What it does |
|---------|--------------|
| `muta run` | Generate mutants, run tests against each, write report |
| `muta mutants` | List generated mutants without running tests |
| `muta report` | Print the last saved report (table) |
| `muta show <file:line[:col]>` | Show the mutated source diff for one mutant |

## Configuration

muta reads config from `muta.toml`, `setup.cfg` (`[mutmut]`/`[muta]`), or
`pyproject.toml` (`[tool.muta]`), with CLI flags taking highest precedence.

```toml
# muta.toml
paths_to_mutate = ["src/"]
tests_dir = "tests/"
python = ".venv/bin/python"
timeout = 30
jobs = 8
```

## How it works

1. **Parse** — tree-sitter parses each Python file once.
2. **Mutate** — walk the AST, emit byte-range replacements per operator.
3. **Plan** — classify mutants into direct-exec (canary-verified) vs pytest paths.
4. **Run** — persistent pytest workers apply mutations; direct-exec mutants splice
   the edit into the code object and re-execute.
5. **Verdict** — exit 0 = survived, 1 = killed, 2 = error, 3 = timeout.
6. **Cache** — verdicts keyed by (file hash, test fingerprint, edit); reruns only
   execute changed mutants.

See the [repository](https://github.com/tuan3w/muta) for full documentation,
observability (`muta status`, `muta events`), and benchmarks.

## License

MIT