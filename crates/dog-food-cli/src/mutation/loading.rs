//! Mutants of code that runs while modules load, all on at once in one run.
//!
//! When a test fails, only the test files it failed in are loaded again, with
//! ever fewer mutants on, until it is clear which of them it noticed. The run
//! goes again without those. When every test passes, the others survive, but
//! first in runs that keep neighbours apart: one mutant could hide another in
//! the same expression or function.

use std::collections::{BTreeSet, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};

use super::crowd::{self, Passed};
use super::together::{self, Alone, Load, Loads};
use super::{Options, Reach, Runner, TestResults};

/// Fewer than this are as quick one at a time: to start with, and once some are
/// clear.
pub const FEWEST: usize = 8;
const FEWEST_LEFT: usize = 4;
/// Of these neighbours no two are on together in the runs that decide.
const APART: usize = 4;
/// How many of the test files that noticed something are searched at once.
const MOST_FILES: usize = 6;
/// How many mutants a load of a test file has when it looks for the one its
/// tests notice.
const BLOCK: usize = 8;

struct Search<'a> {
    runner: &'a Runner<'a>,
    options: &'a Options,
    mutants: &'a [Alone],
    tests: Option<BTreeSet<String>>,
    survived: Passed,
    /// With the tests that failed when it was on alone.
    failed: Passed,
    runs: AtomicUsize,
}

/// Tries `mutants` all at once, where that takes less than one at a time. Returns
/// the ones that survived, with the tests that passed, and the ones that tests
/// killed, with those. `tests`: the ones that can notice them, where the engine
/// knows.
pub fn at_once(
    runner: &Runner,
    options: &Options,
    mutants: &[Alone],
    tests: Option<BTreeSet<String>>,
) -> (Passed, Passed) {
    let mut ids: Vec<usize> = mutants.iter().map(|one| one.id).collect();
    // An expression that holds others goes after them: it keeps them all out.
    let size = |id: &usize| runner.reach.sites.get(id).map(|(_, code)| code.len());
    ids.sort_by_key(|id| (size(id), *id));
    let mut search = Search {
        runner,
        options,
        mutants,
        tests,
        survived: Passed::new(),
        failed: Passed::new(),
        runs: AtomicUsize::new(0),
    };
    for mut group in crowd::apart(&ids, runner.reach, usize::MAX) {
        group.sort_unstable();
        if group.len() >= FEWEST && search.pays(&group) {
            search.settle(group);
        }
    }
    let killed = search.killed();
    debug!(
        "together",
        "of {} mutants reached while modules load, {} survived at once and {} were killed, in {} runs",
        ids.len(),
        search.survived.len(),
        killed.len(),
        search.runs.into_inner()
    );
    (search.survived, killed)
}

