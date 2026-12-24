//! Index of the functions and tests of one Rust source file, with byte ranges.

use std::ops::Range;

use anyhow::{Context, Result};
use proc_macro2::{TokenStream, TokenTree};
use quote::ToTokens;
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::{
    Attribute, Block, ImplItem, Item, ItemFn, Meta, MetaList, Signature, Token, TraitItem, UseTree,
};

#[derive(Debug, Clone)]
pub struct Function {
    /// Module path, impl header and name: the same function keeps it across versions.
    pub key: String,
    /// Short name for reports, such as `Reader::open`.
    pub label: String,
    pub signature: String,
    pub body_tokens: String,
    /// The block with its braces.
    pub body: Range<usize>,
    pub line: usize,
    pub is_const: bool,
    /// Attributes other than `cfg`, which is part of the key.
    pub attributes: String,
    /// A function outside any impl or trait, at the top of its file, with its whole text.
    pub free: Option<Range<usize>>,
}

#[derive(Debug, Default)]
pub struct FileIndex {
    pub functions: Vec<Function>,
    pub tests: Vec<Test>,
    /// Non-function items outside tests.
    pub items: Vec<Other>,
    /// Imports at the top of the file.
    pub imports: Vec<Import>,
}

#[derive(Debug)]
pub struct Other {
    pub label: String,
    pub tokens: String,
    /// Name and text of a `const` at the top of its file.
    pub constant: Option<(String, Range<usize>)>,
}

