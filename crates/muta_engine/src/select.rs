//! Test selection for the pytest path: run only the tests that execute the
//! mutated function.
//!
//! A mutation inside a function body changes nothing until that function
//! runs, so a test that never runs it behaves exactly as it does unmutated,
//! unless tests influence each other. The unmutated suite is therefore
//! measured twice: once as a whole, and once with every test file on its own
//! in reverse order. Selection is dropped for the whole run if any test's
//! outcome differs between the two, and for a single function if the set of
//! tests executing it differs (a cache, a lazy initialiser or a shared
//! fixture ran it on behalf of other tests). Functions that run outside any
//! test (imports, collection) and modules that visibly mutate shared state
//! always get the full suite.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use serde::Deserialize;
use tree_sitter::Node;

use crate::mutate::Mutant;
use crate::plan::{MUTATING_METHODS, is_immutable_literal, parse, text};
use crate::source::SourceFile;

/// Context index the worker uses for code that ran outside any test.
const OUTSIDE_TESTS: i64 = -1;

/// One measured run of the unmutated suite, as reported by a worker.
#[derive(Debug, Deserialize)]
pub struct Baseline {
    /// (node id, test file, outcome) in execution order.
    pub tests: Vec<(String, String, String)>,
    /// target path -> first line of an executed code object -> indices into
    /// `tests`, or `OUTSIDE_TESTS`. A target that was never imported is absent.
    pub cov: HashMap<String, HashMap<u32, Vec<i64>>>,
}

impl Baseline {
    /// Test files in execution order, without duplicates.
    pub fn files(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        self.tests
            .iter()
            .filter(|(_, f, _)| seen.insert(f.as_str()))
            .map(|(_, f, _)| f.clone())
            .collect()
    }
}

/// What a mutant has to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Choice {
    Full,
    /// Indices into the forward baseline's `tests`.
    Tests(Arc<Vec<u32>>),
    /// No test executes the function.
    Unreached {
        module_loaded: bool,
    },
}

struct Def {
    /// 1-based lines, decorators included (`co_firstlineno` of a decorated
    /// function is its first decorator).
    lines: Range<u32>,
    body: Range<usize>,
}

struct Target {
    defs: Vec<Def>,
    shared_state: bool,
}

/// The static half: which function each mutant lives in.
pub struct Selector {
    targets: HashMap<Arc<str>, Target>,
    /// mutant id -> index into its target's `defs`.
    enclosing: HashMap<u64, usize>,
}

/// The measured half: what each function's mutants have to run.
pub struct Selection {
    /// (node id, file) per test; workers get this once and requests refer to
    /// it by index.
    pub tests: Vec<(String, String)>,
    choices: HashMap<Arc<str>, Vec<Choice>>,
}

impl Selector {
    pub fn new(mutants: &[Mutant], files: &HashMap<Arc<str>, SourceFile>) -> Self {
        let mut targets: HashMap<Arc<str>, Target> = HashMap::new();
        let mut enclosing = HashMap::new();
        for m in mutants {
            if !targets.contains_key(&m.path) {
                let Some(target) = files.get(&m.path).and_then(|sf| scan_target(&sf.bytes)) else {
                    continue;
                };
                targets.insert(m.path.clone(), target);
            }
            let innermost = targets[&m.path]
                .defs
                .iter()
                .enumerate()
                .filter(|(_, d)| d.body.start <= m.start && m.end <= d.body.end)
                .min_by_key(|(_, d)| d.body.len());
            if let Some((i, _)) = innermost {
                enclosing.insert(m.id, i);
            }
        }
        Self { targets, enclosing }
    }

    /// False for code that runs at import time (module level, class bodies,
    /// decorators, default arguments): it always needs the full suite.
    pub fn is_selectable(&self, m: &Mutant) -> bool {
        self.enclosing.contains_key(&m.id)
    }

    pub fn target_paths(&self) -> Vec<&str> {
        self.targets.keys().map(|k| k.as_ref()).collect()
    }

    pub fn choice(&self, m: &Mutant, sel: &Selection) -> Choice {
        self.enclosing
            .get(&m.id)
            .and_then(|&i| sel.choices.get(&m.path)?.get(i).cloned())
            .unwrap_or(Choice::Full)
    }

