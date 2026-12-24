//! Turns test runs into a verdict for every change.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

use anyhow::Result;

use crate::instrument::ALL;
use crate::old_code::OldCode;
use crate::report::{Report, TestVerdict, Verdict};
use crate::runner::{Baseline, Listed, Outcome, Runner, TestCase};
use crate::sites::{Changes, NewTest, Old, Site};
use crate::test_files::{module_path, package_dir};
use crate::Clock;

/// Tests named in the report for one change; more would only cost tokens.
const NAMED: usize = 3;

/// How a test takes the loss of a change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Red {
    No,
    Fails,
    /// Runs far past its usual time, which slower old code can do without being wrong.
    Hangs,
}

pub fn judge(
    runner: &Runner,
    root: &Path,
    changes: Changes,
    base: String,
    clock: &mut Clock,
    old_code: impl FnOnce(&[NewTest]) -> Result<OldCode>,
) -> Result<Report> {
    let listed = runner.list()?;
    let found: Vec<(NewTest, Vec<usize>)> = changes
        .new_tests
        .iter()
        .map(|t| (t.clone(), cases_of(root, t, runner, &listed)))
        .collect();
    let is_new: BTreeSet<usize> = found.iter().flat_map(|(_, c)| c).copied().collect();
    let mut bench = Bench {
        runner,
        cases: &listed.cases,
        baselines: BTreeMap::new(),
    };
    bench.measure(is_new.iter().copied().collect())?;
    let new_cases: Vec<usize> = is_new
        .iter()
        .copied()
        .filter(|at| bench.green(*at))
        .collect();
    let all_red: BTreeMap<usize, Red> = bench
        .red_without(ALL, &new_cases, usize::MAX)?
        .into_iter()
        .collect();
    clock.lap("new tests");

    // A test that calls new code and still passes may not even compile on the old one.
    let is_missing = |s: &&Site| s.old == Old::Missing;
    let missing: BTreeSet<usize> = changes
        .sites
        .iter()
        .filter(is_missing)
        .map(|s| s.id)
        .collect();
    let in_doubt = new_cases
        .iter()
        .any(|at| !all_red.contains_key(at) && !bench.baselines[at].reached.is_disjoint(&missing));

    // New tests are the likely proof. All the others only run when that is not enough.
    let mut verdicts = Vec::new();
    for site in changes.sites {
        let reaching = bench.reaching(&site, |at| all_red.contains_key(&at));
        let verdict = bench.verdict(&site, &reaching)?;
        verdicts.push((site, verdict));
    }
    let settled = |v: &Verdict| matches!(v, Verdict::Proven(_) | Verdict::NewCode(1..));
    if !verdicts.iter().all(|(_, v)| settled(v)) {
        let others = (0..listed.cases.len()).filter(|at| !is_new.contains(at));
        bench.measure(others.collect())?;
        clock.lap("other tests with the change");
        for (site, verdict) in verdicts.iter_mut().filter(|(_, v)| !settled(v)) {
            let already = match verdict {
                Verdict::Unproven(n) => *n,
                _ => 0,
            };
            let mut others = bench.reaching(site, |_| true);
            others.retain(|at| !is_new.contains(at));
            let second = bench.verdict(site, &others)?;
            *verdict = match (second, &verdict) {
                (Verdict::Proven(by), _) => Verdict::Proven(by),
                (Verdict::Unproven(_), Verdict::Hangs(_)) => continue,
                (Verdict::Unproven(n), _) => Verdict::Unproven(n + already),
                (Verdict::Unreached | Verdict::NewCode(0), _) => continue,
                (other, _) => other,
            };
        }
    }
    clock.lap("tests without each change");

    let matters = |at: &usize| {
        let reached = bench.baselines.get(at).map(|b| &b.reached);
        is_new.contains(at) || reached.is_some_and(|r| !r.is_empty())
    };
    let failing = bench.baselines.keys().filter(|at| !bench.green(**at));
    let mut report = Report {
        base,
        tests_run: bench.baselines.len(),
        broken: failing
            .filter(|at| matters(at))
            .map(|at| listed.cases[*at].name.clone())
            .collect(),
        sites: verdicts,
        ..Report::default()
    };

    // With every change behind a switch, all of them off is the old code already.
    let switched_is_enough = changes.fixed.is_empty() && !in_doubt;
    let second = if switched_is_enough || new_cases.is_empty() {
        None
    } else {
        Some(old_code(&changes.new_tests)?)
    };
    let old = second.map(|o| OldRunner::new(o, runner)).transpose()?;
    for (test, cases) in found {
        if cases.is_empty() {
            report
                .new_tests
                .push((test.path.clone(), TestVerdict::NotRun));
        }
        for at in cases.iter().filter(|at| bench.green(**at)) {
            let switched = all_red.get(at).copied().unwrap_or(Red::No);
            let verdict = match &old {
                None => plain(switched),
                Some(old) => old.verdict(&test, &bench, *at, switched)?,
            };
            report
                .new_tests
                .push((listed.cases[*at].name.clone(), verdict));
        }
    }
    if let Some(OldRunner {
        built: OldCode::Impossible(why),
        ..
    }) = &old
    {
        report.old_code_error = Some(why.clone());
    }
    if old.is_some() {
        clock.lap("old code");
    }
    report.fixed = changes.fixed;
    Ok(report)
}

