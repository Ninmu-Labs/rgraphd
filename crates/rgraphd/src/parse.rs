//! Pure-Rust `tree-sitter` fact extractor with thread-local parser reuse.

use crate::types::{BlobHash, EdgeKind, FileFacts, Lang, RawImport, RawRef, RawSymbol, SymKind};
use sha1::{Digest, Sha1};
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use tree_sitter::{Language, Node, Parser};

/// Compute the 20-byte Git blob SHA-1: `sha1("blob <len>\0" + bytes)`.
pub fn git_blob_hash(bytes: &[u8]) -> BlobHash {
    let mut hasher = Sha1::new();
    hasher.update(format!("blob {}\0", bytes.len()).as_bytes());
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = [0u8; 20];
    out.copy_from_slice(&digest);
    out
}

unsafe extern "C" {
    fn tree_sitter_blood() -> *const ();
}

/// Official Blood grammar, vendored in `vendor/tree-sitter-blood` and built by `build.rs`.
const BLOOD_LANGUAGE: tree_sitter_language::LanguageFn =
    unsafe { tree_sitter_language::LanguageFn::from_raw(tree_sitter_blood) };

fn ts_language(lang: Lang) -> Language {
    match lang {
        Lang::Rust => tree_sitter_rust::LANGUAGE.into(),
        Lang::Go => tree_sitter_go::LANGUAGE.into(),
        Lang::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        Lang::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
        Lang::JavaScript => tree_sitter_javascript::LANGUAGE.into(),
        Lang::Python => tree_sitter_python::LANGUAGE.into(),
        Lang::Elixir => tree_sitter_elixir::LANGUAGE.into(),
        Lang::Blood => BLOOD_LANGUAGE.into(),
    }
}

thread_local! {
    static PARSER: RefCell<(Option<Lang>, Parser)> = RefCell::new((None, Parser::new()));
}

/// Parse source bytes into path-independent `FileFacts`.
pub fn extract_facts(lang: Lang, source: &[u8]) -> FileFacts {
    let line_count = source.iter().filter(|&&b| b == b'\n').count() as u32 + 1;
    // E04: Expand simple in-file `macro_rules!` invocations before parsing (0 overhead if absent).
    let effective: Cow<'_, [u8]> = if lang == Lang::Rust
        && source.windows(12).any(|w| w == b"macro_rules!")
        && let Ok(s) = std::str::from_utf8(source)
    {
        match expand_rust_macro_rules(s) {
            Some(expanded) => Cow::Owned(expanded.into_bytes()),
            None => Cow::Borrowed(source),
        }
    } else {
        Cow::Borrowed(source)
    };
    extract_source(lang, effective.as_ref(), line_count, None)
}

pub(crate) fn extract_spanned(
    lang: Lang,
    source: &[u8],
) -> (FileFacts, Vec<std::ops::Range<usize>>) {
    let mut ranges = Vec::new();
    let line_count = source.iter().filter(|&&b| b == b'\n').count() as u32 + 1;
    let facts = extract_source(lang, source, line_count, Some(&mut ranges));
    (facts, ranges)
}

fn extract_source(
    lang: Lang,
    src_bytes: &[u8],
    line_count: u32,
    ranges: Option<&mut Vec<std::ops::Range<usize>>>,
) -> FileFacts {
    let tree = parse_with_tls(lang, src_bytes);
    let Some(tree) = tree else {
        return FileFacts {
            line_count,
            ..Default::default()
        };
    };

    let mut ctx = ExtractCtx {
        src: src_bytes,
        ranges,
        facts: FileFacts {
            line_count,
            ..Default::default()
        },
        scope_stack: Vec::new(),
        parent_stack: Vec::new(),
        local_env: HashMap::new(),
    };

    let root = tree.root_node();
    match lang {
        Lang::Rust => ctx.walk_rust(root, false),
        Lang::Go => ctx.walk_go(root),
        Lang::TypeScript | Lang::Tsx | Lang::JavaScript => ctx.walk_js_ts(root),
        Lang::Python => ctx.walk_python(root),
        Lang::Elixir => ctx.walk_elixir(root),
        Lang::Blood => ctx.walk_blood(root),
    }

    ctx.facts
}

fn parse_with_tls(lang: Lang, source: &[u8]) -> Option<tree_sitter::Tree> {
    PARSER.with(|cell| {
        let mut guard = cell.borrow_mut();
        if guard.0 != Some(lang) {
            if guard.1.set_language(&ts_language(lang)).is_err() {
                return None;
            }
            guard.0 = Some(lang);
        }
        guard.1.parse(source, None)
    })
}

struct ExtractCtx<'a> {
    src: &'a [u8],
    ranges: Option<&'a mut Vec<std::ops::Range<usize>>>,
    facts: FileFacts,
    scope_stack: Vec<u32>,
    parent_stack: Vec<String>,
    /// Per-function variable -> resolved type (or `@ret:<fn>` for cross-file return inference).
    local_env: HashMap<String, String>,
}

impl<'a> ExtractCtx<'a> {
    #[inline]
    fn text(&self, node: Node) -> &str {
        node.utf8_text(self.src).unwrap_or("")
    }

    fn first_line_sig(&self, node: Node) -> String {
        first_line(self.text(node))
    }

    fn preceding_doc(&self, node: Node) -> String {
        let mut lines = Vec::new();
        let mut cur = node.prev_sibling();
        while let Some(prev) = cur {
            let k = prev.kind();
            if matches!(
                k,
                "line_comment" | "block_comment" | "comment" | "doc_comment"
            ) {
                let t = self.text(prev).trim();
                if t.starts_with("///")
                    || t.starts_with("//!")
                    || t.starts_with("/**")
                    || t.starts_with("//")
                    || t.starts_with('#')
                {
                    lines.push(t.to_string());
                    if lines.len() >= 6 {
                        break;
                    }
                    cur = prev.prev_sibling();
                    continue;
                }
            } else if k == "attribute_item" {
                cur = prev.prev_sibling();
                continue;
            }
            break;
        }
        lines.reverse();
        lines.join("\n")
    }

    fn current_sym(&self) -> Option<u32> {
        self.scope_stack.last().copied()
    }

    fn current_parent(&self) -> Option<String> {
        self.parent_stack.last().cloned()
    }

    fn push_sym(&mut self, node: Node<'_>, sym: RawSymbol) -> u32 {
        let idx = self.facts.symbols.len() as u32;
        if let Some(ranges) = &mut self.ranges {
            ranges.push(node.byte_range());
        }
        self.facts.symbols.push(sym);
        idx
    }

    fn push_ref(
        &mut self,
        target_name: String,
        qualifier: Option<String>,
        kind: EdgeKind,
        line: u32,
    ) {
        if target_name.is_empty() || target_name.len() > 128 {
            return;
        }
        self.facts.refs.push(RawRef {
            from_sym: self.current_sym(),
            target_name,
            qualifier,
            kind,
            line,
        });
    }

