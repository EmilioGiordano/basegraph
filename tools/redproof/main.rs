//! Checks that the tests of a diff fail once each of its changes is reverted, with a
//! single build that holds both versions of every changed function.

mod build;
#[path = "../common/cargo.rs"]
mod cargo;
mod functions;
#[path = "../common/git.rs"]
mod git;
mod instrument;
mod judge;
mod report;
mod runner;
mod sites;
mod snapshot;
mod test_files;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use clap::Parser;

use build::{Build, CompileError, TestBinary};
use instrument::Placed;
use runner::Runner;
use sites::{Changes, Site};
use snapshot::Snapshot;

#[derive(Parser)]
#[command(
    name = "redproof",
    about = "Prove that tests fail without the change they cover"
)]
struct Cli {
    /// Repository or worktree to check, uncommitted changes included.
    #[arg(default_value = ".")]
    repo: PathBuf,
    /// The change is everything since the merge base with this revision.
    #[arg(long, default_value = "origin/main")]
    base: String,
    /// Packages whose tests run (default: the ones the diff touches).
    #[arg(short, long = "package")]
    packages: Vec<String>,
    /// Folder of the Cargo workspace inside the repository.
    #[arg(long, default_value = "")]
    cargo_dir: PathBuf,
    /// Folder for the checkout, the build and scratch files.
    #[arg(long, env = "REDPROOF_HOME")]
    home: Option<PathBuf>,
    /// Use this existing checkout. Its files are overwritten.
    #[arg(long)]
    checkout: Option<PathBuf>,
    /// Reuse this target directory.
    #[arg(long)]
    target_dir: Option<PathBuf>,
    /// Build jobs for cargo.
    #[arg(short, long)]
    jobs: Option<usize>,
    /// Tests that run at the same time.
    #[arg(long, default_value_t = 8)]
    test_threads: usize,
    /// Seconds one test may take with the change in place.
    #[arg(long, default_value_t = 300)]
    timeout: u64,
    /// Print where the time went to stderr.
    #[arg(long)]
    timings: bool,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let report = run(&cli)?;
    print!("{}", report.text());
    if report.has_gaps() {
        std::process::exit(1);
    }
    Ok(())
}

fn run(cli: &Cli) -> Result<report::Report> {
    let repo = std::path::absolute(&cli.repo).context("resolving the repository")?;
    let home = match &cli.home {
        Some(home) => std::path::absolute(home).context("resolving the home folder")?,
        None => default_home(&repo)?,
    };
    let scratch = home.join("scratch");
    std::fs::create_dir_all(&scratch).context("creating the scratch folder")?;
    // Held until the end: a second run in the same folder would swap files under this build.
    let lock = std::fs::File::create(home.join("lock")).context("creating the lock file")?;
    lock.lock().context("waiting for another redproof")?;
    let checkout = cli.checkout.clone().unwrap_or_else(|| home.join("tree"));
    let target = cli
        .target_dir
        .clone()
        .unwrap_or_else(|| home.join("target"));

    let mut clock = Clock::new(cli.timings);
    let snapshot = Snapshot::take(&repo, &cli.base, &checkout, &scratch)?;
    let mut diff = read_diff(&snapshot)?;
    if diff.changes.sites.is_empty() && diff.changes.new_tests.is_empty() {
        return Ok(report::Report {
            base: snapshot.base,
            fixed: diff.changes.fixed,
            ..Default::default()
        });
    }
    clock.lap("snapshot and diff");

    let cargo_dir = snapshot.dir.join(&cli.cargo_dir);
    let packages = if cli.packages.is_empty() {
        touched_packages(&snapshot.dir, &cargo_dir, &diff.files)?
    } else {
        cli.packages.clone()
    };
    let built = build_instrumented(&snapshot, &mut diff, |dir| {
        build::build_tests(dir, &cargo_dir, &target, &packages, cli.jobs)
    });
    // The checkout never keeps instrumented files, whatever happened to the build.
    snapshot.restore()?;
    let binaries = built?;
    clock.lap("build");

    let runner = Runner {
        binaries,
        threads: cli.test_threads.max(1),
        scratch,
        first_timeout: Duration::from_secs(cli.timeout),
    };
    judge::judge(&runner, diff.changes, snapshot.base, &mut clock)
}

struct Diff {
    changes: Changes,
    /// Every changed Rust file, tests included.
    files: Vec<String>,
}

fn read_diff(snapshot: &Snapshot) -> Result<Diff> {
    let mut diff = Diff {
        changes: Changes::default(),
        files: Vec::new(),
    };
    for file in snapshot.changed_rust_files()? {
        let new_text = read_source(&snapshot.dir.join(&file.path))?;
        let old_text = match &file.old_path {
            Some(path) => Some(without_bom(snapshot.base_text(path)?).replace("\r\n", "\n")),
            None => None,
        };
        let new = match functions::index(&new_text) {
            Ok(index) => index,
            Err(error) => {
                diff.changes
                    .fix(&file.path, "whole file", &error.to_string());
                continue;
            }
        };
        let old = old_text
            .as_deref()
            .and_then(|text| Some((functions::index(text).ok()?, text)));
        if test_files::is_test_file(&snapshot.dir, Path::new(&file.path)) {
            let empty = functions::FileIndex::default();
            diff.changes
                .add_tests(old.as_ref().map_or(&empty, |(i, _)| i), &new);
        } else if file.path.ends_with("build.rs") {
            diff.changes
                .fix(&file.path, "build script", "runs at build time");
        } else {
            diff.changes
                .add_file(&file.path, old.as_ref().map(|(i, t)| (i, *t)), &new);
        }
        diff.files.push(file.path);
    }
    Ok(diff)
}

