//! The verdicts as short lines: the reader is usually a model that pays per token.

use std::collections::BTreeMap;
use std::fmt::Write;

use crate::sites::{Fixed, NewTest, Site};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// This test fails once the change is reverted.
    Proven(String),
    /// This test fails once only this change is reverted. What it does on the whole old code is
    /// not known, for this reason.
    Likely(String, &'static str),
    /// This test does not finish once it is reverted.
    Hangs(String),
    /// This test fails once only this change is reverted, but passes on the whole old code.
    Mixed(String),
    /// This many tests run the change and all pass without it.
    Unproven(usize),
    Unreached,
    /// A function that did not exist, run by at least this many tests.
    NewCode(usize),
    /// The time was over before an answer.
    Cut,
}

/// What a new test does on the old code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestVerdict {
    Red,
    Hangs,
    /// It uses something the change added.
    NeedsChange,
    /// It runs new code from a file or module that the old code does not have.
    NewPlace,
    /// Its file or module is not in the old code. Nothing more is known.
    Homeless,
    NeverRed,
    /// Why the old code cannot tell.
    Unclear(&'static str),
    /// It does not pass every time with the change in place.
    Flaky,
}

#[derive(Debug, Clone, Default)]
pub struct Report {
    pub base: String,
    /// The branch has no commits after the base.
    pub no_commits: bool,
    /// The run goes on, so answers are missing and some may change.
    pub unfinished: bool,
    pub tests_run: usize,
    /// Only the new tests ran.
    pub quick: bool,
    /// Only the old code was built, to see what the new tests do on it.
    pub tests_only: bool,
    pub sites: Vec<(Site, Verdict)>,
    pub fixed: Vec<Fixed>,
    pub new_tests: Vec<(String, TestVerdict)>,
    /// New tests that are ignored or in no tested package.
    pub not_run: Vec<NewTest>,
    /// By file, why not, where that is known.
    pub not_run_why: BTreeMap<String, String>,
    /// Tests that fail with nothing reverted, so they prove nothing.
    pub broken: Vec<String>,
    /// The time was over before everything was tried.
    pub cut: bool,
    /// Why the old code does not build next to the new tests.
    pub old_code_error: Option<String>,
}

impl Report {
    /// Whether some line needs a look.
    pub fn has_gaps(&self) -> bool {
        let gap = |v: &Verdict| !matches!(v, Verdict::Proven(_) | Verdict::NewCode(1..));
        let test_gap = |v: &TestVerdict| {
            use TestVerdict::{NeedsChange, NewPlace, Red};
            !matches!(v, Red | NeedsChange | NewPlace)
        };
        self.sites.iter().any(|(_, v)| gap(v))
            || self.new_tests.iter().any(|(_, v)| test_gap(v))
            || !self.not_run.is_empty()
            || !self.broken.is_empty()
            || !self.fixed.is_empty()
            || self.lacks_tests()
    }

    fn lacks_tests(&self) -> bool {
        self.tests_only && self.new_tests.is_empty() && self.not_run.is_empty()
    }

    pub fn text(&self) -> String {
        let mut out = self.header();
        let settled = self.site_lines(&mut out);
        self.test_lines(&mut out);
        self.fixed_lines(&mut out);
        out.push_str(&settled);
        self.legend(&mut out);
        out
    }

    fn test_lines(&self, out: &mut String) {
        for (test, verdict) in &self.new_tests {
            let (tag, note) = match verdict {
                TestVerdict::Red
                | TestVerdict::NeedsChange
                | TestVerdict::NewPlace
                | TestVerdict::Homeless => continue,
                TestVerdict::Hangs => ("TIMEOUT", "does not finish on the old code"),
                TestVerdict::NeverRed => ("NEVER RED", "passes on the old code"),
                TestVerdict::Unclear(why) => ("UNCLEAR", *why),
                TestVerdict::Flaky => ("FLAKY", "fails on some runs with the change in place"),
            };
            line(out, tag, test, &format!("new test, {note}"));
        }
        let homeless = self.new_tests.iter();
        let homeless = homeless.filter(|(_, v)| *v == TestVerdict::Homeless);
        let homeless: Vec<&str> = homeless.map(|(test, _)| test.as_str()).collect();
        if !homeless.is_empty() {
            let note = "new tests in files or modules that the old code does not have";
            line(out, "NOT TRIED", &few(&homeless), note);
        }
        let mut not_run: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for test in &self.not_run {
            not_run.entry(&test.file).or_default().push(&test.path);
        }
        for (file, tests) in not_run {
            let why = self.not_run_why.get(file).map(String::as_str);
            let why = why.unwrap_or("ignored or in no tested package");
            let note = format!("new tests, {why}: {}", few(&tests));
            line(out, "NOT RUN", file, &note);
        }
        for test in &self.broken {
            line(out, "BROKEN", test, "fails with the change in place");
        }
        if let Some(why) = &self.old_code_error {
            line(out, "NO BUILD", "old code with the new tests", why);
        }
    }

