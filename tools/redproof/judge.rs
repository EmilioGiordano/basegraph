//! Turns test runs into a verdict for every change.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::instrument::ALL;
use crate::old_code::OldCode;
use crate::report::{Report, TestVerdict, Verdict};
use crate::runner::{Baseline, Limit, Listed, Outcome, Runner, TestCase};
use crate::sites::{Changes, NewTest, Old, Site};
use crate::test_files::Modules;
use crate::Clock;

const NO_TIME: TestVerdict = TestVerdict::Unclear("the time was over first");

/// How a test takes the loss of a change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Red {
    No,
    Fails,
    /// Runs far past its usual time, which slower old code can do without being wrong.
    Hangs,
    /// The time was over first.
    Cut,
}

/// The tests that go red without a change.
#[derive(Default)]
struct Reds {
    red: Vec<(usize, Red)>,
    /// They failed too, but one proof was enough to stop.
    likely: Vec<usize>,
    /// Not all of them ran.
    cut: bool,
}

pub struct Scope {
    pub base: String,
    /// Leave out the tests that the change did not touch.
    pub quick: bool,
    /// For running tests, without the builds.
    pub limit: Duration,
}

/// A change with its verdict and the tests that failed without it, the named one first.
struct Judged {
    site: Site,
    verdict: Verdict,
    failed: Vec<usize>,
}

pub fn judge(
    runner: &Runner,
    root: &Path,
    changes: Changes,
    scope: Scope,
    clock: &mut Clock,
    old_code: impl FnOnce(&[NewTest]) -> Result<OldCode>,
    save: &dyn Fn(&Report),
) -> Result<Report> {
    let listed = runner.list()?;
    let found = find_cases(root, &changes.new_tests, runner, &listed);
    clock.lap("finding the new tests");
    let end = Instant::now() + scope.limit;
    let is_new: BTreeSet<usize> = found.iter().flat_map(|(_, c)| c).copied().collect();
    let mut bench = Bench {
        runner,
        cases: &listed.cases,
        baselines: BTreeMap::new(),
        end,
    };
    bench.measure(is_new.iter().copied().collect())?;
    // Alone and once more: what does not pass every time proves nothing.
    let mut alone = BTreeMap::new();
    for at in is_new.iter().copied().filter(|at| bench.green(*at)) {
        alone.insert(at, bench.run(at, None, bench.timeout(at) * 3)?);
    }
    let passing = alone.iter().filter(|(_, o)| **o == Outcome::Pass);
    let new_cases: Vec<usize> = passing.map(|(at, _)| *at).collect();
    let without_all = if changes.beyond_switches {
        // Only to try the likely ones first: the old code gives their verdict.
        bench.suspects(ALL, &new_cases)?
    } else {
        bench.red_without(ALL, &new_cases, usize::MAX)?
    };
    let all_red: BTreeMap<usize, Red> = without_all.red.iter().copied().collect();
    clock.lap("new tests");

    let missing: BTreeSet<usize> = changes
        .sites
        .iter()
        .filter(|s| s.old == Old::Missing)
        .map(|s| s.id)
        .collect();

    // The answer on the old code matters more than one for every function, so it keeps the
    // time it needs: up to three runs of each test.
    if changes.beyond_switches {
        let one_by_one: Duration = new_cases.iter().map(|at| bench.baselines[at].time).sum();
        let left = end.saturating_duration_since(Instant::now());
        bench.end = end - (one_by_one * 3).min(left / 2);
    }
    let lost = found.iter().filter(|(_, cases)| cases.is_empty());
    let mut report = Report {
        base: scope.base,
        unfinished: true,
        quick: scope.quick,
        fixed: changes.fixed,
        not_run: lost.map(|(test, _)| test.clone()).collect(),
        ..Report::default()
    };
    let mut note = |judged: &[Judged]| {
        report.sites = judged.iter().map(Judged::answer).collect();
        save(&report);
    };
    let sites = changes.sites;
    let mut judged = judge_sites(&mut bench, sites, &all_red, &is_new, scope.quick, &mut note)?;
    clock.lap("tests without each change");
    report.broken = bench.broken(&is_new);
    let ran = |b: &&Baseline| b.outcome != Outcome::Cut;
    report.tests_run = bench.baselines.values().filter(ran).count();
    save(&report);

    // When the diff is only bodies behind switches, all of them off is the old code already.
    let started = Instant::now();
    let old = if changes.beyond_switches && !new_cases.is_empty() {
        let built = old_code(&changes.new_tests)?;
        let end = end + started.elapsed();
        let old = OldRunner::new(built, runner, end)?;
        Some(old)
    } else {
        None
    };
    bench.end = end + started.elapsed();
    let mut on_old: BTreeMap<usize, TestVerdict> = BTreeMap::new();
    for (test, cases) in found {
        for at in cases {
            let verdict = match (alone.get(&at), &old) {
                (None, _) if bench.baselines[&at].outcome == Outcome::Cut => NO_TIME,
                // Already in the report as broken.
                (None, _) => continue,
                (Some(Outcome::Cut), _) => NO_TIME,
                (Some(Outcome::Fail | Outcome::TimedOut), _) => TestVerdict::Flaky,
                (Some(Outcome::Pass), Some(old)) => {
                    let runs_new_code = !bench.baselines[&at].reached.is_disjoint(&missing);
                    old.verdict(&test, &bench, at, runs_new_code)?
                }
                (Some(Outcome::Pass), None) => match all_red.get(&at) {
                    None if without_all.cut => NO_TIME,
                    red => plain(red.copied().unwrap_or(Red::No)),
                },
            };
            on_old.insert(at, verdict);
            let name = listed.cases[at].name.clone();
            report.new_tests.push((name, verdict));
            save(&report);
        }
    }
    for one in &mut judged {
        doubt(one, &bench, &on_old, old.as_ref(), changes.beyond_switches)?;
    }
    clock.lap("old code");

    report.cut = bench.cut_short()
        || report.new_tests.iter().any(|(_, v)| *v == NO_TIME)
        || judged.iter().any(|j| j.verdict == Verdict::Cut);
    report.sites = judged.into_iter().map(|j| (j.site, j.verdict)).collect();
    if let Some(OldCode::Impossible(why)) = old.map(|o| o.built) {
        report.old_code_error = Some(why);
    }
    report.unfinished = false;
    Ok(report)
}