/// Builds until it compiles, leaving out the changes whose old body no longer fits.
fn build_instrumented(
    snapshot: &Snapshot,
    diff: &mut Diff,
    build: impl Fn(&Path) -> Result<Build>,
) -> Result<Vec<TestBinary>> {
    loop {
        snapshot.restore()?;
        let placed = write_instrumented(&snapshot.dir, &diff.changes)?;
        let errors = match build(&snapshot.dir)? {
            Build::Ready(binaries) => return Ok(binaries),
            Build::Failed(errors) => errors,
        };
        let guilty = guilty_sites(&errors, &placed);
        if guilty.is_empty() {
            let texts: Vec<&str> = errors.iter().map(|e| e.text.as_str()).collect();
            bail!("the change itself does not compile:\n{}", texts.join("\n"));
        }
        let sites = std::mem::take(&mut diff.changes.sites);
        for site in sites {
            match guilty.get(&site.id) {
                Some(why) => diff.changes.fix(
                    &site.file,
                    &site.function.label,
                    &format!("the old body does not compile alone: {why}"),
                ),
                None => diff.changes.sites.push(site),
            }
        }
    }
}

type PlacedFiles = BTreeMap<PathBuf, Vec<Placed>>;

fn write_instrumented(dir: &Path, changes: &Changes) -> Result<PlacedFiles> {
    let mut by_file: BTreeMap<&str, Vec<&Site>> = BTreeMap::new();
    for site in &changes.sites {
        by_file.entry(&site.file).or_default().push(site);
    }
    let mut placed = PlacedFiles::new();
    for (file, sites) in by_file {
        let path = dir.join(file);
        let revived = changes.revived.get(file).map_or("", String::as_str);
        let (text, places) = instrument::instrument(&read_source(&path)?, &sites, revived);
        std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
        placed.insert(path, places);
    }
    Ok(placed)
}

/// The sites the errors point at, each with its first message.
fn guilty_sites(errors: &[CompileError], placed: &PlacedFiles) -> BTreeMap<usize, String> {
    let mut guilty = BTreeMap::new();
    for error in errors {
        let hit = error.places.iter().find_map(|(path, lines)| {
            let places = placed
                .iter()
                .find(|(p, _)| same_file(p, path))
                .map(|(_, places)| places)?;
            places
                .iter()
                .find(|p| p.lines.start < lines.end && lines.start < p.lines.end)
        });
        if let Some(place) = hit {
            guilty
                .entry(place.site)
                .or_insert_with(|| error.text.clone());
        }
    }
    guilty
}

fn same_file(a: &Path, b: &Path) -> bool {
    a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

fn touched_packages(dir: &Path, cargo_dir: &Path, files: &[String]) -> Result<Vec<String>> {
    let packages = build::workspace_packages(cargo_dir)?;
    let names: BTreeSet<String> = files
        .iter()
        .filter_map(|file| {
            let path = dir.join(file);
            packages
                .iter()
                .filter(|p| path.starts_with(&p.dir))
                .max_by_key(|p| p.dir.components().count())
                .map(|p| p.name.clone())
        })
        .collect();
    if names.is_empty() {
        bail!("the change is outside the workspace packages: name the packages to test with -p");
    }
    Ok(names.into_iter().collect())
}

/// With LF line ends, as git stores them: a string over two lines must not look changed.
fn read_source(path: &Path) -> Result<String> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    Ok(without_bom(text).replace("\r\n", "\n"))
}

fn without_bom(text: String) -> String {
    match text.strip_prefix('\u{feff}') {
        Some(rest) => rest.to_string(),
        None => text,
    }
}

/// One folder per repository path, outside of it: builds inside a synced folder are slow.
fn default_home(repo: &Path) -> Result<PathBuf> {
    let root = std::env::var_os("LOCALAPPDATA")
        .or_else(|| std::env::var_os("XDG_CACHE_HOME"))
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".cache")))
        .context("no cache folder: pass --home")?;
    let name: String = repo
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect();
    Ok(root.join("redproof").join(name.trim_matches('-')))
}

pub struct Clock {
    enabled: bool,
    last: Instant,
}

impl Clock {
    fn new(enabled: bool) -> Self {
        Self {
            enabled,
            last: Instant::now(),
        }
    }

    pub fn lap(&mut self, name: &str) {
        if self.enabled {
            eprintln!("{name}: {:.1}s", self.last.elapsed().as_secs_f64());
        }
        self.last = Instant::now();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_error_is_blamed_on_the_site_that_holds_it() {
        let path = PathBuf::from("a.rs");
        let placed = PlacedFiles::from([(
            path.clone(),
            vec![
                Placed {
                    site: 1,
                    lines: 3..9,
                },
                Placed {
                    site: 2,
                    lines: 12..15,
                },
            ],
        )]);
        let error = |lines| CompileError {
            places: vec![(path.clone(), lines)],
            text: "no".to_string(),
        };
        assert_eq!(
            guilty_sites(&[error(13..14)], &placed)
                .keys()
                .collect::<Vec<_>>(),
            [&2]
        );
        assert!(guilty_sites(&[error(9..12)], &placed).is_empty());
    }
}