fn plain(red: Red) -> TestVerdict {
    match red {
        Red::No => TestVerdict::NeverRed,
        Red::Fails => TestVerdict::Red,
        Red::Hangs => TestVerdict::Hangs,
    }
}

/// The harness names of a new test: several when it is parametrized.
fn cases_of(root: &Path, test: &NewTest, runner: &Runner, listed: &Listed) -> Vec<usize> {
    let expected = format!("{}{}", module_path(root, &test.file), test.path);
    let package = package_dir(root, &test.file).map(|p| root.join(p));
    let in_package = |case: &TestCase| {
        let dir = &runner.binaries[case.binary].package_dir;
        package.as_ref().is_some_and(|p| crate::same_file(p, dir))
    };
    let is_it = |name: &str| {
        name.strip_prefix(expected.as_str())
            .is_some_and(|rest| rest.is_empty() || rest.starts_with("::"))
    };
    // tests/a.rs and tests/b.rs may both hold a test of this name.
    let stem = Path::new(&test.file).file_stem().and_then(|s| s.to_str());
    let own_binary = |case: &TestCase| {
        let target = Some(runner.binaries[case.binary].target.as_str());
        !test.file.contains("tests/") || !module_path(root, &test.file).is_empty() || target == stem
    };
    let matching = |wanted: &dyn Fn(&TestCase) -> bool| -> Vec<usize> {
        let cases = listed.cases.iter().enumerate();
        cases.filter(|(_, c)| wanted(c)).map(|(at, _)| at).collect()
    };
    let exact = matching(&|c| in_package(c) && own_binary(c) && is_it(&c.name));
    let skipped = |c: &TestCase| in_package(c) && own_binary(c) && is_it(&c.name);
    if !exact.is_empty() || listed.ignored.iter().any(skipped) {
        return exact;
    }
    // A `#[path]` module or a target with its own path: the end of the name has to do, as
    // long as only one test ends that way.
    let ending = format!("::{}", test.path);
    let loose = matching(&|c| in_package(c) && (c.name == test.path || c.name.ends_with(&ending)));
    if loose.len() == 1 {
        loose
    } else {
        Vec::new()
    }
}

struct Bench<'a> {
    runner: &'a Runner,
    cases: &'a [TestCase],
    baselines: BTreeMap<usize, Baseline>,
}

