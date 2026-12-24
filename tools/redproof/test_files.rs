//! Tells files that only exist for tests from product code.

use std::path::{Path, PathBuf};

use quote::ToTokens;
use syn::Item;

/// `path` is relative to `root`.
pub fn is_test_file(root: &Path, path: &Path) -> bool {
    let in_test_folder = path.components().any(|c| {
        matches!(
            c.as_os_str().to_str(),
            Some("tests" | "benches" | "examples")
        )
    });
    in_test_folder || declared_for_tests(root, path, 0)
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
        match declaration(&text, name) {
            Some(true) => return true,
            Some(false) => return declared_for_tests(root, &parent, depth + 1),
            None => {}
        }
    }
    false
}

fn parents(folder: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = ["mod.rs", "lib.rs", "main.rs"]
        .iter()
        .map(|n| folder.join(n))
        .collect();
    found.push(folder.with_extension("rs"));
    found
}

/// Whether `mod name;` is there, and if it is, whether only tests see it.
fn declaration(text: &str, name: &str) -> Option<bool> {
    let file = syn::parse_file(text).ok()?;
    file.items.iter().find_map(|item| match item {
        Item::Mod(m) if m.content.is_none() && m.ident == name => Some(m.attrs.iter().any(|a| {
            a.path().is_ident("cfg")
                && a.to_token_stream()
                    .to_string()
                    .replace(' ', "")
                    .contains("(test")
        })),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declarations_say_who_sees_the_module() {
        let text = "mod a; #[cfg(test)] mod b; #[cfg(all(test, windows))] mod c;";
        assert_eq!(declaration(text, "a"), Some(false));
        assert_eq!(declaration(text, "b"), Some(true));
        assert_eq!(declaration(text, "c"), Some(true));
        assert_eq!(declaration(text, "d"), None);
    }

    #[test]
    fn integration_tests_are_test_files() {
        assert!(is_test_file(
            Path::new("."),
            Path::new("crates/a/tests/it.rs")
        ));
    }
}