    /// Combine the whole-suite baseline with the per-file ones. `None` when
    /// the suite is order-dependent and tests cannot be run selectively.
    pub fn resolve(&self, whole: &Baseline, per_file: &[Baseline]) -> Option<Selection> {
        let index: HashMap<&str, usize> = whole
            .tests
            .iter()
            .enumerate()
            .map(|(i, (id, _, _))| (id.as_str(), i))
            .collect();
        if index.len() != whole.tests.len()
            || per_file.iter().map(|b| b.tests.len()).sum::<usize>() != whole.tests.len()
        {
            return None;
        }
        // Per-file test index -> whole-suite test index.
        let mut remaps: Vec<Vec<i64>> = Vec::with_capacity(per_file.len());
        let mut seen = HashSet::new();
        for b in per_file {
            let mut remap = Vec::with_capacity(b.tests.len());
            for (id, _, outcome) in &b.tests {
                let i = *index.get(id.as_str())?;
                if whole.tests[i].2 != *outcome || !seen.insert(i) {
                    return None;
                }
                remap.push(i as i64);
            }
            remaps.push(remap);
        }
        let choices = self
            .targets
            .iter()
            .map(|(path, target)| {
                let loaded = whole.cov.contains_key(path.as_ref())
                    || per_file.iter().any(|b| b.cov.contains_key(path.as_ref()));
                let per_def = target
                    .defs
                    .iter()
                    .map(|def| {
                        let a = tests_running(whole, path, def, |i| i);
                        let mut b = BTreeSet::new();
                        for (base, remap) in per_file.iter().zip(&remaps) {
                            b.extend(tests_running(base, path, def, |i| remap[i as usize]));
                        }
                        if a != b || a.contains(&OUTSIDE_TESTS) || a.len() == whole.tests.len() {
                            Choice::Full
                        } else if a.is_empty() {
                            Choice::Unreached {
                                module_loaded: loaded,
                            }
                        } else if target.shared_state {
                            Choice::Full
                        } else {
                            Choice::Tests(Arc::new(a.into_iter().map(|i| i as u32).collect()))
                        }
                    })
                    .collect();
                (path.clone(), per_def)
            })
            .collect();
        Some(Selection {
            tests: whole
                .tests
                .iter()
                .map(|(id, file, _)| (id.clone(), file.clone()))
                .collect(),
            choices,
        })
    }
}

/// Tests that executed any code object starting inside `def`. Nested defs and
/// lambdas count towards every function around them, so a closure created in
/// one test and called in another is attributed to both.
fn tests_running(
    base: &Baseline,
    path: &str,
    def: &Def,
    remap: impl Fn(i64) -> i64,
) -> BTreeSet<i64> {
    let mut out = BTreeSet::new();
    for (line, tests) in base.cov.get(path).into_iter().flatten() {
        if def.lines.contains(line) {
            out.extend(tests.iter().map(|&i| {
                if i == OUTSIDE_TESTS {
                    OUTSIDE_TESTS
                } else {
                    remap(i)
                }
            }));
        }
    }
    out
}

fn walk<'t>(root: Node<'t>, mut visit: impl FnMut(Node<'t>) -> bool) {
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        if visit(n) {
            let mut c = n.walk();
            stack.extend(n.children(&mut c));
        }
    }
}

fn scan_target(src: &[u8]) -> Option<Target> {
    let tree = parse(src)?;
    let mut defs = Vec::new();
    walk(tree.root_node(), |n| {
        if n.kind() == "function_definition"
            && let Some(body) = n.child_by_field_name("body")
        {
            let outer = n
                .parent()
                .filter(|p| p.kind() == "decorated_definition")
                .unwrap_or(n);
            defs.push(Def {
                lines: outer.start_position().row as u32 + 1..n.end_position().row as u32 + 2,
                body: body.byte_range(),
            });
        }
        true
    });
    Some(Target {
        defs,
        shared_state: mutates_shared_state(src, tree.root_node()),
    })
}

