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
use crate::test_files::module_path;
use crate::Clock;

/// How a test takes the loss of a change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Red {
    No,
    Fails,
    /// Runs far past its usual time, which slower old code can do without being wrong.
    Hangs,
}

pub struct Scope {
    pub base: String,
    /// Leave out the tests that the change did not touch.
    pub quick: bool,
}

pub fn judge(
    runner: &Runner,
    root: &Path,
    changes: Changes,
    scope: Scope,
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
    let mut flaky = BTreeSet::new();
    let mut new_cases = Vec::new();
    for at in is_new.iter().copied().filter(|at| bench.green(*at)) {
        // Alone and once more: what does not pass every time proves nothing.
        if bench.run(at, None, bench.limit(at) * 3)? == Outcome::Pass {
            new_cases.push(at);
        } else {
            flaky.insert(at);
        }
    }
    let all_red = if changes.beyond_switches {
        // Only to try the likely ones first: the old code gives their verdict.
        bench.suspects(ALL, &new_cases)?
    } else {
        bench.red_without(ALL, &new_cases, usize::MAX)?
    };
    let all_red: BTreeMap<usize, Red> = all_red.into_iter().collect();
    clock.lap("new tests");

    let missing: BTreeSet<usize> = changes
        .sites
        .iter()
        .filter(|s| s.old == Old::Missing)
        .map(|s| s.id)
        .collect();

    // New tests are the likely proof. All the others only run when that is not enough.
    let mut verdicts = Vec::new();
    for site in changes.sites {
        let reaching = bench.reaching(&site, |at| all_red.contains_key(&at));
        let verdict = bench.verdict(&site, &reaching)?;
        verdicts.push((site, verdict));
    }
    let settled = |v: &Verdict| matches!(v, Verdict::Proven(_) | Verdict::NewCode(1..));
    if !scope.quick && !verdicts.iter().all(|(_, v)| settled(v)) {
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
        base: scope.base,
        quick: scope.quick,
        tests_run: bench.baselines.len(),
        broken: failing
            .filter(|at| matters(at))
            .map(|at| listed.cases[*at].name.clone())
            .collect(),
        sites: verdicts,
        ..Report::default()
    };

    // When the diff is only bodies behind switches, all of them off is the old code already.
    let old = if changes.beyond_switches && !new_cases.is_empty() {
        let old = OldRunner::new(old_code(&changes.new_tests)?, runner)?;
        clock.lap("old code");
        Some(old)
    } else {
        None
    };
    for (test, cases) in found {
        if cases.is_empty() {
            let path = test.path.clone();
            report.new_tests.push((path, TestVerdict::NotRun));
        }
        for at in cases {
            let verdict = if flaky.contains(&at) {
                TestVerdict::Flaky
            } else if !bench.green(at) {
                // Already in the report as broken.
                continue;
            } else {
                match &old {
                    None => plain(all_red.get(&at).copied().unwrap_or(Red::No)),
                    Some(old) => {
                        let runs_new_code = !bench.baselines[&at].reached.is_disjoint(&missing);
                        old.verdict(&test, &bench, at, runs_new_code)?
                    }
                }
            };
            let name = listed.cases[at].name.clone();
            report.new_tests.push((name, verdict));
        }
    }
    if let Some(OldCode::Impossible(why)) = old.map(|o| o.built) {
        report.old_code_error = Some(why);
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

/// The harness names of a new test: several when it is parametrized, or when more than one
/// target has its file.
fn cases_of(root: &Path, test: &NewTest, runner: &Runner, listed: &Listed) -> Vec<usize> {
    let file = root.join(&test.file);
    let expected: Vec<Option<String>> = runner
        .binaries
        .iter()
        .map(|b| Some(module_path(&b.source, &file)? + &test.path))
        .collect();
    let is_it = |case: &TestCase| {
        let rest = expected[case.binary]
            .as_ref()
            .and_then(|e| case.name.strip_prefix(e.as_str()));
        rest.is_some_and(|rest| rest.is_empty() || rest.starts_with("::"))
    };
    let cases = listed.cases.iter().enumerate();
    cases.filter(|(_, c)| is_it(c)).map(|(at, _)| at).collect()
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
        let red = self.red_without(&site.id.to_string(), reaching, 1)?;
        let named = |kind: Red| {
            let (at, _) = red.iter().find(|(_, r)| *r == kind)?;
            Some(self.cases[*at].name.clone())
        };
        Ok(match (named(Red::Fails), named(Red::Hangs)) {
            (Some(by), _) => Verdict::Proven(by),
            (None, Some(by)) => Verdict::Hangs(by),
            (None, None) => Verdict::Unproven(reaching.len()),
        })
    }

    /// The tests that do not pass with `arm`, tried once.
    fn suspects(&self, arm: &str, tests: &[usize]) -> Result<Vec<(usize, Red)>> {
        let outcomes = self.runner.in_parallel(tests.len(), |i| {
            self.run(tests[i], Some(arm), self.limit(tests[i]))
        })?;
        let red = tests.iter().zip(outcomes).filter_map(|(at, o)| match o {
            Outcome::Pass => None,
            Outcome::Fail => Some((*at, Red::Fails)),
            Outcome::TimedOut => Some((*at, Red::Hangs)),
        });
        Ok(red.collect())
    }

    /// The tests that `arm` turns red, stopping once `enough` of them fail.
    fn red_without(&self, arm: &str, tests: &[usize], enough: usize) -> Result<Vec<(usize, Red)>> {
        let mut red = Vec::new();
        for batch in tests.chunks(self.runner.threads) {
            for (at, _) in self.suspects(arm, batch)? {
                match self.confirm(at, arm)? {
                    Red::No => {}
                    kind => red.push((at, kind)),
                }
                if red.iter().filter(|(_, r)| *r == Red::Fails).count() >= enough {
                    return Ok(red);
                }
            }
        }
        Ok(red)
    }

    /// With nothing else running: twice with the change, twice without it, and once more
    /// with it. A test that is flaky, takes turns or trips on what its last run left behind
    /// does not follow that.
    fn confirm(&self, at: usize, arm: &str) -> Result<Red> {
        let patient = self.limit(at) * 3;
        let passes = || Ok::<_, anyhow::Error>(self.run(at, None, patient)? == Outcome::Pass);
        if !(passes()? && passes()?) {
            return Ok(Red::No);
        }
        let mut kind = Red::Fails;
        for _ in 0..2 {
            match self.run(at, Some(arm), patient)? {
                Outcome::Pass => return Ok(Red::No),
                Outcome::Fail => {}
                Outcome::TimedOut => {
                    kind = Red::Hangs;
                    break;
                }
            }
        }
        Ok(if passes()? { kind } else { Red::No })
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
            OldCode::Built(built) => built.binaries.clone(),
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
        runs_new_code: bool,
    ) -> Result<TestVerdict> {
        let OldCode::Built(built) = &self.built else {
            return Ok(TestVerdict::Unclear("the old code does not build with it"));
        };
        if built.uncompilable.contains(test) {
            return Ok(TestVerdict::NeedsChange);
        }
        if built.homeless.contains(test) {
            return Ok(if runs_new_code {
                TestVerdict::NewPlace
            } else {
                TestVerdict::Unclear("in a new file or module, and runs no new function")
            });
        }
        if built.taken_along.contains(test) {
            return Ok(TestVerdict::Unclear(
                "in a macro call that does not compile on the old code",
            ));
        }
        let wanted = &bench.cases[at];
        let home = &bench.runner.binaries[wanted.binary];
        let same = |c: &&TestCase| {
            let binary = &self.runner.binaries[c.binary];
            c.name == wanted.name && binary.source == home.source
        };
        let Some(case) = self.cases.iter().find(same) else {
            return Ok(TestVerdict::Unclear(
                "not found under this name in the old code",
            ));
        };
        // It passed twice with the change, the second time alone as here. The build with the
        // change is gone by now, so a third failure stands in for one more pass.
        for _ in 0..3 {
            match self.runner.run(case, None, None, bench.limit(at) * 3)? {
                Outcome::Pass if built.new_manifest => {
                    return Ok(TestVerdict::Unclear(
                        "passes on the old code, but with the new Cargo.toml or Cargo.lock",
                    ))
                }
                Outcome::Pass => return Ok(TestVerdict::NeverRed),
                Outcome::TimedOut => return Ok(TestVerdict::Hangs),
                Outcome::Fail => {}
            }
        }
        Ok(TestVerdict::Red)
    }
}