    // -------------------------------------------------------------------------
    // Rust
    // -------------------------------------------------------------------------
    fn walk_rust(&mut self, node: Node, in_test_mod: bool) {
        let kind = node.kind();
        match kind {
            "function_item" | "function_signature_item" => {
                if let Some(name_node) = node.child_by_field_name("name") {
                    let name = self.text(name_node).to_string();
                    let exported = has_rust_pub(node);
                    let is_test = in_test_mod || has_rust_test_attr(node, self.src);
                    let sym_kind = if self.parent_stack.is_empty() {
                        SymKind::Function
                    } else {
                        SymKind::Method
                    };
                    if let Some(ret) = node.child_by_field_name("return_type") {
                        let rty = last_ident(self.text(ret));
                        if !rty.is_empty() && !is_rust_builtin_type(&rty) {
                            self.facts.fn_return_types.push((name.clone(), rty));
                        }
                    }
                    let idx = self.push_sym(
                        node,
                        RawSymbol {
                            name,
                            parent: self.current_parent(),
                            kind: sym_kind,
                            signature: self.first_line_sig(node),
                            doc: self.preceding_doc(node),
                            start_line: node.start_position().row as u32 + 1,
                            end_line: node.end_position().row as u32 + 1,
                            exported,
                            is_test,
                        },
                    );
                    let saved_env = std::mem::take(&mut self.local_env);
                    self.seed_rust_fn_env(node);
                    self.scope_stack.push(idx);
                    self.walk_rust_children(node, is_test);
                    self.scope_stack.pop();
                    self.local_env = saved_env;
                    return;
                }
            }
            "struct_item" | "enum_item" | "trait_item" | "type_item" | "const_item"
            | "static_item" => {
                if let Some(name_node) = node.child_by_field_name("name") {
                    let sym_name = self.text(name_node).to_string();
                    let sym_kind = match kind {
                        "struct_item" => SymKind::Struct,
                        "enum_item" => SymKind::Enum,
                        "trait_item" => SymKind::Trait,
                        "type_item" => SymKind::TypeAlias,
                        _ => SymKind::Const,
                    };
                    if kind == "type_item"
                        && let Some(ty_n) = node.child_by_field_name("type")
                    {
                        let target = last_ident(self.text(ty_n));
                        if !target.is_empty() {
                            self.facts.type_aliases.push((sym_name.clone(), target));
                        }
                    }
                    let idx = self.push_sym(
                        node,
                        RawSymbol {
                            name: sym_name.clone(),
                            parent: self.current_parent(),
                            kind: sym_kind,
                            signature: self.first_line_sig(node),
                            doc: self.preceding_doc(node),
                            start_line: node.start_position().row as u32 + 1,
                            end_line: node.end_position().row as u32 + 1,
                            exported: has_rust_pub(node),
                            is_test: in_test_mod,
                        },
                    );
                    if matches!(kind, "struct_item" | "enum_item") {
                        let line = node.start_position().row as u32 + 1;
                        for tr in extract_rust_derives(node, self.src) {
                            self.facts.refs.push(RawRef {
                                from_sym: Some(idx),
                                target_name: tr,
                                qualifier: None,
                                kind: EdgeKind::Implements,
                                line,
                            });
                        }
                    }
                    self.scope_stack.push(idx);
                    if kind == "trait_item" {
                        self.parent_stack.push(sym_name);
                        self.walk_rust_children(node, in_test_mod);
                        self.parent_stack.pop();
                    } else {
                        self.walk_rust_children(node, in_test_mod);
                    }
                    self.scope_stack.pop();
                    return;
                }
            }
            "macro_definition" => {
                if let Some(name_node) = node.child_by_field_name("name") {
                    self.push_sym(
                        node,
                        RawSymbol {
                            name: self.text(name_node).to_string(),
                            parent: self.current_parent(),
                            kind: SymKind::Macro,
                            signature: self.first_line_sig(node),
                            doc: self.preceding_doc(node),
                            start_line: node.start_position().row as u32 + 1,
                            end_line: node.end_position().row as u32 + 1,
                            exported: true,
                            is_test: in_test_mod,
                        },
                    );
                }
            }
            "mod_item" => {
                if let Some(name_node) = node.child_by_field_name("name") {
                    let name = self.text(name_node).to_string();
                    let is_test =
                        in_test_mod || name == "tests" || has_rust_cfg_test(node, self.src);
                    let idx = self.push_sym(
                        node,
                        RawSymbol {
                            name: name.clone(),
                            parent: self.current_parent(),
                            kind: SymKind::Module,
                            signature: self.first_line_sig(node),
                            doc: self.preceding_doc(node),
                            start_line: node.start_position().row as u32 + 1,
                            end_line: node.end_position().row as u32 + 1,
                            exported: has_rust_pub(node),
                            is_test,
                        },
                    );
                    self.scope_stack.push(idx);
                    self.parent_stack.push(name);
                    self.walk_rust_children(node, is_test);
                    self.parent_stack.pop();
                    self.scope_stack.pop();
                    return;
                }
            }
            "impl_item" => {
                let type_name = node
                    .child_by_field_name("type")
                    .map(|n| last_ident(self.text(n)))
                    .unwrap_or_default();
                let trait_name = node
                    .child_by_field_name("trait")
                    .map(|n| last_ident(self.text(n)));
                if let Some(tr) = trait_name
                    && !type_name.is_empty()
                {
                    self.push_ref(
                        tr,
                        Some(type_name.clone()),
                        EdgeKind::Implements,
                        node.start_position().row as u32 + 1,
                    );
                }
                if !type_name.is_empty() {
                    self.parent_stack.push(type_name);
                    self.walk_rust_children(node, in_test_mod);
                    self.parent_stack.pop();
                    return;
                }
            }
            "use_declaration" => {
                let text = self.text(node);
                let is_reexport = has_rust_pub(node);
                let cleaned = text
                    .trim_start_matches("pub")
                    .trim()
                    .trim_start_matches("use")
                    .trim()
                    .trim_end_matches(';')
                    .trim();
                let alias_pair = cleaned.split_once(" as ").and_then(|(lhs, rhs)| {
                    let orig = last_ident(lhs);
                    let alias = rhs.trim().to_string();
                    (!orig.is_empty() && !alias.is_empty() && alias != "_").then_some((alias, orig))
                });
                let names = extract_rust_use_names(cleaned);
                let path = cleaned.to_string();
                if let Some(pair) = alias_pair {
                    self.facts.type_aliases.push(pair);
                }
                self.facts.imports.push(RawImport {
                    path,
                    names,
                    is_reexport,
                    line: node.start_position().row as u32 + 1,
                });
                return;
            }
            "let_declaration" => {
                // E02: Track local variable types (`let x: Ty = ...` or `let x = make_foo()`).
                if let Some(pat) = node.child_by_field_name("pattern") {
                    let var = pat.utf8_text(self.src).unwrap_or("").trim().to_string();
                    if let Some(ty_n) = node.child_by_field_name("type") {
                        let ty = last_ident(self.text(ty_n));
                        if !ty.is_empty() {
                            self.local_env.insert(var, ty);
                        }
                    } else if let Some(val) = node.child_by_field_name("value")
                        && val.kind() == "call_expression"
                        && let Some(fn_n) = val.child_by_field_name("function")
                    {
                        let (callee, _) = split_callee(self.text(fn_n));
                        if !callee.is_empty() {
                            self.local_env.insert(var, format!("@ret:{callee}"));
                        }
                    }
                }
            }
            "call_expression" => {
                if let Some(func) = node.child_by_field_name("function") {
                    let raw = self.text(func).trim();
                    let (target, mut qual) = split_callee(raw);
                    if raw.contains('.') {
                        let recv = raw.rsplit_once('.').map(|(r, _)| r.trim()).unwrap_or("");
                        if let Some(inferred_ty) = self.local_env.get(recv) {
                            qual = Some(inferred_ty.clone());
                        }
                    } else if qual.as_deref() == Some("Self")
                        && let Some(parent_ty) = self.current_parent()
                    {
                        qual = Some(parent_ty);
                    }
                    self.push_ref(
                        target,
                        qual,
                        EdgeKind::Calls,
                        node.start_position().row as u32 + 1,
                    );
                }
            }
            "macro_invocation" => {
                if let Some(m) = node.child_by_field_name("macro") {
                    let (target, qual) = split_callee(self.text(m));
                    self.push_ref(
                        target,
                        qual,
                        EdgeKind::Calls,
                        node.start_position().row as u32 + 1,
                    );
                }
            }
            "type_identifier" => {
                let name = self.text(node);
                if name.len() > 1 && !is_rust_builtin_type(name) {
                    self.push_ref(
                        name.to_string(),
                        None,
                        EdgeKind::References,
                        node.start_position().row as u32 + 1,
                    );
                }
            }
            _ => {}
        }
        self.walk_rust_children(node, in_test_mod);
    }

