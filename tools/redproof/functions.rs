//! Index of the functions and tests of one Rust source file, with byte ranges.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use anyhow::{Context, Result};
use proc_macro2::{TokenStream, TokenTree};
use quote::ToTokens;
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::{
    Attribute, Block, ImplItem, Item, ItemFn, ItemMacro, ItemUse, Macro, Meta, MetaList, Signature,
    Token, TraitItem, UseTree,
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
    /// Names that code outside imports and tests uses without a path before them.
    pub named: BTreeSet<String>,
    /// Macro calls among the tests, which may make tests that only the compiler sees.
    pub test_macros: Vec<Other>,
}

#[derive(Debug)]
pub struct Other {
    pub label: String,
    /// With the module and the header of what holds it.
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

#[derive(Debug, Clone)]
pub struct Test {
    /// Inline modules and name, such as `tests::reads_a_row`.
    pub path: String,
    /// Attributes, signature and body.
    pub tokens: String,
    /// All of its text, attributes included.
    pub range: Range<usize>,
}

/// `source` must not start with a byte order mark: syn drops it, which shifts every range.
pub fn index(source: &str) -> Result<FileIndex> {
    let file = syn::parse_file(source).context("not parseable as Rust")?;
    let mut out = FileIndex::default();
    if !file.attrs.is_empty() {
        out.other("", "file attributes", all_attributes(&file.attrs));
    }
    walk(&file.items, "", &mut out);
    for item in &file.items {
        if !matches!(item, Item::Use(_)) && !is_cfg_test(attrs(item)) {
            names(item.to_token_stream(), &mut out.named);
        }
    }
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
                    out.other(module, &format!("mod {}", m.ident), tokens(m));
                    continue;
                };
                let path = format!("{module}{}::", m.ident);
                if is_cfg_test(&m.attrs) {
                    collect_tests(inner, &path, out);
                } else {
                    let own = all_attributes(&m.attrs);
                    out.other(module, &format!("mod {} attributes", m.ident), own);
                    walk(inner, &path, out);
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
                let own = all_attributes(&i.attrs);
                out.other(module, &format!("impl {target}"), format!("{header} {own}"));
                for member in &i.items {
                    match member {
                        ImplItem::Fn(f) => {
                            push_method(out, module, &header, &target, &f.attrs, &f.sig, &f.block)
                        }
                        other => out.other(
                            module,
                            &format!("impl {target}"),
                            format!("{header} {}", tokens_for_all(other)),
                        ),
                    }
                }
            }
            Item::Trait(t) => {
                let label = format!("trait {}", t.ident);
                let own = all_attributes(&t.attrs);
                let (generics, above) = (tokens(&t.generics), tokens(&t.supertraits));
                let bounds = tokens(&t.generics.where_clause);
                out.other(module, &label, format!("{own} {generics} {above} {bounds}"));
                for member in &t.items {
                    match member {
                        TraitItem::Fn(f) => match &f.default {
                            Some(block) => {
                                let owner = t.ident.to_string();
                                push_method(out, module, &owner, &owner, &f.attrs, &f.sig, block)
                            }
                            None => out.other(module, &label, tokens(&f.sig)),
                        },
                        other => out.other(module, &label, tokens(other)),
                    }
                }
            }
            Item::Macro(m) if m.ident.is_none() && !is_cfg_test(&m.attrs) => {
                let before = out.tests.len();
                tests_in_macro(&m.mac, module, &mut out.tests);
                if out.tests.len() == before {
                    // Functions in here, as in `cfg_if!`, are out of reach for a switch.
                    out.other(module, &call_label(&m.mac), tokens(m));
                }
            }
            Item::Use(u) if module.is_empty() && !is_cfg_test(&u.attrs) => {
                let root = if u.leading_colon.is_some() { "::" } else { "" };
                imports(&u.tree, root, &mut out.imports);
            }
            Item::Use(u) if !is_cfg_test(&u.attrs) => out.other(module, "use", tokens(u)),
            Item::Use(_) => {}
            other if is_cfg_test(attrs(other)) => {
                collect_tests(std::slice::from_ref(other), module, out);
            }
            Item::Const(c) if module.is_empty() => out.items.push(Other {
                constant: Some((c.ident.to_string(), c.span().byte_range())),
                ..Other::new(module, &item_label(item), &tokens_for_all(c))
            }),
            // The rules of a macro and what a call passes to it are only text.
            Item::Macro(_) => out.other(module, &item_label(item), tokens(item)),
            other => out.other(module, &item_label(other), tokens_for_all(other)),
        }
    }
}

