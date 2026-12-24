//! Old code that an old body needs and the change removed or altered: imports, constants
//! and free functions. Declared inside the old body, it shadows the current version.

use std::collections::BTreeSet;
use std::ops::Range;

use proc_macro2::{TokenStream, TokenTree};

use crate::functions::{FileIndex, Import};

struct Piece {
    /// As the report names it, `None` for imports.
    label: Option<String>,
    defines: BTreeSet<String>,
    uses: BTreeSet<String>,
    text: String,
}

pub struct Revivals {
    pieces: Vec<Piece>,
}

pub struct Revived {
    pub code: String,
    pub labels: Vec<String>,
}

impl Revivals {
    pub fn new(old: &FileIndex, old_text: &str, new: &FileIndex) -> Self {
        let mut pieces = Vec::new();
        // A glob could shadow names of the module that the old body did mean.
        let gone = |i: &&Import| i.name != "*" && !new.imports.contains(i);
        for import in old.imports.iter().filter(gone) {
            let Import { name, path } = import;
            pieces.push(Piece {
                label: rebound(import, new).then(|| format!("use {name}")),
                defines: BTreeSet::from([name.clone()]),
                uses: BTreeSet::new(),
                text: format!("#[allow(unused_imports)]\nuse {path} as {name};\n"),
            });
        }
        for function in &old.functions {
            let Some(range) = &function.free else {
                continue;
            };
            let same = |f: &&crate::functions::Function| {
                f.key == function.key
                    && f.signature == function.signature
                    && (!f.is_const || f.body_tokens == function.body_tokens)
            };
            if new.functions.iter().find(same).is_none() {
                pieces.push(Piece {
                    label: Some(function.label.clone()),
                    defines: BTreeSet::from([function.label.clone()]),
                    uses: idents(&old_text[range.clone()]),
                    text: declared("dead_code", old_text, range),
                });
            }
        }
        for item in &old.items {
            let Some((name, range)) = &item.constant else {
                continue;
            };
            if new.items.iter().all(|i| i.tokens != item.tokens) {
                pieces.push(Piece {
                    label: Some(item.label.clone()),
                    defines: BTreeSet::from([name.clone()]),
                    uses: idents(&old_text[range.clone()]),
                    text: declared("dead_code", old_text, range),
                });
            }
        }
        Self { pieces }
    }

    /// What `body` needs, directly or through another revived piece.
    pub fn for_body(&self, body: &str) -> Revived {
        let mut wanted = idents(body);
        let mut taken = BTreeSet::new();
        loop {
            let next = self
                .pieces
                .iter()
                .enumerate()
                .find(|(at, piece)| !taken.contains(at) && !piece.defines.is_disjoint(&wanted));
            let Some((at, piece)) = next else { break };
            wanted.extend(piece.uses.iter().cloned());
            taken.insert(at);
        }
        let pieces = || taken.iter().map(|at| &self.pieces[*at]);
        Revived {
            code: pieces().map(|p| p.text.as_str()).collect(),
            labels: pieces().filter_map(|p| p.label.clone()).collect(),
        }
    }
}

/// Whether the name now comes from elsewhere, so that code that did not change can still
/// behave differently.
pub fn rebound(import: &Import, new: &FileIndex) -> bool {
    !new.imports.contains(import) && new.imports.iter().any(|i| i.name == import.name)
}

fn declared(lint: &str, text: &str, range: &Range<usize>) -> String {
    format!("#[allow({lint})]\n{}\n", &text[range.clone()])
}

fn idents(text: &str) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    if let Ok(stream) = text.parse::<TokenStream>() {
        collect(stream, &mut found);
    }
    found
}

fn collect(stream: TokenStream, found: &mut BTreeSet<String>) {
    for tree in stream {
        match tree {
            TokenTree::Group(group) => collect(group.stream(), found),
            TokenTree::Ident(ident) => {
                found.insert(ident.to_string());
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::functions::index;

    #[test]
    fn a_body_gets_only_what_it_needs_and_what_that_needs() {
        let old = "use a::Gone; use a::Other; const LIMIT: u8 = 1; const FREE: u8 = 1;
            fn helper() -> Gone { inner() } fn inner() -> Gone { Gone(LIMIT) } fn unrelated() {}";
        let revivals = Revivals::new(&index(old).unwrap(), old, &index("").unwrap());
        let revived = revivals.for_body("{ helper() }");
        assert_eq!(revived.labels, ["helper", "inner", "const LIMIT"]);
        assert!(revived.code.contains("a::Gone") && !revived.code.contains("Other"));
        assert!(revivals.for_body("{ 1 }").code.is_empty());
        assert_eq!(
            revivals.for_body("{ format!(\"{FREE}\") }").labels,
            ["const FREE"]
        );
    }

    #[test]
    fn regrouped_imports_are_not_revived_and_rebound_ones_are() {
        let old = "use a::{B, C}; use x::MAX;";
        let new = "use a::{B, C, D}; use y::MAX;";
        let revivals = Revivals::new(&index(old).unwrap(), old, &index(new).unwrap());
        let revived = revivals.for_body("{ B; C; MAX }");
        assert_eq!(revived.labels, ["use MAX"]);
        assert!(!revived.code.contains("a::B"));
    }

    #[test]
    fn unchanged_code_is_not_revived() {
        let old = "const A: u8 = 1; fn b(x: u8) {}";
        let new = "const A: u8 = 1; fn b(x: u8) { other() }";
        let revivals = Revivals::new(&index(old).unwrap(), old, &index(new).unwrap());
        assert!(revivals.for_body("{ b(A) }").code.is_empty());
    }
}