    fn walk_rust_children(&mut self, node: Node, in_test_mod: bool) {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            self.walk_rust(child, in_test_mod);
        }
    }

    fn seed_rust_fn_env(&mut self, fn_node: Node) {
        let mut generic_bounds: HashMap<String, String> = HashMap::new();
        if let Some(tp) = fn_node.child_by_field_name("type_parameters") {
            let ttext = self.text(tp);
            for part in ttext.trim_matches(|c| c == '<' || c == '>').split(',') {
                if let Some((gvar, bound)) = part.split_once(':') {
                    let b = last_ident(bound.split('+').next().unwrap_or(bound));
                    if !b.is_empty() {
                        generic_bounds.insert(gvar.trim().to_string(), b);
                    }
                }
            }
        }
        if let Some(params) = fn_node.child_by_field_name("parameters") {
            let mut pc = params.walk();
            for p in params.children(&mut pc) {
                if p.kind() == "parameter"
                    && let Some(pat) = p.child_by_field_name("pattern")
                    && let Some(ty_n) = p.child_by_field_name("type")
                {
                    let var = self.text(pat).trim().to_string();
                    let raw_ty = last_ident(self.text(ty_n));
                    let resolved = generic_bounds.get(&raw_ty).cloned().unwrap_or(raw_ty);
                    if !var.is_empty() && !resolved.is_empty() {
                        self.local_env.insert(var, resolved);
                    }
                } else if p.kind() == "self_parameter"
                    && let Some(parent_ty) = self.current_parent()
                {
                    self.local_env.insert("self".to_string(), parent_ty);
                }
            }
        }
    }

    // -------------------------------------------------------------------------
    // Go
    // -------------------------------------------------------------------------
    fn walk_go(&mut self, node: Node) {
        match node.kind() {
            "function_declaration" => {
                if let Some(name_node) = node.child_by_field_name("name") {
                    let name = self.text(name_node).to_string();
                    let exported = name.chars().next().is_some_and(|c| c.is_uppercase());
                    let is_test = name.starts_with("Test") || name.starts_with("Benchmark");
                    let idx = self.push_sym(
                        node,
                        RawSymbol {
                            name,
                            parent: None,
                            kind: SymKind::Function,
                            signature: self.first_line_sig(node),
                            doc: self.preceding_doc(node),
                            start_line: node.start_position().row as u32 + 1,
                            end_line: node.end_position().row as u32 + 1,
                            exported,
                            is_test,
                        },
                    );
                    self.scope_stack.push(idx);
                    self.walk_go_children(node);
                    self.scope_stack.pop();
                    return;
                }
            }
            "method_declaration" => {
                if let Some(name_node) = node.child_by_field_name("name") {
                    let name = self.text(name_node).to_string();
                    let recv = node
                        .child_by_field_name("receiver")
                        .map(|r| extract_go_receiver_type(self.text(r)));
                    let exported = name.chars().next().is_some_and(|c| c.is_uppercase());
                    let idx = self.push_sym(
                        node,
                        RawSymbol {
                            name,
                            parent: recv,
                            kind: SymKind::Method,
                            signature: self.first_line_sig(node),
                            doc: self.preceding_doc(node),
                            start_line: node.start_position().row as u32 + 1,
                            end_line: node.end_position().row as u32 + 1,
                            exported,
                            is_test: false,
                        },
                    );
                    self.scope_stack.push(idx);
                    self.walk_go_children(node);
                    self.scope_stack.pop();
                    return;
                }
            }
            "type_spec" => {
                if let Some(name_node) = node.child_by_field_name("name") {
                    let name = self.text(name_node).to_string();
                    let exported = name.chars().next().is_some_and(|c| c.is_uppercase());
                    let sym_kind = match node.child_by_field_name("type").map(|t| t.kind()) {
                        Some("struct_type") => SymKind::Struct,
                        Some("interface_type") => SymKind::Interface,
                        _ => SymKind::TypeAlias,
                    };
                    let idx = self.push_sym(
                        node,
                        RawSymbol {
                            name,
                            parent: None,
                            kind: sym_kind,
                            signature: self.first_line_sig(node),
                            doc: self.preceding_doc(node),
                            start_line: node.start_position().row as u32 + 1,
                            end_line: node.end_position().row as u32 + 1,
                            exported,
                            is_test: false,
                        },
                    );
                    self.scope_stack.push(idx);
                    self.walk_go_children(node);
                    self.scope_stack.pop();
                    return;
                }
            }
            "import_spec" => {
                if let Some(path_node) = node.child_by_field_name("path") {
                    let path = self.text(path_node).trim_matches('"').to_string();
                    let pkg = path.rsplit('/').next().unwrap_or(&path).to_string();
                    self.facts.imports.push(RawImport {
                        path,
                        names: vec![pkg],
                        is_reexport: false,
                        line: node.start_position().row as u32 + 1,
                    });
                }
            }
            "call_expression" => {
                if let Some(func) = node.child_by_field_name("function") {
                    let (target, qual) = split_callee(self.text(func));
                    self.push_ref(
                        target,
                        qual,
                        EdgeKind::Calls,
                        node.start_position().row as u32 + 1,
                    );
                }
            }
            "type_identifier" => {
                let name = self.text(node);
                if name.len() > 1 && !is_go_builtin_type(name) {
                    self.push_ref(
                        name.to_string(),
                        None,
                        EdgeKind::References,
                        node.start_position().row as u32 + 1,
                    );
                }
            }
            _ => {}
        }
        self.walk_go_children(node);
    }

    fn walk_go_children(&mut self, node: Node) {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            self.walk_go(child);
        }
    }

    // -------------------------------------------------------------------------
    // TypeScript / TSX / JavaScript
    // -------------------------------------------------------------------------
    fn walk_js_ts(&mut self, node: Node) {
        let kind = node.kind();
        match kind {
            "function_declaration" | "generator_function_declaration" => {
                if let Some(name_node) = node.child_by_field_name("name") {
                    let name = self.text(name_node).to_string();
                    let exported = is_js_exported(node);
                    let idx = self.push_sym(
                        node,
                        RawSymbol {
                            name,
                            parent: self.current_parent(),
                            kind: SymKind::Function,
                            signature: self.first_line_sig(node),
                            doc: self.preceding_doc(node),
                            start_line: node.start_position().row as u32 + 1,
                            end_line: node.end_position().row as u32 + 1,
                            exported,
                            is_test: false,
                        },
                    );
                    self.scope_stack.push(idx);
                    self.walk_js_ts_children(node);
                    self.scope_stack.pop();
                    return;
                }
            }
            "method_definition" => {
                if let Some(name_node) = node.child_by_field_name("name") {
                    let idx = self.push_sym(
                        node,
                        RawSymbol {
                            name: self.text(name_node).to_string(),
                            parent: self.current_parent(),
                            kind: SymKind::Method,
                            signature: self.first_line_sig(node),
                            doc: self.preceding_doc(node),
                            start_line: node.start_position().row as u32 + 1,
                            end_line: node.end_position().row as u32 + 1,
                            exported: true,
                            is_test: false,
                        },
                    );
                    self.scope_stack.push(idx);
                    self.walk_js_ts_children(node);
                    self.scope_stack.pop();
                    return;
                }
            }
            "class_declaration" | "abstract_class_declaration" => {
                if let Some(name_node) = node.child_by_field_name("name") {
                    let name = self.text(name_node).to_string();
                    let idx = self.push_sym(
                        node,
                        RawSymbol {
                            name: name.clone(),
                            parent: self.current_parent(),
                            kind: SymKind::Class,
                            signature: self.first_line_sig(node),
                            doc: self.preceding_doc(node),
                            start_line: node.start_position().row as u32 + 1,
                            end_line: node.end_position().row as u32 + 1,
                            exported: is_js_exported(node),
                            is_test: false,
                        },
                    );
                    self.scope_stack.push(idx);
                    self.parent_stack.push(name);
                    self.walk_js_ts_children(node);
                    self.parent_stack.pop();
                    self.scope_stack.pop();
                    return;
                }
            }
            "interface_declaration" | "type_alias_declaration" | "enum_declaration" => {
                if let Some(name_node) = node.child_by_field_name("name") {
                    let sym_kind = match kind {
                        "interface_declaration" => SymKind::Interface,
                        "enum_declaration" => SymKind::Enum,
                        _ => SymKind::TypeAlias,
                    };
                    self.push_sym(
                        node,
                        RawSymbol {
                            name: self.text(name_node).to_string(),
                            parent: self.current_parent(),
                            kind: sym_kind,
                            signature: self.first_line_sig(node),
                            doc: self.preceding_doc(node),
                            start_line: node.start_position().row as u32 + 1,
                            end_line: node.end_position().row as u32 + 1,
                            exported: is_js_exported(node),
                            is_test: false,
                        },
                    );
                }
            }
            "variable_declarator" => {
                if let Some(name_node) = node.child_by_field_name("name")
                    && let Some(val) = node.child_by_field_name("value")
                    && matches!(val.kind(), "arrow_function" | "function_expression")
                {
                    let exported = node.parent().is_some_and(is_js_exported);
                    let idx = self.push_sym(
                        node,
                        RawSymbol {
                            name: self.text(name_node).to_string(),
                            parent: self.current_parent(),
                            kind: SymKind::Function,
                            signature: self.first_line_sig(node),
                            doc: node
                                .parent()
                                .map(|p| self.preceding_doc(p))
                                .unwrap_or_default(),
                            start_line: node.start_position().row as u32 + 1,
                            end_line: node.end_position().row as u32 + 1,
                            exported,
                            is_test: false,
                        },
                    );
                    self.scope_stack.push(idx);
                    self.walk_js_ts_children(val);
                    self.scope_stack.pop();
                    return;
                }
            }
            "import_statement" | "export_statement"
                if let Some(source) = node.child_by_field_name("source") =>
            {
                let source = self.text(source).trim_matches(['"', '\'']).to_owned();
                let mut names = Vec::new();
                collect_js_import_names(node, self.src, &mut names);
                self.facts.imports.push(RawImport {
                    path: source,
                    names,
                    is_reexport: node.kind() == "export_statement",
                    line: node.start_position().row as u32 + 1,
                });
            }
            "call_expression" => {
                if let Some(func) = node.child_by_field_name("function") {
                    let (target, qual) = split_callee(self.text(func));
                    self.push_ref(
                        target,
                        qual,
                        EdgeKind::Calls,
                        node.start_position().row as u32 + 1,
                    );
                }
            }
            _ => {}
        }
        self.walk_js_ts_children(node);
    }

    fn walk_js_ts_children(&mut self, node: Node) {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            self.walk_js_ts(child);
        }
    }

    // -------------------------------------------------------------------------
    // Python
    // -------------------------------------------------------------------------
    fn walk_python(&mut self, node: Node) {
        match node.kind() {
            "function_definition" => {
                if let Some(name_node) = node.child_by_field_name("name") {
                    let name = self.text(name_node).to_string();
                    let exported = !name.starts_with('_');
                    let is_test = name.starts_with("test_");
                    let sym_kind = if self.parent_stack.is_empty() {
                        SymKind::Function
                    } else {
                        SymKind::Method
                    };
                    let idx = self.push_sym(
                        node,
                        RawSymbol {
                            name,
                            parent: self.current_parent(),
                            kind: sym_kind,
                            signature: self.first_line_sig(node),
                            doc: self.preceding_doc(node),
                            start_line: node.start_position().row as u32 + 1,
                            end_line: node.end_position().row as u32 + 1,
                            exported,
                            is_test,
                        },
                    );
                    self.scope_stack.push(idx);
                    self.walk_python_children(node);
                    self.scope_stack.pop();
                    return;
                }
            }
            "class_definition" => {
                if let Some(name_node) = node.child_by_field_name("name") {
                    let name = self.text(name_node).to_string();
                    let exported = !name.starts_with('_');
                    let idx = self.push_sym(
                        node,
                        RawSymbol {
                            name: name.clone(),
                            parent: self.current_parent(),
                            kind: SymKind::Class,
                            signature: self.first_line_sig(node),
                            doc: self.preceding_doc(node),
                            start_line: node.start_position().row as u32 + 1,
                            end_line: node.end_position().row as u32 + 1,
                            exported,
                            is_test: name.starts_with("Test"),
                        },
                    );
                    self.scope_stack.push(idx);
                    self.parent_stack.push(name);
                    self.walk_python_children(node);
                    self.parent_stack.pop();
                    self.scope_stack.pop();
                    return;
                }
            }
            "import_statement" | "import_from_statement" => {
                let text = self.text(node).to_string();
                self.facts.imports.push(RawImport {
                    path: text.clone(),
                    names: text
                        .split(|c: char| !c.is_alphanumeric() && c != '_')
                        .filter(|s| !s.is_empty() && !matches!(*s, "from" | "import" | "as"))
                        .map(String::from)
                        .collect(),
                    is_reexport: false,
                    line: node.start_position().row as u32 + 1,
                });
            }
            "call" => {
                if let Some(func) = node.child_by_field_name("function") {
                    let (target, qual) = split_callee(self.text(func));
                    self.push_ref(
                        target,
                        qual,
                        EdgeKind::Calls,
                        node.start_position().row as u32 + 1,
                    );
                }
            }
            _ => {}
        }
        self.walk_python_children(node);
    }

    fn walk_python_children(&mut self, node: Node) {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            self.walk_python(child);
        }
    }

    // -------------------------------------------------------------------------
    // Elixir
    // -------------------------------------------------------------------------
    fn walk_elixir(&mut self, node: Node) {
        if node.kind() == "call"
            && let Some(target_node) = node.child_by_field_name("target")
        {
            let target_text = self.text(target_node);
            match target_text {
                "defmodule" | "defprotocol" | "defimpl" => {
                    let name = first_elixir_arg_name(node, self.src);
                    if !name.is_empty() {
                        let sym_kind = match target_text {
                            "defprotocol" => SymKind::Trait,
                            _ => SymKind::Module,
                        };
                        let idx = self.push_sym(
                            node,
                            RawSymbol {
                                name: name.clone(),
                                parent: self.current_parent(),
                                kind: sym_kind,
                                signature: self.first_line_sig(node),
                                doc: self.preceding_doc(node),
                                start_line: node.start_position().row as u32 + 1,
                                end_line: node.end_position().row as u32 + 1,
                                exported: true,
                                is_test: name.ends_with("Test"),
                            },
                        );
                        self.scope_stack.push(idx);
                        self.parent_stack.push(name);
                        self.walk_elixir_children(node);
                        self.parent_stack.pop();
                        self.scope_stack.pop();
                        return;
                    }
                }
                "def" | "defp" | "defmacro" | "defmacrop" => {
                    let name = first_elixir_fn_name(node, self.src);
                    if !name.is_empty() {
                        let sym_kind = if target_text.starts_with("defmacro") {
                            SymKind::Macro
                        } else if self.parent_stack.is_empty() {
                            SymKind::Function
                        } else {
                            SymKind::Method
                        };
                        let idx = self.push_sym(
                            node,
                            RawSymbol {
                                name,
                                parent: self.current_parent(),
                                kind: sym_kind,
                                signature: self.first_line_sig(node),
                                doc: self.preceding_doc(node),
                                start_line: node.start_position().row as u32 + 1,
                                end_line: node.end_position().row as u32 + 1,
                                exported: matches!(target_text, "def" | "defmacro"),
                                is_test: false,
                            },
                        );
                        self.scope_stack.push(idx);
                        self.walk_elixir_children(node);
                        self.scope_stack.pop();
                        return;
                    }
                }
                "alias" | "import" | "use" | "require" => {
                    let arg = first_elixir_arg_name(node, self.src);
                    if !arg.is_empty() {
                        let short = arg.rsplit('.').next().unwrap_or(&arg).to_string();
                        self.facts.imports.push(RawImport {
                            path: arg,
                            names: vec![short],
                            is_reexport: false,
                            line: node.start_position().row as u32 + 1,
                        });
                    }
                }
                _ => {
                    let (target, qual) = split_callee(target_text);
                    if !matches!(
                        target.as_str(),
                        "if" | "unless"
                            | "case"
                            | "cond"
                            | "with"
                            | "for"
                            | "fn"
                            | "raise"
                            | "test"
                    ) {
                        self.push_ref(
                            target,
                            qual,
                            EdgeKind::Calls,
                            node.start_position().row as u32 + 1,
                        );
                    }
                }
            }
        }
        self.walk_elixir_children(node);
    }

    fn walk_elixir_children(&mut self, node: Node) {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            self.walk_elixir(child);
        }
    }

    // -------------------------------------------------------------------------
    // Blood
    // -------------------------------------------------------------------------
    fn walk_blood(&mut self, node: Node) {
        let line = node.start_position().row as u32 + 1;
        match node.kind() {
            "fn_item" | "struct_item" | "enum_item" | "trait_item" | "service_item"
            | "layer_item" | "bundle_item" | "type_item" | "const_item" => {
                self.walk_blood_item(node);
                return;
            }
            "namespace_item" => {
                let name = dotted_name(node, self.src);
                self.push_blood_sym(node, name, None, SymKind::Module, false);
                return;
            }
            "test_item" => {
                let name = node
                    .child_by_field_name("name")
                    .map(|n| self.text(n).trim_matches('"').to_string())
                    .unwrap_or_default();
                if !name.is_empty() {
                    let idx = self.push_blood_sym(node, name, None, SymKind::Function, true);
                    self.walk_blood_body(node, idx, None);
                    return;
                }
            }
            "impl_item" => {
                let ty = node
                    .child_by_field_name("type")
                    .map(|n| blood_last_ident(self.text(n)))
                    .unwrap_or_default();
                if !ty.is_empty() {
                    if let Some(tr) = node.child_by_field_name("trait") {
                        let tr = blood_last_ident(self.text(tr));
                        self.push_ref(tr, Some(ty.clone()), EdgeKind::Implements, line);
                    }
                    self.parent_stack.push(ty);
                    self.walk_blood_children(node);
                    self.parent_stack.pop();
                    return;
                }
            }
            "let_statement" => {
                // The value still sees the old binding: `let b = b.total()`.
                self.walk_blood_children(node);
                if let Some(pat) = node.child_by_field_name("pattern") {
                    let var = self.text(pat).trim().to_string();
                    let ty = match node.child_by_field_name("type") {
                        Some(ty) => Some(blood_last_ident(self.text(ty))),
                        None => node
                            .child_by_field_name("value")
                            .and_then(|v| self.blood_value_type(v)),
                    };
                    match ty {
                        Some(ty) if !ty.is_empty() => self.local_env.insert(var, ty),
                        // Shadowing with an unknown type must not keep the old one.
                        _ => self.local_env.remove(&var),
                    };
                }
                return;
            }
            "call_expr" | "generic_call_expr" => {
                if let Some(func) = node.child_by_field_name("function") {
                    let raw = self.text(func).trim();
                    // `.Some(x)` builds a variant of an inferred enum: there is no name to resolve.
                    if !raw.starts_with('.') {
                        let (target, qual) = self.blood_callee(raw);
                        self.push_ref(target, qual, EdgeKind::Calls, line);
                    }
                }
            }
            "construct_expr" => {
                if let Some(head) = node.named_child(0)
                    && head.kind() == "path"
                {
                    let (name, qual) = split_callee(self.text(head));
                    self.push_blood_type_ref(name, qual, line);
                }
            }
            "type_path" => {
                let (name, qual) = split_callee(strip_type_args(self.text(node)));
                self.push_blood_type_ref(name, qual, line);
            }
            "needs_clause" | "fails_clause" => {
                let text = self.text(node);
                let list = text.split_once(char::is_whitespace).map_or("", |(_, l)| l);
                let paths: Vec<String> = list
                    .split(|c: char| c == ',' || c == '{' || c == '}' || c.is_whitespace())
                    .filter(|p| !p.is_empty())
                    .map(str::to_string)
                    .collect();
                for path in paths {
                    let (name, qual) = split_callee(&path);
                    self.push_blood_type_ref(name, qual, line);
                }
                return;
            }
            _ => {}
        }
        self.walk_blood_children(node);
    }

    fn walk_blood_children(&mut self, node: Node) {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            self.walk_blood(child);
        }
    }

    /// Walk a definition's children with it as the enclosing symbol and a fresh variable scope.
    fn walk_blood_body(&mut self, node: Node, idx: u32, parent: Option<String>) {
        let saved_env = std::mem::take(&mut self.local_env);
        self.seed_blood_params(node, parent.as_deref());
        self.scope_stack.push(idx);
        self.walk_blood_children(node);
        self.scope_stack.pop();
        self.local_env = saved_env;
    }

    fn walk_blood_item(&mut self, node: Node) {
        let kind = node.kind();
        let full = dotted_name(node, self.src);
        // `fn Line.total` is a method of `Line`; members of traits and services use the enclosing type.
        let (parent, name) = match full.rsplit_once('.') {
            Some((owner, name)) => (Some(blood_last_ident(owner)), name.to_string()),
            None => (self.current_parent(), full),
        };
        if name.is_empty() {
            self.walk_blood_children(node);
            return;
        }
        let sym_kind = match kind {
            "fn_item" if parent.is_some() => SymKind::Method,
            "fn_item" => SymKind::Function,
            "struct_item" => SymKind::Struct,
            "enum_item" => SymKind::Enum,
            "trait_item" => SymKind::Trait,
            "service_item" => SymKind::Interface,
            "layer_item" => SymKind::Class,
            "type_item" => SymKind::TypeAlias,
            _ => SymKind::Const,
        };
        match kind {
            "fn_item" => {
                if let Some(ret) = node.child_by_field_name("return") {
                    let ret = blood_last_ident(self.text(ret));
                    if !ret.is_empty() && !is_blood_builtin_type(&ret) {
                        self.facts.fn_return_types.push((name.clone(), ret));
                    }
                }
            }
            "type_item" => {
                if let Some(value) = node.child_by_field_name("value") {
                    let target = blood_last_ident(self.text(value));
                    if !target.is_empty() && !is_blood_builtin_type(&target) {
                        self.facts.type_aliases.push((name.clone(), target));
                    }
                }
            }
            _ => {}
        }

        let line = node.start_position().row as u32 + 1;
        let idx = self.push_blood_sym(node, name.clone(), parent.clone(), sym_kind, false);
        self.scope_stack.push(idx);
        for derived in blood_derives(node, self.src) {
            self.push_ref(derived, None, EdgeKind::Implements, line);
        }
        if kind == "layer_item" {
            let mut cursor = node.walk();
            let services: Vec<String> = node
                .children_by_field_name("service", &mut cursor)
                .map(|n| blood_last_ident(self.text(n)))
                .collect();
            for service in services {
                self.push_ref(service, None, EdgeKind::Implements, line);
            }
        }
        self.scope_stack.pop();

        let is_container = matches!(kind, "trait_item" | "service_item" | "layer_item");
        if is_container {
            self.parent_stack.push(name);
        }
        self.walk_blood_body(node, idx, parent);
        if is_container {
            self.parent_stack.pop();
        }
    }

    fn push_blood_sym(
        &mut self,
        node: Node,
        name: String,
        parent: Option<String>,
        kind: SymKind,
        is_test: bool,
    ) -> u32 {
        // Items are public unless marked `priv`.
        let mut cursor = node.walk();
        let private = node
            .children(&mut cursor)
            .any(|c| c.kind() == "visibility" && self.text(c) == "priv");
        // Attributes, and comments between them and the item, are part of the item's node.
        let mut start = node.start_byte();
        let mut doc: Vec<&str> = Vec::new();
        for child in node.children(&mut cursor) {
            if child.kind().contains("comment") {
                doc.push(self.text(child).trim());
            } else if child.kind() != "attribute" {
                start = child.start_byte();
                break;
            }
        }
        let before = self.preceding_doc(node);
        if !before.is_empty() {
            doc.insert(0, &before);
        }
        let doc = doc.join("\n");
        let head = std::str::from_utf8(&self.src[start..node.end_byte()]).unwrap_or("");
        let sym = RawSymbol {
            name,
            parent,
            kind,
            signature: first_line(head),
            doc,
            start_line: node.start_position().row as u32 + 1,
            end_line: node.end_position().row as u32 + 1,
            exported: !private && !is_test,
            is_test,
        };
        self.push_sym(node, sym)
    }

    fn push_blood_type_ref(&mut self, name: String, qualifier: Option<String>, line: u32) {
        if name.len() > 1 && !is_blood_builtin_type(&name) {
            self.push_ref(name, qualifier, EdgeKind::References, line);
        }
    }

    /// Split a callee and replace a variable receiver with its type when that is known.
    fn blood_callee(&self, raw: &str) -> (String, Option<String>) {
        let (target, qual) = split_callee(raw);
        let Some((recv, _)) = raw.rsplit_once('.') else {
            return (target, qual);
        };
        let recv = recv.trim();
        if recv == "Self" {
            return (target, self.current_parent());
        }
        match self.local_env.get(recv) {
            Some(ty) => (target, Some(ty.clone())),
            None => (target, qual),
        }
    }

    /// Type of a `let` value: `Line { .. }`, `Line.new(..)`, or `make_line(..)` via its return type.
    fn blood_value_type(&self, value: Node) -> Option<String> {
        match value.kind() {
            "construct_expr" => {
                let head = value.named_child(0).filter(|h| h.kind() == "path")?;
                Some(blood_last_ident(self.text(head)))
            }
            "question_expr" => self.blood_value_type(value.named_child(0)?),
            "call_expr" | "generic_call_expr" => {
                let func = value.child_by_field_name("function")?;
                let raw = self.text(func);
                if raw.starts_with('.') {
                    return None;
                }
                let (callee, qual) = split_callee(raw);
                let constructor =
                    callee == "new" || callee == "open" || callee.starts_with("from_");
                match qual {
                    Some(q) if constructor && q.starts_with(char::is_uppercase) => Some(q),
                    _ => Some(format!("@ret:{callee}")),
                }
            }
            _ => None,
        }
    }

    fn seed_blood_params(&mut self, node: Node, parent: Option<&str>) {
        let Some(params) = node.child_by_field_name("parameters") else {
            return;
        };
        let mut cursor = params.walk();
        for param in params.children(&mut cursor) {
            if param.kind() == "parameter"
                && let Some(name) = param.child_by_field_name("name")
                && let Some(ty) = param.child_by_field_name("type")
            {
                let mut ty = blood_last_ident(self.text(ty));
                if ty == "Self"
                    && let Some(parent) = parent
                {
                    ty = parent.to_string();
                }
                if !ty.is_empty() {
                    self.local_env.insert(self.text(name).to_string(), ty);
                }
            }
        }
    }
}

