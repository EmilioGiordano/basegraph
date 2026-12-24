//! Tells files that only exist for tests from product code, and where a file sits in its crate.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use syn::ext::IdentExt;
use syn::{Expr, ExprLit, Item, ItemMod, Lit, Meta};

use crate::functions::is_cfg_test;

/// The nearest folder above `file` with a manifest. Both are relative to `root`.
pub fn package_dir(root: &Path, file: &str) -> Option<PathBuf> {
    Path::new(file)
        .ancestors()
        .skip(1)
        .find(|folder| root.join(folder).join("Cargo.toml").exists())
        .map(Path::to_path_buf)
}

pub fn is_test_file(root: &Path, file: &str) -> bool {
    let path = Path::new(file);
    let inside = package_dir(root, file).and_then(|p| path.strip_prefix(p).ok());
    let top = inside
        .and_then(|p| p.components().next())
        .and_then(|c| c.as_os_str().to_str());
    matches!(top, Some("tests" | "benches" | "examples"))
        || is_test_data(path)
        || declared_for_tests(root, path, 0)
}

/// What tests compare with or read, next to the code by the usual names.
fn is_test_data(path: &Path) -> bool {
    let is_rust = path.extension().is_some_and(|e| e == "rs");
    let mut folders = path.iter().filter_map(|p| p.to_str());
    let named = |f: &str| matches!(f, "snapshots" | "testdata" | "test_data" | "fixtures");
    !is_rust && folders.any(named)
}

pub fn is_build_script(root: &Path, file: &str) -> bool {
    package_dir(root, file).is_some_and(|p| p.join("build.rs") == Path::new(file))
}

/// The files of one target, each with the names the harness puts before its tests: several
/// when more than one module has the file.
#[derive(Default)]
pub struct Modules {
    root: PathBuf,
    files: BTreeMap<PathBuf, Vec<String>>,
}

impl Modules {
    /// Follows the `mod` lines from the file that starts the target.
    pub fn from(root: &Path) -> Self {
        let mut out = Self {
            root: root.to_path_buf(),
            ..Self::default()
        };
        if let Some(folder) = root.parent() {
            out.add(root, folder, "", 0);
        }
        out
    }

    /// Whether the `mod` lines lead to `file`.
    pub fn lead_to(&self, file: &Path) -> bool {
        let known = file.canonicalize();
        known.is_ok_and(|file| self.files.contains_key(&file))
    }

    pub fn prefixes(&self, file: &Path) -> Vec<String> {
        let found = file.canonicalize().ok().and_then(|f| self.files.get(&f));
        // A macro can hide the `mod` line, and then the usual layout has to do.
        found.map_or_else(
            || module_path(&self.root, file).into_iter().collect(),
            Vec::clone,
        )
    }

    /// `below` is the folder of the modules that `file` declares.
    fn add(&mut self, file: &Path, below: &Path, prefix: &str, depth: usize) {
        let (Ok(text), Ok(known)) = (std::fs::read_to_string(file), file.canonicalize()) else {
            return;
        };
        let Ok(parsed) = syn::parse_file(&text) else {
            return;
        };
        let names = self.files.entry(known).or_default();
        if depth > 64 || names.iter().any(|n| n == prefix) {
            return;
        }
        names.push(prefix.to_string());
        let beside = file.parent().unwrap_or(below);
        self.follow(&parsed.items, beside, below, prefix, depth);
    }

    /// A `path` attribute counts from `beside`, the usual names from `below`.
    fn follow(&mut self, items: &[Item], beside: &Path, below: &Path, prefix: &str, depth: usize) {
        for item in items {
            let Item::Mod(module) = item else { continue };
            let inner = format!("{prefix}{}::", module.ident);
            let folder = below.join(module.ident.unraw().to_string());
            let path = path_attribute(module);
            if let Some((_, items)) = &module.content {
                let folder = path.map_or(folder, |p| below.join(p));
                self.follow(items, &folder, &folder, &inner, depth);
            } else if let Some(path) = path {
                let file = beside.join(path);
                let folder = file.parent().unwrap_or(beside).to_path_buf();
                self.add(&file, &folder, &inner, depth + 1);
            } else {
                self.add(&folder.with_extension("rs"), &folder, &inner, depth + 1);
                self.add(&folder.join("mod.rs"), &folder, &inner, depth + 1);
            }
        }
    }
}

/// The file in `#[path = "file.rs"]`.
fn path_attribute(module: &ItemMod) -> Option<String> {
    module.attrs.iter().find_map(|a| match &a.meta {
        Meta::NameValue(pair) if pair.path.is_ident("path") => match &pair.value {
            Expr::Lit(ExprLit {
                lit: Lit::Str(text),
                ..
            }) => Some(text.value()),
            _ => None,
        },
        _ => None,
    })
}

/// How the harness names what is at the top of `file` in the target that starts at `root`,
/// by the usual layout: `None` when it cannot be part of it.
fn module_path(root: &Path, file: &Path) -> Option<String> {
    let (root, file) = (root.canonicalize().ok()?, file.canonicalize().ok()?);
    if root == file {
        return Some(String::new());
    }
    let inside = file.strip_prefix(root.parent()?).ok()?.with_extension("");
    let mut parts: Vec<&str> = inside.iter().filter_map(|p| p.to_str()).collect();
    if parts.last() == Some(&"mod") {
        parts.pop();
    }
    Some(parts.iter().map(|p| format!("{p}::")).collect())
}

