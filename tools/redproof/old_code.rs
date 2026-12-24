//! The second build: all the old code with the new tests, as a revert by hand would leave
//! it. It answers for the changes that no switch can express.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::build::{Build, CompileError, TestBinary};
use crate::functions::{module_ends, split_imports, test_regions, test_units, Unit};
use crate::sites::NewTest;
use crate::snapshot::{ChangedFile, Snapshot};
use crate::test_files::is_test_file;
use crate::{is_rust, old_source, read_source, same_file};

pub enum OldCode {
    Built(Built),
    /// The old code does not build next to the new tests, for this reason.
    Impossible(String),
}

#[derive(Default)]
pub struct Built {
    pub binaries: Vec<TestBinary>,
    /// New tests that do not compile without the change.
    pub uncompilable: BTreeSet<NewTest>,
    /// New tests whose file or module the old code does not have.
    pub homeless: BTreeSet<NewTest>,
    /// New tests that went with others that do not compile.
    pub taken_along: BTreeSet<NewTest>,
    /// The new manifest or lock file stayed.
    pub new_manifest: bool,
}

const ROUNDS: usize = 12;

/// Leaves the checkout changed: the caller restores it.
pub fn build(
    snapshot: &Snapshot,
    files: &[ChangedFile],
    new_tests: &[NewTest],
    build: impl Fn() -> Result<Build>,
) -> Result<OldCode> {
    snapshot.restore()?;
    let mut out = Built::default();
    let mut with_tests = Vec::new();
    // Asked before any file changes: the answer depends on the modules above.
    let for_tests: Vec<bool> = files
        .iter()
        .map(|f| is_test_file(&snapshot.dir, f.name()))
        .collect();
    let packages = new_or_gone_packages(files);
    for (file, for_tests) in files.iter().zip(for_tests) {
        if packages
            .iter()
            .any(|p| Path::new(file.name()).starts_with(p))
        {
            // The new manifests list these packages, and the old code never uses them.
            let in_it = |t: &&NewTest| Some(&t.file) == file.path.as_ref();
            out.homeless.extend(new_tests.iter().filter(in_it).cloned());
        } else if for_tests {
            if let (Some(path), true) = (&file.path, is_rust(file)) {
                let path = snapshot.dir.join(path);
                let text = read_source(&path)?;
                // One that does not parse, such as a sample of broken code, stays as it is.
                write(&path, &split_imports(&text).unwrap_or(text))?;
                with_tests.push((path, true));
            }
        } else if is_manifest(file.name()) {
            // The new tests may need a dependency that came with them.
            out.new_manifest = true;
        } else if is_rust(file) {
            let (path, modules) = put_back(snapshot, file)?;
            let lost = |t: &&NewTest| Some(&t.file) == file.path.as_ref() && !modules.hold(&t.path);
            out.homeless.extend(new_tests.iter().filter(lost).cloned());
            with_tests.extend(path.map(|p| (p, false)));
        } else if file.old_path.is_some() {
            // An added one stays: the old code cannot use it, but a new test may.
            snapshot.put_back(file)?;
        }
    }
    for _ in 0..ROUNDS {
        let errors = match build()? {
            Build::Ready(binaries) => {
                out.binaries = binaries;
                return Ok(OldCode::Built(out));
            }
            Build::Failed(errors) => errors,
        };
        let mut progress = false;
        for (path, whole) in &with_tests {
            let Some(gone) = drop_broken(path, *whole, &errors)? else {
                continue;
            };
            progress = true;
            for unit in gone {
                let lost = |t: &&NewTest| {
                    unit.tests.contains(&t.path) && same_file(&snapshot.dir.join(&t.file), path)
                };
                let into = if unit.tests.len() > 1 {
                    &mut out.taken_along
                } else {
                    &mut out.uncompilable
                };
                into.extend(new_tests.iter().filter(lost).cloned());
            }
        }
        if !progress {
            let first = errors.first().map(|e| e.text.clone());
            return Ok(OldCode::Impossible(first.unwrap_or_default()));
        }
    }
    Ok(OldCode::Impossible("too many build rounds".to_string()))
}

fn is_manifest(path: &str) -> bool {
    let name = Path::new(path).file_name().and_then(|n| n.to_str());
    matches!(name, Some("Cargo.toml" | "Cargo.lock"))
}

/// The folders whose manifest the change added or removed.
fn new_or_gone_packages(files: &[ChangedFile]) -> Vec<&Path> {
    let moved = |f: &&ChangedFile| f.path != f.old_path;
    let manifests = files
        .iter()
        .filter(moved)
        .flat_map(|f| [&f.path, &f.old_path]);
    let manifests = manifests.flatten().map(Path::new);
    let folders = manifests.filter(|p| p.file_name().is_some_and(|n| n == "Cargo.toml"));
    folders
        .filter_map(Path::parent)
        .filter(|p| !p.as_os_str().is_empty())
        .collect()
}

/// The inline modules of the old file that got their new tests.
#[derive(Default)]
struct Modules(BTreeSet<String>);

impl Modules {
    /// `test` is a path such as `parser::tests::reads`.
    fn hold(&self, test: &str) -> bool {
        self.0.contains(test)
    }
}

/// Writes the old product code of one file with the tests that the new version has in it.
fn put_back(snapshot: &Snapshot, file: &ChangedFile) -> Result<(Option<PathBuf>, Modules)> {
    let new = match &file.path {
        Some(path) => {
            let path = snapshot.dir.join(path);
            let text = read_source(&path)?;
            std::fs::remove_file(&path).context("removing the new version")?;
            text
        }
        None => String::new(),
    };
    let Some(old_path) = &file.old_path else {
        return Ok((None, Modules::default()));
    };
    let old = old_source(snapshot, old_path)?;
    let (text, modules) = match file.path {
        // Without the new tests when one of the two does not parse.
        Some(_) => with_tests_of(&new, old.clone()).unwrap_or((old, Modules::default())),
        None => (old, Modules::default()),
    };
    let path = snapshot.dir.join(old_path);
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder).context("creating the old folder")?;
    }
    write(&path, &text)?;
    Ok((Some(path), modules))
}