/// One imported name, whatever the grouping of its `use`.
#[derive(Debug, PartialEq, Eq)]
pub struct Import {
    /// `*` for a glob.
    pub name: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Test {
    /// Inline modules and name, such as `tests::reads_a_row`.
    pub path: String,
    /// Attributes, signature and body.
    pub tokens: String,
}

/// `source` must not start with a byte order mark: syn drops it, which shifts every range.
pub fn index(source: &str) -> Result<FileIndex> {
    let file = syn::parse_file(source).context("not parseable as Rust")?;
    let mut out = FileIndex::default();
    if !file.attrs.is_empty() {
        out.other("file attributes".to_string(), attribute_tokens(&file.attrs));
    }
    walk(&file.items, "", &mut out);
    Ok(out)
}

fn walk(items: &[Item], module: &str, out: &mut FileIndex) {
    for item in items {
        match item {
            Item::Fn(f) if is_test(&f.attrs) => out.tests.push(test(f, module)),
            Item::Fn(f) => {
                push_method(out, module, "", "", &f.attrs, &f.sig, &f.block);
                if let Some(function) = out.functions.last_mut() {
                    if module.is_empty() && function.body == f.block.span().byte_range() {
                        function.free = Some(f.span().byte_range());
                    }
                }
            }
            Item::Mod(m) => {
                let Some((_, inner)) = &m.content else {
                    out.other(format!("mod {}", m.ident), tokens(m));
                    continue;
                };
                if is_cfg_test(&m.attrs) {
                    collect_tests(inner, &format!("{module}{}::", m.ident), &mut out.tests);
                } else {
                    walk(inner, &format!("{module}{}::", m.ident), out);
                }
            }
            Item::Impl(i) if !is_cfg_test(&i.attrs) => {
                let target = tokens(&i.self_ty).replace(' ', "");
                let trait_name = i.trait_.as_ref().map(|(_, path, _)| tokens(path));
                let header = format!(
                    "{}|{}|{target}|{}",
                    tokens(&i.generics),
                    trait_name.unwrap_or_default(),
                    tokens(&i.generics.where_clause)
                );
                let own = attribute_tokens(&i.attrs);
                if !own.is_empty() {
                    out.other(format!("impl {target} attributes"), own);
                }
                for member in &i.items {
                    match member {
                        ImplItem::Fn(f) => {
                            push_method(out, module, &header, &target, &f.attrs, &f.sig, &f.block)
                        }
                        other => out.other(format!("impl {target}"), tokens(other)),
                    }
                }
            }
            Item::Trait(t) => {
                for member in &t.items {
                    match member {
                        TraitItem::Fn(f) => match &f.default {
                            Some(block) => {
                                let owner = t.ident.to_string();
                                push_method(out, module, &owner, &owner, &f.attrs, &f.sig, block)
                            }
                            None => out.other(format!("trait {}", t.ident), tokens(&f.sig)),
                        },
                        other => out.other(format!("trait {}", t.ident), tokens(other)),
                    }
                }
            }
            Item::Macro(m) if m.ident.is_none() && !is_cfg_test(&m.attrs) => {
                let before = out.tests.len();
                tests_in_macro(&m.mac.tokens, module, &mut out.tests);
                if out.tests.len() == before {
                    // Functions in here, as in `cfg_if!`, are out of reach for a switch.
                    out.other(format!("{}! call", tokens(&m.mac.path)), tokens(m));
                }
            }
            Item::Use(u) if module.is_empty() && !is_cfg_test(&u.attrs) => {
                let root = if u.leading_colon.is_some() { "::" } else { "" };
                imports(&u.tree, root, &mut out.imports);
            }
            Item::Use(u) if !is_cfg_test(&u.attrs) => out.other("use".to_string(), tokens(u)),
            Item::Use(_) => {}
            other if is_cfg_test(attrs(other)) => {}
            Item::Const(c) if module.is_empty() => out.items.push(Other {
                label: item_label(item),
                tokens: tokens(c),
                constant: Some((c.ident.to_string(), c.span().byte_range())),
            }),
            other => out.other(item_label(other), tokens(other)),
        }
    }
}

impl FileIndex {
    fn other(&mut self, label: String, tokens: String) {
        self.items.push(Other {
            label,
            tokens,
            constant: None,
        });
    }
}

fn imports(tree: &UseTree, prefix: &str, found: &mut Vec<Import>) {
    let mut add = |name: String, path: String| found.push(Import { name, path });
    match tree {
        UseTree::Path(path) => {
            let whole = format!("{prefix}{}", path.ident);
            // `use a::b::{self, c}` brings in `b` too.
            if let UseTree::Group(group) = &*path.tree {
                let is_self = |t: &UseTree| matches!(t, UseTree::Name(n) if n.ident == "self");
                if group.items.iter().any(is_self) {
                    add(path.ident.to_string(), whole.clone());
                }
            }
            imports(&path.tree, &format!("{whole}::"), found);
        }
        UseTree::Name(name) if name.ident == "self" => {}
        UseTree::Name(name) => add(name.ident.to_string(), format!("{prefix}{}", name.ident)),
        UseTree::Rename(r) if r.ident == "self" => add(
            r.rename.to_string(),
            prefix.trim_end_matches(':').to_string(),
        ),
        UseTree::Rename(r) => add(r.rename.to_string(), format!("{prefix}{}", r.ident)),
        UseTree::Glob(_) => add("*".to_string(), format!("{prefix}*")),
        UseTree::Group(group) => {
            for inner in &group.items {
                imports(inner, prefix, found);
            }
        }
    }
}

/// Everything at the top of a file that only tests compile.
pub fn test_regions(source: &str) -> Result<Vec<Range<usize>>> {
    let file = syn::parse_file(source).context("not parseable as Rust")?;
    let only_tests = file.items.iter().filter(|item| match item {
        Item::Fn(i) => is_cfg_test(&i.attrs),
        Item::Mod(i) => is_cfg_test(&i.attrs),
        Item::Use(i) => is_cfg_test(&i.attrs),
        other => is_cfg_test(attrs(other)),
    });
    Ok(only_tests.map(|item| item.span().byte_range()).collect())
}

/// Every test with the text to take out to be rid of it, which for tests in a macro is the
/// whole macro call.
pub fn test_ranges(source: &str) -> Result<Vec<(String, Range<usize>)>> {
    fn visit(items: &[Item], prefix: &str, found: &mut Vec<(String, Range<usize>)>) {
        for item in items {
            match item {
                Item::Fn(f) if is_test(&f.attrs) => {
                    found.push((test(f, prefix).path, f.span().byte_range()));
                }
                Item::Mod(m) => {
                    let inner = m.content.as_ref().map_or(&[][..], |(_, i)| i);
                    visit(inner, &format!("{prefix}{}::", m.ident), found);
                }
                Item::Macro(m) => {
                    let mut tests = Vec::new();
                    tests_in_macro(&m.mac.tokens, prefix, &mut tests);
                    found.extend(tests.into_iter().map(|t| (t.path, m.span().byte_range())));
                }
                _ => {}
            }
        }
    }
    let file = syn::parse_file(source).context("not parseable as Rust")?;
    let mut found = Vec::new();
    visit(&file.items, "", &mut found);
    Ok(found)
}

fn push_method(
    out: &mut FileIndex,
    module: &str,
    header: &str,
    owner: &str,
    attrs: &[Attribute],
    sig: &Signature,
    block: &Block,
) {
    if is_cfg_test(attrs) {
        return;
    }
    // Two versions of a function behind different cfgs are different functions.
    let cfgs: String = attrs
        .iter()
        .filter(|a| a.path().is_ident("cfg"))
        .map(tokens)
        .collect();
    let name = sig.ident.to_string();
    let label = if owner.is_empty() {
        name.clone()
    } else {
        format!("{owner}::{name}")
    };
    out.functions.push(Function {
        key: format!("{module}{header}::{name}{cfgs}"),
        label,
        signature: tokens(sig),
        body_tokens: tokens(block),
        body: block.span().byte_range(),
        line: sig.ident.span().start().line,
        is_const: sig.constness.is_some(),
        attributes: attribute_tokens(attrs),
        free: None,
    });
}

fn test(f: &ItemFn, module: &str) -> Test {
    Test {
        path: format!("{module}{}", f.sig.ident),
        tokens: tokens(f),
    }
}

/// Attributes that can change behaviour, without the `cfg`s.
fn attribute_tokens(attrs: &[Attribute]) -> String {
    let kept = attrs.iter().filter(|a| !a.path().is_ident("cfg"));
    kept.map(tokens).collect::<Vec<_>>().concat()
}

fn collect_tests(items: &[Item], module: &str, tests: &mut Vec<Test>) {
    for item in items {
        match item {
            Item::Fn(f) if is_test(&f.attrs) => tests.push(test(f, module)),
            Item::Mod(m) => {
                if let Some((_, inner)) = &m.content {
                    collect_tests(inner, &format!("{module}{}::", m.ident), tests);
                }
            }
            Item::Macro(m) => tests_in_macro(&m.mac.tokens, module, tests),
            _ => {}
        }
    }
}

/// `proptest! { #[test] fn name(..) { .. } }` hides its tests inside macro tokens.
fn tests_in_macro(stream: &TokenStream, module: &str, tests: &mut Vec<Test>) {
    let trees: Vec<TokenTree> = stream.clone().into_iter().collect();
    let mut marked = false;
    let mut at = 0;
    while at < trees.len() {
        match &trees[at] {
            TokenTree::Group(g) if g.stream().to_string() == "test" => marked = true,
            TokenTree::Ident(i) if i == "fn" && marked => {
                let Some(TokenTree::Ident(name)) = trees.get(at + 1) else {
                    break;
                };
                let rest = trees[at + 2..]
                    .iter()
                    .take_while(|t| !matches!(t, TokenTree::Punct(p) if p.as_char() == '#'));
                tests.push(Test {
                    path: format!("{module}{name}"),
                    tokens: rest.map(|t| t.to_string()).collect(),
                });
                marked = false;
            }
            _ => {}
        }
        at += 1;
    }
}

/// Matches `#[test]`, `#[tokio::test]`, `#[rstest]`, `#[test_case(..)]` and the like.
fn is_test(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|a| {
        a.path()
            .segments
            .last()
            .is_some_and(|s| s.ident.to_string().contains("test") || s.ident == "quickcheck")
    })
}

