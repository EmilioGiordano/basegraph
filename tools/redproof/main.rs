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
mod merge;
mod old_code;
mod old_runner;
mod report;
mod revive;
mod runner;
mod sites;
mod snapshot;
mod test_files;
mod workspaces;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use clap::Parser;

use build::{Build, CompileError, TestBinary};
use instrument::Placed;
use runner::Runner;
use sites::{Changes, Fixed, NewTest, Old, Site};
use snapshot::{ChangedFile, Snapshot};

#[derive(Parser)]
#[command(
    name = "redproof",
    version,
    about = "Prove that tests fail without the change they cover"
)]
struct Cli {
    /// Repository or worktree to check, uncommitted changes included.
    #[arg(default_value = ".")]
    repo: PathBuf,
    /// The change is everything since the merge base with this revision (default: the main
    /// branch).
    #[arg(long)]
    base: Option<String>,
    /// Packages whose tests run (default: the ones the diff touches).
    #[arg(short, long = "package")]
    packages: Vec<String>,
    /// Folder of the Cargo workspace, from the top of the repository (default: the one that
    /// holds the folder to check). Name it more than once to get one report over several.
    #[arg(long = "cargo-dir")]
    cargo_dirs: Vec<PathBuf>,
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
    /// Seconds for running tests, all together, in each workspace. Builds come on top. What
    /// is left without an answer then is reported as such.
    #[arg(long, default_value_t = 600)]
    limit: u64,
    /// Build and run only the new and changed tests.
    #[arg(long)]
    quick: bool,
    /// Only tell whether the new and changed tests fail on the old code, with a single build.
    #[arg(long, conflicts_with = "quick")]
    tests_only: bool,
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
    snapshot::check_apart(&repo, &home)?;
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
    let mut lock = std::fs::File::options();
    let lock = lock.create(true).truncate(false).write(true);
    let lock = lock
        .open(home.join("lock"))
        .context("creating the lock file")?;
    lock.lock().context("waiting for another redproof")?;
    let saved = home.join("report.txt");
    // One of an earlier run would be taken for this one's.
    if saved.exists() {
        std::fs::remove_file(&saved).context("removing the earlier report")?;
    }

    let mut clock = Clock::new(cli.timings);
    let snapshot = Snapshot::take(&repo, cli.base.as_deref(), &home)?;
    let files = snapshot.changed_files()?;
    if files.is_empty() {
        bail!(
            "nothing changed since {}: name where the change starts with --base",
            snapshot.base
        );
    }
    let mut changes = read_changes(&snapshot, &files)?;
    clock.lap("snapshot and diff");
    if changes.sites.is_empty() && changes.new_tests.is_empty() {
        return Ok(report::Report {
            base: snapshot.base,
            no_commits: snapshot.no_commits,
            quick: cli.quick,
            tests_only: cli.tests_only,
            fixed: changes.fixed,
            ..Default::default()
        });
    }

    let dirs = match cli.cargo_dirs.as_slice() {
        [] => vec![workspaces::around(&snapshot.dir, &snapshot.inside)?],
        dirs => dirs.to_vec(),
    };
    let targets = workspaces::choose(&snapshot.dir, &dirs, &cli.packages, &files)?;
    eprintln!("results as they come: {}", saved.display());
    let session = Session {
        cli,
        snapshot: &snapshot,
        files: &files,
        home: &home,
    };
    let mut done: Option<report::Report> = None;
    let mut tested = BTreeSet::new();
    for (at, target) in targets.iter().enumerate() {
        // Each workspace leaves out other changes, so each starts from all of them.
        if at > 0 {
            changes = read_changes(&snapshot, &files)?;
        }
        let with_done = |new: report::Report| match &done {
            Some(done) => merge::merge(done.clone(), new),
            None => new,
        };
        // For a run that gets killed. Not worth stopping for when it cannot be written.
        let save = |draft: &report::Report| {
            let _ = std::fs::write(&saved, with_done(draft.clone()).text());
        };
        let changes = std::mem::take(&mut changes);
        let found = match cli.tests_only {
            true => session.check_tests(target, &changes, &mut clock, &save),
            false => session.check(target, changes, &mut clock, &save),
        };
        let found = found.with_context(|| format!("testing {}", target.packages.join(", ")))?;
        tested.extend(found.tested);
        done = Some(with_done(found.report));
    }
    let mut report = done.context("no workspace to test")?;
    report.no_commits = snapshot.no_commits;
    report.not_run_why = workspaces::reasons(&snapshot.dir, &report.not_run, &tested);
    workspaces::set_apart(&snapshot.dir, &mut report, &tested);
    let _ = std::fs::write(&saved, report.text());
    Ok(report)
}

/// What the checks in all the workspaces share.
struct Session<'a> {
    cli: &'a Cli,
    snapshot: &'a Snapshot,
    files: &'a [ChangedFile],
    home: &'a Path,
}

struct Checked {
    report: report::Report,
    /// Folders of the packages whose tests ran.
    tested: BTreeSet<PathBuf>,
}

