//! What the new tests do on the old code.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::build::TestBinary;
use crate::judge::{find_cases, OnOld};
use crate::old_code::OldCode;
use crate::report::{Report, TestVerdict};
use crate::runner::{Limit, Listed, Outcome, Runner, TestCase};
use crate::sites::NewTest;
use crate::test_files::package_dir;

pub const TIME_OVER: &str = "the time was over first";
pub const NO_TIME: TestVerdict = TestVerdict::Unclear(TIME_OVER);
const NOT_FOUND: TestVerdict = TestVerdict::Unclear("not found under this name in the old code");

const NEW_MANIFEST: &str = "passes on the old code, but with the new Cargo.toml or Cargo.lock";

/// The new tests on top of the old code.
pub struct OldRunner {
    built: OldCode,
    runner: Runner,
    listed: Listed,
    end: Instant,
}

impl OldRunner {
    pub fn new(built: OldCode, like: &Runner, end: Instant) -> Result<Self> {
        let binaries = match &built {
            OldCode::Built(built) => built.binaries.clone(),
            OldCode::Impossible(_) => Vec::new(),
        };
        let runner = Runner {
            binaries,
            threads: like.threads,
            scratch: like.scratch.clone(),
            first_timeout: like.first_timeout,
            least_timeout: like.least_timeout,
        };
        let listed = runner.list()?;
        Ok(Self {
            built,
            runner,
            listed,
            end,
        })
    }

    pub fn into_built(self) -> OldCode {
        self.built
    }

    /// For a test that the change did not touch.
    pub fn existing(&self, test: &TestCase, home: &TestBinary, timeout: Duration) -> Result<OnOld> {
        let OldCode::Built(built) = &self.built else {
            return Ok(OnOld::Unknown("the old code does not build"));
        };
        let Some(case) = self.find(test, home) else {
            return Ok(OnOld::Unknown("not found under this name in the old code"));
        };
        Ok(match self.run(case, timeout)? {
            Outcome::Pass if built.new_manifest => OnOld::Unknown(NEW_MANIFEST),
            Outcome::Pass => OnOld::Passes,
            Outcome::Fail | Outcome::TimedOut => OnOld::Fails,
            Outcome::Cut => OnOld::Unknown(TIME_OVER),
        })
    }

    /// `case` and `home` are the test and its program with the change in place.
    pub fn verdict(
        &self,
        test: &NewTest,
        case: &TestCase,
        home: &TestBinary,
        timeout: Duration,
        runs_new_code: bool,
    ) -> Result<TestVerdict> {
        match self.without_running(test) {
            Some(TestVerdict::Homeless) if runs_new_code => return Ok(TestVerdict::NewPlace),
            Some(TestVerdict::Homeless) => {
                return Ok(TestVerdict::Unclear(
                    "in a new file or module, and runs no new function",
                ))
            }
            Some(verdict) => return Ok(verdict),
            None => {}
        }
        // It passed twice with the change, the second time alone as here. The build with the
        // change is gone by now, so a third failure stands in for one more pass.
        match self.find(case, home) {
            Some(case) => self.tries(case, timeout, 3),
            None => Ok(NOT_FOUND),
        }
    }

    /// The answer for all the new tests in the `tested` package folders, without a look at
    /// how they do with the change in place.
    pub fn new_tests(
        self,
        root: &Path,
        new_tests: &[NewTest],
        tested: &BTreeSet<PathBuf>,
    ) -> Result<Report> {
        let mut report = Report {
            tests_only: true,
            ..Report::default()
        };
        let mut to_run = Vec::new();
        for test in new_tests {
            let package = package_dir(root, &test.file).map(|p| root.join(p));
            if !package.is_some_and(|p| tested.contains(&p)) {
                report.not_run.push(test.clone());
            } else if let Some(verdict) = self.without_running(test) {
                report.new_tests.push((test.path.clone(), verdict));
            } else {
                to_run.push(test.clone());
            }
        }
        let ignored = Listed {
            cases: self.listed.ignored.clone(),
            ..Listed::default()
        };
        let mut cases: Vec<&TestCase> = Vec::new();
        let mut missing = Vec::new();
        for (test, found) in find_cases(root, &to_run, &self.runner, &self.listed) {
            if found.is_empty() {
                missing.push(test);
            }
            cases.extend(found.into_iter().map(|at| &self.listed.cases[at]));
        }
        for (test, found) in find_cases(root, &missing, &self.runner, &ignored) {
            if found.is_empty() {
                report.new_tests.push((test.path, NOT_FOUND));
            } else {
                report.not_run.push(test);
            }
        }
        for (case, verdict) in cases.iter().zip(self.judge(&cases)?) {
            report.new_tests.push((case.name.clone(), verdict));
        }
        report.tests_run = cases.len();
        report.cut = report.new_tests.iter().any(|(_, v)| *v == NO_TIME);
        if let OldCode::Impossible(why) = self.built {
            report.old_code_error = Some(why);
        }
        Ok(report)
    }

    /// All at the same time first, and those that fail twice more alone.
    fn judge(&self, cases: &[&TestCase]) -> Result<Vec<TestVerdict>> {
        let timeout = self.runner.first_timeout;
        let first = self
            .runner
            .in_parallel(cases.len(), |at| self.tries(cases[at], timeout, 1))?;
        let again = |(case, verdict): (&&TestCase, TestVerdict)| match verdict {
            TestVerdict::Red => self.tries(case, timeout, 2),
            other => Ok(other),
        };
        cases.iter().zip(first).map(again).collect()
    }

    /// What is known of a new test from the build alone.
    fn without_running(&self, test: &NewTest) -> Option<TestVerdict> {
        let OldCode::Built(built) = &self.built else {
            return Some(TestVerdict::Unclear("the old code does not build with it"));
        };
        if built.uncompilable.contains(test) {
            return Some(TestVerdict::NeedsChange);
        }
        if built.homeless.contains(test) {
            return Some(TestVerdict::Homeless);
        }
        built.taken_along.contains(test).then_some({
            TestVerdict::Unclear("in a macro call that does not compile on the old code")
        })
    }

    /// Red only when it fails this many times in a row.
    fn tries(&self, case: &TestCase, timeout: Duration, times: usize) -> Result<TestVerdict> {
        for _ in 0..times {
            match self.run(case, timeout)? {
                Outcome::Pass if self.has_new_manifest() => {
                    return Ok(TestVerdict::Unclear(NEW_MANIFEST))
                }
                Outcome::Pass => return Ok(TestVerdict::NeverRed),
                Outcome::TimedOut => return Ok(TestVerdict::Hangs),
                Outcome::Cut => return Ok(NO_TIME),
                Outcome::Fail => {}
            }
        }
        Ok(TestVerdict::Red)
    }

    fn has_new_manifest(&self) -> bool {
        matches!(&self.built, OldCode::Built(built) if built.new_manifest)
    }

    /// A test under the name and the target it has with the change.
    fn find(&self, wanted: &TestCase, home: &TestBinary) -> Option<&TestCase> {
        self.listed.cases.iter().find(|c| {
            let binary = &self.runner.binaries[c.binary];
            c.name == wanted.name && binary.source == home.source
        })
    }

    fn run(&self, case: &TestCase, timeout: Duration) -> Result<Outcome> {
        let limit = Limit {
            timeout,
            end: self.end,
        };
        self.runner.run(case, None, None, limit)
    }
}