/// Constructors whose result holds no state a test could observe.
const STATELESS_CALLS: &[&str] = &[
    "compile",
    "getLogger",
    "TypeVar",
    "ParamSpec",
    "NewType",
    "namedtuple",
    "frozenset",
    "tuple",
    "Path",
    "Decimal",
    "Fraction",
];

/// Last name of an identifier / attribute / subscript chain: the container a
/// write goes through (`Q` for `Q[0]`, `items` for `self.items`).
fn last_name<'a>(src: &'a [u8], n: Node<'a>) -> Option<&'a str> {
    match n.kind() {
        "identifier" => text(src, n),
        "attribute" => text(src, n.child_by_field_name("attribute")?),
        "subscript" => last_name(src, n.child_by_field_name("value")?),
        _ => None,
    }
}

/// Does any function write to module- or class-level state? Then a mutant can
/// leave residue that only a test which never runs the function notices.
fn mutates_shared_state(src: &[u8], root: Node<'_>) -> bool {
    // Names bound outside functions: name -> built by an unknown call.
    let mut shared: HashMap<&str, bool> = HashMap::new();
    let mut classes: HashSet<&str> = HashSet::from(["cls"]);
    let mut functions = Vec::new();
    walk(root, |n| {
        match n.kind() {
            "function_definition" => {
                functions.push(n);
                return false;
            }
            "class_definition" => {
                classes.extend(n.child_by_field_name("name").and_then(|x| text(src, x)));
            }
            "assignment" => {
                if let (Some(left), Some(right)) = (
                    n.child_by_field_name("left"),
                    n.child_by_field_name("right"),
                ) && let Some(name) = last_name(src, left)
                    && !is_immutable_literal(src, right)
                {
                    let opaque = right.kind() == "call"
                        && !right
                            .child_by_field_name("function")
                            .and_then(|f| last_name(src, f))
                            .is_some_and(|f| STATELESS_CALLS.contains(&f));
                    shared.insert(name, opaque);
                }
            }
            _ => {}
        }
        true
    });
    let is_shared = |n: Node<'_>| last_name(src, n).is_some_and(|x| shared.contains_key(x));
    let is_write = |target: Node<'_>| match target.kind() {
        "subscript" => target.child_by_field_name("value").is_some_and(is_shared),
        "attribute" => target.child_by_field_name("object").is_some_and(|o| {
            is_shared(o)
                || (o.kind() == "identifier" && text(src, o).is_some_and(|x| classes.contains(x)))
        }),
        _ => false,
    };
    let mut found = false;
    for f in functions {
        walk(f, |n| {
            found = found
                || match n.kind() {
                    "global_statement" => true,
                    "assignment" | "augmented_assignment" => {
                        n.child_by_field_name("left").is_some_and(|left| {
                            let mut c = left.walk();
                            is_write(left) || left.named_children(&mut c).any(is_write)
                        })
                    }
                    "delete_statement" => {
                        let mut hit = false;
                        walk(n, |x| {
                            hit = hit || is_write(x);
                            !hit
                        });
                        hit
                    }
                    "call" => call_changes_shared(src, n, &shared),
                    _ => false,
                };
            !found
        });
    }
    found
}