impl Session<'_> {
    fn check(
        &self,
        on: &workspaces::Target,
        mut changes: Changes,
        clock: &mut Clock,
        save: &dyn Fn(&report::Report),
    ) -> Result<Checked> {
        let Session { cli, snapshot, .. } = self;
        let programs = match cli.quick {
            true => on.programs(&snapshot.dir, &changes.new_tests),
            false => None,
        };
        let build = || self.build(on, programs.as_deref());
        let built = build_instrumented(snapshot, &mut changes, build);
        snapshot.restore()?;
        let runner = self.runner(built?);
        clock.lap("build");

        let scope = judge::Scope {
            base: snapshot.base.clone(),
            quick: cli.quick,
            limit: Duration::from_secs(cli.limit),
        };
        let old_code = |new_tests: &[NewTest]| {
            let old = old_code::build(snapshot, self.files, new_tests, build);
            snapshot.restore()?;
            old
        };
        let report = judge::judge(
            &runner,
            &snapshot.dir,
            changes,
            scope,
            clock,
            old_code,
            save,
        );
        snapshot.restore()?;
        Ok(Checked {
            report: report?,
            tested: on.package_dirs(&runner.binaries),
        })
    }

    /// Builds nothing but the old code with the new tests.
    fn check_tests(
        &self,
        on: &workspaces::Target,
        changes: &Changes,
        clock: &mut Clock,
        save: &dyn Fn(&report::Report),
    ) -> Result<Checked> {
        let Session { cli, snapshot, .. } = self;
        let new_tests = &changes.new_tests;
        let programs = on.programs(&snapshot.dir, new_tests);
        let build = || self.build(on, programs.as_deref());
        let old = old_code::build(snapshot, self.files, new_tests, build);
        snapshot.restore()?;
        let old = old?;
        clock.lap("build");
        let tested = on.package_dirs(match &old {
            old_code::OldCode::Built(built) => &built.binaries,
            old_code::OldCode::Impossible(_) => &[],
        });
        let end = Instant::now() + Duration::from_secs(cli.limit);
        let old = old_runner::OldRunner::new(old, &self.runner(Vec::new()), end)?;
        let mut report = old.new_tests(&snapshot.dir, new_tests, &tested)?;
        clock.lap("new tests on the old code");
        report.base = snapshot.base.clone();
        // Tests that a macro makes have no name to look for, nor those of a file nobody can read.
        let unseen = |f: &&Fixed| {
            let hides = ["tests that have no name here", "not parseable as Rust"];
            hides.iter().any(|h| f.reason.contains(h))
        };
        report.fixed = changes.fixed.iter().filter(unseen).cloned().collect();
        report.unfinished = true;
        save(&report);
        report.unfinished = false;
        Ok(Checked { report, tested })
    }

    fn build(&self, on: &workspaces::Target, programs: Option<&[build::Program]>) -> Result<Build> {
        build::build_tests(
            &self.snapshot.dir,
            &on.dir,
            &self.home.join("target"),
            &on.packages,
            programs,
            self.cli.jobs,
        )
    }

    fn runner(&self, binaries: Vec<TestBinary>) -> Runner {
        Runner {
            binaries,
            threads: self.cli.test_threads.max(1),
            scratch: self.home.join("scratch"),
            first_timeout: Duration::from_secs(self.cli.timeout),
            least_timeout: Duration::from_secs(self.cli.least_timeout),
        }
    }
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
        let mut reason = "old body does not compile here";
        if guilty.is_empty() {
            guilty = suspects(&changes.sites);
            reason = "old body may break the code around it";
        }
        for site in std::mem::take(&mut changes.sites) {
            if guilty.contains(&site.id) {
                changes.fix(&site.file, &site.function.label, reason);
            } else {
                changes.sites.push(site);
            }
        }
    }
}

/// The sites that can break code outside of them. Only an `async` or `impl` signature lets a
/// body show, as when a future is no longer `Send`. Without them it is any old body, and
/// with no site left the build tells whether the change itself is at fault.
fn suspects(sites: &[Site]) -> BTreeSet<usize> {
    let shows = |s: &&Site| {
        let mut words = s.function.signature.split_whitespace();
        words.any(|w| matches!(w, "async" | "impl"))
    };
    let ids = |found: Vec<&Site>| found.iter().map(|s| s.id).collect::<BTreeSet<_>>();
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

/// The sites the errors point at.
fn guilty_sites(errors: &[CompileError], placed: &PlacedFiles) -> BTreeSet<usize> {
    let site_of = |(path, lines): &(PathBuf, std::ops::Range<usize>)| {
        let (_, places) = placed.iter().find(|(p, _)| same_file(p, path))?;
        let hit = |p: &&Placed| p.lines.start < lines.end && lines.start < p.lines.end;
        places.iter().find(hit).map(|p| p.site)
    };
    let of_error = |e: &CompileError| e.places.iter().find_map(site_of);
    errors.iter().filter_map(of_error).collect()
}

pub fn same_file(a: &Path, b: &Path) -> bool {
    a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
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
        assert_eq!(guilty_sites(&[error(13..14)], &placed), BTreeSet::from([2]));
        assert!(guilty_sites(&[error(9..12)], &placed).is_empty());
    }
}
