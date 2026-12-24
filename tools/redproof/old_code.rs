//! The second build: all the old code with the new tests, as a revert by hand would leave
//! it. It answers for the changes that no switch can express.

use std::collections::BTreeSet;
use std::ops::Range;
use std::path::Path;

use anyhow::{Context, Result};

use crate::build::{Build, CompileError, TestBinary};
use crate::functions::{test_ranges, test_regions};
use crate::sites::NewTest;
use crate::snapshot::{ChangedFile, Snapshot};
use crate::test_files::is_test_file;
use crate::{old_source, read_source, same_file};

pub enum OldCode {
    Built {
        binaries: Vec<TestBinary>,
        /// New tests that do not compile without the change.
        uncompilable: BTreeSet<NewTest>,
    },
    /// The old code does not build next to the new tests, for this reason.
    Impossible(String),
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
    let test_files: Vec<&str> = files
        .iter()
        .filter_map(|f| f.path.as_deref())
        .filter(|p| is_test_file(&snapshot.dir, p))
        .collect();
    let mut uncompilable = BTreeSet::new();
    for file in files {
        let is_test = file
            .path
            .as_deref()
            .is_some_and(|p| test_files.contains(&p));
        if !is_test {
            put_back(snapshot, file)?;
        }
        if let (Some(path), None, false) = (&file.path, &file.old_path, is_test) {
            uncompilable.extend(new_tests.iter().filter(|t| t.file == *path).cloned());
        }
    }
    for _ in 0..ROUNDS {
        let errors = match build()? {
            Build::Ready(binaries) => {
                return Ok(OldCode::Built {
                    binaries,
                    uncompilable,
                })
            }
            Build::Failed(errors) => errors,
        };
        let mut progress = false;
        for test_file in new_tests.iter().map(|t| &t.file).collect::<BTreeSet<_>>() {
            let whole = test_files.contains(&test_file.as_str());
            let Some(dropped) = drop_broken(&snapshot.dir, test_file, whole, &errors)? else {
                continue;
            };
            progress = true;
            let gone = |t: &&NewTest| match &dropped {
                Dropped::Everything => t.file == *test_file,
                Dropped::Tests(paths) => t.file == *test_file && paths.contains(&t.path),
            };
            uncompilable.extend(new_tests.iter().filter(gone).cloned());
        }
        if !progress {
            let first = errors.first().map(|e| e.text.clone());
            return Ok(OldCode::Impossible(first.unwrap_or_default()));
        }
    }
    Ok(OldCode::Impossible("too many build rounds".to_string()))
}

/// The old product code of one file, with the tests the new version has in it.
fn put_back(snapshot: &Snapshot, file: &ChangedFile) -> Result<()> {
    let tests = match &file.path {
        Some(path) => {
            let path = snapshot.dir.join(path);
            let new = read_source(&path)?;
            std::fs::remove_file(&path).context("removing the new version")?;
            let regions = test_regions(&new)?;
            regions
                .iter()
                .map(|r| format!("\n{}\n", &new[r.clone()]))
                .collect()
        }
        None => String::new(),
    };
    let Some(old_path) = &file.old_path else {
        return Ok(());
    };
    let mut old = old_source(snapshot, old_path)?;
    if file.path.is_some() {
        for region in test_regions(&old)? {
            blank(&mut old, &region);
        }
    }
    let path = snapshot.dir.join(old_path);
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder).context("creating the old folder")?;
    }
    std::fs::write(&path, old + &tests).with_context(|| format!("writing {}", path.display()))
}

#[derive(Debug, PartialEq, Eq)]
enum Dropped {
    Tests(BTreeSet<String>),
    Everything,
}

/// Takes the tests with errors out of `file`, or all its test code when the error is in
/// what they share.
fn drop_broken(
    root: &Path,
    file: &str,
    whole_file: bool,
    errors: &[CompileError],
) -> Result<Option<Dropped>> {
    let path = root.join(file);
    let lines: Vec<&Range<usize>> = errors
        .iter()
        .filter_map(|e| e.places.first())
        .filter(|(place, _)| same_file(place, &path))
        .map(|(_, lines)| lines)
        .collect();
    if lines.is_empty() {
        return Ok(None);
    }
    let mut text = read_source(&path)?;
    let mut regions = test_regions(&text)?;
    if whole_file {
        regions.clear();
        regions.push(0..text.len());
    }
    let Some(dropped) = blank_broken(&mut text, &regions, &lines)? else {
        return Ok(None);
    };
    std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
    Ok(Some(dropped))
}

fn blank_broken(
    text: &mut String,
    regions: &[Range<usize>],
    errors: &[&Range<usize>],
) -> Result<Option<Dropped>> {
    let holds = |range: &Range<usize>, error: &Range<usize>, text: &str| {
        let line = |at: usize| text[..at].bytes().filter(|b| *b == b'\n').count() + 1;
        line(range.start) <= error.start && error.end <= line(range.end) + 1
    };
    let tests = test_ranges(text)?;
    let in_test = |e: &Range<usize>| tests.iter().any(|(_, r)| holds(r, e, text));
    if errors.iter().all(|e| in_test(e)) {
        let broken: Vec<_> = tests
            .iter()
            .filter(|(_, r)| errors.iter().any(|e| holds(r, e, text)))
            .cloned()
            .collect();
        for (_, range) in &broken {
            blank(text, range);
        }
        let paths = broken.into_iter().map(|(path, _)| path).collect();
        return Ok(Some(Dropped::Tests(paths)));
    }
    let hit = |r: &&Range<usize>| errors.iter().any(|e| holds(r, e, text));
    if !regions.iter().any(|r| hit(&r)) {
        return Ok(None);
    }
    for region in regions {
        blank(text, region);
    }
    Ok(Some(Dropped::Everything))
}

/// Keeps the line numbers of what follows.
fn blank(text: &mut String, range: &Range<usize>) {
    let spaces: String = text[range.clone()]
        .bytes()
        .map(|b| if b == b'\n' { '\n' } else { ' ' })
        .collect();
    text.replace_range(range.clone(), &spaces);
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = "fn a() {}\n#[cfg(test)]\nmod tests {\n    use super::x;\n    #[test]\n    fn t() { x() }\n    #[test]\n    fn u() {}\n}\n";

    #[test]
    fn an_error_in_a_test_takes_only_that_test() {
        let mut text = TEXT.to_string();
        let regions = test_regions(TEXT).unwrap();
        let dropped = blank_broken(&mut text, &regions, &[&(6..7)]).unwrap();
        let expected = BTreeSet::from(["tests::t".to_string()]);
        assert_eq!(dropped, Some(Dropped::Tests(expected)));
        assert!(!text.contains("fn t") && text.contains("fn u"));
        assert_eq!(text.lines().count(), TEXT.lines().count());
    }

    #[test]
    fn an_error_in_shared_test_code_takes_all_of_it() {
        let mut text = TEXT.to_string();
        let regions = test_regions(TEXT).unwrap();
        let dropped = blank_broken(&mut text, &regions, &[&(4..5)]).unwrap();
        assert_eq!(dropped, Some(Dropped::Everything));
        assert_eq!(text.trim(), "fn a() {}");
    }

    #[test]
    fn an_error_in_product_code_takes_nothing() {
        let mut text = TEXT.to_string();
        let regions = test_regions(TEXT).unwrap();
        assert_eq!(blank_broken(&mut text, &regions, &[&(1..2)]).unwrap(), None);
        assert_eq!(text, TEXT);
    }
}
