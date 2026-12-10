//! tree-sitter parsing + a mutant catalogue per source file.
//!
//! Operators are byte-range replacements computed once per file; applying a
//! mutant never touches the parser again. That is where the speedup over
//! source-text tools (mutmut patches text, cosmic-ray re-walks ASTs) comes
//! from, together with process-level parallelism and the run cache.

use std::sync::Arc;

use anyhow::{Context, Result};
use tree_sitter::{Node, Parser, Tree};

use crate::source::SourceFile;

/// A mutation operator family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Operator {
    /// Arithmetic operator swaps: + - * / // % @ << >> & | ^.
    Arithmetic,
    /// Bitwise inversion of comparisons: < <= > >= == !=.
    Comparison,
    /// Boolean operator / literal swaps: `and`->`or`, True<->False, not.
    Boolean,
    /// Numeric literal replacements: 0, 1, and sign flips on ints/floats.
    NumberLiteral,
    /// Replace a call expression body with a no-op constant (`None`).
    CallReturn,
    /// Delete a decorator (changes class/function behavior).
    Decorator,
    /// Negate a condition: `if x:` -> `if not x:` (and `while`).
    ConditionNegation,
    /// Return None from a function (swallow return value).
    ReturnValue,
    /// Replace subscript/slice index constant with an off-by-one.
    OffByOne,
    /// Augmented assignment operator swaps (+=, -=, ...).
    Augmented,
}

impl Operator {
    pub const ALL: [Operator; 10] = [
        Operator::Arithmetic,
        Operator::Comparison,
        Operator::Boolean,
        Operator::NumberLiteral,
        Operator::CallReturn,
        Operator::Decorator,
        Operator::ConditionNegation,
        Operator::ReturnValue,
        Operator::OffByOne,
        Operator::Augmented,
    ];
}

/// A mutation candidate before line/col annotation: (start, end, replacement, operator).
type RawMutant = (usize, usize, Vec<u8>, Operator);

/// One mutation candidate: a byte-range replacement in `path`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mutant {
    pub id: u64,
    pub path: Arc<str>,
    pub start: usize,
    pub end: usize,
    pub replacement: Vec<u8>,
    pub operator: Operator,
    /// 1-based line of the edit start, for reports.
    pub line: u32,
    pub col: u32,
    /// True when the mutated byte range lies inside a `while`/`for` loop body
    /// (or a loop condition). Mutations here can change loop termination and
    /// hang; the scheduler runs them last within a worker batch so a hang does
    /// not strand cheaper mutants behind it (measured ~0.44s tail on the
    /// benchmark fixture). Purely a scheduling hint: verdicts are keyed by id,
    /// so order is correctness-neutral.
    pub in_loop: bool,
}

pub struct ParseOutput {
    pub tree: Tree,
    pub mutants: Vec<Mutant>,
}

fn parse_source(bytes: &[u8]) -> Result<Tree> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_python::LANGUAGE.into())
        .context("failed to load python grammar")?;
    parser
        .parse(bytes, None)
        .context("python parse failed (syntax error?)")
}

/// Compute all mutants for one file. `line_starts` enables O(log n) offset ->
/// line/col mapping for reports.
pub fn collect_mutants(sf: &SourceFile, operators: &[Operator]) -> Result<Vec<Mutant>> {
    let tree = parse_source(&sf.bytes)?;
    let mut out = Vec::new();
    let mut id = 0u64;
    let root = tree.root_node();
    visit(root, sf, operators, &mut out, &mut id, 0);
    let line_starts = line_table(&sf.bytes);
    for m in &mut out {
        let (l, c) = offset_to_line_col(&line_starts, m.start);
        m.line = l as u32;
        m.col = c as u32;
    }
    Ok(out)
}

fn line_table(bytes: &[u8]) -> Vec<usize> {
    let mut starts = vec![0usize];
    for (i, b) in bytes.iter().enumerate() {
        if *b == b'\n' {
            starts.push(i + 1);
        }
    }
    starts
}

fn offset_to_line_col(starts: &[usize], off: usize) -> (usize, usize) {
    // binary search: find last start <= off
    let idx = match starts.binary_search(&off) {
        Ok(i) => i,
        Err(0) => 0,
        Err(i) => i - 1,
    };
    let line_start = starts[idx];
    (idx + 1, off - line_start + 1)
}

