fn main() {
    let mut p = tree_sitter::Parser::new();
    p.set_language(&tree_sitter_python::LANGUAGE.into())
        .unwrap();
    let tree = p.parse(b"from src.control import *\n", None).unwrap();
    fn dump(n: tree_sitter::Node, src: &[u8], indent: usize) {
        let text = std::str::from_utf8(&src[n.start_byte()..n.end_byte()]).unwrap_or("?");
        println!(
            "{}{} [{},{}] named={} text={:?}",
            " ".repeat(indent),
            n.kind(),
            n.start_byte(),
            n.end_byte(),
            n.is_named(),
            text
        );
        let mut c = n.walk();
        for ch in n.children(&mut c) {
            dump(ch, src, indent + 2);
        }
    }
    let src = b"from src.control import *\n";
    dump(tree.root_node(), src, 0);
}
