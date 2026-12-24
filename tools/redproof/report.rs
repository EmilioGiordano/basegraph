//! The verdicts as short lines: the reader is usually a model that pays per token.

use std::fmt::Write;

use crate::sites::{Fixed, Site};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// These tests fail once the change is reverted.
    Proven(Vec<String>),
    /// These tests do not finish once it is reverted.
    Hangs(Vec<String>),
    /// This many tests run the change and all pass without it.
    Unproven(usize),
    Unreached,
    /// A function that did not exist, run by at least this many tests.
    NewCode(usize),
}

/// What a new test does on the old code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestVerdict {
    Red,
    Hangs,
    /// It uses something the change added.
    NeedsChange,
    NeverRed,
    /// Why the old code cannot tell.
    Unclear(&'static str),
    /// It does not pass every time with the change in place.
    Flaky,
    NotRun,
}

#[derive(Debug, Default)]
pub struct Report {
    pub base: String,
    pub tests_run: usize,
    /// Only the new tests ran.
    pub quick: bool,
    pub sites: Vec<(Site, Verdict)>,
    pub fixed: Vec<Fixed>,
    pub new_tests: Vec<(String, TestVerdict)>,
    /// Tests that fail with nothing reverted, so they prove nothing.
    pub broken: Vec<String>,
    /// Why the old code does not build next to the new tests.
    pub old_code_error: Option<String>,
}

impl Report {
    /// Whether some line needs a look.
    pub fn has_gaps(&self) -> bool {
        let gap = |v: &Verdict| !matches!(v, Verdict::Proven(_) | Verdict::NewCode(1..));
        let test_gap = |v: &TestVerdict| !matches!(v, TestVerdict::Red | TestVerdict::NeedsChange);
        self.sites.iter().any(|(_, v)| gap(v))
            || self.new_tests.iter().any(|(_, v)| test_gap(v))
            || !self.broken.is_empty()
            || !self.fixed.is_empty()
    }

    pub fn text(&self) -> String {
        let mut out = self.header();
        let mut line = |tag: &str, subject: &str, note: &str| {
            let _ = writeln!(out, "{tag:<9} {subject} | {note}");
        };
        for (site, verdict) in &self.sites {
            let mut place = format!(
                "{}:{} {}",
                site.file, site.function.line, site.function.label
            );
            if !site.with.is_empty() {
                let _ = write!(place, " (with {})", site.with.join(", "));
            }
            match verdict {
                Verdict::Proven(by) => line("PROVEN", &place, &by.join(", ")),
                Verdict::Hangs(by) => line(
                    "TIMEOUT",
                    &place,
                    &format!("without the change these do not finish: {}", by.join(", ")),
                ),
                Verdict::Unproven(n) => line(
                    "UNPROVEN",
                    &place,
                    &format!("{n} tests run it, all pass without the change"),
                ),
                Verdict::Unreached => line("UNREACHED", &place, "no test runs it"),
                Verdict::NewCode(0) => line("UNREACHED", &place, "new, no test runs it"),
                Verdict::NewCode(n) => line("NEW", &place, &format!("run by {n} or more tests")),
            }
        }
        for fixed in &self.fixed {
            let subject = format!("{} {}", fixed.file, fixed.label);
            line("UNCHECKED", &subject, &fixed.reason);
        }
        for (test, verdict) in &self.new_tests {
            match verdict {
                TestVerdict::Red | TestVerdict::NeedsChange => {}
                TestVerdict::Hangs => {
                    line("TIMEOUT", test, "new test, does not finish on the old code")
                }
                TestVerdict::NeverRed => {
                    line("NEVER RED", test, "new test, passes on the old code")
                }
                TestVerdict::Unclear(why) => line("UNCLEAR", test, &format!("new test, {why}")),
                TestVerdict::Flaky => line(
                    "FLAKY",
                    test,
                    "new test, fails on some runs with the change in place",
                ),
                TestVerdict::NotRun => {
                    line("NOT RUN", test, "new test, ignored or in no tested package")
                }
            }
        }
        for test in &self.broken {
            line("BROKEN", test, "fails with the change in place");
        }
        if let Some(why) = &self.old_code_error {
            line("NO BUILD", "old code with the new tests", why);
        }
        if self.quick {
            out.push_str(
                "--quick: only the new tests ran, others may run or prove these functions.\n",
            );
        }
        self.legend(&mut out);
        out
    }

    fn header(&self) -> String {
        let count =
            |wanted: TestVerdict| self.new_tests.iter().filter(|(_, v)| *v == wanted).count();
        let mut out = format!(
            "redproof against {}: {} functions to check, {} tests run; {} new tests, {} fail on the old code",
            &self.base[..self.base.len().min(9)],
            self.sites.len(),
            self.tests_run,
            self.new_tests.len(),
            count(TestVerdict::Red),
        );
        match count(TestVerdict::NeedsChange) {
            0 => {}
            n => {
                let _ = write!(out, ", {n} do not compile on it");
            }
        }
        out.push('\n');
        out
    }

    /// Only for verdicts that could be read as a fault that they are not.
    fn legend(&self, out: &mut String) {
        if self
            .sites
            .iter()
            .any(|(_, v)| matches!(v, Verdict::Unproven(_)))
        {
            out.push_str("UNPROVEN: right for a refactor or a speed-up, else a test is missing.\n");
        }
        if self
            .new_tests
            .iter()
            .any(|(_, v)| *v == TestVerdict::NeverRed)
        {
            out.push_str("NEVER RED: right for a test that guards what the change keeps, else it proves nothing. Property tests ran one seed.\n");
        }
    }
}