// -----------------------------------------------------------------------------
// Small language helpers
// -----------------------------------------------------------------------------

/// The first line of an item without its `{`, cut to 200 bytes.
fn first_line(s: &str) -> String {
    let line = s.lines().next().unwrap_or("").trim();
    let trimmed = line.trim_end_matches('{').trim();
    if trimmed.len() > 200 {
        let cut = trimmed.floor_char_boundary(197);
        format!("{}...", &trimmed[..cut])
    } else {
        trimmed.to_string()
    }
}

/// Join an item's `name` field, which Blood splits into segments (`fn Line.total`).
fn dotted_name(node: Node, src: &[u8]) -> String {
    let mut cursor = node.walk();
    let from_field: String = node
        .children_by_field_name("name", &mut cursor)
        .filter_map(|n| n.utf8_text(src).ok())
        .collect();
    if !from_field.is_empty() {
        return from_field.replace("r#", "");
    }
    // `namespace a.b` has no field name.
    let text = node.utf8_text(src).unwrap_or("");
    let rest = text.split_once(char::is_whitespace).map_or("", |(_, r)| r);
    rest.trim().trim_end_matches(';').trim().to_string()
}

fn strip_type_args(s: &str) -> &str {
    s.split('<').next().unwrap_or(s).trim()
}

