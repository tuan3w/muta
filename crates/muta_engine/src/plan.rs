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
    let mut out = HashSet::new();
    for m in mutants {
        let Some(sf) = sources.get(m.path.as_ref()) else {
            continue;
        };
        if !mutant_source_parses(sf, m) {
            out.insert(m.id);
        }
    }
    out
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
    pub test_functions: Vec<Vec<String>>,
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

struct TestFileInfo {
    /// module-level test functions in source order
    functions: Vec<TestFn>,
    /// imported bindings: local name -> dotted module path (e.g. "pytest")
    imports: HashMap<String, String>,
    from_imports: HashMap<String, (String, String)>, // local -> (module, attr)
    /// modules imported via `from M import *`: the test module can reference
    /// ANY public name of M, so every function of M is a potential callee.
    wildcard_imports: Vec<String>,
}

fn parse(bytes: &[u8]) -> Option<tree_sitter::Tree> {
    let mut p = Parser::new();
    p.set_language(&tree_sitter_python::LANGUAGE.into()).ok()?;
    p.parse(bytes, None)
}

fn text<'a>(src: &'a [u8], n: Node<'a>) -> Option<&'a str> {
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
                        // qualified call (pkg.mod.fn / obj.method): the
                        // target module is reachable through imports; the
                        // canary proves execution at runtime.
                        Some(i) => {
                            tf.qualified.push(d[..i].to_string());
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

/// Build the direct-exec plan for a set of source files.
///
/// `sources` maps relative path -> source (NON-test files only: the CLI's
/// mutant collection excludes test files). `root` is the project root; test
/// files are discovered on disk with the same rule as the CLI's exclusion
/// (name starts with test_ / ends _test.py / under tests/ or test/).
pub fn plan_direct(
    root: &std::path::Path,
    sources: &HashMap<Arc<str>, SourceFile>,
) -> Result<HashMap<String, DirectPlan>> {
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

    // 3. scan test files
    let mut test_infos: HashMap<String, TestFileInfo> = HashMap::new();
    for (rel, sf) in &test_files {
        let Some(tree) = parse(&sf.bytes) else {
            continue;
        };
        let root = tree.root_node();
        let mut info = TestFileInfo {
            functions: Vec::new(),
            imports: HashMap::new(),
            from_imports: HashMap::new(),
            wildcard_imports: Vec::new(),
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
                    let modname = match parts.next() {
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
                    let mut tf = TestFn {
                        name: name.to_string(),
                        local_defs: HashMap::new(),
                        callees: Vec::new(),
                        external: Vec::new(),
                        qualified: Vec::new(),
                    };
                    scan_function(&sf.bytes, child, &mut tf);
                    info.functions.push(tf);
                }
                _ => {}
            }
        }
        test_infos.insert(rel.clone(), info);
    }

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
        let mut ok = true;
        for trel in &importers {
            let Some(ts) = test_files.iter().find(|(r, _)| r == trel).map(|(_, s)| s) else {
                ok = false;
                break;
            };
            let Some(tree) = parse(&ts.bytes) else {
                ok = false;
                break;
            };
            let root = tree.root_node();
            let mut c = root.walk();
            for child in root.children(&mut c) {
                if child.kind() == "import_from_statement" {
                    // relative import => package test, fall back
                    if let Some(m) = child.named_child(0)
                        && m.kind() == "relative_import"
                    {
                        ok = false;
                        break;
                    }
                }
            }
            if !ok {
                break;
            }
        }
        if !ok {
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
                test_functions,
            },
        );
    }
    Ok(plans)
}

/// Does a planned test function statically reach a definition inside the
/// mutated module? Used by the runner to decide per-mutant directability:
/// the mutant's line must be inside a function that the test can call.
///
/// Returns true if the mutant's containing function (by line) is reachable
/// from any planned test function through local call chains.
pub fn mutant_line_is_reachable(
    root: &std::path::Path,
    plan: &DirectPlan,
    sources: &HashMap<Arc<str>, SourceFile>,
    mutant_line: usize,
) -> bool {
    // find the module's function containing mutant_line (1-based)
    let Some(sf) = sources.get(plan.module_rel.as_str()) else {
        return false;
    };
    let Some(tree) = parse(&sf.bytes) else {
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
            if mutant_line >= line_of(&sf.bytes, s)
                && mutant_line <= line_of(&sf.bytes, e)
                && let Some(nn) = child.child_by_field_name("name")
                && let Some(name) = text(&sf.bytes, nn)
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
        if wildcard_imports_module(root, trel, &plan.module_name) {
            return true;
        }
        let Some(ts) = find_test_file(root, trel, sources) else {
            return false;
        };
        let Some(ttree) = parse(&ts.bytes) else {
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
            let Some(name) = text(&ts.bytes, name_node) else {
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
            scan_function(&ts.bytes, child, &mut tf);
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
                        && text(&ts.bytes, nn) == Some(callee.as_str())
                    {
                        let mut sub = TestFn {
                            name: callee.clone(),
                            local_defs: HashMap::new(),
                            callees: Vec::new(),
                            external: Vec::new(),
                            qualified: Vec::new(),
                        };
                        scan_function(&ts.bytes, ch, &mut sub);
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
fn mutant_line_via_import(
    root: &std::path::Path,
    plan: &DirectPlan,
    sources: &HashMap<Arc<str>, SourceFile>,
    mutant_line: usize,
) -> bool {
    let Some(sf) = sources.get(plan.module_rel.as_str()) else {
        return false;
    };
    let Some(tree) = parse(&sf.bytes) else {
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
            if mutant_line >= line_of(&sf.bytes, s)
                && mutant_line <= line_of(&sf.bytes, e)
                && let Some(nn) = child.child_by_field_name("name")
                && let Some(name) = text(&sf.bytes, nn)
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
        let Some(ts) = find_test_file(root, trel, sources) else {
            return false;
        };
        let Some(ttree) = parse(&ts.bytes) else {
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
                            text(&ts.bytes, m).map(|s| s.to_string())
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
                        if let Some(full) = dotted_import(imp, &ts.bytes) {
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
                            && let Some(full) = dotted_import(dn, &ts.bytes)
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
fn wildcard_imports_module(
    root: &std::path::Path,
    trel: &str,
    module_name: &str,
) -> bool {
    let empty = HashMap::new();
    let Some(ts) = find_test_file(root, trel, &empty) else {
        return false;
    };
    let Some(ttree) = parse(&ts.bytes) else {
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
            Some(m) if m.kind() == "dotted_name" => {
                text(&ts.bytes, m).map(|s| s.to_string())
            }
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
    let plans = plan_direct(root, sources).unwrap_or_default();
    if std::env::var("MUTA_DEBUG").is_ok() {
        eprintln!(
            "[muta] plan_direct: {} module plans; keys: {:?}",
            plans.len(),
            plans.keys().collect::<Vec<_>>()
        );
    }
    let mut out = HashMap::new();
    for m in mutants {
        if !operator_is_directable(m.operator) {
            continue;
        }
        let Some(plan) = plans.get(m.path.as_ref()) else {
            continue;
        };
        // mutant line must be inside a function the tests can reach:
        // either through local call chains, or through an imported name
        // bound from the mutated module (`from M import f` / `import M`).
        if !mutant_line_is_reachable(root, plan, sources, m.line as usize)
            && !mutant_line_via_import(root, plan, sources, m.line as usize)
        {
            continue;
        }
        out.insert(m.id, plan.clone());
    }
    out
}
