//! Turns test runs into a verdict for every change.

use std::collections::BTreeSet;
use std::time::Duration;

use anyhow::Result;

use crate::instrument::ALL;
use crate::report::{Report, Verdict};
use crate::runner::{Baseline, Outcome, Runner, TestCase};
use crate::sites::{Changes, Old, Site};
use crate::Clock;

/// Tests named in the report for one change; more would only cost tokens.
const NAMED: usize = 3;

pub fn judge(runner: &Runner, changes: Changes, base: String, clock: &mut Clock) -> Result<Report> {
    let cases = runner.list()?;
    let baselines = runner.baseline(&cases)?;
    clock.lap("tests with the change");
    let bench = Bench {
        runner,
        cases: &cases,
        baselines: &baselines,
    };
    let mut report = Report {
        base,
        tests_run: cases.len(),
        fixed: changes.fixed,
        ..Report::default()
    };

    let green = |at: &usize| baselines[*at].outcome == Outcome::Pass;
    let is_new = |at: &usize| changes.new_tests.iter().any(|t| is_named(&cases[*at], t));
    let broken = (0..cases.len()).filter(|at| !green(at));
    report.broken = broken.map(|at| cases[at].name.clone()).collect();
    let new_tests: Vec<usize> = (0..cases.len())
        .filter(|at| green(at) && is_new(at))
        .collect();
    let listed = |t: &&String| cases.iter().any(|c| is_named(c, t));
    report.not_run = changes
        .new_tests
        .iter()
        .filter(|t| !listed(t))
        .cloned()
        .collect();

    let red: BTreeSet<usize> = bench
        .red_without(ALL, &new_tests, usize::MAX)?
        .into_iter()
        .collect();
    report.red_new_tests = red.len();
    report.never_red = new_tests
        .iter()
        .filter(|at| !red.contains(at))
        .map(|at| cases[*at].name.clone())
        .collect();

    for site in changes.sites {
        let mut reaching: Vec<usize> = (0..cases.len())
            .filter(|at| green(at) && baselines[*at].reached.contains(&site.id))
            .collect();
        // New tests are the likely proof, then the quick ones.
        reaching.sort_by_key(|at| (!red.contains(at), baselines[*at].time));
        let verdict = bench.verdict(&site, &reaching)?;
        report.sites.push((site, verdict));
    }
    clock.lap("tests without the change");
    Ok(report)
}

struct Bench<'a> {
    runner: &'a Runner,
    cases: &'a [TestCase],
    baselines: &'a [Baseline],
}

impl Bench<'_> {
    fn verdict(&self, site: &Site, reaching: &[usize]) -> Result<Verdict> {
        if site.old == Old::Missing {
            return Ok(Verdict::NewCode(reaching.len()));
        }
        if reaching.is_empty() {
            return Ok(Verdict::Unreached);
        }
        let red = self.red_without(&site.id.to_string(), reaching, NAMED)?;
        if red.is_empty() {
            return Ok(Verdict::Unproven(reaching.len()));
        }
        let names = red.iter().take(NAMED);
        Ok(Verdict::Proven(
            names.map(|at| self.cases[*at].name.clone()).collect(),
        ))
    }

    /// The tests that fail with `arm` reverted, stopping once `enough` are found.
    fn red_without(&self, arm: &str, tests: &[usize], enough: usize) -> Result<Vec<usize>> {
        let mut red = Vec::new();
        for batch in tests.chunks(self.runner.threads * 4) {
            let results = self.runner.in_parallel(batch.len(), |i| {
                self.is_red(&self.cases[batch[i]], arm, self.timeout(batch[i]))
            })?;
            red.extend(
                batch
                    .iter()
                    .zip(results)
                    .filter_map(|(at, is_red)| is_red.then_some(*at)),
            );
            if red.len() >= enough {
                break;
            }
        }
        Ok(red)
    }

    /// A flaky test must not count as proof, so a failure is repeated and compared.
    fn is_red(&self, case: &TestCase, arm: &str, timeout: Duration) -> Result<bool> {
        let without = || self.runner.run(case, Some(arm), None, timeout);
        Ok(without()? != Outcome::Pass
            && self.runner.run(case, None, None, timeout)? == Outcome::Pass
            && without()? != Outcome::Pass)
    }

    fn timeout(&self, at: usize) -> Duration {
        (self.baselines[at].time * 10).max(Duration::from_secs(20))
    }
}

/// `name` is the bare function name; parametrized tests append their cases to it.
fn is_named(case: &TestCase, name: &str) -> bool {
    case.name.split("::").any(|part| part == name)
}
