//! Static direct-exec planner.
//!
//! Decides, per mutant, whether its verdict can be obtained WITHOUT pytest:
//! a test function that (1) has no pytest-only dependencies, (2) statically
//! calls into the mutated module, and (3) can be proven (via a trace canary
//! scoped to the test frame) to have executed the mutated line.
//!
//! Everything uncertain is left for the pytest worker path: the planner is
//! allowed to be wrong only in the conservative direction (planned => safe,
//! unplanned => fallback).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::Result;
use tree_sitter::{Node, Parser};

use crate::source::SourceFile;

/// Splice a mutant's replacement into the module source and check whether
/// the result still parses. Used at PLAN time: a mutant whose mutated source
/// is a SyntaxError can never be imported, so its verdict is a deterministic
/// ERROR without running anything (the pytest path agrees: collection fails).
///
/// tree-sitter's error recovery is not identical to CPython's, so this is a
/// conservative hint, never a verdict source on its own: a `false` here means
/// "definitely broken" only when CPython also rejects the source (verified by
/// the worker, which compiles the spliced source before reporting).
fn mutant_source_parses(sf: &SourceFile, m: &crate::mutate::Mutant) -> bool {
    let mut bytes = Vec::with_capacity(sf.bytes.len() + m.replacement.len());
    bytes.extend_from_slice(&sf.bytes[..m.start.min(sf.bytes.len())]);
    bytes.extend_from_slice(&m.replacement);
    if m.end <= sf.bytes.len() {
        bytes.extend_from_slice(&sf.bytes[m.end..]);
    }
    match parse(&bytes) {
        Some(tree) => !tree.root_node().has_error(),
        None => false,
    }
}

/// Mutant ids whose spliced source does not parse (tree-sitter view). The
/// runner uses this to skip the pytest fallback for mutants that can never
/// be imported: their verdict is ERROR without executing anything.
pub fn syntax_error_mutants(
    mutants: &[crate::mutate::Mutant],
    sources: &HashMap<Arc<str>, SourceFile>,
) -> HashSet<u64> {
    use rayon::prelude::*;
    // Each splice is parsed independently (parse() builds its own Parser),
    // so check mutants in parallel instead of one tree-sitter parse at a
    // time on the critical path before any worker starts.
    mutants
        .par_iter()
        .filter_map(|m| {
            let sf = sources.get(m.path.as_ref())?;
            (!mutant_source_parses(sf, m)).then_some(m.id)
        })
        .collect()
}

/// One planned direct-exec candidate: a mutated module plus the test modules
/// (and their pytest-free test functions) that import and call it.
#[derive(Debug, Clone)]
pub struct DirectPlan {
    /// Project-relative path of the mutated module (== mutant path).
    pub module_rel: String,
    /// Dotted import name of the module.
    pub module_name: String,
    /// Test module relative paths, sorted (execution order).
    pub test_modules: Vec<String>,
    /// Per test module: the pytest-free test function names, in source order.
    /// Used for the unmutated baseline measurement (all of them).
    pub test_functions: Vec<Vec<String>>,
    /// Per test module: the subset of `test_functions` that can statically
    /// reach the mutated function (filled in by `plan_for_mutants` per
    /// mutant; defaults to the full set). The worker runs only this subset
    /// for the mutated run; a mutant whose line never fires still falls
    /// back to pytest, so narrowing can only cost time, never a verdict.
    pub run_test_functions: Vec<Vec<String>>,
}

/// Which mutant kinds can be direct-executed. Only edits that live INSIDE a
/// function body: a module-level edit (decorators, module-level statements)
/// executes at import time and cannot be tied to a test invocation by the
/// frame-scoped canary without false positives (a decorator def in the mutated
/// module fires the trace even when no test calls it).
pub fn operator_is_directable(op: crate::mutate::Operator) -> bool {
    use crate::mutate::Operator::*;
    matches!(
        op,
        Arithmetic
            | Comparison
            | Boolean
            | NumberLiteral
            | CallReturn
            | ConditionNegation
            | ReturnValue
            | OffByOne
            | Augmented
    )
    // Decorator is excluded: module-level.
}

#[derive(Clone)]
struct TestFn {
    name: String,
    /// local name -> defining function name (module-level defs only)
    local_defs: HashMap<String, String>,
    /// transitive local call targets (names), computed
    callees: Vec<String>,
    /// names called that are NOT locally defined (builtins, imported names)
    external: Vec<String>,
    /// dotted qualified calls like pkg.mod.fn or obj.method() bases
    qualified: Vec<String>,
}

pub struct TestFileInfo {
    /// module-level test functions in source order
    functions: Vec<TestFn>,
    /// imported bindings: local name -> dotted module path (e.g. "pytest")
    imports: HashMap<String, String>,
    from_imports: HashMap<String, (String, String)>, // local -> (module, attr)
    /// modules imported via `from M import *`: the test module can reference
    /// ANY public name of M, so every function of M is a potential callee.
    wildcard_imports: Vec<String>,
    /// `from . import ...` / `from .pkg import ...`: package test modules
    /// are not direct-plannable (their imports resolve differently at run
    /// time). Computed during the scan so step 4 need not re-parse.
    has_relative_import: bool,
    /// Every module-level function definition (test or helper), by name,
    /// for transitive call-closure analysis when narrowing test sets.
    all_functions: HashMap<String, TestFn>,
    /// A top-level statement (outside any def/class) containing a call:
    /// its result may depend on mutated code at import time, so the
    /// module's test set cannot be narrowed safely.
    has_top_level_calls: bool,
    /// Any class definition: methods are invisible to `all_functions`, so a
    /// test can reach the mutated function through an instance and the
    /// call closure would miss it.
    has_class: bool,
    /// A function uses a construct the static call closure cannot see:
    /// dynamic calls (getattr/eval/subscript-call/...), `global` /
    /// `nonlocal`, or a generator (`yield`). Such a test may reach the
    /// mutated function (or share state) in ways narrowing cannot prove.
    has_dynamic: bool,
    /// A top-level assignment that is not a plain immutable constant:
    /// shared mutable state at import time makes tests order-dependent.
    has_mutable_top_level: bool,
}

pub(crate) fn parse(bytes: &[u8]) -> Option<tree_sitter::Tree> {
    let mut p = Parser::new();
    p.set_language(&tree_sitter_python::LANGUAGE.into()).ok()?;
    p.parse(bytes, None)
}

pub(crate) fn text<'a>(src: &'a [u8], n: Node<'_>) -> Option<&'a str> {
    std::str::from_utf8(&src[n.start_byte()..n.end_byte()]).ok()
}