impl Judged {
    fn answer(&self) -> (Site, Verdict) {
        (self.site.clone(), self.verdict.clone())
    }
}

/// New tests are the likely proof. All the others only run when that is not enough.
fn judge_sites(
    bench: &mut Bench,
    sites: Vec<Site>,
    all_red: &BTreeMap<usize, Red>,
    is_new: &BTreeSet<usize>,
    quick: bool,
    note: &mut dyn FnMut(&[Judged]),
) -> Result<Vec<Judged>> {
    let mut judged = Vec::new();
    for site in sites {
        let reaching = bench.reaching(&site, |at| all_red.contains_key(&at));
        let (verdict, failed) = bench.verdict(&site, &reaching)?;
        judged.push(Judged {
            site,
            verdict,
            failed,
        });
        note(&judged);
    }
    let settled = |v: &Verdict| matches!(v, Verdict::Proven(_) | Verdict::NewCode(1..));
    if !quick && !judged.iter().all(|j| settled(&j.verdict)) {
        let others = (0..bench.cases.len()).filter(|at| !is_new.contains(at));
        bench.measure(others.collect())?;
        for at in 0..judged.len() {
            let one = &mut judged[at];
            if settled(&one.verdict) {
                continue;
            }
            let mut others = bench.reaching(&one.site, |_| true);
            others.retain(|at| !is_new.contains(at));
            let (second, failed) = bench.verdict(&one.site, &others)?;
            one.verdict = match (second, &one.verdict) {
                (Verdict::Proven(by), _) => Verdict::Proven(by),
                (_, Verdict::Hangs(_) | Verdict::Cut) => continue,
                (Verdict::Unproven(n), Verdict::Unproven(already)) => {
                    Verdict::Unproven(n + already)
                }
                (Verdict::Unreached | Verdict::NewCode(0), _) => continue,
                (other, _) => other,
            };
            one.failed = failed;
            note(&judged);
        }
    }
    if bench.cut_short() {
        // One of the tests that did not run could be the one.
        let open = |v: &Verdict| {
            matches!(
                v,
                Verdict::Unproven(_) | Verdict::Unreached | Verdict::NewCode(0)
            )
        };
        for one in judged.iter_mut().filter(|j| open(&j.verdict)) {
            one.verdict = Verdict::Cut;
        }
    }
    Ok(judged)
}

