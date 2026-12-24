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
use sites::{Changes, Site};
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
    let scratch = home.join("scratch");
    std::fs::create_dir_all(&scratch).context("creating the scratch folder")?;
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
        base,
        &mut clock,
        |new_tests| {
            let rust: Vec<ChangedFile> = files.into_iter().filter(is_rust).collect();
            let old = old_code::build(&snapshot, &rust, new_tests, build);
            snapshot.restore()?;
            old
        },
    );
    snapshot.restore()?;
    report
}

fn is_rust(file: &ChangedFile) -> bool {
    let name = file.path.as_ref().or(file.old_path.as_ref());
    name.is_some_and(|n| n.ends_with(".rs"))
}

fn read_changes(snapshot: &Snapshot, files: &[ChangedFile]) -> Result<Changes> {
    let mut changes = Changes::default();
    let mut others = Vec::new();
    for file in files {
        let old_text = match &file.old_path {
            Some(path) if is_rust(file) => Some(old_source(snapshot, path)?),
            _ => None,
        };
        let old = old_text
            .as_deref()
            .and_then(|text| Some((functions::index(text).ok()?, text)));
        let Some(path) = &file.path else {
            let old_path = file.old_path.as_deref().unwrap_or_default();
            if is_rust(file) && !test_files::is_test_file(&snapshot.dir, old_path) {
                changes.fix(old_path, "whole file", "file removed");
            }
            continue;
        };
        let for_tests = test_files::is_test_file(&snapshot.dir, path);
        if !is_rust(file) {
            if !for_tests && matters_to_tests(path) {
                others.push(path.as_str());
            }
            continue;
        }
        if test_files::is_build_script(&snapshot.dir, path) {
            changes.fix(path, "build script", "runs at build time");
            continue;
        }
        let new = match functions::index(&read_source(&snapshot.dir.join(path))?) {
            Ok(index) => index,
            Err(error) => {
                changes.fix(path, "whole file", &error.to_string());
                continue;
            }
        };
        if for_tests {
            let empty = functions::FileIndex::default();
            changes.add_tests(path, old.as_ref().map_or(&empty, |(i, _)| i), &new);
        } else {
            changes.add_file(path, old.as_ref().map(|(i, t)| (i, *t)), &new);
        }
    }
    for path in others {
        changes.fix(path, "whole file", "not Rust, stays in every build");
    }
    Ok(changes)
}

/// Text for people and settings of tools cannot turn a test red.
fn matters_to_tests(path: &str) -> bool {
    let hidden =
        path.starts_with('.') || path.contains("/.") || path.contains("proptest-regressions/");
    let extension = Path::new(path).extension().and_then(|e| e.to_str());
    !hidden
        && !matches!(
            extension,
            Some("md" | "lock" | "yml" | "yaml" | "sh" | "ps1")
        )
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
            // An old body can break code elsewhere, as an async one that is no longer Send
            // does. Without any switch the build tells whether the change itself is at fault.
            let why = errors.first().map(|e| e.text.clone()).unwrap_or_default();
            guilty = changes.sites.iter().map(|s| (s.id, why.clone())).collect();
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
            let path = dir.join(file.path.as_ref().or(file.old_path.as_ref())?);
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