impl Search<'_> {
    fn next_run(&self) -> usize {
        self.runs.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn reach(&self) -> &Reach {
        self.runner.reach
    }

    fn of<'s>(&'s self, ids: &'s [usize]) -> impl Iterator<Item = &'s Alone> {
        self.mutants.iter().filter(|one| ids.contains(&one.id))
    }

    /// Where each test file has its own modules, a run of all takes a load of
    /// each file; one at a time takes those of each mutant.
    fn pays(&self, group: &[usize]) -> bool {
        let files: BTreeSet<&String> = self.of(group).flat_map(|one| &one.files).collect();
        let alone: usize = self.of(group).map(|one| one.files.len()).sum();
        !self.runner.engine.loads_apart() || files.len() * (APART + 1) < alone
    }

    /// The tests that can notice mutants of `ids`; `None`: every test.
    fn scope(&self, ids: &[usize]) -> Option<BTreeSet<String>> {
        if !self.runner.engine.loads_apart() {
            return self.tests.clone();
        }
        let files: BTreeSet<&String> = self.of(ids).flat_map(|one| &one.files).collect();
        let files: Vec<String> = files.into_iter().cloned().collect();
        Some(self.reach().tests_of(&files))
    }

    /// One run with all of `ids` on; the test files that noticed one, too.
    fn run(&self, ids: &[usize]) -> Option<(TestResults, BTreeSet<String>)> {
        let tests = self.scope(ids);
        let tag = format!("b{}", self.next_run());
        let results = crowd::run(self.runner, ids, tests.as_ref(), &tag, true)?;
        let files = noticed_in(&results, tests.as_ref(), self.reach());
        debug!(
            "together",
            "{tag}: {} mutants on at once were noticed in {} test files",
            ids.len(),
            files.len()
        );
        Some((results, files))
    }

    fn settle(&mut self, mut open: Vec<usize>) {
        while open.len() >= FEWEST_LEFT {
            // One of them stopped the run, or hung.
            let Some((_, files)) = self.run(&open) else {
                return self.settle_halves(&open);
            };
            if files.is_empty() {
                return self.keep_apart(&open);
            }
            let noticed = self.noticed(&open, files);
            open.retain(|id| !noticed.contains(id));
            // Only several of them together are noticed.
            if noticed.is_empty() {
                return self.settle_halves(&open);
            }
        }
    }

    fn settle_halves(&mut self, ids: &[usize]) {
        for first in 0..2 {
            self.settle(ids.iter().skip(first).step_by(2).copied().collect());
        }
    }

    /// The runs that decide: `ids` survived together, and do so again with their
    /// neighbours off.
    fn keep_apart(&mut self, ids: &[usize]) {
        let part = |first: usize| ids.iter().skip(first).step_by(APART).copied().collect();
        let parts: Vec<Vec<usize>> = (0..APART.min(ids.len())).map(part).collect();
        let survivors = |part: &Vec<usize>| {
            let (results, files) = self.run(part)?;
            files.is_empty().then(|| in_effect(part, &results))
        };
        // A Vitest run has processes of its own for its test files.
        let places = match self.runner.engine.confirms_together() {
            true => 1,
            false => self.options.jobs.max(1),
        };
        let mut survived = Vec::new();
        for some in parts.chunks(places) {
            std::thread::scope(|scope| {
                let start = |part| scope.spawn(move || survivors(part));
                let started: Vec<_> = some.iter().map(start).collect();
                survived.extend(started.into_iter().filter_map(|run| run.join().ok()?));
            });
        }
        self.survived.extend(survived.into_iter().flatten());
    }

    /// The mutants of `open` that tests of `files` notice.
    fn noticed(&mut self, open: &[usize], files: BTreeSet<String>) -> HashSet<usize> {
        let mut files: Vec<String> = files.into_iter().collect();
        let time = |file: &String| {
            let tests = self.reach().tests_of(std::slice::from_ref(file));
            self.runner.timeouts.limit(self.reach(), Some(&tests))
        };
        files.sort_by_cached_key(time);
        files.truncate(MOST_FILES);
        let needs = |file: &String| {
            let loading = self.of(open).filter(|one| one.files.contains(file));
            loading.map(|one| one.id).collect()
        };
        let whole = |file: String| match self.runner.engine.loads_apart() {
            true => (file.clone(), needs(&file)),
            false => (file, open.to_vec()),
        };
        let mut loads: Vec<Load> = files.into_iter().map(whole).collect();
        // All at once, to see which take effect there, then a few, then each.
        let (many, few): (Vec<Load>, _) = self
            .failed(&loads)
            .into_iter()
            .partition(|(_, ids)| ids.len() > BLOCK);
        let blocks: Vec<Load> = many.iter().flat_map(|load| split(load, BLOCK)).collect();
        loads = self.failed(&blocks);
        loads.extend::<Vec<Load>>(few);
        loads = loads.iter().flat_map(|load| split(load, 1)).collect();
        // In one of the files each: the next round asks the others.
        let mut asked = HashSet::new();
        loads.retain(|(_, ids)| asked.insert(ids[0]));
        let said = self.load(&loads);
        let alone: HashSet<usize> = loads
            .iter()
            .filter(|(file, ids)| said.noticed(ids[0], file, self.reach()))
            .map(|(_, ids)| ids[0])
            .collect();
        for id in &alone {
            let by = said.failed_with(*id, &self.reach().failing);
            if !by.is_empty() {
                self.failed.insert(*id, by);
            }
        }
        alone
    }

    /// The mutants whose tests failed, in test files that pass alone with no
    /// mutant on.
    fn killed(&self) -> Passed {
        let part = |test: &String| self.reach().part_of(test);
        let parts: BTreeSet<String> = self.failed.values().flatten().filter_map(part).collect();
        let clean = parts
            .into_iter()
            .map(|part| (part, vec![together::NO_MUTANT]));
        let clean: Vec<Load> = clean.collect();
        let said = self.load(&clean);
        let fails = |part: &String| said.noticed(together::NO_MUTANT, part, self.reach());
        let failing: BTreeSet<&String> = clean
            .iter()
            .map(|(part, _)| part)
            .filter(|part| fails(part))
            .collect();
        let sound = |tests: &BTreeSet<String>| {
            let mut parts = tests.iter().filter_map(part);
            parts.all(|part| !failing.contains(&part))
        };
        let killed = self.failed.iter().filter(|(_, tests)| sound(tests));
        killed.map(|(id, tests)| (*id, tests.clone())).collect()
    }

    /// The loads whose tests noticed something, with the mutants that took
    /// effect in them.
    fn failed(&self, loads: &[Load]) -> Vec<Load> {
        let said = self.load(loads);
        let noticed = loads
            .iter()
            .filter(|(file, ids)| said.noticed(ids[0], file, self.reach()));
        let own = |(file, ids): &Load| (file.clone(), said.in_effect(ids, file));
        noticed.map(own).collect()
    }

    fn load(&self, loads: &[Load]) -> Loads {
        let tag = format!("l{}", self.next_run());
        together::load(self.runner, self.options, loads, &tag)
    }
}

