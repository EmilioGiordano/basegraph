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
mod old_code;
mod report;
mod revive;
mod runner;
mod sites;
mod snapshot;
mod test_files;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use clap::Parser;

use build::{Build, CompileError, TestBinary};
use instrument::Placed;
use runner::Runner;
use sites::{Changes, Old, Site};
use snapshot::{ChangedFile, Snapshot};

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
    #[arg(long, default_value = ".")]
    cargo_dir: PathBuf,
    /// Folder for the checkout, the build and scratch files.
    #[arg(long, env = "REDPROOF_HOME")]
    home: Option<PathBuf>,
    /// Build jobs for cargo.
    #[arg(short, long)]
    jobs: Option<usize>,
    /// Tests that run at the same time.
    #[arg(long, default_value_t = 8)]
    test_threads: usize,
    /// Seconds one test may take with the change in place.
    #[arg(long, default_value_t = 300)]
    timeout: u64,
    /// Seconds one test gets at least without the change, before it counts as hanging.
    #[arg(long, default_value_t = 20)]
    least_timeout: u64,
    /// Run only the new and changed tests.
    #[arg(long)]
    quick: bool,
    /// Print where the time went to stderr.
    #[arg(long)]
    timings: bool,
}

fn main() -> ExitCode {
    match run(&Cli::parse()) {
        Ok(report) => {
            print!("{}", report.text());
            ExitCode::from(u8::from(report.has_gaps()))
        }
        Err(error) => {
            eprintln!("Error: {error:?}");
            ExitCode::from(2)
        }
    }
}

fn run(cli: &Cli) -> Result<report::Report> {
    let repo = std::path::absolute(&cli.repo).context("resolving the repository")?;
    let home = match &cli.home {
        Some(home) => std::path::absolute(home).context("resolving the home folder")?,
        None => default_home(&repo)?,
    };
    let marker = home.join("redproof-home");
    if home.join("tree").exists() && !marker.exists() {
        bail!(
            "{} has a tree folder that is not redproof's, and it would be emptied",
            home.display()
        );
    }
    let scratch = home.join("scratch");
    std::fs::create_dir_all(&scratch).context("creating the scratch folder")?;
    std::fs::write(&marker, "").context("marking the folder")?;
    // Held until the end: a second run in the same folder would swap files under this build.
    let lock = std::fs::File::create(home.join("lock")).context("creating the lock file")?;
    lock.lock().context("waiting for another redproof")?;

    let mut clock = Clock::new(cli.timings);
    let snapshot = Snapshot::take(&repo, &cli.base, &home)?;
    let files = snapshot.changed_files()?;
    let mut changes = read_changes(&snapshot, &files)?;
    clock.lap("snapshot and diff");
    if changes.sites.is_empty() && changes.new_tests.is_empty() {
        return Ok(report::Report {
            base: snapshot.base,
            fixed: changes.fixed,
            ..Default::default()
        });
    }

    let cargo_dir = snapshot.dir.join(&cli.cargo_dir);
    let packages = if cli.packages.is_empty() {
        touched_packages(&snapshot.dir, &cargo_dir, &files)?
    } else {
        cli.packages.clone()
    };
    let target = home.join("target");
    let build = || build::build_tests(&snapshot.dir, &cargo_dir, &target, &packages, cli.jobs);
    let built = build_instrumented(&snapshot, &mut changes, build);
    snapshot.restore()?;
    let runner = Runner {
        binaries: built?,
        threads: cli.test_threads.max(1),
        scratch,
        first_timeout: Duration::from_secs(cli.timeout),
        least_timeout: Duration::from_secs(cli.least_timeout),
    };
    clock.lap("build");

    let base = snapshot.base.clone();
    let report = judge::judge(
        &runner,
        &snapshot.dir,
        changes,
        judge::Scope {
            base,
            quick: cli.quick,
        },
        &mut clock,
        |new_tests| {
            let old = old_code::build(&snapshot, &files, new_tests, build);
            snapshot.restore()?;
            old
        },
    );
    snapshot.restore()?;
    report
}

pub fn is_rust(file: &ChangedFile) -> bool {
    file.name().ends_with(".rs")
}

fn read_changes(snapshot: &Snapshot, files: &[ChangedFile]) -> Result<Changes> {
    let mut changes = Changes::default();
    let (rust, others): (Vec<_>, Vec<_>) = files.iter().partition(|f| is_rust(f));
    for file in rust {
        add_rust(&mut changes, snapshot, file)?;
    }
    for file in others {
        let name = file.name();
        if matters_to_tests(name) && !test_files::is_test_file(&snapshot.dir, name) {
            let removed = if file.path.is_none() { "removed, " } else { "" };
            changes.fix(name, "whole file", &format!("{removed}not Rust"));
        }
    }
    Ok(changes)
}