/// Last segment of a Blood type or path: `view shop.Line<T>` -> `Line`.
fn blood_last_ident(s: &str) -> String {
    let mut base = strip_type_args(s);
    for prefix in ["view ", "dyn ", "mut ", "move "] {
        base = base.strip_prefix(prefix).unwrap_or(base).trim_start();
    }
    let last = base.rsplit('.').next().unwrap_or(base).trim();
    if last.chars().all(|c| c.is_alphanumeric() || c == '_') {
        last.to_string()
    } else {
        String::new()
    }
}

/// Traits named in an item's `@derive(...)` attributes.
fn blood_derives(node: Node, src: &[u8]) -> Vec<String> {
    let mut cursor = node.walk();
    node.children(&mut cursor)
        .filter(|c| c.kind() == "attribute")
        .filter_map(|c| {
            let text = c.utf8_text(src).ok()?;
            text.strip_prefix("@derive(")?.strip_suffix(')')
        })
        .flat_map(|list| list.split(','))
        .map(blood_last_ident)
        .filter(|name| !name.is_empty())
        .collect()
}

fn is_blood_builtin_type(name: &str) -> bool {
    matches!(
        name,
        "bool"
            | "str"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "i8"
            | "i16"
            | "i32"
            | "i64"
            | "f16"
            | "f32"
            | "f64"
            | "Vec"
            | "Option"
            | "Result"
            | "Box"
            | "Map"
            | "Set"
            | "Self"
    )
}