/// One old body among new code can make a mix that never existed. A test that fails on it and
/// passes on the whole old code shows nothing about the change.
fn doubt(
    one: &mut Judged,
    bench: &Bench,
    on_old: &BTreeMap<usize, TestVerdict>,
    old: Option<&OldRunner>,
    beyond_switches: bool,
) -> Result<()> {
    if !matches!(one.verdict, Verdict::Proven(_)) {
        return Ok(());
    }
    for (place, at) in one.failed.iter().enumerate() {
        let passes = match (on_old.get(at), old) {
            (Some(verdict), _) => *verdict == TestVerdict::NeverRed,
            (None, Some(old)) => old.passes(bench, *at)?,
            (None, None) if beyond_switches => false,
            (None, None) => bench.run(*at, Some(ALL), bench.timeout(*at))? == Outcome::Pass,
        };
        if !passes {
            // Of those after the first, only a failure on the old code makes a proof.
            let sure = place == 0 || on_old.get(at) == Some(&TestVerdict::Red);
            if sure {
                one.verdict = Verdict::Proven(bench.cases[*at].name.clone());
                return Ok(());
            }
        }
    }
    if let Some(first) = one.failed.first() {
        one.verdict = Verdict::Mixed(bench.cases[*first].name.clone());
    }
    Ok(())
}

fn plain(red: Red) -> TestVerdict {
    match red {
        Red::No => TestVerdict::NeverRed,
        Red::Fails => TestVerdict::Red,
        Red::Hangs => TestVerdict::Hangs,
        Red::Cut => NO_TIME,
    }
}

/// The harness names of the new tests: several for one that is parametrized, or when more
/// than one module has its file.
fn find_cases(
    root: &Path,
    tests: &[NewTest],
    runner: &Runner,
    listed: &Listed,
) -> Vec<(NewTest, Vec<usize>)> {
    let binaries = runner.binaries.iter();
    let modules: Vec<Modules> = binaries.map(|b| Modules::from(&b.source)).collect();
    let mut found = Vec::new();
    for test in tests {
        let file = root.join(&test.file);
        let expected: Vec<Vec<String>> = modules
            .iter()
            .map(|m| {
                m.prefixes(&file)
                    .iter()
                    .map(|p| p.to_owned() + &test.path)
                    .collect()
            })
            .collect();
        let is_it = |case: &TestCase| {
            expected[case.binary].iter().any(|name| {
                let rest = case.name.strip_prefix(name.as_str());
                rest.is_some_and(|rest| rest.is_empty() || rest.starts_with("::"))
            })
        };
        let cases = listed.cases.iter().enumerate();
        let cases = cases.filter(|(_, c)| is_it(c)).map(|(at, _)| at).collect();
        found.push((test.clone(), cases));
    }
    found
}

struct Bench<'a> {
    runner: &'a Runner,
    cases: &'a [TestCase],
    baselines: BTreeMap<usize, Baseline>,
    /// No test runs after this.
    end: Instant,
}