fn add_rust(changes: &mut Changes, snapshot: &Snapshot, file: &ChangedFile) -> Result<()> {
    let name = file.name();
    let for_tests = test_files::is_test_file(&snapshot.dir, name);
    let Some(path) = &file.path else {
        if !for_tests {
            changes.fix(name, "whole file", "file removed");
        }
        return Ok(());
    };
    if test_files::is_build_script(&snapshot.dir, path) {
        changes.fix(path, "build script", "runs at build time");
        return Ok(());
    }
    let old_text = match &file.old_path {
        Some(old) => old_source(snapshot, old)?,
        None => String::new(),
    };
    let new_text = read_source(&snapshot.dir.join(path))?;
    let (old, new) = match (functions::index(&old_text), functions::index(&new_text)) {
        (Ok(old), Ok(new)) => (old, new),
        (Err(error), _) | (_, Err(error)) => {
            changes.fix(path, "whole file", &error.to_string());
            return Ok(());
        }
    };
    if for_tests {
        changes.add_tests(path, &old, &new);
    } else {
        changes.add_file(path, Some((&old, &old_text)), &new);
    }
    Ok(())
}

/// Text for people, settings of tools and saved seeds cannot turn a test red.
fn matters_to_tests(path: &str) -> bool {
    let hidden = path.starts_with('.') || path.contains("/.");
    !hidden && !path.ends_with(".md") && !path.contains("proptest-regressions")
}

/// Builds until it compiles, leaving out the changes whose old body no longer fits.
fn build_instrumented(
    snapshot: &Snapshot,
    changes: &mut Changes,
    build: impl Fn() -> Result<Build>,
) -> Result<Vec<TestBinary>> {
    loop {
        snapshot.restore()?;
        let placed = write_instrumented(&snapshot.dir, &changes.sites)?;
        let errors = match build()? {
            Build::Ready(binaries) => {
                changes.settle();
                return Ok(binaries);
            }
            Build::Failed(errors) => errors,
        };
        if changes.sites.is_empty() {
            let texts: Vec<&str> = errors.iter().map(|e| e.text.as_str()).collect();
            bail!("the change itself does not compile:\n{}", texts.join("\n"));
        }
        let mut guilty = guilty_sites(&errors, &placed);
        if guilty.is_empty() {
            let why = errors.first().map(|e| e.text.clone()).unwrap_or_default();
            guilty = suspects(&changes.sites)
                .into_iter()
                .map(|id| (id, format!("it breaks code around it: {why}")))
                .collect();
        }
        for site in std::mem::take(&mut changes.sites) {
            match guilty.get(&site.id) {
                Some(why) => changes.fix(
                    &site.file,
                    &site.function.label,
                    &format!("the old body does not compile here: {why}"),
                ),
                None => changes.sites.push(site),
            }
        }
    }
}

/// The sites that can break code outside of them. Only an `async` or `impl` signature lets a
/// body show, as when a future is no longer `Send`. Without them it is any old body, and
/// with no site left the build tells whether the change itself is at fault.
fn suspects(sites: &[Site]) -> Vec<usize> {
    let shows = |s: &&Site| {
        let mut words = s.function.signature.split_whitespace();
        words.any(|w| matches!(w, "async" | "impl"))
    };
    let ids = |found: Vec<&Site>| found.iter().map(|s| s.id).collect::<Vec<_>>();
    let old = || sites.iter().filter(|s| s.old != Old::Missing);
    let mut found = ids(old().filter(shows).collect());
    if found.is_empty() {
        found = ids(old().collect());
    }
    if found.is_empty() {
        found = ids(sites.iter().collect());
    }
    found
}

type PlacedFiles = BTreeMap<PathBuf, Vec<Placed>>;

fn write_instrumented(dir: &Path, sites: &[Site]) -> Result<PlacedFiles> {
    let mut by_file: BTreeMap<&str, Vec<&Site>> = BTreeMap::new();
    for site in sites {
        by_file.entry(&site.file).or_default().push(site);
    }
    let mut placed = PlacedFiles::new();
    for (file, sites) in by_file {
        let path = dir.join(file);
        let (text, places) = instrument::instrument(&read_source(&path)?, &sites);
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

pub fn same_file(a: &Path, b: &Path) -> bool {
    a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

fn touched_packages(dir: &Path, cargo_dir: &Path, files: &[ChangedFile]) -> Result<Vec<String>> {
    let packages = build::workspace_packages(cargo_dir)?;
    let names: BTreeSet<String> = files
        .iter()
        .filter(|f| is_rust(f))
        .filter_map(|file| {
            let path = dir.join(file.name());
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
pub fn read_source(path: &Path) -> Result<String> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    Ok(plain_source(text))
}

pub fn old_source(snapshot: &Snapshot, path: &str) -> Result<String> {
    Ok(plain_source(snapshot.base_text(path)?))
}

fn plain_source(text: String) -> String {
    without_bom(text).replace("\r\n", "\n")
}

fn without_bom(text: String) -> String {
    match text.strip_prefix('\u{feff}') {
        Some(rest) => rest.to_string(),
        None => text,
    }
}

/// One folder for all the worktrees of a repository, so that they share the build. It is
/// outside of it: builds inside a synced folder are slow.
fn default_home(repo: &Path) -> Result<PathBuf> {
    let root = std::env::var_os("LOCALAPPDATA")
        .or_else(|| std::env::var_os("XDG_CACHE_HOME"))
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".cache")))
        .context("no cache folder: pass --home")?;
    let args = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
    let common = git::run(repo, &args, &[])?;
    let name: String = common
        .trim()
        .trim_end_matches("/.git")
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