fn has_rust_pub(node: Node) -> bool {
    let mut cursor = node.walk();
    node.children(&mut cursor)
        .any(|c| c.kind() == "visibility_modifier")
}

fn has_rust_test_attr(node: Node, src: &[u8]) -> bool {
    let mut cur = node.prev_sibling();
    while let Some(prev) = cur {
        if prev.kind() == "attribute_item" {
            let t = prev.utf8_text(src).unwrap_or("");
            if t.contains("test") {
                return true;
            }
            cur = prev.prev_sibling();
        } else {
            break;
        }
    }
    false
}

fn has_rust_cfg_test(node: Node, src: &[u8]) -> bool {
    let mut cur = node.prev_sibling();
    while let Some(prev) = cur {
        if prev.kind() == "attribute_item" {
            let t = prev.utf8_text(src).unwrap_or("");
            if t.contains("cfg(test)") {
                return true;
            }
            cur = prev.prev_sibling();
        } else {
            break;
        }
    }
    false
}

fn extract_rust_use_names(use_path: &str) -> Vec<String> {
    if let Some(brace_start) = use_path.find('{')
        && let Some(brace_end) = use_path.rfind('}')
    {
        return use_path[brace_start + 1..brace_end]
            .split(',')
            .filter_map(|part| {
                let name = part
                    .split(" as ")
                    .last()?
                    .trim()
                    .rsplit("::")
                    .next()?
                    .trim();
                (!name.is_empty() && name != "*" && name != "self").then(|| name.to_string())
            })
            .collect();
    }
    let last = use_path
        .split(" as ")
        .last()
        .unwrap_or(use_path)
        .rsplit("::")
        .next()
        .unwrap_or("")
        .trim();
    if !last.is_empty() && last != "*" {
        vec![last.to_string()]
    } else {
        Vec::new()
    }
}

