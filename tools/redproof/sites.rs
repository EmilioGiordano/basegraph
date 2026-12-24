//! What a diff changed, as switches ("sites") that can be flipped at run time.

use std::collections::{BTreeMap, HashMap};

use crate::functions::{FileIndex, Function};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Old {
    /// The body before the change, with its braces.
    Body(String),
    /// The function did not exist: arming the site makes it panic.
    Missing,
}

#[derive(Debug, Clone)]
pub struct Site {
    pub id: usize,
    pub file: String,
    pub function: Function,
    pub old: Old,
}

/// A change no switch can express, such as a new signature or a changed constant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fixed {
    pub file: String,
    pub label: String,
    pub reason: String,
}

#[derive(Debug, Default)]
pub struct Changes {
    pub sites: Vec<Site>,
    pub fixed: Vec<Fixed>,
    pub new_tests: Vec<String>,
    /// For every file, the removed code that old bodies may still need.
    pub revived: BTreeMap<String, String>,
}

impl Changes {
    /// `old` is the file at the base with its text, `None` when the diff added it.
    pub fn add_file(&mut self, file: &str, old: Option<(&FileIndex, &str)>, new: &FileIndex) {
        let empty = FileIndex::default();
        let (old_index, old_text) = old.unwrap_or((&empty, ""));
        self.add_tests(old_index, new);
        let before = by_key(&old_index.functions);
        let after = by_key(&new.functions);
        for function in &new.functions {
            let (then, now) = (
                before.get(function.key.as_str()),
                &after[function.key.as_str()],
            );
            let old = match then.map(Vec::as_slice) {
                None => Old::Missing,
                Some([was])
                    if was.signature == function.signature
                        && was.body_tokens == function.body_tokens =>
                {
                    continue
                }
                Some([was]) if was.signature != function.signature => {
                    self.fix(file, &function.label, "signature changed");
                    continue;
                }
                Some([was]) if now.len() == 1 => Old::Body(old_text[was.body.clone()].to_string()),
                Some(_) => {
                    self.fix(file, &function.label, "defined more than once");
                    continue;
                }
            };
            if function.is_const {
                self.fix(file, &function.label, "const fn");
                continue;
            }
            self.sites.push(Site {
                id: self.sites.len() + 1,
                file: file.to_string(),
                function: function.clone(),
                old,
            });
        }
        let revived = revive(old_index, old_text, new, &after);
        if !revived.is_empty() {
            self.revived.insert(file.to_string(), revived);
        }
        for function in &old_index.functions {
            if !after.contains_key(function.key.as_str()) {
                self.fix(file, &function.label, "function removed");
            }
        }
        self.add_items(file, old_index, new);
    }

    /// Tests of a file that holds nothing else, such as `tests/*.rs`.
    pub fn add_tests(&mut self, old: &FileIndex, new: &FileIndex) {
        let changed = new.tests.iter().filter(|t| !old.tests.contains(t));
        self.new_tests.extend(changed.map(|t| t.name.clone()));
    }

    fn add_items(&mut self, file: &str, old: &FileIndex, new: &FileIndex) {
        for (label, tokens) in &new.items {
            if old.items.iter().any(|(_, t)| t == tokens) {
                continue;
            }
            // A new item changes nothing by itself: the code that uses it does.
            if old.items.iter().any(|(l, _)| l == label) {
                self.fix(file, label, "item changed");
            }
        }
    }

    pub fn fix(&mut self, file: &str, label: &str, reason: &str) {
        let fixed = Fixed {
            file: file.to_string(),
            label: label.to_string(),
            reason: reason.to_string(),
        };
        if !self.fixed.contains(&fixed) {
            self.fixed.push(fixed);
        }
    }
}

/// Statements that bring back the imports and free functions the change removed. They go
/// inside each old body, where they shadow nothing of the current code.
fn revive(
    old: &FileIndex,
    old_text: &str,
    new: &FileIndex,
    after: &HashMap<&str, Vec<&Function>>,
) -> String {
    let imports = old
        .imports
        .iter()
        .filter(|(tokens, _)| !new.imports.iter().any(|(t, _)| t == tokens))
        .map(|(_, range)| ("unused_imports", range));
    let functions = old
        .functions
        .iter()
        .filter(|f| !after.contains_key(f.key.as_str()))
        .filter_map(|f| f.free.as_ref().map(|range| ("dead_code", range)));
    imports
        .chain(functions)
        .map(|(lint, range)| format!("#[allow({lint})] {}\n", &old_text[range.clone()]))
        .collect()
}

fn by_key(functions: &[Function]) -> HashMap<&str, Vec<&Function>> {
    let mut map: HashMap<&str, Vec<&Function>> = HashMap::new();
    for function in functions {
        map.entry(function.key.as_str()).or_default().push(function);
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::functions::index;

    fn changes(old: &str, new: &str) -> Changes {
        let mut out = Changes::default();
        let before = index(old).unwrap();
        out.add_file("a.rs", Some((&before, old)), &index(new).unwrap());
        out
    }

    #[test]
    fn a_changed_body_is_a_site_with_the_old_text() {
        let found = changes(
            "fn a() -> u8 { 1 }\nfn b() {}",
            "fn a() -> u8 { 2 }\nfn b() {}",
        );
        assert_eq!(found.sites.len(), 1);
        assert_eq!(found.sites[0].old, Old::Body("{ 1 }".to_string()));
        assert!(found.fixed.is_empty());
    }

    #[test]
    fn a_new_function_is_a_missing_site() {
        let found = changes("", "fn a() {}");
        assert_eq!(found.sites[0].old, Old::Missing);
    }

    #[test]
    fn what_a_switch_cannot_express_is_reported() {
        let found = changes(
            "fn a(x: u8) {} const B: u8 = 1; const fn c() -> u8 { 1 } fn d() {}",
            "fn a(x: u16) {} const B: u8 = 2; const fn c() -> u8 { 2 }",
        );
        assert!(found.sites.is_empty());
        let reasons: Vec<&str> = found.fixed.iter().map(|f| f.reason.as_str()).collect();
        assert_eq!(
            reasons,
            [
                "signature changed",
                "const fn",
                "function removed",
                "item changed"
            ]
        );
    }

    #[test]
    fn only_added_or_changed_tests_are_new() {
        let old = "#[test] fn a() { x(1) } #[test] fn b() {}";
        let new = "#[test] fn a() { x(2) } #[test] fn b() {} #[test] fn c() {}";
        assert_eq!(changes(old, new).new_tests, ["a", "c"]);
    }
}