impl FileIndex {
    fn other(&mut self, module: &str, label: &str, tokens: String) {
        self.items.push(Other::new(module, label, &tokens));
    }
}

impl Other {
    fn new(module: &str, label: &str, tokens: &str) -> Self {
        let place = match module.trim_end_matches(':') {
            "" => String::new(),
            module => format!(" in {module}"),
        };
        Self {
            label: format!("{label}{place}"),
            tokens: format!("{module} {label} {tokens}"),
            constant: None,
        }
    }

    pub fn is_macro_call(&self) -> bool {
        self.label.contains("! call")
    }
}

fn call_label(call: &Macro) -> String {
    format!("{}! call", tokens(&call.path))
}

/// Names used without a path or a dot before them, the ones that an item or an import next
/// to the code can stand for.
pub fn names(stream: TokenStream, found: &mut BTreeSet<String>) {
    let trees: Vec<TokenTree> = stream.into_iter().collect();
    let is = |at: Option<usize>, c: char| {
        let tree = at.and_then(|at| trees.get(at));
        matches!(tree, Some(TokenTree::Punct(p)) if p.as_char() == c)
    };
    for (at, tree) in trees.iter().enumerate() {
        let before = |n: usize| at.checked_sub(n);
        match tree {
            TokenTree::Group(group) => names(group.stream(), found),
            TokenTree::Ident(ident) => {
                let in_path = is(before(1), ':') && is(before(2), ':');
                let member = is(before(1), '.') && !is(before(2), '.');
                let field = is(Some(at + 1), ':') && !is(Some(at + 2), ':');
                if !in_path && !member && !field {
                    found.insert(ident.to_string());
                }
            }
            // "{LIMIT}" in a format string names the constant.
            TokenTree::Literal(literal) => {
                let text = literal.to_string();
                for part in text.split('{').skip(1) {
                    let name = part
                        .split(|c: char| !c.is_alphanumeric() && c != '_')
                        .next();
                    found.extend(name.filter(|n| !n.is_empty()).map(str::to_string));
                }
            }
            TokenTree::Punct(_) => {}
        }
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

/// Code that only tests compile.
#[derive(Debug, Clone)]
pub struct Region {
    /// The inline modules around it, such as `parser::`.
    pub module: String,
    /// The start of the `impl` it is in.
    pub header: Option<String>,
    pub range: Range<usize>,
}

impl Region {
    /// Its code as it can stand at the end of its module.
    pub fn text(&self, source: &str) -> String {
        let code = &source[self.range.clone()];
        match &self.header {
            Some(header) => format!("\n#[cfg(test)]\n{header} {{\n{code}\n}}\n"),
            None => format!("\n{code}\n"),
        }
    }
}

pub fn test_regions(source: &str) -> Result<Vec<Region>> {
    fn visit(items: &[Item], module: &str, found: &mut Vec<Region>) {
        for item in items {
            let mut add = |header: Option<String>, range: Range<usize>| {
                found.push(Region {
                    module: module.to_string(),
                    header,
                    range,
                });
            };
            match item {
                _ if is_cfg_test(attrs(item)) => add(None, item.span().byte_range()),
                Item::Macro(m) if !macro_tests(m, "").is_empty() => {
                    add(None, item.span().byte_range());
                }
                Item::Mod(m) => {
                    let inner = m.content.as_ref().map_or(&[][..], |(_, i)| i);
                    visit(inner, &format!("{module}{}::", m.ident), found);
                }
                Item::Impl(i) if i.trait_.is_none() => {
                    for member in &i.items {
                        if let ImplItem::Fn(f) = member {
                            if is_cfg_test(&f.attrs) {
                                let (generics, bounds) = (&i.generics, &i.generics.where_clause);
                                let (generics, bounds) = (tokens(generics), tokens(bounds));
                                let header =
                                    format!("impl {generics} {} {bounds}", tokens(&i.self_ty));
                                add(Some(header), f.span().byte_range());
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    let mut found = Vec::new();
    visit(&parse(source)?.items, "", &mut found);
    Ok(found)
}

/// Where code can be added at the end of every inline module, and of the file as "".
pub fn module_ends(source: &str) -> Result<BTreeMap<String, usize>> {
    fn visit(items: &[Item], module: &str, found: &mut BTreeMap<String, usize>) {
        for item in items {
            if let Item::Mod(m) = item {
                if let Some((braces, inner)) = &m.content {
                    let path = format!("{module}{}::", m.ident);
                    visit(inner, &path, found);
                    found.insert(path, braces.span.close().byte_range().start);
                }
            }
        }
    }
    let mut found = BTreeMap::from([(String::new(), source.len())]);
    visit(&parse(source)?.items, "", &mut found);
    Ok(found)
}

/// The smallest piece of test code that can be taken out alone.
#[derive(Debug, Clone)]
pub struct Unit {
    pub range: Range<usize>,
    /// The tests that go with it: none for a helper, several for a macro call.
    pub tests: Vec<String>,
}

/// The units of the test code, macro calls after the tests in them, or of all the code when the `whole` file is for tests.
pub fn test_units(source: &str, whole: bool) -> Result<Vec<Unit>> {
    fn visit(items: &[Item], prefix: &str, inside: bool, found: &mut Vec<Unit>) {
        for item in items {
            let inside = inside || is_cfg_test(attrs(item));
            let tests = match item {
                Item::Mod(m) if m.content.is_some() => {
                    let inner = m.content.as_ref().map_or(&[][..], |(_, i)| i);
                    visit(inner, &format!("{prefix}{}::", m.ident), inside, found);
                    continue;
                }
                Item::Fn(f) if is_test(&f.attrs) => vec![test(f, prefix)],
                Item::Macro(m) => macro_tests(m, prefix),
                _ => Vec::new(),
            };
            if matches!(item, Item::Macro(_)) {
                found.extend(tests.iter().map(|t| Unit {
                    range: t.range.clone(),
                    tests: vec![t.path.clone()],
                }));
            }
            if inside || !tests.is_empty() {
                found.push(Unit {
                    range: item.span().byte_range(),
                    tests: tests.into_iter().map(|t| t.path).collect(),
                });
            }
        }
    }
    let mut found = Vec::new();
    visit(&parse(source)?.items, "", whole, &mut found);
    Ok(found)
}

/// The same code with one line for every imported name, so that a name that is not there
/// takes no other with it.
pub fn split_imports(source: &str) -> Result<String> {
    fn visit(items: &[Item], found: &mut Vec<(Range<usize>, String)>) {
        for item in items {
            match item {
                Item::Mod(m) => visit(m.content.as_ref().map_or(&[][..], |(_, i)| i), found),
                Item::Use(u) => found.push((u.span().byte_range(), one_by_one(u))),
                _ => {}
            }
        }
    }
    let mut found = Vec::new();
    visit(&parse(source)?.items, &mut found);
    let mut out = source.to_string();
    for (range, text) in found.into_iter().rev() {
        out.replace_range(range, &text);
    }
    Ok(out)
}

fn one_by_one(item: &ItemUse) -> String {
    let root = if item.leading_colon.is_some() {
        "::"
    } else {
        ""
    };
    let mut names = Vec::new();
    imports(&item.tree, root, &mut names);
    let head = format!("{} {}", all_attributes(&item.attrs), tokens(&item.vis));
    let line = |Import { name, path }: &Import| match name.as_str() {
        "*" => format!("{head} use {path};"),
        name => format!("{head} use {path} as {name};"),
    };
    names.iter().map(line).collect::<Vec<_>>().join("\n")
}

fn parse(source: &str) -> Result<syn::File> {
    syn::parse_file(source).context("not parseable as Rust")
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
        range: f.span().byte_range(),
    }
}

/// Attributes that can change behaviour, without the `cfg`s.
fn attribute_tokens(attrs: &[Attribute]) -> String {
    let kept = attrs.iter().filter(|a| !a.path().is_ident("cfg"));
    kept.map(tokens).collect::<Vec<_>>().concat()
}

fn all_attributes(attrs: &[Attribute]) -> String {
    attrs.iter().map(tokens).collect::<Vec<_>>().concat()
}

fn collect_tests(items: &[Item], module: &str, out: &mut FileIndex) {
    for item in items {
        match item {
            Item::Fn(f) if is_test(&f.attrs) => out.tests.push(test(f, module)),
            Item::Mod(m) => {
                if let Some((_, inner)) = &m.content {
                    collect_tests(inner, &format!("{module}{}::", m.ident), out);
                }
            }
            Item::Macro(m) if m.ident.is_none() => {
                let before = out.tests.len();
                tests_in_macro(&m.mac, module, &mut out.tests);
                if out.tests.len() == before {
                    let call = Other::new(module, &call_label(&m.mac), &tokens(m));
                    out.test_macros.push(call);
                }
            }
            _ => {}
        }
    }
}

fn macro_tests(item: &ItemMacro, module: &str) -> Vec<Test> {
    let mut tests = Vec::new();
    // The rules of a macro may write tests, but they are none.
    if item.ident.is_none() {
        tests_in_macro(&item.mac, module, &mut tests);
    }
    tests
}

/// `proptest! { #[test] fn name(..) { .. } }` hides its tests inside macro tokens.
fn tests_in_macro(call: &Macro, module: &str, tests: &mut Vec<Test>) {
    let trees: Vec<TokenTree> = call.tokens.clone().into_iter().collect();
    // `quickcheck!` makes a test of every function in it, marked or not.
    let all = call
        .path
        .segments
        .last()
        .is_some_and(|s| s.ident == "quickcheck");
    let mut marked = all;
    let mut at = 0;
    while at < trees.len() {
        match &trees[at] {
            TokenTree::Group(g) if g.stream().to_string() == "test" => marked = true,
            TokenTree::Ident(i) if i == "fn" && marked => {
                let Some(TokenTree::Ident(name)) = trees.get(at + 1) else {
                    break;
                };
                let ends = |t: &TokenTree| match t {
                    TokenTree::Punct(p) => p.as_char() == '#',
                    TokenTree::Ident(i) => all && i == "fn",
                    _ => false,
                };
                let rest: Vec<&TokenTree> =
                    trees[at + 2..].iter().take_while(|t| !ends(t)).collect();
                let first = with_attributes(&trees, at);
                let last = rest.last().map_or(name.span(), |t| t.span());
                tests.push(Test {
                    path: format!("{module}{name}"),
                    tokens: rest.iter().map(|t| t.to_string()).collect(),
                    range: trees[first].span().byte_range().start..last.byte_range().end,
                });
                marked = all;
            }
            _ => {}
        }
        at += 1;
    }
}

/// The first token of the attributes right before `at`.
fn with_attributes(trees: &[TokenTree], mut at: usize) -> usize {
    while at >= 2
        && matches!(&trees[at - 1], TokenTree::Group(_))
        && matches!(&trees[at - 2], TokenTree::Punct(p) if p.as_char() == '#')
    {
        at -= 2;
    }
    at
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
        Item::ExternCrate(i) => &i.attrs,
        Item::Fn(i) => &i.attrs,
        Item::Macro(i) => &i.attrs,
        Item::Mod(i) => &i.attrs,
        Item::Trait(i) => &i.attrs,
        Item::Use(i) => &i.attrs,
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

/// Without `pub` and its kind: who may use an item does not change what it does.
fn tokens_for_all(node: &impl ToTokens) -> String {
    strip_visibility(strip_docs(node.to_token_stream())).to_string()
}

fn strip_visibility(stream: TokenStream) -> TokenStream {
    let mut out = Vec::new();
    let mut trees = stream.into_iter().peekable();
    while let Some(tree) = trees.next() {
        match tree {
            TokenTree::Ident(word) if word == "pub" => {
                trees.next_if(is_scope);
            }
            TokenTree::Group(g) => out.push(TokenTree::Group(proc_macro2::Group::new(
                g.delimiter(),
                strip_visibility(g.stream()),
            ))),
            other => out.push(other),
        }
    }
    out.into_iter().collect()
}

/// The `(crate)` of `pub(crate)`, and not the tuple of `pub (u8, u8)`.
fn is_scope(tree: &TokenTree) -> bool {
    let TokenTree::Group(group) = tree else {
        return false;
    };
    let words: Vec<String> = group.stream().into_iter().map(|t| t.to_string()).collect();
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    matches!(words[..], ["crate" | "self" | "super"] | ["in", ..])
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
    fn who_may_use_an_item_is_not_part_of_it() {
        let item = |source: &str| index(source).unwrap().items[0].tokens.clone();
        assert_eq!(
            item("const A: u8 = 1;"),
            item("pub(crate) const A: u8 = 1;")
        );
        assert_eq!(
            item("struct A(u8);"),
            item("pub struct A(pub(in a::b) u8);")
        );
        assert_ne!(item("struct A(pub (u8, u8));"), item("struct A(pub u8);"));
        assert_ne!(
            item("macro_rules! m { (pub) => {} }"),
            item("macro_rules! m { () => {} }")
        );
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
        assert!(found.items[0].is_macro_call());
    }

    #[test]
    fn test_code_is_found_at_any_depth() {
        let source = "fn a() {}\nmod p { fn b() {}\n#[cfg(test)]\nmod tests { use super::b; #[test] fn t() {} } }\n#[test] fn u() {}";
        let regions = test_regions(source).unwrap();
        let modules: Vec<&str> = regions.iter().map(|r| r.module.as_str()).collect();
        assert_eq!(modules, ["p::", ""]);
        assert!(source[regions[0].range.clone()].starts_with("#[cfg(test)]"));
        let units = test_units(source, false).unwrap();
        let texts: Vec<&str> = units.iter().map(|u| &source[u.range.clone()]).collect();
        assert_eq!(
            texts,
            ["use super::b;", "#[test] fn t() {}", "#[test] fn u() {}"]
        );
        assert_eq!(units[1].tests, ["p::tests::t"]);
        assert_eq!(&source[module_ends(source).unwrap()["p::"]..][..1], "}");
    }

    #[test]
    fn tests_in_a_macro_call_are_units_of_their_own() {
        let source = "suite! {\n #![x]\n /// Doc.\n #[test]\n fn a() {}\n #[test]\n fn b() {}\n}";
        let units = test_units(source, false).unwrap();
        assert_eq!(
            &source[units[0].range.clone()],
            "/// Doc.\n #[test]\n fn a() {}"
        );
        assert_eq!(&source[units[1].range.clone()], "#[test]\n fn b() {}");
        assert_eq!(units[2].tests, ["a", "b"]);
        assert_eq!(test_regions(source).unwrap().len(), 1);
    }

    #[test]
    fn a_test_helper_in_an_impl_can_stand_alone() {
        let source = "impl<T> X<T> where T: A { fn a() {} #[cfg(test)] fn peek() {} }";
        let region = &test_regions(source).unwrap()[0];
        let text = region.text(source);
        assert!(
            text.contains("where T : A {") && text.contains("fn peek()"),
            "{text}"
        );
        assert!(syn::parse_file(&text).is_ok());
        assert!(!text.contains("fn a()"));
    }

    #[test]
    fn grouped_imports_get_a_line_each() {
        let text = split_imports("mod t { use super::{a, b::{self, *}}; } fn f() {}").unwrap();
        for expected in [
            "use super::a as a;",
            "use super::b as b;",
            "use super::b::*;",
        ] {
            assert!(text.contains(expected), "{text}");
        }
        assert!(text.ends_with("} fn f() {}"));
    }

    #[test]
    fn only_bare_names_count_as_used() {
        let mut found = BTreeSet::new();
        let code = "{ crate::A; v.len(); X { size: B }; 0..C; D::new(); \"{E}\" }";
        names(code.parse().unwrap(), &mut found);
        let found: Vec<&str> = found.iter().map(String::as_str).collect();
        assert_eq!(found, ["B", "C", "D", "E", "X", "crate", "v"]);
    }

    #[test]
    fn equal_items_in_different_places_differ() {
        let found = index(
            "impl A { const N: u8 = 1; } impl B { const N: u8 = 1; } mod m { const C: u8 = 1; }",
        )
        .unwrap();
        let distinct: BTreeSet<&str> = found.items.iter().map(|i| i.tokens.as_str()).collect();
        assert_eq!(distinct.len(), found.items.len());
        assert!(found.items.iter().any(|i| i.label == "const C in m"));
    }

    #[test]
    fn every_function_of_quickcheck_is_a_test_and_other_calls_are_kept() {
        let source = "#[cfg(test)] mod t { quickcheck! { fn a(x: u8) -> bool { x == x } fn b() -> bool { true } } table!(c); }";
        let found = index(source).unwrap();
        let names: Vec<&str> = found.tests.iter().map(|t| t.path.as_str()).collect();
        assert_eq!(names, ["t::a", "t::b"]);
        assert_eq!(found.test_macros[0].label, "table! call in t");
    }

    #[test]
    fn same_method_name_in_two_impls_has_two_keys() {
        let found = index("impl A for X { fn f() {} } impl B for X { fn f() {} }").unwrap();
        assert_ne!(found.functions[0].key, found.functions[1].key);
    }
}
