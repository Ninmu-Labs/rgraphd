//! Compiles the vendored Blood tree-sitter grammar.

fn main() {
    let src = "vendor/tree-sitter-blood/src";
    cc::Build::new()
        .include(src)
        .file(format!("{src}/parser.c"))
        .file(format!("{src}/scanner.c"))
        .std("c11")
        .warnings(false)
        .compile("tree-sitter-blood");
    println!("cargo:rerun-if-changed={src}");
}