pub fn is_cfg_test(attrs: &[Attribute]) -> bool {
    is_test(attrs)
        || attrs.iter().any(|a| {
            a.path().is_ident("cfg") && a.parse_args::<Meta>().is_ok_and(|m| needs_test(&m))
        })
}

/// Whether a `cfg` predicate only holds in test builds: `any(test, unix)` does not.
fn needs_test(predicate: &Meta) -> bool {
    let inner = |list: &MetaList| {
        list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
            .map(|p| p.iter().map(needs_test).collect::<Vec<_>>())
            .unwrap_or_default()
    };
    match predicate {
        Meta::Path(path) => path.is_ident("test"),
        Meta::List(list) if list.path.is_ident("all") => inner(list).contains(&true),
        Meta::List(list) if list.path.is_ident("any") => {
            let parts = inner(list);
            !parts.is_empty() && !parts.contains(&false)
        }
        _ => false,
    }
}

fn attrs(item: &Item) -> &[Attribute] {
    match item {
        Item::Const(i) => &i.attrs,
        Item::Enum(i) => &i.attrs,
        Item::Macro(i) => &i.attrs,
        Item::Static(i) => &i.attrs,
        Item::Struct(i) => &i.attrs,
        Item::Type(i) => &i.attrs,
        Item::Impl(i) => &i.attrs,
        _ => &[],
    }
}

fn item_label(item: &Item) -> String {
    match item {
        Item::Const(i) => format!("const {}", i.ident),
        Item::Enum(i) => format!("enum {}", i.ident),
        Item::Macro(i) => format!(
            "macro {}",
            i.ident.as_ref().map(|n| n.to_string()).unwrap_or_default()
        ),
        Item::Static(i) => format!("static {}", i.ident),
        Item::Struct(i) => format!("struct {}", i.ident),
        Item::Type(i) => format!("type {}", i.ident),
        _ => "item".to_string(),
    }
}