fn call_changes_shared(src: &[u8], call: Node<'_>, shared: &HashMap<&str, bool>) -> bool {
    let Some(f) = call.child_by_field_name("function") else {
        return false;
    };
    match f.kind() {
        // next(COUNTER)
        "identifier" => {
            text(src, f) == Some("next")
                && call
                    .child_by_field_name("arguments")
                    .and_then(|a| a.named_child(0))
                    .and_then(|a| last_name(src, a))
                    .is_some_and(|x| shared.contains_key(x))
        }
        "attribute" => {
            let method = f
                .child_by_field_name("attribute")
                .and_then(|a| text(src, a))
                .unwrap_or("");
            f.child_by_field_name("object")
                .and_then(|o| last_name(src, o))
                .and_then(|x| shared.get(x))
                .is_some_and(|&opaque| opaque || MUTATING_METHODS.contains(&method))
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shared(src: &str) -> bool {
        scan_target(src.as_bytes()).unwrap().shared_state
    }

    #[test]
    fn shared_state_is_found_only_when_a_function_writes_it() {
        for src in [
            "Q = []\ndef f(x):\n    Q.append(x)\n",
            "D: dict = {}\ndef f(k):\n    D[k] = 1\n",
            "D = {}\ndef f(k):\n    del D[k]\n",
            "N = 0\ndef f():\n    global N\n    N += 1\n",
            "ids = count()\ndef f():\n    return next(ids)\n",
            "q = Queue()\ndef f(x):\n    q.put(x)\n",
            "class A:\n    n = 0\n    def f(self):\n        A.n += 1\n",
            "class A:\n    seen = []\n    def f(self, x):\n        self.seen.append(x)\n",
        ] {
            assert!(shared(src), "missed: {src}");
        }
        for src in [
            "D = {1: 2}\ndef f(k):\n    return D[k]\n",
            "R = re.compile('x')\ndef f(s):\n    return R.sub('', s)\n",
            "log = logging.getLogger('x')\ndef f():\n    log.info('x')\n",
            "class A:\n    def __init__(self):\n        self.items = []\n    def f(self, x):\n        self.items.append(x)\n",
            "def f(x):\n    out = []\n    out.append(x)\n    return out\n",
        ] {
            assert!(!shared(src), "false alarm: {src}");
        }
    }

    const SRC: &str = "\
@deco
def a(x=4):
    return x + 3
def b():
    return 2
";

    fn setup() -> (Vec<Mutant>, Selector) {
        let sf = SourceFile::new("m.py".to_string(), SRC.as_bytes().to_vec());
        let ops = [crate::Operator::NumberLiteral, crate::Operator::ReturnValue];
        let mut mutants = crate::collect_mutants(&sf, &ops).unwrap();
        mutants.sort_by_key(|m| (m.line, m.start));
        let files = HashMap::from([(Arc::from("m.py"), sf)]);
        let sel = Selector::new(&mutants, &files);
        (mutants, sel)
    }

    fn base(tests: &[(&str, &str)], cov: &[(u32, &[i64])]) -> Baseline {
        Baseline {
            tests: tests
                .iter()
                .map(|(id, out)| (id.to_string(), "t.py".to_string(), out.to_string()))
                .collect(),
            cov: HashMap::from([(
                "m.py".to_string(),
                cov.iter().map(|(l, t)| (*l, t.to_vec())).collect(),
            )]),
        }
    }

    #[test]
    fn choices_follow_the_measured_tests() {
        let (mutants, sel) = setup();
        let default_arg = mutants.iter().find(|m| m.line == 2).unwrap();
        let in_a = mutants.iter().find(|m| m.line == 3).unwrap();
        let in_b = mutants.iter().find(|m| m.line == 5).unwrap();
        assert!(!sel.is_selectable(default_arg), "defaults run at import");
        assert!(sel.is_selectable(in_a) && sel.is_selectable(in_b));

        let whole = base(&[("t1", "p"), ("t2", "p")], &[(1, &[0])]);
        let rev = |out: &str, a: &[i64]| base(&[("t2", "p"), ("t1", out)], &[(1, a)]);

        let s = sel.resolve(&whole, &[rev("p", &[1])]).unwrap();
        assert_eq!(sel.choice(in_a, &s), Choice::Tests(Arc::new(vec![0])));
        assert_eq!(
            sel.choice(in_b, &s),
            Choice::Unreached {
                module_loaded: true
            }
        );
        assert_eq!(sel.choice(default_arg, &s), Choice::Full);

        // Another test runs `a` when the order changes: cached result.
        let s = sel.resolve(&whole, &[rev("p", &[0])]).unwrap();
        assert_eq!(sel.choice(in_a, &s), Choice::Full);

        // Runs at import as well.
        let s = sel.resolve(&whole, &[rev("p", &[1, -1])]).unwrap();
        assert_eq!(sel.choice(in_a, &s), Choice::Full);

        // Outcome depends on order, or a test vanished: no selection at all.
        assert!(sel.resolve(&whole, &[rev("s", &[1])]).is_none());
        assert!(sel.resolve(&whole, &[base(&[("t2", "p")], &[])]).is_none());
    }
}