fn enabled(ops: &[Operator], op: Operator) -> bool {
    ops.contains(&op)
}

fn text<'a>(src: &'a [u8], n: Node<'a>) -> &'a [u8] {
    &src[n.start_byte()..n.end_byte()]
}

fn visit<'tree>(
    node: Node<'tree>,
    sf: &SourceFile,
    ops: &[Operator],
    out: &mut Vec<Mutant>,
    id: &mut u64,
    depth: usize,
) {
    let src = &sf.bytes[..];
    let in_loop = depth > 0;
    // Entering a loop increments depth for its subtree; the loop's own
    // condition/operator mutants are still considered "in loop".
    let child_depth = match node.kind() {
        "while_statement" | "for_statement" => depth + 1,
        _ => depth,
    };
    match node.kind() {
        "binary_operator" => {
            if (enabled(ops, Operator::Arithmetic) || enabled(ops, Operator::Boolean))
                && let Some(muts) = arithmetic_variants(src, node, ops)
            {
                push_all(out, id, &sf.path, muts, in_loop);
            }
        }
        "comparison_operator" => {
            if enabled(ops, Operator::Comparison)
                && let Some(muts) = comparison_variants(src, node, ops)
            {
                push_all(out, id, &sf.path, muts, in_loop);
            }
        }
        "boolean_operator" => {
            if enabled(ops, Operator::Boolean)
                && let Some(m) = boolean_variant(src, node)
            {
                push(out, id, &sf.path, m, in_loop);
            }
        }
        "integer" | "float" => {
            if enabled(ops, Operator::NumberLiteral)
                && let Some(m) = number_literal_variant(src, node)
            {
                push(out, id, &sf.path, m, in_loop);
            }
        }
        "true" => {
            if enabled(ops, Operator::Boolean) {
                push_raw(
                    out,
                    id,
                    &sf.path,
                    node,
                    Operator::Boolean,
                    b"False".to_vec(),
                    in_loop,
                );
            }
        }
        "false" => {
            if enabled(ops, Operator::Boolean) {
                push_raw(
                    out,
                    id,
                    &sf.path,
                    node,
                    Operator::Boolean,
                    b"True".to_vec(),
                    in_loop,
                );
            }
        }
        "none" => {
            // none -> a truthy value; catches tests that rely on None-ness
            if enabled(ops, Operator::Boolean) {
                push_raw(
                    out,
                    id,
                    &sf.path,
                    node,
                    Operator::Boolean,
                    b"1".to_vec(),
                    in_loop,
                );
            }
        }
        "call" => {
            if enabled(ops, Operator::CallReturn)
                && let Some(m) = call_return_variant(src, node)
            {
                push(out, id, &sf.path, m, in_loop);
            }
        }
        "decorator" => {
            if enabled(ops, Operator::Decorator) {
                push_raw(
                    out,
                    id,
                    &sf.path,
                    node,
                    Operator::Decorator,
                    Vec::new(),
                    in_loop,
                );
            }
        }
        "conditional_expression" => {}
        "if_statement" | "while_statement" => {
            if enabled(ops, Operator::ConditionNegation)
                && let Some(m) = condition_negation(src, node, ops)
            {
                push(out, id, &sf.path, m, in_loop);
            }
        }
        "return_statement" => {
            if enabled(ops, Operator::ReturnValue)
                && let Some(child) = node
                    .named_child(1)
                    .or_else(|| node.child_by_field_name("value"))
            {
                let (s, e) = (child.start_byte(), child.end_byte());
                out.push(Mutant {
                    id: next_id(id),
                    path: sf.path.clone(),
                    start: s,
                    end: e,
                    replacement: b"None".to_vec(),
                    operator: Operator::ReturnValue,
                    line: 0,
                    col: 0,
                    in_loop,
                });
            }
        }
        "subscript" => {
            if enabled(ops, Operator::OffByOne)
                && let Some(idx) = node
                    .named_child(1)
                    .or_else(|| node.child_by_field_name("subscript"))
                && let Some(m) = off_by_one(src, idx)
            {
                push(out, id, &sf.path, m, in_loop);
            }
        }
        "assignment" => {
            if enabled(ops, Operator::Augmented) {
                // augmented_assignment is its own node kind in tree-sitter-python
            }
        }
        "augmented_assignment" => {
            if enabled(ops, Operator::Augmented)
                && let Some(muts) = augmented_variant(src, node, ops)
            {
                push_all(out, id, &sf.path, muts, in_loop);
            }
        }
        "not_operator" if enabled(ops, Operator::Boolean) => {
            // `not x` -> just `x` is risky; instead insert `not` is done via
            // condition negation. Skip.
        }
        _ => {}
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        visit(child, sf, ops, out, id, child_depth);
    }
}

