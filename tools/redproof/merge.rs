//! One report from the runs in several workspaces: what one of them cannot tell, another may.

use crate::report::{Report, Verdict};
use crate::sites::{Fixed, Site};

pub fn merge(first: Report, second: Report) -> Report {
    let mut sites: Vec<(Site, Verdict)> = Vec::new();
    let mut fixed = join_fixed(&first.fixed, &second.fixed);
    let mut rest = second.sites.clone();
    for (site, verdict) in &first.sites {
        match rest.iter().position(|(s, _)| same(s, site)) {
            Some(at) => sites.push((site.clone(), stronger(verdict.clone(), rest.remove(at).1))),
            None => settle(site, verdict, &first, &second, &mut sites, &mut fixed),
        }
    }
    for (site, verdict) in &rest {
        settle(site, verdict, &second, &first, &mut sites, &mut fixed);
    }
    let mut broken = first.broken;
    broken.extend(second.broken);
    broken.sort();
    broken.dedup();
    let mut not_run = first.not_run;
    not_run.retain(|t| second.not_run.contains(t));
    Report {
        base: first.base,
        no_commits: first.no_commits || second.no_commits,
        unfinished: first.unfinished || second.unfinished,
        tests_run: first.tests_run + second.tests_run,
        quick: first.quick || second.quick,
        tests_only: first.tests_only || second.tests_only,
        sites,
        fixed,
        new_tests: [first.new_tests, second.new_tests].concat(),
        not_run,
        not_run_why: first.not_run_why,
        broken,
        cut: first.cut || second.cut,
        old_code_error: first.old_code_error.or(second.old_code_error),
    }
}

fn same(a: &Site, b: &Site) -> bool {
    a.file == b.file && a.function.label == b.function.label && a.function.line == b.function.line
}

/// `other` has no verdict on this site. When its old body did not compile there, a run that
/// never reached the function may not have compiled it at all, and knows less.
fn settle(
    site: &Site,
    verdict: &Verdict,
    own: &Report,
    other: &Report,
    sites: &mut Vec<(Site, Verdict)>,
    fixed: &mut Vec<Fixed>,
) {
    let of_site = |f: &Fixed| f.file == site.file && f.label == site.function.label;
    let only_there = |f: &Fixed| of_site(f) && !own.fixed.contains(f);
    let twin = |s: &Site| s.file == site.file && s.function.label == site.function.label;
    if own.sites.iter().filter(|(s, _)| twin(s)).count() > 1 {
        // The line of the other run does not tell which of them it is about.
        sites.push((site.clone(), verdict.clone()));
        return;
    }
    let ran = !matches!(verdict, Verdict::Unreached | Verdict::NewCode(0));
    if ran {
        fixed.retain(|f| !only_there(f));
    }
    if ran || !other.fixed.iter().any(only_there) {
        sites.push((site.clone(), verdict.clone()));
    }
}

/// The same change can carry a longer reason in one of them.
fn join_fixed(first: &[Fixed], second: &[Fixed]) -> Vec<Fixed> {
    let mut all = first.to_vec();
    for fixed in second {
        let twin = all.iter_mut().find(|f| {
            f.file == fixed.file
                && f.label == fixed.label
                && (f.reason.starts_with(&fixed.reason) || fixed.reason.starts_with(&f.reason))
        });
        match twin {
            Some(twin) if twin.reason.len() < fixed.reason.len() => *twin = fixed.clone(),
            Some(_) => {}
            None => all.push(fixed.clone()),
        }
    }
    all
}

fn stronger(a: Verdict, b: Verdict) -> Verdict {
    match (a, b) {
        (Verdict::Unproven(a), Verdict::Unproven(b)) => Verdict::Unproven(a + b),
        (Verdict::NewCode(a), Verdict::NewCode(b)) => Verdict::NewCode(a + b),
        (a, b) if strength(&b) > strength(&a) => b,
        (a, _) => a,
    }
}

fn strength(verdict: &Verdict) -> u8 {
    match verdict {
        Verdict::Unreached => 0,
        Verdict::NewCode(_) => 1,
        Verdict::Unproven(_) => 2,
        Verdict::Cut => 3,
        Verdict::Mixed(_) => 4,
        Verdict::Hangs(_) => 5,
        Verdict::Likely(..) => 6,
        Verdict::Proven(_) => 7,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::functions::index;
    use crate::sites::{Changes, NewTest};

    fn site() -> Site {
        let (old, new) = ("fn a() -> u8 { 1 }", "fn a() -> u8 { 2 }");
        let mut changes = Changes::default();
        let before = index(old).unwrap();
        changes.add_file("a.rs", Some((&before, old)), &index(new).unwrap());
        changes.sites.remove(0)
    }

    fn judged(verdict: Verdict) -> Report {
        Report {
            sites: vec![(site(), verdict)],
            ..Report::default()
        }
    }

    fn unchecked(label: &str, reason: &str) -> Report {
        let fixed = Fixed {
            file: "a.rs".to_string(),
            label: label.to_string(),
            reason: reason.to_string(),
        };
        Report {
            fixed: vec![fixed],
            ..Report::default()
        }
    }

    #[test]
    fn a_proof_in_either_run_is_enough_and_tests_add_up() {
        let proven = Verdict::Proven("t".to_string());
        for (a, b, expected) in [
            (Verdict::Unproven(2), proven.clone(), proven.clone()),
            (proven.clone(), Verdict::Unreached, proven),
            (
                Verdict::Unproven(2),
                Verdict::Unproven(3),
                Verdict::Unproven(5),
            ),
            (Verdict::Cut, Verdict::Unproven(1), Verdict::Cut),
        ] {
            let merged = merge(judged(a), judged(b));
            assert_eq!(merged.sites.len(), 1);
            assert_eq!(merged.sites[0].1, expected);
        }
    }

    #[test]
    fn a_function_checked_in_only_one_run_gets_one_line() {
        let dropped = || unchecked("a", "old body does not compile here");
        for swap in [false, true] {
            let both = |judged: Report| {
                if swap {
                    merge(judged, dropped())
                } else {
                    merge(dropped(), judged)
                }
            };
            let seen = both(judged(Verdict::Unproven(1)));
            assert_eq!((seen.sites.len(), seen.fixed.len()), (1, 0));
            let unseen = both(judged(Verdict::Unreached));
            assert_eq!((unseen.sites.len(), unseen.fixed.len()), (0, 1));
        }
    }

    #[test]
    fn two_functions_with_one_name_lose_no_line() {
        let mut other = site();
        other.function.line += 5;
        let mut own = judged(Verdict::Unproven(1));
        own.sites.push((other, Verdict::Unreached));
        let merged = merge(own, unchecked("a", "old body does not compile here"));
        assert_eq!((merged.sites.len(), merged.fixed.len()), (2, 1));
    }

    #[test]
    fn the_longer_reason_and_only_tests_that_no_run_had_stay() {
        let short = unchecked("const A", "item changed");
        let long = unchecked("const A", "item changed, goes back only in a");
        assert_eq!(merge(short, long.clone()).fixed, long.fixed);

        let missing = |paths: &[&str]| Report {
            not_run: paths
                .iter()
                .map(|p| NewTest {
                    file: "a.rs".to_string(),
                    path: p.to_string(),
                })
                .collect(),
            ..Report::default()
        };
        let merged = merge(missing(&["x", "y"]), missing(&["y", "z"]));
        assert_eq!(merged.not_run, missing(&["y"]).not_run);
    }
}
