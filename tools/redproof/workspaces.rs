//! Which packages of which Cargo workspaces to test.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use crate::build::{workspace, Package, Program, TestBinary};
use crate::is_rust;
use crate::report::{Report, Verdict};
use crate::sites::{Fixed, NewTest};
use crate::snapshot::ChangedFile;
use crate::test_files::Modules;

pub struct Target {
    pub dir: PathBuf,
    pub packages: Vec<String>,
}

/// The workspace that holds the folder `inside` of the checkout, as Cargo would find it.
pub fn around(root: &Path, inside: &Path) -> Result<PathBuf> {
    let mut above = inside.ancestors();
    let Some(near) = above.find(|d| root.join(d).join("Cargo.toml").exists()) else {
        bail!("no Cargo.toml in this folder or above: name the one that has it with --cargo-dir");
    };
    let found = workspace(&root.join(near))?.root;
    // A workspace above the repository is not in the checkout.
    let dir = found.strip_prefix(root).unwrap_or(near);
    Ok(dir.to_path_buf())
}

/// `named` packages go to the workspaces that have them. Without any, the ones the diff
/// touches are taken.
pub fn choose(
    root: &Path,
    dirs: &[PathBuf],
    named: &[String],
    files: &[ChangedFile],
) -> Result<Vec<Target>> {
    if let ([dir], [_, ..]) = (dirs, named) {
        return Ok(vec![Target {
            dir: root.join(dir),
            packages: named.to_vec(),
        }]);
    }
    let mut targets = Vec::new();
    for dir in dirs {
        let within = || format!("in the workspace {}", dir.display());
        let known = workspace(&root.join(dir)).with_context(within)?.packages;
        let packages = if named.is_empty() {
            let touched = touched(root, &known, files).with_context(within)?;
            eprintln!("testing {} (-p to choose)", touched.join(", "));
            touched
        } else {
            let here = |name: &&String| known.iter().any(|p| p.name == **name);
            named.iter().filter(here).cloned().collect()
        };
        if packages.is_empty() {
            bail!("no -p names a package {}", within());
        }
        targets.push(Target {
            dir: root.join(dir),
            packages,
        });
    }
    let nowhere = |name: &&String| !targets.iter().any(|t| t.packages.contains(name));
    if let Some(name) = named.iter().find(nowhere) {
        bail!("no --cargo-dir has the package {name}");
    }
    Ok(targets)
}

impl Target {
    /// Folders of the tested packages, also of one that had nothing to build.
    pub fn package_dirs(&self, built: &[TestBinary]) -> BTreeSet<PathBuf> {
        let known = workspace(&self.dir).map_or_else(|_| Vec::new(), |w| w.packages);
        let named = known
            .into_iter()
            .filter(|p| self.packages.contains(&p.name));
        let built = built.iter().map(|b| b.package_dir.clone());
        named.map(|p| p.dir).chain(built).collect()
    }

    /// The programs that hold the new tests, or the product code alone when there are none.
    /// `None` when that cannot be told, and then all of them are needed.
    pub fn programs(&self, root: &Path, new_tests: &[NewTest]) -> Option<Vec<Program>> {
        let known = workspace(&self.dir).ok()?.packages;
        let named = |name: &String| known.iter().find(|p| p.name == *name);
        let packages: Vec<&Package> = self.packages.iter().map(named).collect::<Option<_>>()?;
        let files: BTreeSet<PathBuf> = new_tests.iter().map(|t| root.join(&t.file)).collect();
        let mut left: BTreeSet<&PathBuf> = files
            .iter()
            .filter(|f| packages.iter().any(|p| f.starts_with(&p.dir)))
            .collect();
        let all = packages.iter().flat_map(|p| &p.programs);
        if left.is_empty() {
            let product = all.filter(|p| p.is_product() && !p.conditional);
            return Some(product.cloned().collect());
        }
        let mut needed = Vec::new();
        for program in all {
            let modules = Modules::from(&program.source);
            let held: Vec<&PathBuf> = files.iter().filter(|f| modules.lead_to(f)).collect();
            if !held.is_empty() {
                needed.push(program.clone());
                left.retain(|f| !held.contains(f));
            }
        }
        let sure = left.is_empty() && !needed.iter().any(|p| p.conditional);
        sure.then_some(needed)
    }
}

fn touched(root: &Path, packages: &[Package], files: &[ChangedFile]) -> Result<Vec<String>> {
    let names: BTreeSet<String> = files
        .iter()
        .filter(|f| is_rust(f))
        .filter_map(|file| owner(packages, &root.join(file.name())))
        .map(|p| p.name.clone())
        .collect();
    if names.is_empty() {
        bail!("the change is outside the workspace packages: name the packages to test with -p");
    }
    Ok(names.into_iter().collect())
}

fn owner<'a>(packages: &'a [Package], path: &Path) -> Option<&'a Package> {
    packages
        .iter()
        .filter(|p| path.starts_with(&p.dir))
        .max_by_key(|p| p.dir.components().count())
}

/// Why the tests of each file did not run, where that is known. `tested` are package folders.
pub fn reasons(
    root: &Path,
    not_run: &[NewTest],
    tested: &BTreeSet<PathBuf>,
) -> BTreeMap<String, String> {
    let files: BTreeSet<&String> = not_run.iter().map(|t| &t.file).collect();
    let with_reason = |file: &String| Some((file.clone(), reason(root, file, tested)?));
    files.into_iter().filter_map(with_reason).collect()
}

fn reason(root: &Path, file: &str, tested: &BTreeSet<PathBuf>) -> Option<String> {
    let home = home_of(root, file)?;
    if tested.contains(&home.package_dir) {
        return Some("ignored or left out by a cfg".to_string());
    }
    Some(format!("to run them {}", home.options))
}

/// "No test runs it" is not known of a function when the tests of its own package did not run.
pub fn set_apart(root: &Path, report: &mut Report, tested: &BTreeSet<PathBuf>) {
    let mut homes: BTreeMap<String, Option<Home>> = BTreeMap::new();
    let Report { sites, fixed, .. } = report;
    sites.retain(|(site, verdict)| {
        if !matches!(verdict, Verdict::Unreached | Verdict::NewCode(0)) {
            return true;
        }
        let home = homes
            .entry(site.file.clone())
            .or_insert_with(|| home_of(root, &site.file));
        let Some(home) = home.as_ref().filter(|h| !tested.contains(&h.package_dir)) else {
            return true;
        };
        fixed.push(Fixed {
            file: site.file.clone(),
            label: format!("{}:{}", site.function.label, site.function.line),
            reason: format!(
                "the tests of this package did not run, {} for them",
                home.options
            ),
        });
        false
    });
}

struct Home {
    package_dir: PathBuf,
    /// What to add to the command for the tests of the package.
    options: String,
}

fn home_of(root: &Path, file: &str) -> Option<Home> {
    let path = root.join(file);
    let mut above = path.ancestors().skip(1).take_while(|d| d.starts_with(root));
    let home = above.find(|d| d.join("Cargo.toml").exists())?;
    let found = workspace(home).ok()?;
    let package = owner(&found.packages, &path)?;
    let dir = found.root.strip_prefix(root).ok()?;
    let mut options = format!("add -p {}", package.name);
    if dir != Path::new("") {
        let dir = dir.display().to_string().replace('\\', "/");
        options.push_str(&format!(" --cargo-dir {dir}"));
    }
    Some(Home {
        package_dir: package.dir.clone(),
        options,
    })
}