fn last_ident(s: &str) -> String {
    let base = s.split('<').next().unwrap_or(s).trim();
    base.rsplit("::")
        .next()
        .unwrap_or(base)
        .trim_start_matches('&')
        .trim_start_matches("mut ")
        .trim()
        .to_string()
}

fn split_callee(s: &str) -> (String, Option<String>) {
    let trimmed = s.trim();
    if let Some((q, name)) = trimmed.rsplit_once("::") {
        let target = name.split('<').next().unwrap_or(name).trim().to_string();
        return (target, Some(last_ident(q)));
    }
    if let Some((q, name)) = trimmed.rsplit_once('.') {
        let target = name.split('<').next().unwrap_or(name).trim().to_string();
        let qual = q.rsplit(['.', '(', ' ']).next().unwrap_or(q).trim();
        let qual_opt =
            (!qual.is_empty() && qual != "self" && qual != "this").then(|| qual.to_string());
        return (target, qual_opt);
    }
    (
        trimmed
            .split('<')
            .next()
            .unwrap_or(trimmed)
            .trim()
            .to_string(),
        None,
    )
}

fn is_rust_builtin_type(name: &str) -> bool {
    matches!(
        name,
        "u8" | "u16"
            | "u32"
            | "u64"
            | "u128"
            | "usize"
            | "i8"
            | "i16"
            | "i32"
            | "i64"
            | "i128"
            | "isize"
            | "f32"
            | "f64"
            | "bool"
            | "char"
            | "str"
            | "String"
            | "Vec"
            | "Option"
            | "Result"
            | "Box"
            | "Arc"
            | "Rc"
            | "Self"
            | "HashMap"
            | "HashSet"
            | "BTreeMap"
            | "Path"
            | "PathBuf"
    )
}

