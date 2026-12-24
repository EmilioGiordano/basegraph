//! Index of the functions and tests of one Rust source file, with byte ranges.

use std::ops::Range;

use anyhow::{Context, Result};
use proc_macro2::{TokenStream, TokenTree};
use quote::ToTokens;
use syn::spanned::Spanned;
use syn::{Attribute, Block, ImplItem, Item, Signature, TraitItem};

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
    /// A function outside any impl or trait, at the top of its file, with its whole text.
    pub free: Option<Range<usize>>,
}

#[derive(Debug, Default)]
pub struct FileIndex {
    pub functions: Vec<Function>,
    pub tests: Vec<Test>,
    /// Non-function items outside tests as (label, tokens).
    pub items: Vec<(String, String)>,
    /// Imports at the top of the file as (tokens, range).
    pub imports: Vec<(String, Range<usize>)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Test {
    pub name: String,
    pub tokens: String,
}

/// `source` must not start with a byte order mark: syn drops it, which shifts every range.
pub fn index(source: &str) -> Result<FileIndex> {
    let file = syn::parse_file(source).context("not parseable as Rust")?;
    let mut out = FileIndex::default();
    walk(&file.items, "", &mut out);
    Ok(out)
}

fn walk(items: &[Item], module: &str, out: &mut FileIndex) {
    for item in items {
        match item {
            Item::Fn(f) if is_test(&f.attrs) => out.tests.push(Test {
                name: f.sig.ident.to_string(),
                tokens: tokens(&f.block),
            }),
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
                    out.items.push((format!("mod {}", m.ident), tokens(m)));
                    continue;
                };
                if is_cfg_test(&m.attrs) {
                    collect_tests(inner, &mut out.tests);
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
                for member in &i.items {
                    match member {
                        ImplItem::Fn(f) => {
                            push_method(out, module, &header, &target, &f.attrs, &f.sig, &f.block)
                        }
                        other => out.items.push((format!("impl {target}"), tokens(other))),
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
                            None => out
                                .items
                                .push((format!("trait {}", t.ident), tokens(&f.sig))),
                        },
                        other => out
                            .items
                            .push((format!("trait {}", t.ident), tokens(other))),
                    }
                }
            }
            Item::Macro(m) if m.ident.is_none() => tests_in_macro(&m.mac.tokens, &mut out.tests),
            Item::Use(u) if module.is_empty() && !is_cfg_test(&u.attrs) => {
                out.imports.push((tokens(&u.tree), u.span().byte_range()))
            }
            Item::Use(_) => {}
            other if is_cfg_test(attrs(other)) => {}
            other => out.items.push((item_label(other), tokens(other))),
        }
    }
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
        free: None,
    });
}

fn collect_tests(items: &[Item], tests: &mut Vec<Test>) {
    for item in items {
        match item {
            Item::Fn(f) if is_test(&f.attrs) => tests.push(Test {
                name: f.sig.ident.to_string(),
                tokens: tokens(&f.block),
            }),
            Item::Mod(m) => {
                if let Some((_, inner)) = &m.content {
                    collect_tests(inner, tests);
                }
            }
            Item::Macro(m) => tests_in_macro(&m.mac.tokens, tests),
            _ => {}
        }
    }
}

/// `proptest! { #[test] fn name(..) { .. } }` hides its tests inside macro tokens.
fn tests_in_macro(stream: &TokenStream, tests: &mut Vec<Test>) {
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
                    name: name.to_string(),
                    tokens: rest.map(|t| t.to_string()).collect(),
                });
                marked = false;
            }
            _ => {}
        }
        at += 1;
    }
}

/// Matches `#[test]`, `#[tokio::test]`, `#[gpui::test]` and the like.
fn is_test(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|a| {
        a.path()
            .segments
            .last()
            .is_some_and(|s| s.ident == "test" || s.ident == "test_case")
    })
}

fn is_cfg_test(attrs: &[Attribute]) -> bool {
    is_test(attrs)
        || attrs.iter().any(|a| {
            let text = tokens(a).replace(' ', "");
            a.path().is_ident("cfg") && (text == "#[cfg(test)]" || text.contains("all(test,"))
        })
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
        let names: Vec<&str> = found.tests.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["t", "u", "v", "w"]);
        assert!(found.functions.is_empty());
    }

    #[test]
    fn comments_do_not_change_a_body() {
        let one = index("fn a() { /* x */ let b = 1; }").unwrap();
        let two = index("/// Doc.\nfn a() {\n    // y\n    let b = 1;\n}").unwrap();
        assert_eq!(one.functions[0].body_tokens, two.functions[0].body_tokens);
    }

    #[test]
    fn same_method_name_in_two_impls_has_two_keys() {
        let found = index("impl A for X { fn f() {} } impl B for X { fn f() {} }").unwrap();
        assert_ne!(found.functions[0].key, found.functions[1].key);
    }
}