/// Token text without comments: doc comments are attributes and are dropped too.
fn tokens(node: &impl ToTokens) -> String {
    strip_docs(node.to_token_stream()).to_string()
}

fn strip_docs(stream: TokenStream) -> TokenStream {
    let trees: Vec<TokenTree> = stream.into_iter().collect();
    let mut out = Vec::with_capacity(trees.len());
    let mut at = 0;
    while at < trees.len() {
        let is_hash = matches!(&trees[at], TokenTree::Punct(p) if p.as_char() == '#');
        let is_doc = matches!(trees.get(at + 1), Some(TokenTree::Group(g))
            if matches!(g.stream().into_iter().next(), Some(TokenTree::Ident(i)) if i == "doc"));
        if is_hash && is_doc {
            at += 2;
            continue;
        }
        out.push(match &trees[at] {
            TokenTree::Group(g) => TokenTree::Group(proc_macro2::Group::new(
                g.delimiter(),
                strip_docs(g.stream()),
            )),
            other => other.clone(),
        });
        at += 1;
    }
    out.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_cover_the_body_with_crlf_and_wide_characters() {
        let source = "// ñandú\r\nfn a() -> u8 { 1 }\r\nimpl X { fn b(&self) { \"é\"; } }\r\n";
        let found = index(source).unwrap();
        let bodies: Vec<&str> = found
            .functions
            .iter()
            .map(|f| &source[f.body.clone()])
            .collect();
        assert_eq!(bodies, ["{ 1 }", "{ \"é\"; }"]);
        assert_eq!(found.functions[1].label, "X::b");
    }

    #[test]
    fn tests_are_not_functions() {
        let source = "#[test] fn t() {} #[tokio::test] async fn u() {}
            #[cfg(test)] mod tests { fn helper() {} #[test] fn v() {}
            proptest! { #[test] fn w(x in 0..3) { check(x) } } }";
        let found = index(source).unwrap();
        let names: Vec<&str> = found.tests.iter().map(|t| t.path.as_str()).collect();
        assert_eq!(names, ["t", "u", "tests::v", "tests::w"]);
        assert!(found.functions.is_empty());
    }

    #[test]
    fn comments_do_not_change_a_body() {
        let one = index("fn a() { /* x */ let b = 1; }").unwrap();
        let two = index("/// Doc.\nfn a() {\n    // y\n    let b = 1;\n}").unwrap();
        assert_eq!(one.functions[0].body_tokens, two.functions[0].body_tokens);
    }

    #[test]
    fn imports_know_the_names_they_bring_in() {
        let found = index("use a::{self, b::{C, d as e, self as g}, f::*}; use ::h;").unwrap();
        let pairs: Vec<(&str, &str)> = found
            .imports
            .iter()
            .map(|i| (i.name.as_str(), i.path.as_str()))
            .collect();
        assert_eq!(
            pairs,
            [
                ("a", "a"),
                ("C", "a::b::C"),
                ("e", "a::b::d"),
                ("g", "a::b"),
                ("*", "a::f::*"),
                ("h", "::h")
            ]
        );
    }

    #[test]
    fn only_a_cfg_that_needs_test_marks_test_code() {
        let test_only = |cfg: &str| {
            let found = index(&format!("#[cfg({cfg})] fn a() {{}}")).unwrap();
            found.functions.is_empty()
        };
        assert!(test_only("test") && test_only("all(windows, test)"));
        assert!(!test_only("not(test)") && !test_only("any(test, unix)"));
    }

    #[test]
    fn code_inside_a_macro_call_is_an_item() {
        let found = index("cfg_if! { if #[cfg(unix)] { fn a() {} } }").unwrap();
        assert_eq!(found.items[0].label, "cfg_if! call");
    }

    #[test]
    fn test_code_is_found_by_range() {
        let source = "fn a() {}\n#[cfg(test)]\nmod tests { #[test] fn t() {} }\n#[test] fn u() {}";
        let regions = test_regions(source).unwrap();
        assert!(source[regions[0].clone()].starts_with("#[cfg(test)]"));
        assert_eq!(regions.len(), 2);
        let tests = test_ranges(source).unwrap();
        assert_eq!(&source[tests[0].1.clone()], "#[test] fn t() {}");
        assert_eq!(tests[1].0, "u");
    }

    #[test]
    fn same_method_name_in_two_impls_has_two_keys() {
        let found = index("impl A for X { fn f() {} } impl B for X { fn f() {} }").unwrap();
        assert_ne!(found.functions[0].key, found.functions[1].key);
    }
}