fn next_id(id: &mut u64) -> u64 {
    let v = *id;
    *id += 1;
    v
}

fn push_raw(
    out: &mut Vec<Mutant>,
    id: &mut u64,
    path: &Arc<str>,
    node: Node<'_>,
    op: Operator,
    replacement: Vec<u8>,
    in_loop: bool,
) {
    out.push(Mutant {
        id: next_id(id),
        path: path.clone(),
        start: node.start_byte(),
        end: node.end_byte(),
        replacement,
        operator: op,
        line: 0,
        col: 0,
        in_loop,
    });
}

fn push(out: &mut Vec<Mutant>, id: &mut u64, path: &Arc<str>, m: RawMutant, in_loop: bool) {
    out.push(Mutant {
        id: next_id(id),
        path: path.clone(),
        start: m.0,
        end: m.1,
        replacement: m.2,
        operator: m.3,
        line: 0,
        col: 0,
        in_loop,
    });
}

fn push_all(
    out: &mut Vec<Mutant>,
    id: &mut u64,
    path: &Arc<str>,
    muts: Vec<RawMutant>,
    in_loop: bool,
) {
    for m in muts {
        push(out, id, path, m, in_loop);
    }
}

fn arithmetic_variants(
    src: &[u8],
    node: tree_sitter::Node<'_>,
    ops: &[Operator],
) -> Option<Vec<RawMutant>> {
    let op_node = node.child_by_field_name("operator")?;
    let op_text = text(src, op_node);
    let s = op_node.start_byte();
    let e = op_node.end_byte();
    let candidates: &[&[u8]] = match op_text {
        b"+" => &[b"-".as_slice()],
        b"-" => &[b"+".as_slice()],
        b"*" => &[b"/".as_slice(), b"%".as_slice()],
        b"/" => &[b"//".as_slice(), b"*".as_slice()],
        b"//" => &[b"/".as_slice()],
        b"%" => &[b"*".as_slice()],
        b"**" => &[b"*".as_slice()],
        b"<<" => &[b">>".as_slice()],
        b">>" => &[b"<<".as_slice()],
        b"@" => &[b"|".as_slice()],
        b"&" => &[b"|".as_slice()],
        b"|" => &[b"&".as_slice()],
        b"^" => &[b"|".as_slice()],
        _ => return None,
    };
    let _ = ops;
    Some(
        candidates
            .iter()
            .map(|c| (s, e, c.to_vec(), Operator::Arithmetic))
            .collect(),
    )
}

fn comparison_variants(
    src: &[u8],
    node: tree_sitter::Node<'_>,
    _ops: &[Operator],
) -> Option<Vec<RawMutant>> {
    // comparison_operator has no "operator" field; the operator is an anon
    // child between the two operands.
    let op_node = node.children(&mut node.walk()).find(|c| !c.is_named())?;
    let op_text = text(src, op_node);
    let s = op_node.start_byte();
    let e = op_node.end_byte();
    let candidates: &[&[u8]] = match op_text {
        b"<" => &[b">=".as_slice()],
        b"<=" => &[b">".as_slice()],
        b">" => &[b"<=".as_slice()],
        b">=" => &[b"<".as_slice()],
        b"==" => &[b"!=".as_slice()],
        b"!=" => &[b"==".as_slice()],
        _ => return None,
    };
    Some(
        candidates
            .iter()
            .map(|c| (s, e, c.to_vec(), Operator::Comparison))
            .collect(),
    )
}

fn boolean_variant(src: &[u8], node: tree_sitter::Node<'_>) -> Option<RawMutant> {
    let op_node = node.child_by_field_name("operator")?;
    let op_text = text(src, op_node);
    let rep: &[u8] = match op_text {
        b"and" => b"or",
        b"or" => b"and",
        _ => return None,
    };
    Some((
        op_node.start_byte(),
        op_node.end_byte(),
        rep.to_vec(),
        Operator::Boolean,
    ))
}

