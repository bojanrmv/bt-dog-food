//! Likely survivors, all on in one run: when every test passes, none of them is
//! noticed, and one run has said so for all. When some tests fail, the mutants
//! those reach go on in smaller groups, and what is left runs alone.
//!
//! One mutant can hide another, so mutants whose code overlaps are never on
//! together, and a mutant counts only when the run noted that it took effect in
//! each of its tests. All of them passed their tests one at a time before.

use std::collections::{BTreeSet, HashMap};
use std::ops::Range;

use super::{Ran, Reach, Runner, TestResults, TestRun};

/// Fewer than this are as quick one at a time.
pub const FEWEST: usize = 4;

/// In the runs that decide, a mutant's nearest neighbours that are on have so many
/// others between them, less one: one mutant can hide what another next to it does.
pub const APART: usize = 4;

/// Where a mutant's code is: its file and the bytes a switch replaced.
pub type Site = (String, Range<usize>);

/// Mutants and the tests that passed with them on.
pub type Passed = HashMap<usize, BTreeSet<String>>;

/// The mutants of `ids` that survive together.
pub fn survivors(runner: &Runner, ids: &[usize]) -> Passed {
    let mut survived = Passed::new();
    let mut open = ids.to_vec();
    let mut most = open.len();
    let mut fruitless = 0;
    let mut runs = 0;
    while open.len() >= FEWEST && fruitless < 2 {
        let before = open.len();
        let groups = apart(&open, runner.reach, most.max(FEWEST));
        for group in groups.iter().filter(|group| group.len() >= FEWEST) {
            survived.extend(once(runner, group, &format!("a{runs}")));
            runs += 1;
        }
        open.retain(|id| !survived.contains_key(id));
        if open.len() * 3 > before * 2 {
            fruitless += 1;
        }
        most = open.len().min(most) / 2;
    }
    debug!(
        "together",
        "{} of {} likely survivors confirmed all at once, in {runs} runs",
        survived.len(),
        ids.len()
    );
    survived
}

/// Mutants whose code does not overlap.
#[derive(Default)]
struct Group<'a> {
    mutants: Vec<usize>,
    code: Vec<&'a Site>,
}

impl Group<'_> {
    fn is_clear_of(&self, (file, code): &Site) -> bool {
        let apart = |other: &Range<usize>| other.end <= code.start || code.end <= other.start;
        let mut own = self.code.iter();
        own.all(|(other, range)| other != file || apart(range))
    }
}

/// `ids` in groups of at most `most` whose code does not overlap.
pub fn apart(ids: &[usize], reach: &Reach, most: usize) -> Vec<Vec<usize>> {
    let mut groups: Vec<Group> = Vec::new();
    for &id in ids {
        let Some(site) = reach.sites.get(&id) else {
            continue;
        };
        let fits = |g: &Group| g.mutants.len() < most && g.is_clear_of(site);
        let place = groups.iter().position(fits).unwrap_or_else(|| {
            groups.push(Group::default());
            groups.len() - 1
        });
        groups[place].mutants.push(id);
        groups[place].code.push(site);
    }
    groups.into_iter().map(|group| group.mutants).collect()
}

/// `ids` in groups whose code does not overlap, where any two of a group have at
/// least `gap` - 1 others between them.
pub fn far_apart(ids: &[usize], reach: &Reach, gap: usize) -> Vec<Vec<usize>> {
    let mut groups: Vec<(Group, usize)> = Vec::new();
    let known = |id: &usize| Some((*id, reach.sites.get(id)?));
    for (n, (id, site)) in ids.iter().filter_map(known).enumerate() {
        let fits = |(group, last): &(Group, usize)| last + gap <= n && group.is_clear_of(site);
        let place = groups.iter().position(fits).unwrap_or_else(|| {
            groups.push((Group::default(), n));
            groups.len() - 1
        });
        let (group, last) = &mut groups[place];
        group.mutants.push(id);
        group.code.push(site);
        *last = n;
    }
    groups.into_iter().map(|(group, _)| group.mutants).collect()
}

/// The mutants of `group` that nothing noticed in one run with all of them on.
fn once(runner: &Runner, group: &[usize], tag: &str) -> Passed {
    let of = |id: &usize| {
        runner
            .reach
            .by_mutant
            .get(id)
            .into_iter()
            .flatten()
            .cloned()
    };
    let tests: BTreeSet<String> = group.iter().flat_map(of).collect();
    let results = run(runner, group, Some(&tests), tag, false);
    let found = results.map_or_else(Passed::new, |r| unnoticed(group, &r, runner.reach));
    debug!(
        "together",
        "{tag}: {} of {} mutants on at once were not noticed",
        found.len(),
        group.len()
    );
    found
}

