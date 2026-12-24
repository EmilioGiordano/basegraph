//! Runs single tests, one process each, with some changes reverted.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};

use crate::build::TestBinary;
use crate::instrument::{ARM, TRACE};

#[derive(Debug, Clone)]
pub struct TestCase {
    pub binary: usize,
    /// Path inside its binary, as the test harness takes it.
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Pass,
    Fail,
    TimedOut,
    /// The time for the whole run was over first.
    Cut,
}

#[derive(Debug, Clone, Copy)]
pub struct Limit {
    /// What this test may take.
    pub timeout: Duration,
    /// When the time for the whole run is over.
    pub end: Instant,
}

#[derive(Debug, Clone)]
pub struct Baseline {
    pub outcome: Outcome,
    pub time: Duration,
    pub reached: BTreeSet<usize>,
}

pub struct Runner {
    pub binaries: Vec<TestBinary>,
    pub threads: usize,
    pub scratch: PathBuf,
    pub first_timeout: Duration,
    /// What a test gets at least when a change is reverted, however quick it was before.
    pub least_timeout: Duration,
}

#[derive(Debug, Default)]
pub struct Listed {
    pub cases: Vec<TestCase>,
    pub ignored: Vec<TestCase>,
}

impl Runner {
    pub fn list(&self) -> Result<Listed> {
        let mut listed = Listed::default();
        for (binary, exe) in self.binaries.iter().enumerate() {
            let ignored: BTreeSet<String> = list_binary(exe, &["--ignored"])?.into_iter().collect();
            let names = list_binary(exe, &[])?;
            for name in names {
                let kind = if ignored.contains(&name) {
                    &mut listed.ignored
                } else {
                    &mut listed.cases
                };
                kind.push(TestCase { binary, name });
            }
        }
        Ok(listed)
    }

    /// Every test once with nothing reverted, noting the changes each one goes through.
    pub fn baseline(&self, cases: &[TestCase], end: Instant) -> Result<Vec<Baseline>> {
        let limit = Limit {
            timeout: self.first_timeout,
            end,
        };
        self.in_parallel(cases.len(), |at| {
            let trace = self
                .scratch
                .join(format!("trace-{}-{at}", std::process::id()));
            let started = Instant::now();
            let outcome = self.run(&cases[at], None, Some(&trace), limit)?;
            let time = started.elapsed();
            let text = std::fs::read_to_string(&trace).unwrap_or_default();
            let _ = std::fs::remove_file(&trace);
            Ok(Baseline {
                outcome,
                time,
                reached: text.lines().filter_map(|l| l.parse().ok()).collect(),
            })
        })
    }

    pub fn run(
        &self,
        case: &TestCase,
        arm: Option<&str>,
        trace: Option<&Path>,
        limit: Limit,
    ) -> Result<Outcome> {
        if Instant::now() >= limit.end {
            return Ok(Outcome::Cut);
        }
        let binary = &self.binaries[case.binary];
        let mut cmd = command(binary);
        cmd.args([case.name.as_str(), "--exact"])
            .env_remove(ARM)
            .env_remove(TRACE)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(arm) = arm {
            cmd.env(ARM, arm);
        }
        if let Some(trace) = trace {
            cmd.env(TRACE, trace);
        }
        let mut child = cmd
            .spawn()
            .with_context(|| format!("starting {}", binary.path.display()))?;
        let started = Instant::now();
        let mut pause = Duration::from_millis(2);
        loop {
            if let Some(status) = child.try_wait().context("waiting for a test")? {
                return Ok(if status.success() {
                    Outcome::Pass
                } else {
                    Outcome::Fail
                });
            }
            let hangs = started.elapsed() > limit.timeout;
            if hangs || Instant::now() >= limit.end {
                child.kill().context("stopping a test")?;
                child.wait().context("stopping a test")?;
                return Ok(if hangs {
                    Outcome::TimedOut
                } else {
                    Outcome::Cut
                });
            }
            std::thread::sleep(pause);
            pause = (pause * 2).min(Duration::from_millis(25));
        }
    }

    /// Calls `job` for `0..count` on the worker threads and keeps the order of the results.
    pub fn in_parallel<T: Send>(
        &self,
        count: usize,
        job: impl Fn(usize) -> Result<T> + Sync,
    ) -> Result<Vec<T>> {
        let next = AtomicUsize::new(0);
        let done = Mutex::new(Vec::with_capacity(count));
        std::thread::scope(|scope| {
            for _ in 0..self.threads.min(count) {
                scope.spawn(|| loop {
                    let at = next.fetch_add(1, Ordering::Relaxed);
                    if at >= count {
                        break;
                    }
                    let result = job(at);
                    if let Ok(mut done) = done.lock() {
                        done.push((at, result));
                    }
                });
            }
        });
        let Ok(mut done) = done.into_inner() else {
            bail!("a worker thread panicked");
        };
        done.sort_by_key(|(at, _)| *at);
        done.into_iter().map(|(_, result)| result).collect()
    }
}

fn command(binary: &TestBinary) -> Command {
    let mut cmd = Command::new(&binary.path);
    // cargo runs tests from the package folder, and tests look for fixtures there.
    cmd.current_dir(&binary.package_dir)
        .env("CARGO_MANIFEST_DIR", &binary.package_dir);
    // The same cases with and without the change, or luck would decide the verdict. A failure
    // is expected here: shrinking it or writing it down for later is wasted work.
    if std::env::var_os("PROPTEST_RNG_SEED").is_none() {
        cmd.env("PROPTEST_RNG_SEED", "1");
    }
    cmd.env("PROPTEST_MAX_SHRINK_ITERS", "0")
        .env("PROPTEST_DISABLE_FAILURE_PERSISTENCE", "true");
    cmd
}

fn list_binary(binary: &TestBinary, extra: &[&str]) -> Result<Vec<String>> {
    let output = command(binary)
        .args(["--list", "--format", "terse"])
        .args(extra)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("listing the tests of {}", binary.target))?;
    if !output.status.success() {
        bail!(
            "{} does not list its tests: {}",
            binary.target,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(parse_list(&String::from_utf8_lossy(&output.stdout)))
}

fn parse_list(output: &str) -> Vec<String> {
    output
        .lines()
        .filter_map(|l| l.strip_suffix(": test"))
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runner() -> Runner {
        Runner {
            binaries: Vec::new(),
            threads: 3,
            scratch: PathBuf::new(),
            first_timeout: Duration::from_secs(1),
            least_timeout: Duration::from_secs(1),
        }
    }

    #[test]
    fn listing_keeps_tests_and_drops_benchmarks() {
        assert_eq!(
            parse_list("a::b: test\nc: benchmark\nd: test\n"),
            ["a::b", "d"]
        );
    }

    #[test]
    fn parallel_results_keep_their_order() {
        let squares = runner().in_parallel(50, |i| Ok(i * i)).unwrap();
        assert_eq!(squares, (0..50).map(|i| i * i).collect::<Vec<_>>());
        assert!(runner().in_parallel(0, Ok).unwrap().is_empty());
    }

    #[test]
    fn one_failed_job_fails_the_batch() {
        assert!(runner()
            .in_parallel(5, |i| if i == 3 { bail!("x") } else { Ok(i) })
            .is_err());
    }
}