/// dotted name of an identifier chain: `a.b.c` -> "a.b.c". Returns None for
/// anything else (calls, lists, ...).
fn dotted(n: Node<'_>, src: &[u8]) -> Option<String> {
    match n.kind() {
        "identifier" | "dotted_name" => text(src, n).map(|s| s.to_string()),
        "attribute" => {
            let obj = n.named_child(0)?;
            let attr = n.named_child(1)?;
            let mut s = dotted(obj, src)?;
            s.push('.');
            s.push_str(text(src, attr)?);
            Some(s)
        }
        _ => None,
    }
}

/// dotted name of an import name node, which may be `identifier`,
/// `attribute`, or `aliased_name` (dotted_name as: alias).
fn dotted_import(n: Node<'_>, src: &[u8]) -> Option<String> {
    match n.kind() {
        "aliased_name" => {
            let inner = n.named_child(0)?;
            dotted_import(inner, src)
        }
        "identifier" | "attribute" | "dotted_name" => dotted(n, src),
        _ => None,
    }
}

/// Scan a function body: local defs (nested), called names, qualified refs.
fn scan_function(src: &[u8], fbody: Node<'_>, tf: &mut TestFn) {
    let mut stack = vec![fbody];
    let mut seen_defs: HashSet<String> = HashSet::new();
    while let Some(n) = stack.pop() {
        match n.kind() {
            "function_definition" => {
                if let Some(nn) = n.child_by_field_name("name")
                    && let Some(name) = text(src, nn)
                    && seen_defs.insert(name.to_string())
                {
                    tf.local_defs.insert(name.to_string(), name.to_string());
                }
                // still walk into the body for calls
            }
            "call" => {
                if let Some(fname) = n.named_child(0)
                    && let Some(d) = dotted(fname, src)
                {
                    match d.rfind('.') {
                        // qualified call (pkg.mod.fn / obj.method): keep the
                        // full dotted name; narrowing uses its last segment.
                        Some(i) => {
                            tf.qualified.push(d.to_string());
                            // the final segment may still be a local name
                            // (e.g. `math.floor` vs helper `floor`)
                            let last = &d[i + 1..];
                            if tf.local_defs.contains_key(last) {
                                tf.callees.push(last.to_string());
                            }
                        }
                        // bare name: local def (module-level helper) or
                        // external (builtin / imported name). Imported
                        // names are recorded as qualified-ish targets so
                        // reachability can tie them to the module.
                        None => {
                            if tf.local_defs.contains_key(&d) {
                                tf.callees.push(d);
                            } else {
                                tf.external.push(d);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        let mut c = n.walk();
        for ch in n.children(&mut c) {
            stack.push(ch);
        }
    }
}

/// Bare call names whose effect the static call closure cannot see.
const DYNAMIC_CALLS: &[&str] = &[
    "getattr",
    "setattr",
    "delattr",
    "eval",
    "exec",
    "globals",
    "locals",
    "vars",
    "compile",
    "__import__",
    "breakpoint",
    "hasattr",
];

/// True if the subtree contains a construct that can reach code, or mutate
/// state, in a way a name-based call graph cannot see: `global` /
/// `nonlocal`, `yield`, or a call whose target is not a plain identifier /
/// attribute chain (subscript, call result, ...) or a dynamic builtin.
fn subtree_has_dynamic(src: &[u8], node: Node<'_>) -> bool {
    let mut stack = vec![node];
    while let Some(n) = stack.pop() {
        match n.kind() {
            "global_statement" | "nonlocal_statement" | "yield_expression" => return true,
            "call" => {
                if let Some(f) = n.named_child(0) {
                    match f.kind() {
                        "identifier" | "attribute" | "dotted_name" => {
                            if f.kind() == "identifier"
                                && let Some(name) = text(src, f)
                                && DYNAMIC_CALLS.contains(&name)
                            {
                                return true;
                            }
                        }
                        _ => return true,
                    }
                }
            }
            _ => {}
        }
        let mut c = n.walk();
        for ch in n.children(&mut c) {
            stack.push(ch);
        }
    }
    false
}

/// True for a literal that cannot be mutated through a reference:
/// numbers, strings, booleans, `None`, unary +/- on a number, and tuples
/// of such values. Lists/dicts/sets/calls/names are shared state.
pub(crate) fn is_immutable_literal(_src: &[u8], node: Node<'_>) -> bool {
    match node.kind() {
        "integer" | "float" | "string" | "true" | "false" | "none" => true,
        "unary_expression" => {
            let mut c = node.walk();
            let mut operand = None;
            for ch in node.named_children(&mut c) {
                operand = Some(ch);
            }
            operand.is_some_and(|o| matches!(o.kind(), "integer" | "float"))
        }
        "tuple" | "tuple_pattern" => {
            let mut c = node.walk();
            node.named_children(&mut c)
                .all(|ch| is_immutable_literal(_src, ch))
        }
        "parenthesized_expression" => node
            .named_child(0)
            .is_some_and(|ch| is_immutable_literal(_src, ch)),
        _ => false,
    }
}

/// Root identifier of an attribute/subscript chain (`a.b[0].c` -> `a`).
fn root_identifier(node: Node<'_>, src: &[u8]) -> Option<String> {
    let mut n = node;
    loop {
        match n.kind() {
            "identifier" => return text(src, n).map(str::to_string),
            "attribute" | "subscript" => {
                n = n.named_child(0)?;
            }
            _ => return None,
        }
    }
}

/// Method names that mutate their receiver in place.
pub(crate) const MUTATING_METHODS: &[&str] = &[
    "append",
    "extend",
    "insert",
    "pop",
    "remove",
    "clear",
    "update",
    "add",
    "discard",
    "sort",
    "reverse",
    "setdefault",
    "popitem",
];

/// Collect names bound *inside* one function (excluding nested defs/classes,
/// which are checked separately): plain/for/with/walrus/except/import
/// targets and nested def names. Parameters are excluded on purpose:
/// mutating a parameter mutates the caller's object.
fn collect_local_names(src: &[u8], fn_node: Node<'_>) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut stack: Vec<Node<'_>> = fn_node.children(&mut fn_node.walk()).collect();
    while let Some(n) = stack.pop() {
        match n.kind() {
            "function_definition" | "class_definition" => {
                if let Some(nn) = n.child_by_field_name("name")
                    && let Some(name) = text(src, nn)
                {
                    out.insert(name.to_string());
                }
                continue; // nested body checked as its own function
            }
            "assignment" | "augmented_assignment" | "delete_statement" => {
                if let Some(left) = n.child_by_field_name("left") {
                    collect_pattern_names(src, left, &mut out);
                }
            }
            "for_statement" => {
                if let Some(var) = n.child_by_field_name("left") {
                    collect_pattern_names(src, var, &mut out);
                }
                // fall through: body still walked below
            }
            "with_statement" => {
                let mut c = n.walk();
                for ch in n.named_children(&mut c) {
                    if ch.kind() == "with_clause" {
                        let mut c2 = ch.walk();
                        for part in ch.named_children(&mut c2) {
                            if matches!(
                                part.kind(),
                                "identifier" | "tuple_pattern" | "list_pattern" | "starred_pattern"
                            ) {
                                collect_pattern_names(src, part, &mut out);
                            }
                        }
                    }
                }
            }
            "assignment_expression" => {
                if let Some(t) = n.child_by_field_name("left")
                    && let Some(name) = text(src, t)
                {
                    out.insert(name.to_string());
                }
            }
            "except_clause" => {
                let mut c = n.walk();
                for ch in n.named_children(&mut c) {
                    if ch.kind() == "identifier"
                        && let Some(name) = text(src, ch)
                    {
                        out.insert(name.to_string());
                    }
                }
            }
            "import_statement" | "import_from_statement" => {
                let mut c = n.walk();
                for imp in n.named_children(&mut c) {
                    if let Some(dn) = imp.named_child(0)
                        && let Some(full) = dotted_import(dn, src)
                    {
                        out.insert(full.rsplit('.').next().unwrap_or(&full).to_string());
                    }
                }
            }
            _ => {}
        }
        let mut c = n.walk();
        for ch in n.children(&mut c) {
            stack.push(ch);
        }
    }
    out
}

fn collect_pattern_names(src: &[u8], node: Node<'_>, out: &mut HashSet<String>) {
    match node.kind() {
        "identifier" => {
            if let Some(name) = text(src, node) {
                out.insert(name.to_string());
            }
        }
        "tuple_pattern" | "list_pattern" | "starred_pattern" | "parenthesized_expression" => {
            let mut c = node.walk();
            for ch in node.named_children(&mut c) {
                collect_pattern_names(src, ch, out);
            }
        }
        _ => {}
    }
}

/// One function of a mutated module: pure enough that dropping a test that
/// cannot reach it cannot change any other test's verdict? Rejects while
/// loops (termination depends on shared/mutated state in practice), dynamic
/// constructs, and any write/mutation through a parameter, a global, or an
/// unknown object. Writes to locally built containers are fine.
fn fn_is_narrowable(src: &[u8], fn_node: Node<'_>) -> bool {
    if subtree_has_dynamic(src, fn_node) {
        return false;
    }
    let locals = collect_local_names(src, fn_node);
    let mut stack: Vec<Node<'_>> = fn_node.children(&mut fn_node.walk()).collect();
    while let Some(n) = stack.pop() {
        match n.kind() {
            "function_definition" | "class_definition" => continue,
            "while_statement" => return false,
            "assignment" | "augmented_assignment" | "delete_statement" => {
                let Some(left) = n.child_by_field_name("left") else {
                    return false;
                };
                match left.kind() {
                    "identifier" => {
                        if !locals.contains(text(src, left).unwrap_or("")) {
                            return false; // writes a global / parameter binding
                        }
                    }
                    "tuple_pattern" | "list_pattern" | "starred_pattern" => {
                        let mut names = HashSet::new();
                        collect_pattern_names(src, left, &mut names);
                        if names.iter().any(|nm| !locals.contains(nm)) {
                            return false;
                        }
                    }
                    "subscript" | "attribute" => {
                        // mutates the object itself: only safe on a
                        // container built inside this function.
                        match root_identifier(left, src) {
                            Some(root) if locals.contains(&root) => {}
                            _ => return false,
                        }
                    }
                    _ => return false,
                }
            }
            "call" => {
                if let Some(f) = n.named_child(0)
                    && f.kind() == "attribute"
                    && let Some(attr) = f.named_child(1)
                    && let Some(aname) = text(src, attr)
                    && MUTATING_METHODS.contains(&aname)
                {
                    match f.named_child(0).and_then(|obj| root_identifier(obj, src)) {
                        Some(root) if locals.contains(&root) => {}
                        _ => return false,
                    }
                }
            }
            _ => {}
        }
        let mut c = n.walk();
        for ch in n.children(&mut c) {
            stack.push(ch);
        }
    }
    true
}

/// Pure-import whitelist for a mutated module: only deterministic,
/// stateless stdlib modules. Anything else (os/sys/time/random/...) means a
/// test's outcome can depend on state narrowing cannot model.
const PURE_IMPORTS: &[&str] = &["math", "fractions", "decimal"];

fn import_is_pure(src: &[u8], node: Node<'_>) -> bool {
    match node.kind() {
        "import_statement" => {
            let mut c = node.walk();
            node.named_children(&mut c).all(|imp| {
                imp.named_child(0)
                    .and_then(|dn| dotted_import(dn, src))
                    .is_some_and(|full| {
                        PURE_IMPORTS
                            .iter()
                            .any(|m| full == *m || full.starts_with(&format!("{m}.")))
                    })
            })
        }
        "import_from_statement" => {
            let mut w = node.walk();
            let first = node.named_children(&mut w).next();
            match first {
                Some(m) if m.kind() == "dotted_name" => text(src, m).is_some_and(|modname| {
                    modname == "__future__"
                        || PURE_IMPORTS
                            .iter()
                            .any(|m| modname == *m || modname.starts_with(&format!("{m}.")))
                }),
                _ => false,
            }
        }
        _ => false,
    }
}

/// Can this mutated module's tests be narrowed safely? Only stateless,
/// side-effect-free modules qualify: top level is imports + immutable
/// constants + function definitions; no classes, no decorators, no while
/// loops, and every function is narrowable (see `fn_is_narrowable`).
/// Stateful modules (module-level queues/counters, `while` drain loops)
/// keep the full test set: a test that only sets up or only observes state
/// can kill a mutant in another function, and dropping it loses verdicts
/// or leaves residue that makes a kept test hang.
fn module_is_narrowable(src: &[u8], tree: &tree_sitter::Tree) -> bool {
    let root = tree.root_node();
    let mut fns: Vec<Node<'_>> = Vec::new();
    let mut c = root.walk();
    for child in root.children(&mut c) {
        match child.kind() {
            "import_statement" | "import_from_statement" => {
                if !import_is_pure(src, child) {
                    return false;
                }
            }
            "function_definition" => {
                if child
                    .named_child(0)
                    .is_some_and(|n| n.kind() == "decorator")
                {
                    return false;
                }
                fns.push(child);
            }
            "assignment" => {
                let (Some(left), Some(right)) = (
                    child.child_by_field_name("left"),
                    child.child_by_field_name("right"),
                ) else {
                    return false;
                };
                if left.kind() != "identifier" || !is_immutable_literal(src, right) {
                    return false;
                }
            }
            "expression_statement" => {
                // docstring only
                let mut named: Vec<_> = child.named_children(&mut child.walk()).collect();
                if named.len() != 1 || named.pop().is_none_or(|n| n.kind() != "string") {
                    return false;
                }
            }
            "pass" | "comment" => {}
            _ => return false,
        }
    }
    // nested function definitions anywhere in the module
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        if n.kind() == "function_definition" && !fns.iter().any(|f| f.id() == n.id()) {
            fns.push(n);
        }
        let mut c = n.walk();
        for ch in n.children(&mut c) {
            stack.push(ch);
        }
    }
    fns.iter().all(|f| fn_is_narrowable(src, *f))
}

/// Build the direct-exec plan for a set of source files.
///
/// `sources` maps relative path -> source (NON-test files only: the CLI's
/// mutant collection excludes test files). `root` is the project root; test
/// files are discovered on disk with the same rule as the CLI's exclusion
/// (name starts with test_ / ends _test.py / under tests/ or test/).
pub fn plan_direct(
    root: &std::path::Path,
    sources: &HashMap<Arc<str>, SourceFile>,
) -> Result<(HashMap<String, DirectPlan>, HashMap<String, TestFileInfo>)> {
    // 1. classify files
    let mut test_files: Vec<(String, SourceFile)> = Vec::new();
    let mut mod_files: HashMap<String, (String, SourceFile)> = HashMap::new(); // dotted name -> (rel, sf)
    // test files from disk (the sources map never contains them)
    if let Ok(rd) = std::fs::read_dir(root) {
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let p = e.path();
            if !p.is_file() {
                continue;
            }
            if p.extension().map(|x| x != "py").unwrap_or(true) {
                continue;
            }
            let name = p
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            let is_test = name.starts_with("test_") || name.ends_with("_test.py");
            if !is_test {
                continue;
            }
            let rel = name.clone();
            match std::fs::read(&p) {
                Ok(bytes) => {
                    test_files.push((rel.clone(), SourceFile::new(rel.clone(), bytes)));
                }
                Err(_) => continue,
            }
        }
    }
    // tests/ and test/ directories, recursively
    for subdir in ["tests", "test"] {
        let dir = root.join(subdir);
        if !dir.is_dir() {
            continue;
        }
        for entry in walkdir::WalkDir::new(&dir)
            .into_iter()
            .filter_entry(|e| {
                let name = e.file_name().to_string_lossy();
                !matches!(name.as_ref(), "__pycache__" | ".git")
            })
            .flatten()
        {
            let p = entry.path();
            if !p.is_file() || p.extension().map(|x| x != "py").unwrap_or(true) {
                continue;
            }
            let rel = p
                .strip_prefix(root)
                .unwrap_or(p)
                .to_string_lossy()
                .to_string();
            match std::fs::read(p) {
                Ok(bytes) => {
                    test_files.push((rel.clone(), SourceFile::new(rel.clone(), bytes)));
                }
                Err(_) => continue,
            }
        }
    }
    for (rel, sf) in sources {
        let rel = rel.to_string();
        let name = rel.rsplit('/').next().unwrap_or(&rel).to_string();
        // dotted module name from path: pkg/mod.py -> pkg.mod ; mod.py -> mod
        let stem = name.trim_end_matches(".py").to_string();
        let parent = rel.rfind('/').map(|i| &rel[..i]).unwrap_or("");
        let dotted = if parent.is_empty() {
            stem.clone()
        } else {
            format!("{parent}.{stem}")
        };
        mod_files.entry(dotted).or_insert((rel, sf.clone()));
    }
    test_files.sort_by(|a, b| a.0.cmp(&b.0));
    if std::env::var("MUTA_DEBUG").is_ok() {
        eprintln!(
            "[muta] plan_direct: root={} test_files={:?}",
            root.display(),
            test_files.iter().map(|(r, _)| r).collect::<Vec<_>>()
        );
    }

    // 2. (module import graphs are derived from test-file imports below;
    //     non-test modules need no scan for the conservative plan)

    // 3. scan test files (independent parses: run in parallel)
    use rayon::prelude::*;
    let scanned: Vec<(String, TestFileInfo)> = test_files
        .par_iter()
        .filter_map(|(rel, sf)| {
            let tree = parse(&sf.bytes)?;
            let root = tree.root_node();
            let mut info = TestFileInfo {
                functions: Vec::new(),
                imports: HashMap::new(),
                from_imports: HashMap::new(),
                wildcard_imports: Vec::new(),
                has_relative_import: false,
                all_functions: HashMap::new(),
                has_top_level_calls: false,
                has_class: false,
                has_dynamic: false,
                has_mutable_top_level: false,
            };
            // module-level imports
            let mut cursor = root.walk();
            for child in root.children(&mut cursor) {
                match child.kind() {
                    "import_statement" => {
                        // `import a.b.c` binds local name `c` to module a.b.c
                        let mut c2 = child.walk();
                        for imp in child.named_children(&mut c2) {
                            if let Some(dn) = imp.named_child(0)
                                && let Some(full) = dotted_import(dn, &sf.bytes)
                            {
                                let local = full.rsplit('.').next().unwrap_or(&full).to_string();
                                info.imports.insert(local, full);
                            }
                        }
                    }
                    "import_from_statement" => {
                        // `from m import x, y` / `from . import x` (relative: skip)
                        let mut w = child.walk();
                        let mut parts = child.named_children(&mut w);
                        let first = parts.next();
                        if matches!(first, Some(m) if m.kind() == "relative_import") {
                            info.has_relative_import = true;
                        }
                        let modname = match first {
                            Some(m) if m.kind() == "dotted_name" => {
                                text(&sf.bytes, m).map(|s| s.to_string())
                            }
                            _ => None,
                        };
                        let Some(modname) = modname else { continue };
                        // `from m import *`: tree-sitter models the star as a
                        // named `wildcard_import` node. The test module can then
                        // reference ANY public name of m, so record the module as
                        // a wildcard importer (reachability still checked per mutant).
                        let mut c3 = child.walk();
                        for ch in child.children(&mut c3) {
                            if ch.kind() == "wildcard_import" {
                                info.wildcard_imports.push(modname.clone());
                                break;
                            }
                        }
                        for imp in parts {
                            if imp.kind() != "dotted_name" {
                                continue;
                            }
                            let Some(full) = dotted_import(imp, &sf.bytes) else {
                                continue;
                            };
                            let local = full.rsplit('.').next().unwrap_or(&full).to_string();
                            info.from_imports
                                .insert(local.clone(), (modname.clone(), full));
                            // The test body references the LOCAL binding name;
                            // resolve it against the test module namespace at run
                            // time (the mutated module is imported under its real
                            // name), so only the module name matters for planning.
                        }
                    }
                    "function_definition" => {
                        let name_node = match child.child_by_field_name("name") {
                            Some(n) => n,
                            None => continue,
                        };
                        let Some(name) = text(&sf.bytes, name_node) else {
                            continue;
                        };
                        let mut tf = TestFn {
                            name: name.to_string(),
                            local_defs: HashMap::new(),
                            callees: Vec::new(),
                            external: Vec::new(),
                            qualified: Vec::new(),
                        };
                        scan_function(&sf.bytes, child, &mut tf);
                        if subtree_has_dynamic(&sf.bytes, child) {
                            info.has_dynamic = true;
                        }
                        info.all_functions.insert(name.to_string(), tf);
                        if !name.starts_with("test") {
                            continue;
                        }
                        // reject decorators and parameters (pytest-only features)
                        let has_decorator = child
                            .named_child(0)
                            .map(|c| c.kind() == "decorator")
                            .unwrap_or(false);
                        if has_decorator {
                            continue;
                        }
                        let params = child.child_by_field_name("parameters");
                        if let Some(p) = params {
                            let nparams = p.named_child_count();
                            if nparams > 0 {
                                continue;
                            }
                        }
                        info.functions.push(info.all_functions[name].clone());
                    }
                    _ => {
                        if child.kind() == "class_definition" {
                            info.has_class = true;
                            continue;
                        }
                        // Shared mutable top-level state makes tests
                        // order-dependent: only plain immutable constants may
                        // be narrowed past.
                        if matches!(
                            child.kind(),
                            "assignment" | "augmented_assignment" | "delete_statement"
                        ) {
                            let plain_const = child.kind() == "assignment"
                                && child
                                    .child_by_field_name("left")
                                    .is_some_and(|l| l.kind() == "identifier")
                                && child
                                    .child_by_field_name("right")
                                    .is_some_and(|r| is_immutable_literal(&sf.bytes, r));
                            if !plain_const {
                                info.has_mutable_top_level = true;
                            }
                        }
                        // Any other top-level statement (assignment, bare
                        // expression, if, ...) containing a call may bake a
                        // mutated result into module state at import time.
                        let mut stack = vec![child];
                        while let Some(n) = stack.pop() {
                            if n.kind() == "call" {
                                info.has_top_level_calls = true;
                                break;
                            }
                            let mut c = n.walk();
                            for ch in n.children(&mut c) {
                                stack.push(ch);
                            }
                        }
                    }
                }
            }
            Some((rel.clone(), info))
        })
        .collect();
    let test_infos: HashMap<String, TestFileInfo> = scanned.into_iter().collect();

    // 4. build plans per mutated module
    let mut plans: HashMap<String, DirectPlan> = HashMap::new();
    for (dotted, (rel, _sf)) in &mod_files {
        // test modules that import this module (directly or via `from X import y`)
        let mut importers: Vec<String> = Vec::new();
        for (trel, tinfo) in &test_infos {
            let direct = tinfo
                .imports
                .values()
                .any(|v| v == dotted || v.starts_with(&format!("{dotted}.")));
            let fromimp = tinfo
                .from_imports
                .values()
                .any(|(m, _)| m == dotted || m.starts_with(&format!("{dotted}.")));
            let wildcard = tinfo
                .wildcard_imports
                .iter()
                .any(|m| m == dotted || m.starts_with(&format!("{dotted}.")));
            if direct || fromimp || wildcard {
                importers.push(trel.clone());
            }
        }
        if importers.is_empty() {
            continue;
        }
        // all importers must be flat test modules with no relative imports
        // (conservative: any package/relative-import test module falls back)
        // — recorded during the step-3 scan, no re-parse needed.
        if importers
            .iter()
            .any(|trel| test_infos.get(trel).is_none_or(|t| t.has_relative_import))
        {
            continue;
        }
        importers.sort();
        // every importer must have at least one pytest-free test function;
        // collect the function names per module for the worker.
        let mut test_functions: Vec<Vec<String>> = Vec::new();
        let mut all_ok = true;
        for trel in &importers {
            let Some(tinfo) = test_infos.get(trel) else {
                all_ok = false;
                break;
            };
            if tinfo.functions.is_empty() {
                all_ok = false;
                break;
            }
            test_functions.push(tinfo.functions.iter().map(|f| f.name.clone()).collect());
        }
        if !all_ok {
            continue;
        }
        plans.insert(
            rel.clone(),
            DirectPlan {
                module_rel: rel.clone(),
                module_name: dotted.clone(),
                test_modules: importers,
                run_test_functions: test_functions.clone(),
                test_functions,
            },
        );
    }
    Ok((plans, test_infos))
}

/// Does a planned test function statically reach a definition inside the
/// mutated module? Used by the runner to decide per-mutant directability:
/// the mutant's line must be inside a function that the test can call.
///
/// Returns true if the mutant's containing function (by line) is reachable
/// from any planned test function through local call chains.
/// Pre-read and pre-parsed sources for reachability checks: every plan's
/// target module plus every test module it names, parsed ONCE. The old code
/// re-parsed the target and every test file for each distinct enclosing
/// function, which dominated planning time on multi-function modules.
pub struct ParsedFiles {
    files: HashMap<String, SourceFile>,
    trees: HashMap<String, tree_sitter::Tree>,
}

impl ParsedFiles {
    fn get(&self, rel: &str) -> Option<(&[u8], &tree_sitter::Tree)> {
        Some((self.files.get(rel)?.bytes.as_slice(), self.trees.get(rel)?))
    }
}

pub fn mutant_line_is_reachable(
    parsed: &ParsedFiles,
    plan: &DirectPlan,
    mutant_line: usize,
) -> bool {
    // find the module's function containing mutant_line (1-based)
    let Some((bytes, tree)) = parsed.get(&plan.module_rel) else {
        return false;
    };
    let troot = tree.root_node();
    // locate enclosing function def
    let mut enclosing: Option<(String, usize, usize)> = None;
    let mut cursor = troot.walk();
    for child in troot.children(&mut cursor) {
        if child.kind() == "function_definition" {
            let s = child.start_byte();
            let e = child.end_byte();
            if mutant_line >= line_of(bytes, s)
                && mutant_line <= line_of(bytes, e)
                && let Some(nn) = child.child_by_field_name("name")
                && let Some(name) = text(bytes, nn)
            {
                enclosing = Some((name.to_string(), s, e));
                break;
            }
        }
    }
    let Some((enc, _, _)) = enclosing else {
        return false;
    };
    // any planned test function whose callee closure reaches `enc`; a test
    // module that wildcard-imports the module binds every public name of it,
    // so every test function there can call `enc` directly.
    for trel in &plan.test_modules {
        if wildcard_imports_module(parsed, trel, &plan.module_name) {
            return true;
        }
        let Some((ts_bytes, ttree)) = parsed.get(trel) else {
            return false;
        };
        let mut c = ttree.root_node().walk();
        for child in ttree.root_node().children(&mut c) {
            if child.kind() != "function_definition" {
                continue;
            }
            let name_node = match child.child_by_field_name("name") {
                Some(n) => n,
                None => continue,
            };
            let Some(name) = text(ts_bytes, name_node) else {
                continue;
            };
            if !name.starts_with("test") {
                continue;
            }
            let mut tf = TestFn {
                name: name.to_string(),
                local_defs: HashMap::new(),
                callees: Vec::new(),
                external: Vec::new(),
                qualified: Vec::new(),
            };
            scan_function(ts_bytes, child, &mut tf);
            // transitive closure over local defs
            let mut seen: HashSet<String> = HashSet::new();
            let mut work: Vec<String> = tf.callees.clone();
            while let Some(callee) = work.pop() {
                if !seen.insert(callee.clone()) {
                    continue;
                }
                if callee == enc {
                    return true;
                }
                // callee may itself call others; find its def in this test file
                // (helpers defined in the test module) and extend
                let mut c2 = ttree.root_node().walk();
                for ch in ttree.root_node().children(&mut c2) {
                    if ch.kind() != "function_definition" {
                        continue;
                    }
                    if let Some(nn) = ch.child_by_field_name("name")
                        && text(ts_bytes, nn) == Some(callee.as_str())
                    {
                        let mut sub = TestFn {
                            name: callee.clone(),
                            local_defs: HashMap::new(),
                            callees: Vec::new(),
                            external: Vec::new(),
                            qualified: Vec::new(),
                        };
                        scan_function(ts_bytes, ch, &mut sub);
                        work.extend(sub.callees);
                    }
                }
            }
        }
    }
    false
}

/// True if the mutant's line is inside a function of the mutated module that
/// the test module imports (`from M import f` where f is that function, or
/// `import M` + qualified call). This is the common flat-test shape.
fn mutant_line_via_import(parsed: &ParsedFiles, plan: &DirectPlan, mutant_line: usize) -> bool {
    let Some((bytes, tree)) = parsed.get(&plan.module_rel) else {
        return false;
    };
    let mroot = tree.root_node();
    // enclosing module-level function containing the mutant line
    let mut enclosing: Option<String> = None;
    let mut cursor = mroot.walk();
    for child in mroot.children(&mut cursor) {
        if child.kind() == "function_definition" {
            let s = child.start_byte();
            let e = child.end_byte();
            if mutant_line >= line_of(bytes, s)
                && mutant_line <= line_of(bytes, e)
                && let Some(nn) = child.child_by_field_name("name")
                && let Some(name) = text(bytes, nn)
            {
                enclosing = Some(name.to_string());
                break;
            }
        }
    }
    let Some(enc) = enclosing else {
        return false;
    };
    // any test module importing the module (plan already guarantees one) and
    // binding the enclosing function name (via from-import) or the module
    // itself (via plain import => qualified calls possible)
    for trel in &plan.test_modules {
        let Some((ts_bytes, ttree)) = parsed.get(trel) else {
            return false;
        };
        let mut c = ttree.root_node().walk();
        for child in ttree.root_node().children(&mut c) {
            match child.kind() {
                "import_from_statement" => {
                    let mut w = child.walk();
                    let mut parts = child.named_children(&mut w);
                    let modname = match parts.next() {
                        Some(m) if m.kind() == "dotted_name" => {
                            text(ts_bytes, m).map(|s| s.to_string())
                        }
                        _ => None,
                    };
                    if modname.as_deref() != Some(plan.module_name.as_str()) {
                        continue;
                    }
                    // `from M import *` binds every public name of M,
                    // including the enclosing function: reachable.
                    let mut c4 = child.walk();
                    for ch in child.children(&mut c4) {
                        if ch.kind() == "wildcard_import" {
                            return true;
                        }
                    }
                    for imp in parts {
                        if let Some(full) = dotted_import(imp, ts_bytes) {
                            let last = full.rsplit('.').next().unwrap_or(&full);
                            if last == enc {
                                return true;
                            }
                        }
                    }
                }
                "import_statement" => {
                    let mut w = child.walk();
                    for imp in child.named_children(&mut w) {
                        if let Some(dn) = imp.named_child(0)
                            && let Some(full) = dotted_import(dn, ts_bytes)
                            && full == plan.module_name
                        {
                            return true;
                        }
                    }
                }
                _ => {}
            }
        }
    }
    false
}

/// Does test module `trel` contain `from <module_name> import *`? Such a
/// module binds every public name of the target, so any test function in it
/// can reference any function of the mutated module.
fn wildcard_imports_module(parsed: &ParsedFiles, trel: &str, module_name: &str) -> bool {
    let Some((ts_bytes, ttree)) = parsed.get(trel) else {
        return false;
    };
    let mut c = ttree.root_node().walk();
    for child in ttree.root_node().children(&mut c) {
        if child.kind() != "import_from_statement" {
            continue;
        }
        let mut w = child.walk();
        let mut parts = child.named_children(&mut w);
        let modname = match parts.next() {
            Some(m) if m.kind() == "dotted_name" => text(ts_bytes, m).map(|s| s.to_string()),
            _ => None,
        };
        if modname.as_deref() != Some(module_name) {
            continue;
        }
        let mut c4 = child.walk();
        for ch in child.children(&mut c4) {
            if ch.kind() == "wildcard_import" {
                return true;
            }
        }
    }
    false
}

fn line_of(bytes: &[u8], off: usize) -> usize {
    let mut line = 1usize;
    for &b in &bytes[..off.min(bytes.len())] {
        if b == b'\n' {
            line += 1;
        }
    }
    line
}

/// Locate a test file by relative path: read from disk under `root` (test
/// files are not in the `sources` map), falling back to `sources`.
fn find_test_file<'a>(
    root: &std::path::Path,
    rel: &str,
    sources: &'a HashMap<Arc<str>, SourceFile>,
) -> Option<std::borrow::Cow<'a, SourceFile>> {
    use std::borrow::Cow;
    if let Some(sf) = sources.get(rel) {
        return Some(Cow::Borrowed(sf));
    }
    let p = root.join(rel);
    if p.is_file()
        && let Ok(bytes) = std::fs::read(&p)
    {
        return Some(Cow::Owned(SourceFile::new(rel.to_string(), bytes)));
    }
    None
}

fn tree_has_top_level_calls(tree: &tree_sitter::Tree) -> bool {
    let mut c = tree.root_node().walk();
    for child in tree.root_node().children(&mut c) {
        if matches!(
            child.kind(),
            "import_statement"
                | "import_from_statement"
                | "function_definition"
                | "class_definition"
        ) {
            continue;
        }
        let mut stack = vec![child];
        while let Some(n) = stack.pop() {
            if n.kind() == "call" {
                return true;
            }
            let mut cc = n.walk();
            for ch in n.children(&mut cc) {
                stack.push(ch);
            }
        }
    }
    false
}

/// Call targets of a scanned function: bare callees, external names, and
/// the last segment of every qualified (dotted) call.
fn call_targets(tf: &TestFn) -> Vec<String> {
    let mut out = tf.callees.clone();
    out.extend(tf.external.iter().cloned());
    for q in &tf.qualified {
        out.push(q.rsplit('.').next().unwrap_or(q).to_string());
    }
    out
}

/// Can this test function, through its local call closure and the source
/// call graph, execute the mutated function `enc`? A call target that is
/// not in the graph (builtin, stdlib, unknown) is a dead end; only a
/// chain ending at `enc` keeps the test. Name-based (not qualified by
/// module), so same-named functions over-approximate — safe direction.
fn fn_reaches_enc(
    tf: &TestFn,
    info: &TestFileInfo,
    enc: &str,
    source_graph: &HashMap<String, Vec<String>>,
) -> bool {
    let mut seen: HashSet<String> = HashSet::new();
    let mut work: Vec<String> = call_targets(tf);
    while let Some(callee) = work.pop() {
        if !seen.insert(callee.clone()) {
            continue;
        }
        if callee == enc {
            return true;
        }
        if let Some(sub) = info.all_functions.get(&callee) {
            work.extend(call_targets(sub));
        }
        if let Some(targets) = source_graph.get(&callee) {
            work.extend(targets.iter().cloned());
        }
    }
    false
}

/// Narrow a plan's per-test-module function lists to those that can reach
/// `enc`. Returns None (keep the full set) when any guard fails: the target
/// module is stateful (mutable state / while loops / dynamic constructs),
/// bakes results at import time, or a test module was not scanned.
///
/// Static reachability is not killability: a dropped test can kill through
/// shared module state (setup/cleanup/observer tests calling a *different*
/// function), dynamic dispatch, or a helper in another module. Narrowing is
/// therefore only allowed when the target module is provably pure and
/// stateless and every test module is independent and non-dynamic; any
/// doubt keeps that module's full set, so narrowing can only cost time.
#[allow(clippy::too_many_arguments)]
fn narrowed_functions(
    plan: &DirectPlan,
    enc: &str,
    test_infos: &HashMap<String, TestFileInfo>,
    target_top_calls: bool,
    target_narrowable: bool,
    source_graph: &HashMap<String, Vec<String>>,
    source_dotted: &HashSet<String>,
    test_dotted: &HashSet<String>,
) -> Option<Vec<Vec<String>>> {
    if target_top_calls || !target_narrowable {
        return None;
    }
    let mut out = Vec::with_capacity(plan.test_modules.len());
    for (trel, fns) in plan.test_modules.iter().zip(&plan.test_functions) {
        let info = test_infos.get(trel)?;
        // Imports of another source/test module: its helpers may reach
        // `enc` (or share state) invisibly to this module's call closure.
        let imports_other = info
            .imports
            .values()
            .chain(info.from_imports.values().map(|(m, _)| m))
            .chain(info.wildcard_imports.iter())
            .any(|m| {
                let is_target =
                    m == &plan.module_name || m.starts_with(&format!("{}.", plan.module_name));
                !is_target
                    && (source_dotted.contains(m)
                        || source_dotted
                            .iter()
                            .any(|d| d.starts_with(&format!("{m}.")))
                        || test_dotted.contains(m)
                        || test_dotted.iter().any(|d| d.starts_with(&format!("{m}."))))
            });
        if info.has_top_level_calls
            || info.has_class
            || info.has_dynamic
            || info.has_mutable_top_level
            || imports_other
        {
            out.push(fns.clone());
            continue;
        }
        let subset: Vec<String> = fns
            .iter()
            .filter(|name| {
                info.functions
                    .iter()
                    .find(|f| f.name.as_str() == name.as_str())
                    .is_some_and(|tf| fn_reaches_enc(tf, info, enc, source_graph))
            })
            .cloned()
            .collect();
        out.push(subset);
    }
    Some(out)
}

/// Entry point used by the runner: plan direct execution for all mutants.
///
/// Returns a map mutant_id -> DirectPlan. A mutant is planned iff:
///  - its operator is directable (not a module-level decorator edit),
///  - its module has a plan (a flat test module imports it),
///  - the mutant's line lies inside a function reachable from a test fn
///    through the test module's imports of that module.
pub fn plan_for_mutants(
    root: &std::path::Path,
    mutants: &[crate::mutate::Mutant],
    sources: &HashMap<Arc<str>, SourceFile>,
) -> HashMap<u64, DirectPlan> {
    let (plans, test_infos) = plan_direct(root, sources).unwrap_or_default();
    if std::env::var("MUTA_DEBUG").is_ok() {
        eprintln!(
            "[muta] plan_direct: {} module plans; keys: {:?}",
            plans.len(),
            plans.keys().collect::<Vec<_>>()
        );
    }
    // Read and parse every needed file once (target modules from `sources`,
    // test modules from disk), so reachability checks below only scan
    // trees instead of re-reading and re-parsing per enclosing function.
    let mut files: HashMap<String, SourceFile> = HashMap::new();
    for plan in plans.values() {
        if let Some(sf) = sources.get(plan.module_rel.as_str()) {
            files
                .entry(plan.module_rel.clone())
                .or_insert_with(|| sf.clone());
        }
        for trel in &plan.test_modules {
            if files.contains_key(trel) {
                continue;
            }
            if let Some(sf) = find_test_file(root, trel, sources) {
                files.insert(trel.clone(), sf.into_owned());
            }
        }
    }
    let trees: HashMap<String, tree_sitter::Tree> = files
        .par_iter()
        .filter_map(|(rel, sf)| parse(&sf.bytes).map(|t| (rel.clone(), t)))
        .collect();
    let parsed = ParsedFiles { files, trees };
    // Call graph over the mutated (non-test) sources, keyed by function
    // name, and whether each target module bakes values at import time.
    // Both gate test-set narrowing below.
    let mut source_graph: HashMap<String, Vec<String>> = HashMap::new();
    let mut target_top_calls: HashMap<String, bool> = HashMap::new();
    let mut target_narrowable: HashMap<String, bool> = HashMap::new();
    // Dotted names of every mutated (non-test) source and every test module,
    // for the imports-other-module narrowing guard.
    let dotted_of = |rel: &str| -> String {
        let stem = rel
            .rsplit('/')
            .next()
            .unwrap_or(rel)
            .trim_end_matches(".py");
        let parent = rel.rfind('/').map(|i| &rel[..i]).unwrap_or("");
        if parent.is_empty() {
            stem.to_string()
        } else {
            format!("{parent}.{stem}")
        }
    };
    let source_dotted: HashSet<String> = sources.keys().map(|k| dotted_of(k)).collect();
    let test_dotted: HashSet<String> = test_infos.keys().map(|k| dotted_of(k)).collect();
    for (rel, tree) in &parsed.trees {
        if !sources.contains_key(rel.as_str()) {
            continue;
        }
        target_top_calls.insert(rel.clone(), tree_has_top_level_calls(tree));
        target_narrowable.insert(
            rel.clone(),
            parsed
                .get(rel)
                .is_some_and(|(bytes, tree)| module_is_narrowable(bytes, tree)),
        );
        let Some((bytes, _)) = parsed.get(rel) else {
            continue;
        };
        let mut stack = vec![tree.root_node()];
        while let Some(n) = stack.pop() {
            if n.kind() == "function_definition"
                && let Some(nn) = n.child_by_field_name("name")
                && let Some(name) = text(bytes, nn)
            {
                let mut tf = TestFn {
                    name: name.to_string(),
                    local_defs: HashMap::new(),
                    callees: Vec::new(),
                    external: Vec::new(),
                    qualified: Vec::new(),
                };
                scan_function(bytes, n, &mut tf);
                source_graph
                    .entry(name.to_string())
                    .or_default()
                    .extend(call_targets(&tf));
            }
            let mut c = n.walk();
            for ch in n.children(&mut c) {
                stack.push(ch);
            }
        }
    }
    // Both reachability checks depend only on the mutant's enclosing
    // function, not on its exact line. First group mutants by enclosing
    // function (function ranges from the pre-parsed trees), then evaluate
    // each distinct function once, in parallel, and stamp the verdict.
    let mut fn_cache: HashMap<String, Vec<(String, usize, usize)>> = HashMap::new();
    // (module rel, enclosing fn, start line) -> mutant ids
    let mut groups: Vec<(String, String, usize, Vec<u64>)> = Vec::new();
    let mut group_index: HashMap<(String, String), usize> = HashMap::new();
    for m in mutants {
        if !operator_is_directable(m.operator) || !plans.contains_key(m.path.as_ref()) {
            continue;
        }
        let Some((bytes, tree)) = parsed.get(m.path.as_ref()) else {
            continue;
        };
        let fns = fn_cache.entry(m.path.to_string()).or_insert_with(|| {
            let mut out: Vec<(String, usize, usize)> = Vec::new();
            let mut cursor = tree.root_node().walk();
            for child in tree.root_node().children(&mut cursor) {
                if child.kind() != "function_definition" {
                    continue;
                }
                if let Some(nn) = child.child_by_field_name("name")
                    && let Some(name) = text(bytes, nn)
                {
                    out.push((
                        name.to_string(),
                        line_of(bytes, child.start_byte()),
                        line_of(bytes, child.end_byte()),
                    ));
                }
            }
            out
        });
        let Some((enc, start_line, _)) = fns
            .iter()
            .find(|(_, s, e)| (m.line as usize) >= *s && (m.line as usize) <= *e)
            .cloned()
        else {
            continue;
        };
        let key = (m.path.to_string(), enc.clone());
        match group_index.get(&key) {
            Some(&gi) => groups[gi].3.push(m.id),
            None => {
                group_index.insert(key, groups.len());
                groups.push((m.path.to_string(), enc, start_line, vec![m.id]));
            }
        }
    }
    use rayon::prelude::*;
    let mut out = HashMap::new();
    let plan_by_id: HashMap<u64, &DirectPlan> = mutants
        .iter()
        .filter_map(|m| plans.get(m.path.as_ref()).map(|p| (m.id, p)))
        .collect();
    type NarrowOutcome = (Vec<u64>, bool, Option<Vec<Vec<String>>>);
    let results: Vec<NarrowOutcome> = groups
        .par_iter()
        .map(|(rel, enc, start_line, ids)| {
            let plan = &plans[rel];
            let reachable = mutant_line_is_reachable(&parsed, plan, *start_line)
                || mutant_line_via_import(&parsed, plan, *start_line);
            let narrowed = reachable
                .then(|| {
                    narrowed_functions(
                        plan,
                        enc,
                        &test_infos,
                        target_top_calls.get(rel).copied().unwrap_or(true),
                        target_narrowable.get(rel).copied().unwrap_or(false),
                        &source_graph,
                        &source_dotted,
                        &test_dotted,
                    )
                })
                .flatten();
            (ids.clone(), reachable, narrowed)
        })
        .collect();
    for (ids, reachable, narrowed) in results {
        if !reachable {
            continue;
        }
        for id in ids {
            if let Some(plan) = plan_by_id.get(&id) {
                let mut p = (*plan).clone();
                if let Some(run) = &narrowed {
                    p.run_test_functions = run.clone();
                }
                out.insert(id, p);
            }
        }
    }
    out
}
