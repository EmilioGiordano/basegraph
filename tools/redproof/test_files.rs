//! Tells files that only exist for tests from product code, and where a file sits in its crate.

use std::path::{Path, PathBuf};

use syn::Item;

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
    matches!(top, Some("tests" | "benches" | "examples")) || declared_for_tests(root, path, 0)
}

pub fn is_build_script(root: &Path, file: &str) -> bool {
    package_dir(root, file).is_some_and(|p| p.join("build.rs") == Path::new(file))
}

/// The module path that the test harness prints for the top of this file, by the usual
/// layout; a `#[path]` attribute can make it wrong.
pub fn module_path(root: &Path, file: &str) -> String {
    let inside = package_dir(root, file)
        .and_then(|p| Path::new(file).strip_prefix(p).ok())
        .unwrap_or(Path::new(file));
    let mut parts: Vec<&str> = inside.iter().filter_map(|p| p.to_str()).collect();
    let stem = parts
        .pop()
        .and_then(|f| f.strip_suffix(".rs"))
        .unwrap_or("");
    match parts.first() {
        Some(&"src") if parts.get(1) == Some(&"bin") => return String::new(),
        Some(&"src") => {
            parts.remove(0);
            if !(matches!(stem, "lib" | "main") && parts.is_empty()) {
                parts.push(stem);
            }
        }
        // tests/it.rs and tests/it/main.rs are crates of their own.
        Some(_) if parts.len() == 1 => return String::new(),
        Some(_) => {
            parts.drain(..2);
            if stem != "main" {
                parts.push(stem);
            }
        }
        None => return String::new(),
    }
    if parts.last() == Some(&"mod") {
        parts.pop();
    }
    parts.iter().map(|p| format!("{p}::")).collect()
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
        Item::Mod(m) if m.content.is_none() && m.ident == name => Some(is_cfg_test(&m.attrs)),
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
        assert_eq!(declaration(text, "a"), Some(false));
        assert_eq!(declaration(text, "b"), Some(true));
        assert_eq!(declaration(text, "c"), Some(true));
        assert_eq!(declaration(text, "d"), Some(false));
        assert_eq!(declaration(text, "e"), None);
    }

    #[test]
    fn module_paths_follow_the_usual_layout() {
        // This repository is a package, so its own root serves.
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let paths = [
            ("src/lib.rs", ""),
            ("src/a.rs", "a::"),
            ("src/a/mod.rs", "a::"),
            ("src/a/lib.rs", "a::lib::"),
            ("src/bin/tool.rs", ""),
            ("tests/it.rs", ""),
            ("tests/it/main.rs", ""),
            ("tests/it/part.rs", "part::"),
        ];
        for (file, expected) in paths {
            assert_eq!(module_path(root, file), expected, "{file}");
        }
    }

    #[test]
    fn only_the_test_folder_of_a_package_holds_test_files() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        assert!(is_test_file(root, "tests/it.rs"));
        assert!(!is_test_file(root, "src/examples/loader.rs"));
        assert!(!is_build_script(root, "src/rebuild.rs"));
    }
}