fn is_go_builtin_type(name: &str) -> bool {
    matches!(
        name,
        "string"
            | "int"
            | "int8"
            | "int16"
            | "int32"
            | "int64"
            | "uint"
            | "uint8"
            | "uint16"
            | "uint32"
            | "uint64"
            | "uintptr"
            | "float32"
            | "float64"
            | "bool"
            | "byte"
            | "rune"
            | "error"
            | "any"
    )
}

fn extract_go_receiver_type(recv: &str) -> String {
    let inner = recv.trim().trim_start_matches('(').trim_end_matches(')');
    let last = inner.split_whitespace().last().unwrap_or(inner);
    last.trim_start_matches('*')
        .split('[')
        .next()
        .unwrap_or(last)
        .to_string()
}

fn is_js_exported(node: Node) -> bool {
    node.parent()
        .is_some_and(|p| p.kind() == "export_statement")
}

fn collect_js_import_names(node: Node, src: &[u8], out: &mut Vec<String>) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        match child.kind() {
            "identifier" => {
                let t = child.utf8_text(src).unwrap_or("");
                if !t.is_empty() {
                    out.push(t.to_string());
                }
            }
            "import_specifier" => {
                if let Some(n) = child.child_by_field_name("name") {
                    let t = n.utf8_text(src).unwrap_or("");
                    if !t.is_empty() {
                        out.push(t.to_string());
                    }
                }
            }
            "import_clause" | "named_imports" | "namespace_import" => {
                collect_js_import_names(child, src, out);
            }
            _ => {}
        }
    }
}

fn first_elixir_arg_name(call_node: Node, src: &[u8]) -> String {
    let mut cursor = call_node.walk();
    for child in call_node.children(&mut cursor) {
        if child.kind() == "arguments" {
            let mut ac = child.walk();
            if let Some(first) = child.named_children(&mut ac).next() {
                return first
                    .utf8_text(src)
                    .unwrap_or("")
                    .split(',')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_string();
            }
        }
    }
    String::new()
}

fn first_elixir_fn_name(call_node: Node, src: &[u8]) -> String {
    let arg = first_elixir_arg_name(call_node, src);
    // e.g. `foo(a, b) when ...` -> `foo`
    arg.split(['(', ' ', ','])
        .next()
        .unwrap_or("")
        .trim()
        .to_string()
}

/// Extract trait names from preceding `#[derive(TraitA, TraitB)]` attributes on a Rust item.
fn extract_rust_derives(node: Node, src: &[u8]) -> Vec<String> {
    let mut traits = Vec::new();
    let mut cur = node.prev_sibling();
    while let Some(prev) = cur {
        if prev.kind() == "attribute_item" {
            let t = prev.utf8_text(src).unwrap_or("");
            if let Some(rest) = t.split("derive(").nth(1)
                && let Some(inner) = rest.split(')').next()
            {
                for part in inner.split(',') {
                    let tr = last_ident(part);
                    if !tr.is_empty() {
                        traits.push(tr);
                    }
                }
            }
            cur = prev.prev_sibling();
        } else {
            break;
        }
    }
    traits
}

/// Lightweight in-file `macro_rules!` expander for simple `($x:ident|ty|expr) => { ... }` rules.
fn expand_rust_macro_rules(src: &str) -> Option<String> {
    let bytes = src.as_bytes();
    let tree = parse_with_tls(Lang::Rust, bytes)?;
    let root = tree.root_node();

    let mut macros: HashMap<String, (String, String)> = HashMap::new();
    let mut cursor = root.walk();
    for child in root.children(&mut cursor) {
        if child.kind() == "macro_definition"
            && let Some(name_n) = child.child_by_field_name("name")
        {
            let mname = name_n.utf8_text(bytes).unwrap_or("").to_string();
            let full = child.utf8_text(bytes).unwrap_or("");
            if let Some(arrow) = full.find("=>") {
                let lhs = &full[..arrow];
                let rhs = &full[arrow + 2..];
                if let Some(dollar) = lhs.find('$') {
                    let param: String = lhs[dollar + 1..]
                        .chars()
                        .take_while(|c| c.is_alphanumeric() || *c == '_')
                        .collect();
                    if let Some(b_start) = rhs.find('{')
                        && let Some(b_end) = rhs.rfind('}')
                        && b_end > b_start
                    {
                        let inner = rhs[b_start + 1..b_end].trim();
                        let body = inner
                            .rsplit_once('}')
                            .map(|(before, _)| before.trim())
                            .unwrap_or(inner)
                            .to_string();
                        if !param.is_empty() && !body.is_empty() {
                            macros.insert(mname, (param, body));
                        }
                    }
                }
            }
        }
    }
    if macros.is_empty() {
        return None;
    }

    let mut replacements: Vec<(usize, usize, String)> = Vec::new();
    collect_rust_macro_invocations(root, bytes, &macros, &mut replacements);
    if replacements.is_empty() {
        return None;
    }
    replacements.sort_unstable_by_key(|item| std::cmp::Reverse(item.0));
    let mut expanded = src.to_string();
    for (s, e, rep) in replacements {
        if e <= expanded.len()
            && s <= e
            && expanded.is_char_boundary(s)
            && expanded.is_char_boundary(e)
        {
            expanded.replace_range(s..e, &rep);
        }
    }
    Some(expanded)
}

fn collect_rust_macro_invocations(
    node: Node,
    bytes: &[u8],
    macros: &HashMap<String, (String, String)>,
    out: &mut Vec<(usize, usize, String)>,
) {
    if node.kind() == "macro_invocation"
        && let Some(m) = node.child_by_field_name("macro")
    {
        let mname = m.utf8_text(bytes).unwrap_or("");
        if let Some((param, body)) = macros.get(mname) {
            let full = node.utf8_text(bytes).unwrap_or("");
            if let Some(open) = full.find('(')
                && let Some(close) = full.rfind(')')
                && close > open
            {
                let arg = full[open + 1..close].trim();
                let replaced = body.replace(&format!("${param}"), arg);
                out.push((node.start_byte(), node.end_byte(), replaced));
                return;
            }
        }
    }
    let mut c = node.walk();
    for child in node.children(&mut c) {
        collect_rust_macro_invocations(child, bytes, macros, out);
    }
}