/// One run of `tests`, or of every test, with all of `group` on; `None` when it
/// did not come to its end. `stops`: a test file is over once a test of it failed.
pub fn run(
    runner: &Runner,
    group: &[usize],
    tests: Option<&BTreeSet<String>>,
    tag: &str,
    stops: bool,
) -> Option<TestResults> {
    let (reach, engine) = (runner.reach, runner.engine);
    let limit = match tests {
        Some(_) => runner
            .timeouts
            .limit_in(reach, tests, engine.whole_files().as_ref()),
        None => runner.timeouts.limit(reach, None),
    };
    let ran = runner.within_budget(
        limit,
        |limit| engine.crowd(group, tests, reach, limit, tag, stops),
        |_| false,
    );
    match ran {
        Ok(Ran::Done(Some((TestRun::Passed | TestRun::Failed, results)))) => Some(results),
        Ok(_) => None,
        Err(err) => {
            debug!("together", "{tag}: could not run: {err}");
            None
        }
    }
}

/// The mutants that took effect in each test that reaches them, while it passed.
fn unnoticed(group: &[usize], results: &TestResults, reach: &Reach) -> Passed {
    let survived = |id: usize| {
        let tests = reach.by_mutant.get(&id).filter(|tests| !tests.is_empty())?;
        let passed =
            |test: &String| results.outcome.get(test) == Some(&true) && results.activated(test, id);
        tests.iter().all(passed).then(|| (id, tests.clone()))
    };
    group.iter().filter_map(|id| survived(*id)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reach(entries: &[(usize, &[&str], Range<usize>)]) -> Reach {
        let mut reach = Reach::default();
        for (id, tests, code) in entries {
            let tests: BTreeSet<String> = tests.iter().map(|t| t.to_string()).collect();
            for test in &tests {
                reach.home.insert(test.clone(), "a.test.ts".into());
            }
            reach.by_mutant.insert(*id, tests);
            reach.sites.insert(*id, ("a.ts".into(), code.clone()));
        }
        reach
    }

    fn results(tests: &[(&str, bool)], on: &[(&str, usize)]) -> TestResults {
        let mut results = TestResults::of(tests.iter().map(|(t, p)| (t.to_string(), *p)).collect());
        results.activated = Some(on.iter().map(|(t, id)| (t.to_string(), *id)).collect());
        results
    }

    fn ids(passed: &Passed) -> BTreeSet<usize> {
        passed.keys().copied().collect()
    }

    #[test]
    fn mutants_whose_code_overlaps_are_never_on_together() {
        let mut reach = reach(&[
            (1, &["t"], 0..10),
            (2, &["t"], 2..5),
            (3, &["t"], 10..12),
            (4, &["t"], 0..10),
            (5, &["t"], 0..10),
        ]);
        reach.sites.insert(5, ("b.ts".into(), 0..10));
        let groups = apart(&[1, 2, 3, 4, 5], &reach, 9);
        assert_eq!(groups, [vec![1, 3, 5], vec![2], vec![4]]);
        let small = apart(&[1, 2, 3, 4, 5], &reach, 2);
        assert_eq!(small, [vec![1, 3], vec![2, 5], vec![4]]);
        assert!(apart(&[9], &reach, 9).is_empty(), "nothing known of it");
    }

    #[test]
    fn neighbours_are_never_on_together() {
        let mut reach = Reach::default();
        for id in 0..6 {
            reach.sites.insert(id, ("a.ts".into(), id..id + 1));
        }
        reach.sites.insert(6, ("a.ts".into(), 0..6));
        let ids: Vec<usize> = (0..7).collect();
        let groups = far_apart(&ids, &reach, 3);
        assert_eq!(groups, [vec![0, 3], vec![1, 4], vec![2, 5], vec![6]]);
        assert!(far_apart(&[], &reach, 3).is_empty());
    }

    #[test]
    fn only_mutants_that_no_failed_test_reaches_survive() {
        let reach = reach(&[
            (1, &["a"], 0..1),
            (2, &["a", "b"], 1..2),
            (3, &["c"], 2..3),
            (4, &["d"], 3..4),
        ]);
        let results = results(
            &[("a", true), ("b", false), ("c", true)],
            &[("a", 1), ("a", 2), ("b", 2)],
        );
        // 3 never took effect, and the test of 4 did not report.
        let found = unnoticed(&[1, 2, 3, 4], &results, &reach);
        assert_eq!(ids(&found), BTreeSet::from([1]));
    }
}