/// `load` in loads of at most `most` mutants.
fn split((file, ids): &Load, most: usize) -> Vec<Load> {
    let some = ids.chunks(most);
    some.map(|ids| (file.clone(), ids.to_vec())).collect()
}

/// The files of the tests (of `tests`, or of all) that did not pass, but for
/// those that fail without a mutant.
fn noticed_in(
    results: &TestResults,
    tests: Option<&BTreeSet<String>>,
    reach: &Reach,
) -> BTreeSet<String> {
    let counts = |test: &String| {
        !reach.failing.contains(test) && tests.is_none_or(|tests| tests.contains(test))
    };
    let counted = reach.home.keys().filter(|test| counts(test));
    let noticed = counted.filter(|test| results.outcome.get(*test) != Some(&true));
    noticed.filter_map(|test| reach.part_of(test)).collect()
}

/// The mutants of `ids` that took effect somewhere, with the tests that passed.
/// One that was on alone counts like one in a run of its own.
fn in_effect(ids: &[usize], results: &TestResults) -> Passed {
    let activated = results.activated.iter().flatten();
    let on: BTreeSet<usize> = activated.map(|(_, id)| *id).collect();
    let passed = results.outcome.iter().filter(|(_, passed)| **passed);
    let passed: BTreeSet<String> = passed.map(|(test, _)| test.clone()).collect();
    let survived = ids.iter().filter(|id| ids.len() == 1 || on.contains(id));
    survived.map(|id| (*id, passed.clone())).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn results(tests: &[(&str, bool)], on: &[usize]) -> TestResults {
        let mut results = TestResults::of(tests.iter().map(|(t, p)| (t.to_string(), *p)).collect());
        results.activated = Some(on.iter().map(|id| (String::new(), *id)).collect());
        results
    }

    #[test]
    fn the_files_of_tests_that_did_not_pass_noticed_something() {
        let mut reach = Reach {
            whole_homes: true,
            ..Reach::default()
        };
        for (test, home) in [
            ("a", "x\\a.ts"),
            ("b", "b.ts"),
            ("c", "c.ts"),
            ("old", "old.ts"),
        ] {
            reach.home.insert(test.into(), home.into());
        }
        reach.failing.insert("old".into());
        let ran = results(&[("a", false), ("b", true), ("old", false)], &[]);
        let files = noticed_in(&ran, None, &reach);
        let missing = ["c.ts".to_string(), "x/a.ts".to_string()];
        assert_eq!(files, BTreeSet::from(missing), "c did not report");
        let only = BTreeSet::from(["b".to_string()]);
        assert!(noticed_in(&ran, Some(&only), &reach).is_empty());
    }

    #[test]
    fn only_mutants_that_took_effect_survive() {
        let ran = results(&[("a", true), ("b", false)], &[1, 3]);
        let survived = in_effect(&[1, 2], &ran);
        assert_eq!(survived.keys().collect::<Vec<_>>(), [&1]);
        assert_eq!(survived[&1], BTreeSet::from(["a".to_string()]));
        assert_eq!(in_effect(&[2], &ran).len(), 1, "on alone");
    }

    #[test]
    fn a_load_is_split_into_smaller_ones() {
        let file = || "a.ts".to_string();
        let loads = split(&(file(), vec![1, 2, 3]), 2);
        assert_eq!(loads, [(file(), vec![1, 2]), (file(), vec![3])]);
    }
}