    /// One line for every function, but those without an answer share the one of their file.
    /// Gives back the lines that need no look, for the end.
    fn site_lines(&self, out: &mut String) -> String {
        let mut settled = String::new();
        let mut doubts = String::new();
        let mut lacking: Vec<(&str, &str, usize, String)> = Vec::new();
        let mut cut: BTreeMap<&str, Vec<String>> = BTreeMap::new();
        let mut new = 0;
        for (site, verdict) in &self.sites {
            let mut name = format!("{}:{}", site.function.label, site.function.line);
            if !site.with.is_empty() {
                let _ = write!(name, " (with {})", site.with.join(", "));
            }
            let place = format!("{} {name}", site.file);
            let (tag, note) = match verdict {
                Verdict::Proven(by) => {
                    line(&mut settled, "PROVEN", &place, by);
                    continue;
                }
                Verdict::Hangs(by) => {
                    let note = format!("without the change this does not finish: {by}");
                    line(&mut doubts, "TIMEOUT", &place, &note);
                    continue;
                }
                Verdict::Likely(by, why) => {
                    let note = format!("{by}, but on the whole old code: {why}");
                    line(&mut doubts, "LIKELY", &place, &note);
                    continue;
                }
                Verdict::Mixed(by) => {
                    let note = format!("fails with only this gone, passes on the old code: {by}");
                    line(&mut doubts, "MIXED", &place, &note);
                    continue;
                }
                Verdict::NewCode(1..) => {
                    new += 1;
                    continue;
                }
                Verdict::Unproven(tests) => ("UNPROVEN", format!("{place} | {tests} tests run it")),
                Verdict::Unreached | Verdict::NewCode(_) => ("UNREACHED", place),
                Verdict::Cut => {
                    cut.entry(&site.file).or_default().push(name);
                    continue;
                }
            };
            lacking.push((tag, &site.file, site.function.line, note));
        }
        lacking.sort();
        for (tag, _, _, text) in lacking {
            let _ = writeln!(out, "{tag:<9} {text}");
        }
        out.push_str(&doubts);
        for (file, names) in cut {
            line(out, "NO TIME", file, &names.join(", "));
        }
        if new > 0 {
            let _ = writeln!(settled, "{:<9} {new} functions, all run by tests", "NEW");
        }
        settled
    }

    fn fixed_lines(&self, out: &mut String) {
        let mut files: BTreeMap<&str, BTreeMap<&str, Vec<&str>>> = BTreeMap::new();
        for Fixed {
            file,
            label,
            reason,
        } in &self.fixed
        {
            let reasons = files.entry(file).or_default();
            reasons.entry(reason).or_default().push(label);
        }
        for (file, reasons) in files {
            for (reason, labels) in reasons {
                let note = format!("{reason}: {}", labels.join(", "));
                line(out, "UNCHECKED", file, &note);
            }
        }
    }

    fn header(&self) -> String {
        let base = &self.base[..self.base.len().min(9)];
        if self.unfinished && self.tests_only {
            return format!(
                "redproof against {base}, UNFINISHED: {} new tests have an answer so far.\n",
                self.new_tests.len(),
            );
        }
        if self.unfinished {
            return format!(
                "redproof against {base}, UNFINISHED: {} functions and {} new tests have an answer so far. PROVEN may still turn into MIXED, UNPROVEN and UNREACHED into PROVEN.\n",
                self.sites.len(),
                self.new_tests.len(),
            );
        }
        let count =
            |wanted: TestVerdict| self.new_tests.iter().filter(|(_, v)| *v == wanted).count();
        let scope = if self.tests_only {
            "new tests only".to_string()
        } else {
            let functions = self.sites.len();
            format!(
                "{functions} functions to check, {} tests run",
                self.tests_run
            )
        };
        let mut out = format!(
            "redproof against {base}: {scope}; {} new tests, {} fail on the old code",
            self.new_tests.len() + self.not_run.len(),
            count(TestVerdict::Red),
        );
        for (verdict, what) in [
            (TestVerdict::NeedsChange, "do not compile on it"),
            (TestVerdict::NewPlace, "test new files or modules"),
            (TestVerdict::Homeless, "not tried"),
        ] {
            let tests = count(verdict);
            if tests > 0 {
                let _ = write!(out, ", {tests} {what}");
            }
        }
        let lacks = |v: &Verdict| {
            matches!(
                v,
                Verdict::Unproven(_) | Verdict::Unreached | Verdict::NewCode(0)
            )
        };
        let lacking = self.sites.iter().filter(|(_, v)| lacks(v)).count();
        if lacking > 0 {
            let _ = write!(out, "; {lacking} functions that no test notices");
        }
        if !self.fixed.is_empty() {
            let _ = write!(out, "; {} changes without a check", self.fixed.len());
        }
        out.push('\n');
        out
    }

    /// Only for verdicts that could be read as a fault that they are not.
    fn legend(&self, out: &mut String) {
        if self.quick {
            out.push_str(
                "--quick: only the new tests ran, others may run or prove the functions.\n",
            );
        }
        if self.no_commits {
            out.push_str("No commits after the base: only uncommitted changes were checked.\n");
        }
        if self.tests_only {
            out.push_str("--tests-only: takes for granted that the new tests pass with the change. Which functions lack a test, --quick tells.\n");
        }
        if self.lacks_tests() {
            out.push_str("No test was added or changed.\n");
        }
        let any = |is_it: fn(&Verdict) -> bool| self.sites.iter().any(|(_, v)| is_it(v));
        if self.cut {
            out.push_str("The time was over before all was tried: raise --limit for the rest.\n");
        }
        if any(|v| matches!(v, Verdict::Mixed(_))) {
            out.push_str("MIXED: the test trips on old and new code together, it does not show the old fault.\n");
        }
        if any(|v| matches!(v, Verdict::Unproven(_))) {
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

fn few(names: &[&str]) -> String {
    let shown = names[..names.len().min(3)].join(", ");
    match names.len().saturating_sub(3) {
        0 => shown,
        more => format!("{shown} and {more} more"),
    }
}

fn line(out: &mut String, tag: &str, subject: &str, note: &str) {
    let _ = writeln!(out, "{tag:<9} {subject} | {note}");
}