impl Bench<'_> {
    /// Runs these tests with the change in place and notes what they reach.
    fn measure(&mut self, tests: Vec<usize>) -> Result<()> {
        let cases: Vec<TestCase> = tests.iter().map(|at| self.cases[*at].clone()).collect();
        let measured = self.runner.baseline(&cases)?;
        self.baselines.extend(tests.into_iter().zip(measured));
        Ok(())
    }

    fn green(&self, at: usize) -> bool {
        self.baselines
            .get(&at)
            .is_some_and(|b| b.outcome == Outcome::Pass)
    }

    /// The measured tests that pass and run `site`: the `first` ones, then the quick ones.
    fn reaching(&self, site: &Site, first: impl Fn(usize) -> bool) -> Vec<usize> {
        let runs_it = |at: &usize| self.green(*at) && self.baselines[at].reached.contains(&site.id);
        let mut found: Vec<usize> = self.baselines.keys().copied().filter(runs_it).collect();
        found.sort_by_key(|at| (!first(*at), self.baselines[at].time));
        found
    }

    fn verdict(&self, site: &Site, reaching: &[usize]) -> Result<Verdict> {
        if site.old == Old::Missing {
            return Ok(Verdict::NewCode(reaching.len()));
        }
        if reaching.is_empty() {
            return Ok(Verdict::Unreached);
        }
        let red = self.red_without(&site.id.to_string(), reaching, NAMED)?;
        let named = |kind: Red| -> Vec<String> {
            let matching = red.iter().filter(|(_, r)| *r == kind).take(NAMED);
            matching
                .map(|(at, _)| self.cases[*at].name.clone())
                .collect()
        };
        let (fails, hangs) = (named(Red::Fails), named(Red::Hangs));
        Ok(match (fails.is_empty(), hangs.is_empty()) {
            (false, _) => Verdict::Proven(fails),
            (true, false) => Verdict::Hangs(hangs),
            (true, true) => Verdict::Unproven(reaching.len()),
        })
    }

    /// The tests that `arm` turns red, stopping once `enough` of them fail.
    fn red_without(&self, arm: &str, tests: &[usize], enough: usize) -> Result<Vec<(usize, Red)>> {
        let mut red = Vec::new();
        for batch in tests.chunks(self.runner.threads) {
            let suspects = self.runner.in_parallel(batch.len(), |i| {
                let limit = self.limit(batch[i]);
                self.run(batch[i], Some(arm), limit)
            })?;
            for (at, outcome) in batch.iter().zip(suspects) {
                if outcome == Outcome::Pass {
                    continue;
                }
                match self.confirm(*at, arm)? {
                    Red::No => {}
                    kind => red.push((*at, kind)),
                }
            }
            if red.iter().filter(|(_, r)| *r == Red::Fails).count() >= enough {
                break;
            }
        }
        Ok(red)
    }

    /// With nothing else running, the test has to pass with the change and fail without it,
    /// twice in turns: a flaky test or one that clashes with another proves nothing.
    fn confirm(&self, at: usize, arm: &str) -> Result<Red> {
        let patient = self.limit(at) * 3;
        let mut kind = Red::No;
        for _ in 0..2 {
            if self.run(at, None, patient)? != Outcome::Pass {
                return Ok(Red::No);
            }
            kind = match self.run(at, Some(arm), patient)? {
                Outcome::Pass => return Ok(Red::No),
                Outcome::Fail => Red::Fails,
                Outcome::TimedOut => return Ok(Red::Hangs),
            };
        }
        Ok(kind)
    }

    fn run(&self, at: usize, arm: Option<&str>, limit: Duration) -> Result<Outcome> {
        self.runner.run(&self.cases[at], arm, None, limit)
    }

    fn limit(&self, at: usize) -> Duration {
        (self.baselines[&at].time * 10).max(self.runner.least_timeout)
    }
}

/// The new tests on top of the old code.
struct OldRunner {
    built: OldCode,
    runner: Runner,
    cases: Vec<TestCase>,
}

impl OldRunner {
    fn new(built: OldCode, like: &Runner) -> Result<Self> {
        let binaries = match &built {
            OldCode::Built { binaries, .. } => binaries.clone(),
            OldCode::Impossible(_) => Vec::new(),
        };
        let runner = Runner {
            binaries,
            threads: 1,
            scratch: like.scratch.clone(),
            first_timeout: like.first_timeout,
            least_timeout: like.least_timeout,
        };
        let cases = runner.list()?.cases;
        Ok(Self {
            built,
            runner,
            cases,
        })
    }

    fn verdict(
        &self,
        test: &NewTest,
        bench: &Bench,
        at: usize,
        switched: Red,
    ) -> Result<TestVerdict> {
        // What the switches alone show, when the old code cannot say more.
        let fallback = || match switched {
            Red::No => TestVerdict::Unclear,
            red => plain(red),
        };
        let uncompilable = match &self.built {
            OldCode::Impossible(_) => return Ok(fallback()),
            OldCode::Built { uncompilable, .. } => uncompilable,
        };
        if uncompilable.contains(test) {
            return Ok(TestVerdict::NeedsChange);
        }
        let wanted = &bench.cases[at];
        let home = &bench.runner.binaries[wanted.binary];
        let same = |c: &&TestCase| {
            let binary = &self.runner.binaries[c.binary];
            c.name == wanted.name
                && binary.target == home.target
                && binary.package_dir == home.package_dir
        };
        let Some(case) = self.cases.iter().find(same) else {
            return Ok(fallback());
        };
        let limit = bench.limit(at) * 3;
        for _ in 0..2 {
            match self.runner.run(case, None, None, limit)? {
                Outcome::Pass => return Ok(TestVerdict::NeverRed),
                Outcome::TimedOut => return Ok(TestVerdict::Hangs),
                Outcome::Fail => {}
            }
        }
        Ok(TestVerdict::Red)
    }
}
