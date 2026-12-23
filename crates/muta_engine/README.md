# muta_engine

Fast Python mutation testing engine: AST operators, parallel runner, incremental cache.

This is the library crate behind [`muta_cli`](https://crates.io/crates/muta_cli). It provides:

- **AST-driven mutation** — tree-sitter parses each Python file once; operators are byte-range replacements computed up front.
- **Direct-exec fast path** — planned mutants are applied by splicing bytes into the module's code object and re-executing, skipping pytest collection entirely (canary-guarded for soundness).
- **Persistent workers** — a few long-lived pytest processes serve all mutants from one shared queue; interpreter + pytest startup is paid once per worker, not per mutant.
- **Incremental cache** — verdicts keyed by (file content hash, test-set fingerprint, edit); reruns only execute what changed.

## Usage

```rust
use muta_engine::{Runner, RunConfig, Operator};

let cfg = RunConfig {
    test_args: vec!["tests/".into(), "-q".into()],
    python: "python3".into(),
    timeout_secs: 30,
    jobs: 4,
    ..Default::default()
};
let runner = Runner::new(".", cfg);
// runner.run(&mutants, &sources) -> Vec<MutantOutcome>
```

See the [muta_cli](https://crates.io/crates/muta_cli) crate for the full CLI, or the
[repository](https://github.com/tuan3w/muta) for documentation and benchmarks.

## License

MIT