//! What a diff changed, as switches ("sites") that can be flipped at run time.

use std::collections::HashMap;

use crate::functions::{FileIndex, Function};
use crate::revive::{rebound, Revivals};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Old {
    /// The block as it was before the change.
    Body(String),
    /// The function did not exist, so there is nothing to go back to.
    Missing,
}

#[derive(Debug, Clone)]
pub struct Site {
    pub id: usize,
    pub file: String,
    pub function: Function,
    pub old: Old,
    /// Changes no switch can express alone that go back together with this one.
    pub with: Vec<String>,
}

/// A change that no site reverts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fixed {
    pub file: String,
    pub label: String,
    pub reason: String,
}

/// An added or changed test.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct NewTest {
    pub file: String,
    /// Inline modules and name inside the file.
    pub path: String,
}

#[derive(Debug, Default)]
pub struct Changes {
    pub sites: Vec<Site>,
    pub fixed: Vec<Fixed>,
    pub new_tests: Vec<NewTest>,
}

impl Changes {
    /// `old` is the file at the base with its text, `None` when the diff added it.
    pub fn add_file(&mut self, file: &str, old: Option<(&FileIndex, &str)>, new: &FileIndex) {
        let empty = FileIndex::default();
        let (old_index, old_text) = old.unwrap_or((&empty, ""));
        self.add_tests(file, old_index, new);
        let revivals = Revivals::new(old_index, old_text, new);
        let before = by_key(&old_index.functions);
        let after = by_key(&new.functions);
        for function in &new.functions {
            let was = match before.get(function.key.as_str()).map(Vec::as_slice) {
                None => {
                    if function.is_const {
                        self.fix(file, &function.label, "new const fn");
                    } else {
                        self.push(file, function, Old::Missing, Vec::new());
                    }
                    continue;
                }
                Some([was]) => was,
                Some(several) => {
                    let same = |f: &&Function| f.body_tokens == function.body_tokens;
                    if !several.iter().any(same) {
                        self.fix(file, &function.label, "defined more than once");
                    }
                    continue;
                }
            };
            if was.signature != function.signature {
                self.fix(file, &function.label, "signature changed");
                continue;
            }
            if was.attributes != function.attributes {
                self.fix(file, &function.label, "attributes changed");
            }
            let changed = was.body_tokens != function.body_tokens;
            let old_body = &old_text[was.body.clone()];
            let revived = revivals.for_body(old_body);
            // An unchanged body still behaves differently when a constant it uses changed.
            if !changed && revived.labels.is_empty() {
                continue;
            }
            if function.is_const {
                self.fix(file, &function.label, "const fn");
                continue;
            }
            if after[function.key.as_str()].len() > 1 {
                self.fix(file, &function.label, "defined more than once");
                continue;
            }
            let old = Old::Body(format!("{{ {}{old_body} }}", revived.code));
            self.push(file, function, old, revived.labels);
        }
        for function in &old_index.functions {
            if !after.contains_key(function.key.as_str()) {
                self.fix(file, &function.label, "function removed");
            }
        }
        self.add_items(file, old_index, new);
    }

    /// Tests of a file that holds nothing else, such as `tests/*.rs`.
    pub fn add_tests(&mut self, file: &str, old: &FileIndex, new: &FileIndex) {
        let changed = new.tests.iter().filter(|t| !old.tests.contains(t));
        self.new_tests.extend(changed.map(|t| NewTest {
            file: file.to_string(),
            path: t.path.clone(),
        }));
    }

    fn push(&mut self, file: &str, function: &Function, old: Old, with: Vec<String>) {
        self.sites.push(Site {
            id: self.sites.len() + 1,
            file: file.to_string(),
            function: function.clone(),
            old,
            with,
        });
    }

    fn add_items(&mut self, file: &str, old: &FileIndex, new: &FileIndex) {
        for item in &old.items {
            if new.items.iter().any(|i| i.tokens == item.tokens) {
                continue;
            }
            // A new item changes nothing by itself: the code that uses it does.
            let kept = new.items.iter().any(|i| i.label == item.label);
            let reason = if kept { "item changed" } else { "item removed" };
            self.fix(file, &item.label, reason);
        }
        for import in &old.imports {
            if rebound(import, new) {
                self.fix(file, &format!("use {}", import.name), "import changed");
            } else if import.name == "*" && !new.imports.contains(import) {
                self.fix(file, &format!("use {}", import.path), "import removed");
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

    /// Drops the changes that some site takes back with it. Only true once the sites that do
    /// not compile are gone.
    pub fn settle(&mut self) {
        let sites = &self.sites;
        self.fixed.retain(|f| {
            !sites
                .iter()
                .any(|s| s.file == f.file && s.with.contains(&f.label))
        });
    }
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
        assert_eq!(found.sites[0].old, Old::Body("{ { 1 } }".to_string()));
        assert!(found.fixed.is_empty());
    }

    #[test]
    fn a_name_imported_from_elsewhere_and_a_new_attribute_are_changes() {
        let mut found = changes(
            "use a::MAX; fn f() -> u8 { MAX } #[inline] fn g() {}",
            "use b::MAX; fn f() -> u8 { MAX } #[cached] fn g() {}",
        );
        found.settle();
        assert_eq!(found.sites[0].with, ["use MAX"]);
        assert_eq!(found.fixed[0].reason, "attributes changed");
        assert_eq!(found.fixed.len(), 1);
    }

    #[test]
    fn a_new_function_is_a_missing_site() {
        let found = changes("", "fn a() {}");
        assert_eq!(found.sites[0].old, Old::Missing);
    }

    #[test]
    fn what_a_switch_cannot_express_is_reported() {
        let found = changes(
            "impl A { fn a(x: u8) {} } struct B(u8); const fn c() -> u8 { 1 } fn d() {}",
            "impl A { fn a(x: u16) {} } struct B(u16); const fn c() -> u8 { 2 }",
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
    fn a_new_signature_goes_back_with_its_caller() {
        let mut found = changes(
            "fn a(x: u8) {} fn b() { a(1) }",
            "fn a(x: u8, y: u8) {} fn b() { a(1, 2) }",
        );
        assert_eq!(found.sites[0].with, ["a"]);
        found.settle();
        assert!(found.fixed.is_empty());
    }

    #[test]
    fn a_constant_goes_back_in_the_functions_that_use_it() {
        let mut found = changes(
            "const MAX: u8 = 1; fn a() -> u8 { MAX } fn b() {}",
            "const MAX: u8 = 2; fn a() -> u8 { MAX } fn b() {}",
        );
        assert_eq!(found.sites.len(), 1);
        assert_eq!(found.sites[0].with, ["const MAX"]);
        found.settle();
        assert!(found.fixed.is_empty());
    }

    #[test]
    fn only_added_or_changed_tests_are_new() {
        let old = "#[test] fn a() { x(1) } #[test] fn b() {}";
        let new = "#[test] fn a() { x(2) } #[test] fn b() {} #[test] fn c() {}";
        let found = changes(old, new);
        let paths: Vec<&str> = found.new_tests.iter().map(|t| t.path.as_str()).collect();
        assert_eq!(paths, ["a", "c"]);
    }
}
