//! The verdicts as short lines: the reader is usually a model that pays per token.

use std::fmt::Write;

use crate::sites::{Fixed, Site};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// These tests fail once the change is reverted.
    Proven(Vec<String>),
    /// This many tests run the change and all pass without it.
    Unproven(usize),
    Unreached,
    /// A function that did not exist, run by this many tests.
    NewCode(usize),
}

#[derive(Debug, Default)]
pub struct Report {
    pub base: String,
    pub tests_run: usize,
    pub sites: Vec<(Site, Verdict)>,
    pub fixed: Vec<Fixed>,
    /// New tests that pass with every reversible change reverted.
    pub never_red: Vec<String>,
    pub red_new_tests: usize,
    /// Tests that fail with nothing reverted, so they prove nothing.
    pub broken: Vec<String>,
    /// New tests of the diff that no binary listed.
    pub not_run: Vec<String>,
}

impl Report {
    pub fn has_gaps(&self) -> bool {
        let gap = |v: &Verdict| {
            matches!(
                v,
                Verdict::Unproven(_) | Verdict::Unreached | Verdict::NewCode(0)
            )
        };
        self.sites.iter().any(|(_, v)| gap(v))
            || !self.never_red.is_empty()
            || !self.broken.is_empty()
    }

    pub fn text(&self) -> String {
        let mut out = String::new();
        let new_tests = self.never_red.len() + self.red_new_tests;
        let _ = writeln!(
            out,
            "redproof against {}: {} changed functions, {} of {new_tests} new tests fail without the change, {} tests in total",
            &self.base[..self.base.len().min(9)],
            self.sites.len(),
            self.red_new_tests,
            self.tests_run
        );
        for (site, verdict) in &self.sites {
            let place = format!(
                "{}:{} {}",
                site.file, site.function.line, site.function.label
            );
            let _ = match verdict {
                Verdict::Proven(by) => writeln!(out, "PROVEN    {place} | {}", by.join(", ")),
                Verdict::Unproven(n) => {
                    writeln!(
                        out,
                        "UNPROVEN  {place} | {n} tests run it, all pass without the change"
                    )
                }
                Verdict::Unreached => writeln!(out, "UNREACHED {place} | no test runs it"),
                Verdict::NewCode(0) => {
                    writeln!(out, "UNREACHED {place} | new, no test runs it")
                }
                Verdict::NewCode(n) => writeln!(out, "NEW       {place} | run by {n} tests"),
            };
        }
        for fixed in &self.fixed {
            let _ = writeln!(
                out,
                "UNCHECKED {} {} | {}",
                fixed.file, fixed.label, fixed.reason
            );
        }
        let caveat = if self.fixed.is_empty() {
            ""
        } else {
            " (the UNCHECKED changes stayed in place)"
        };
        for test in &self.never_red {
            let _ = writeln!(
                out,
                "NEVER RED {test} | new test, passes without the change{caveat}"
            );
        }
        for test in &self.broken {
            let _ = writeln!(out, "BROKEN    {test} | fails with the change in place");
        }
        for test in &self.not_run {
            let _ = writeln!(
                out,
                "NOT RUN   {test} | new test, ignored or outside these packages"
            );
        }
        out.push_str(self.legend());
        out
    }

    /// Only when a verdict could be read as a fault that it is not.
    fn legend(&self) -> &'static str {
        let unproven = |(_, v): &(Site, Verdict)| matches!(v, Verdict::Unproven(_));
        match (
            self.sites.iter().any(unproven),
            !self.never_red.is_empty(),
        ) {
            (true, true) => "UNPROVEN is expected of refactors and speed-ups, NEVER RED of tests that guard behaviour the change keeps. Otherwise a test is missing. Property tests ran with one seed.\n",
            (true, false) => "UNPROVEN is expected of refactors and speed-ups. Otherwise a test is missing. Property tests ran with one seed.\n",
            (false, true) => "NEVER RED is expected of tests that guard behaviour the change keeps. Otherwise the test proves nothing. Property tests ran with one seed.\n",
            (false, false) => "",
        }
    }
}