/// The product code of `old` with the test code of `new`, each piece in its module.
fn with_tests_of(new: &str, mut old: String) -> Result<(String, Modules)> {
    for region in test_regions(&old)? {
        blank(&mut old, &region.range);
    }
    let mut pieces: BTreeMap<String, String> = BTreeMap::new();
    for region in test_regions(new)? {
        let text = pieces.entry(region.module.clone()).or_default();
        text.push_str(&region.text(new));
    }
    let mut ends: Vec<(String, usize)> = module_ends(&old)?.into_iter().collect();
    ends.sort_by_key(|(_, at)| std::cmp::Reverse(*at));
    for (module, at) in ends {
        if let Some(text) = pieces.remove(&module) {
            old.insert_str(at, &text);
        }
    }
    let old = split_imports(&old)?;
    let held = test_units(&old, false)?.into_iter().flat_map(|u| u.tests);
    let modules = Modules(held.collect());
    Ok((old, modules))
}

/// Takes the smallest pieces of test code with errors out of the file and gives them back,
/// `None` when no error is in its test code.
fn drop_broken(path: &Path, whole: bool, errors: &[CompileError]) -> Result<Option<Vec<Unit>>> {
    let lines: Vec<&Range<usize>> = errors
        .iter()
        .filter_map(|e| e.places.first())
        .filter(|(place, _)| same_file(place, path))
        .map(|(_, lines)| lines)
        .collect();
    if lines.is_empty() {
        return Ok(None);
    }
    let mut text = read_source(path)?;
    let broken = match broken_units(&text, whole, &lines) {
        Ok(broken) if !broken.is_empty() => broken,
        _ => return Ok(None),
    };
    for unit in &broken {
        blank(&mut text, &unit.range);
    }
    write(path, &text)?;
    Ok(Some(broken))
}

fn broken_units(text: &str, whole: bool, errors: &[&Range<usize>]) -> Result<Vec<Unit>> {
    let line = |at: usize| text[..at].bytes().filter(|b| *b == b'\n').count() + 1;
    let units: Vec<(Unit, (usize, usize))> = test_units(text, whole)?
        .into_iter()
        .map(|u| (line(u.range.start), line(u.range.end), u))
        .map(|(first, last, unit)| (unit, (first, last)))
        .collect();
    let mut broken = BTreeSet::new();
    for error in errors {
        let holds = |(first, last): &(usize, usize)| *first <= error.start && error.end <= last + 1;
        let around = units.iter().map(|(_, lines)| lines).filter(|l| holds(l));
        // Units that share their lines cannot be told apart.
        let smallest = around.min_by_key(|(first, last)| last - first);
        broken.extend(smallest.copied());
    }
    let hit = units
        .into_iter()
        .filter(|(_, lines)| broken.contains(lines));
    Ok(hit.map(|(unit, _)| unit).collect())
}

/// Keeps the line numbers of what follows.
fn blank(text: &mut String, range: &Range<usize>) {
    let spaces: String = text[range.clone()]
        .bytes()
        .map(|b| if b == b'\n' { '\n' } else { ' ' })
        .collect();
    text.replace_range(range.clone(), &spaces);
}

fn write(path: &Path, text: &str) -> Result<()> {
    std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = "fn a() {}\n#[cfg(test)]\nmod tests {\n    use super::x;\n    #[test]\n    fn t() { x() }\n    #[test]\n    fn u() {}\n}\n";

    #[test]
    fn an_error_takes_only_the_piece_that_holds_it() {
        let test = broken_units(TEXT, false, &[&(6..7)]).unwrap();
        assert_eq!(
            (test.len(), &test[0].tests[..]),
            (1, &["tests::t".to_string()][..])
        );
        let import = broken_units(TEXT, false, &[&(4..5)]).unwrap();
        assert_eq!(&TEXT[import[0].range.clone()], "use super::x;");
        assert!(import[0].tests.is_empty());
        assert!(broken_units(TEXT, false, &[&(1..2)]).unwrap().is_empty());
    }

    #[test]
    fn blanking_keeps_the_lines() {
        let mut text = TEXT.to_string();
        let unit = &test_units(TEXT, false).unwrap()[1];
        blank(&mut text, &unit.range);
        assert!(!text.contains("fn t") && text.contains("fn u"));
        assert_eq!(text.lines().count(), TEXT.lines().count());
    }

    #[test]
    fn new_tests_go_to_their_module_in_the_old_code() {
        let tests = |n: u8| format!("#[cfg(test)] mod tests {{ #[test] fn t() {{ x({n}) }} }}");
        let old = format!("mod p {{ fn a() {{ 1 }} {} }}", tests(1));
        let new = format!(
            "mod p {{ fn a() {{ 2 }} {} }} mod q {{ {} }}",
            tests(2),
            tests(3)
        );
        let (text, modules) = with_tests_of(&new, old).unwrap();
        assert!(text.contains("{ 1 }") && text.contains("x(2)"));
        assert!(!text.contains("x(1)") && !text.contains("x(3)"));
        assert!(modules.hold("p::tests::t") && !modules.hold("q::tests::t"));
        assert_eq!(test_units(&text, false).unwrap()[0].tests, ["p::tests::t"]);
    }
}