/// Follows `#[cfg(test)] mod name;` up the module tree.
fn declared_for_tests(root: &Path, path: &Path, depth: usize) -> bool {
    if depth > 8 {
        return false;
    }
    let (Some(folder), Some(stem)) = (path.parent(), path.file_stem().and_then(|s| s.to_str()))
    else {
        return false;
    };
    let (folder, name) = if stem == "mod" {
        match (folder.parent(), folder.file_name().and_then(|n| n.to_str())) {
            (Some(above), Some(name)) => (above, name),
            _ => return false,
        }
    } else {
        (folder, stem)
    };
    for parent in parents(folder) {
        if parent == path {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(root.join(&parent)) else {
            continue;
        };
        match declaration(&text, |m| m.ident.unraw() == name) {
            Some(true) => return true,
            Some(false) => return declared_for_tests(root, &parent, depth + 1),
            None => {}
        }
    }
    match declared_by_path(root, path) {
        Some((_, true)) => true,
        Some((parent, false)) => declared_for_tests(root, &parent, depth + 1),
        None => false,
    }
}

/// The file that declares `path` with a `path` attribute, looked for next to it and one folder
/// above, and whether only tests see the module.
fn declared_by_path(root: &Path, path: &Path) -> Option<(PathBuf, bool)> {
    let wanted = root.join(path).canonicalize().ok()?;
    let folders = path.ancestors().skip(1).take(2);
    let entries = folders.filter_map(|f| Some((f, std::fs::read_dir(root.join(f)).ok()?)));
    let files = entries.flat_map(|(f, e)| e.flatten().map(move |e| f.join(e.file_name())));
    files
        .filter(|f| f != path && f.extension().is_some_and(|e| e == "rs"))
        .find_map(|file| {
            let text = std::fs::read_to_string(root.join(&file)).ok()?;
            let folder = root.join(file.parent()?);
            let is_it = |m: &ItemMod| {
                let target = path_attribute(m).and_then(|p| folder.join(p).canonicalize().ok());
                target.as_ref() == Some(&wanted)
            };
            let for_tests = declaration(text.contains("#[path").then_some(&text)?, is_it)?;
            Some((file, for_tests))
        })
}

fn parents(folder: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = ["mod.rs", "lib.rs", "main.rs"]
        .iter()
        .map(|n| folder.join(n))
        .collect();
    found.push(folder.with_extension("rs"));
    found
}

/// Whether the `mod name;` that `is_it` picks is there, and if so, whether only tests see it.
fn declaration(text: &str, is_it: impl Fn(&ItemMod) -> bool) -> Option<bool> {
    let file = syn::parse_file(text).ok()?;
    file.items.iter().find_map(|item| match item {
        Item::Mod(m) if m.content.is_none() && is_it(m) => Some(is_cfg_test(&m.attrs)),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declarations_say_who_sees_the_module() {
        let text = "mod a; #[cfg(test)] mod b; #[cfg(all(test, windows))] mod c;
            #[cfg(not(test))] mod d;";
        let seen = |name: &str| declaration(text, |m| m.ident == name);
        assert_eq!(seen("a"), Some(false));
        assert_eq!(seen("b"), Some(true));
        assert_eq!(seen("c"), Some(true));
        assert_eq!(seen("d"), Some(false));
        assert_eq!(seen("e"), None);
    }

    #[test]
    fn module_paths_start_at_the_root_of_the_target() {
        let here = Path::new(env!("CARGO_MANIFEST_DIR")).join("tools");
        let path = |root: &str, file: &str| module_path(&here.join(root), &here.join(file));
        let main = "redproof/main.rs";
        assert_eq!(path(main, main).as_deref(), Some(""));
        assert_eq!(path(main, "redproof/judge.rs").as_deref(), Some("judge::"));
        assert_eq!(path(main, "common/git.rs"), None);
    }

    #[test]
    fn a_module_with_a_path_has_the_name_of_its_mod_line() {
        let here = Path::new(env!("CARGO_MANIFEST_DIR")).join("tools");
        let modules = Modules::from(&here.join("redproof/main.rs"));
        let prefixes = |file: &str| modules.prefixes(&here.join(file));
        assert_eq!(prefixes("common/git.rs"), ["git::"]);
        assert_eq!(prefixes("redproof/judge.rs"), ["judge::"]);
        assert_eq!(prefixes("redproof/main.rs"), [""]);
        assert!(prefixes("scorer/main.rs").is_empty());
    }

    #[test]
    fn only_the_test_folder_of_a_package_holds_test_files() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        assert!(is_test_file(root, "tests/it.rs"));
        assert!(!is_test_file(root, "src/examples/loader.rs"));
        assert!(!is_build_script(root, "src/rebuild.rs"));
        assert!(is_test_file(root, "src/snapshots/a.snap"));
        assert!(!is_test_file(root, "src/fixtures/a.rs"));
    }
}