impl Bench<'_> {
    /// Runs these tests with the change in place and notes what they reach.
    fn measure(&mut self, tests: Vec<usize>) -> Result<()> {
        let cases: Vec<TestCase> = tests.iter().map(|at| self.cases[*at].clone()).collect();
        let measured = self.runner.baseline(&cases, self.end)?;
        self.baselines.extend(tests.into_iter().zip(measured));
        Ok(())
    }

    fn cut_short(&self) -> bool {
        self.baselines.values().any(|b| b.outcome == Outcome::Cut)
    }

    /// The tests that fail with the change in place and have to do with it.
    fn broken(&self, is_new: &BTreeSet<usize>) -> Vec<String> {
        let failed = self.baselines.iter().filter(|(at, b)| {
            matches!(b.outcome, Outcome::Fail | Outcome::TimedOut)
                && (is_new.contains(at) || !b.reached.is_empty())
        });
        failed.map(|(at, _)| self.cases[*at].name.clone()).collect()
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

    /// The verdict and the tests that failed, the named one first.
    fn verdict(&self, site: &Site, reaching: &[usize]) -> Result<(Verdict, Vec<usize>)> {
        if site.old == Old::Missing {
            return Ok((Verdict::NewCode(reaching.len()), Vec::new()));
        }
        if reaching.is_empty() {
            return Ok((Verdict::Unreached, Vec::new()));
        }
        let found = self.red_without(&site.id.to_string(), reaching, 1)?;
        let first = |kind: Red| {
            found
                .red
                .iter()
                .find(|(_, r)| *r == kind)
                .map(|(at, _)| *at)
        };
        let name = |at: usize| self.cases[at].name.clone();
        if let Some(at) = first(Red::Fails) {
            let mut failed = vec![at];
            failed.extend(found.likely);
            return Ok((Verdict::Proven(name(at)), failed));
        }
        let verdict = match first(Red::Hangs) {
            Some(at) => Verdict::Hangs(name(at)),
            None if found.cut => Verdict::Cut,
            None => Verdict::Unproven(reaching.len()),
        };
        Ok((verdict, Vec::new()))
    }

    /// The tests that do not pass with `arm`, tried once.
    fn suspects(&self, arm: &str, tests: &[usize]) -> Result<Reds> {
        let outcomes = self.runner.in_parallel(tests.len(), |i| {
            self.run(tests[i], Some(arm), self.timeout(tests[i]))
        })?;
        let mut found = Reds::default();
        for (at, outcome) in tests.iter().zip(outcomes) {
            match outcome {
                Outcome::Pass => {}
                Outcome::Fail => found.red.push((*at, Red::Fails)),
                Outcome::TimedOut => found.red.push((*at, Red::Hangs)),
                Outcome::Cut => found.cut = true,
            }
        }
        Ok(found)
    }

    /// The tests that `arm` turns red, stopping once `enough` of them fail.
    fn red_without(&self, arm: &str, tests: &[usize], enough: usize) -> Result<Reds> {
        let mut found = Reds::default();
        let mut failed = 0;
        for batch in tests.chunks(self.runner.threads) {
            let suspects = self.suspects(arm, batch)?;
            found.cut |= suspects.cut;
            for (at, seen) in suspects.red {
                if failed >= enough {
                    if seen == Red::Fails {
                        found.likely.push(at);
                    }
                    continue;
                }
                match self.confirm(at, arm)? {
                    Red::No => {}
                    Red::Cut => found.cut = true,
                    kind => {
                        failed += usize::from(kind == Red::Fails);
                        found.red.push((at, kind));
                    }
                }
            }
            if failed >= enough || found.cut {
                break;
            }
        }
        Ok(found)
    }

    /// With nothing else running: twice with the change, twice without it, and once more
    /// with it. A test that is flaky, takes turns or trips on what its last run left behind
    /// does not follow that.
    fn confirm(&self, at: usize, arm: &str) -> Result<Red> {
        let patient = self.timeout(at) * 3;
        let mut kind = Red::Fails;
        for (arm, passes) in [
            (None, true),
            (None, true),
            (Some(arm), false),
            (Some(arm), false),
            (None, true),
        ] {
            if arm.is_some() && kind == Red::Hangs {
                continue;
            }
            match self.run(at, arm, patient)? {
                Outcome::Cut => return Ok(Red::Cut),
                Outcome::Pass if passes => {}
                Outcome::Fail if !passes => {}
                Outcome::TimedOut if !passes => kind = Red::Hangs,
                _ => return Ok(Red::No),
            }
        }
        Ok(kind)
    }

    fn run(&self, at: usize, arm: Option<&str>, timeout: Duration) -> Result<Outcome> {
        let limit = Limit {
            timeout,
            end: self.end,
        };
        self.runner.run(&self.cases[at], arm, None, limit)
    }

    fn timeout(&self, at: usize) -> Duration {
        (self.baselines[&at].time * 10).max(self.runner.least_timeout)
    }
}

/// The new tests on top of the old code.
struct OldRunner {
    built: OldCode,
    runner: Runner,
    cases: Vec<TestCase>,
    end: Instant,
}

impl OldRunner {
    fn new(built: OldCode, like: &Runner, end: Instant) -> Result<Self> {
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
            end,
        })
    }

    /// A test under the name and the target it has with the change.
    fn find(&self, bench: &Bench, at: usize) -> Option<&TestCase> {
        let wanted = &bench.cases[at];
        let home = &bench.runner.binaries[wanted.binary];
        self.cases.iter().find(|c| {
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

    /// Whether a test that the change did not touch is known to pass on the old code.
    fn passes(&self, bench: &Bench, at: usize) -> Result<bool> {
        if !matches!(&self.built, OldCode::Built(built) if !built.new_manifest) {
            return Ok(false);
        }
        match self.find(bench, at) {
            Some(case) => Ok(self.run(case, bench.timeout(at) * 3)? == Outcome::Pass),
            None => Ok(false),
        }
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
        let Some(case) = self.find(bench, at) else {
            return Ok(TestVerdict::Unclear(
                "not found under this name in the old code",
            ));
        };
        // It passed twice with the change, the second time alone as here. The build with the
        // change is gone by now, so a third failure stands in for one more pass.
        for _ in 0..3 {
            match self.run(case, bench.timeout(at) * 3)? {
                Outcome::Pass if built.new_manifest => {
                    return Ok(TestVerdict::Unclear(
                        "passes on the old code, but with the new Cargo.toml or Cargo.lock",
                    ))
                }
                Outcome::Pass => return Ok(TestVerdict::NeverRed),
                Outcome::TimedOut => return Ok(TestVerdict::Hangs),
                Outcome::Cut => return Ok(NO_TIME),
                Outcome::Fail => {}
            }
        }
        Ok(TestVerdict::Red)
    }
}