fn number_literal_variant(src: &[u8], node: tree_sitter::Node<'_>) -> Option<RawMutant> {
    let t = text(src, node);
    let s = node.start_byte();
    let e = node.end_byte();
    if t.starts_with(b"-") {
        // -5 -> 5 : drop the sign
        return Some((s, e, t[1..].to_vec(), Operator::NumberLiteral));
    }
    // integer literals: replace with 0 and 1 -> pick 0 (cheaper, more kills)
    if node.kind() == "integer" {
        if t == b"0" {
            return None;
        }
        return Some((s, e, b"1".to_vec(), Operator::NumberLiteral));
    }
    // float: try integer truncation
    if node.kind() == "float" && t.starts_with(b"0.") {
        return Some((s, e, b"0".to_vec(), Operator::NumberLiteral));
    }
    None
}

fn call_return_variant(src: &[u8], node: tree_sitter::Node<'_>) -> Option<RawMutant> {
    // Replace the whole call with `None`; skip dunder/magic calls and
    // obviously-side-effecting ones is hard statically, keep it simple:
    // skip calls whose function name is a builtin that is commonly relied on
    // for its return in tests is not knowable; mutate and let tests decide.
    let fname = node
        .named_child(0)
        .or_else(|| node.child_by_field_name("function"))?;
    let ftext = text(src, fname);
    if ftext.starts_with(b"__") {
        return None;
    }
    Some((
        node.start_byte(),
        node.end_byte(),
        b"None".to_vec(),
        Operator::CallReturn,
    ))
}

fn condition_negation(
    src: &[u8],
    node: tree_sitter::Node<'_>,
    _ops: &[Operator],
) -> Option<RawMutant> {
    // tree-sitter if_statement/while_statement expose the condition via the
    // "condition" field; named_child(1) is the body (consequence), which would
    // produce `not (return x)` -> syntax error. Field first, positional fallback.
    let cond = node
        .child_by_field_name("condition")
        .or_else(|| node.named_child(1))?;
    let t = text(src, cond);
    if t.starts_with(b"not ") {
        // `not x` -> `x`: delete the "not " prefix (4 bytes), keep the operand.
        let s = cond.start_byte();
        let e = cond.start_byte() + 4;
        return Some((s, e, Vec::new(), Operator::ConditionNegation));
    }
    let mut rep = b"not (".to_vec();
    rep.extend_from_slice(t);
    rep.push(b')');
    Some((
        cond.start_byte(),
        cond.end_byte(),
        rep,
        Operator::ConditionNegation,
    ))
}

fn off_by_one(src: &[u8], node: tree_sitter::Node<'_>) -> Option<RawMutant> {
    if node.kind() != "integer" {
        return None;
    }
    let t = text(src, node);
    let parsed = std::str::from_utf8(t)
        .ok()
        .and_then(|s| s.parse::<i64>().ok());
    let v = parsed?;
    if v == 0 {
        return None;
    }
    let rep = (v - 1).to_string().into_bytes();
    Some((node.start_byte(), node.end_byte(), rep, Operator::OffByOne))
}

fn augmented_variant(
    src: &[u8],
    node: tree_sitter::Node<'_>,
    _ops: &[Operator],
) -> Option<Vec<RawMutant>> {
    let op_node = node.child_by_field_name("operator")?;
    let op_text = text(src, op_node);
    let s = op_node.start_byte();
    let e = op_node.end_byte();
    let candidates: &[&[u8]] = match op_text {
        b"+=" => &[b"-=".as_slice()],
        b"-=" => &[b"+=".as_slice()],
        b"*=" => &[b"/=".as_slice()],
        b"/=" => &[b"*=".as_slice()],
        b"%=" => &[b"*=".as_slice()],
        _ => return None,
    };
    Some(
        candidates
            .iter()
            .map(|c| (s, e, c.to_vec(), Operator::Augmented))
            .collect(),
    )
}

/// Parse a file and collect mutants in one step (used by CLI).
pub fn analyze(sf: &SourceFile, operators: &[Operator]) -> Result<Vec<Mutant>> {
    collect_mutants(sf, operators)
}

/// Check whether a byte range parses to valid python when spliced in. Cheap
/// syntactic sanity filter so obviously-broken mutants are not run.
pub fn syntactically_valid(bytes: &[u8]) -> bool {
    match parse_source(bytes) {
        Ok(tree) => {
            let root = tree.root_node();
            !root.has_error()
        }
        Err(_) => false,
    }
}
