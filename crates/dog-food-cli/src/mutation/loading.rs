//! Mutants of code that runs while modules load, all on at once in one run.
//!
//! When a test fails, only the test files it failed in are loaded again, with
//! ever fewer mutants on, until it is clear which of them it noticed. The run
//! goes again without those. When every test passes, the others survive, but
//! first in runs that keep neighbours apart: one mutant could hide another in
//! the same expression or function.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use super::crowd::{self, Passed};
use super::together::{self, Alone, Load, Loads};
use super::{Options, Reach, Runner, TestResults};

/// Fewer than this are as quick one at a time: to start with, and once some are
/// clear.
pub const FEWEST: usize = 8;
const FEWEST_LEFT: usize = 4;
/// Of these neighbours no two are on together in the runs that decide.
const APART: usize = 4;
/// How many of the test files that noticed something are searched at once, and
/// how many where a load costs no process.
const MOST_FILES: usize = 6;
const MOST_FILES_SHARED: usize = 16;
/// How many mutants a load of a test file has when it looks for the one its
/// tests notice.
const BLOCK: usize = 8;
/// How long the tests of a file may take, without mutants, in loads that look for
/// the mutant a test noticed. The slowest ones are left out, but for those that
/// noticed something.
const MOST_TEST_TIME: Duration = Duration::from_secs(2);

struct Search<'a> {
    runner: &'a Runner<'a>,
    options: &'a Options,
    mutants: &'a [Alone],
    tests: Option<BTreeSet<String>>,
    survived: Passed,
    /// With the tests that failed when it was on alone.
    failed: Passed,
    /// Passed while others were on, one of which could hide it.
    likely: Vec<usize>,
    /// The mutants a test file was loaded with to guess.
    guessed: HashSet<(String, usize)>,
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
        likely: Vec::new(),
        guessed: HashSet::new(),
        runs: AtomicUsize::new(0),
    };
    let mut open = ids.clone();
    while let Some(mut group) = crowd::apart(&open, runner.reach, usize::MAX)
        .into_iter()
        .next()
    {
        open.retain(|id| !group.contains(id));
        group.sort_unstable();
        if group.len() >= search.fewest(FEWEST) && search.pays(&group) {
            search.settle(group);
            let noticed = search.guess(&open);
            open.retain(|id| !noticed.contains(id));
        }
    }
    search.keep_apart();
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

    /// `most`, but for loads that share a process: they are so quick that even one
    /// mutant takes less here than in runs of its own.
    fn fewest(&self, most: usize) -> usize {
        if self.runner.engine.loads_share() {
            1
        } else {
            most
        }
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
        while open.len() >= self.fewest(FEWEST_LEFT) {
            // One of them stopped the run, or hung.
            let Some((results, files)) = self.run(&open) else {
                return self.settle_halves(&open);
            };
            if files.is_empty() && open.len() == 1 {
                return self.survived.extend(in_effect(&open, &results));
            }
            if files.is_empty() {
                return self.likely.append(&mut open);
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
        // It gets a run of its own.
        if ids.len() < 2 {
            return;
        }
        for first in 0..2 {
            self.settle(ids.iter().skip(first).step_by(2).copied().collect());
        }
    }

    /// The runs that decide: those that passed together do so again with their
    /// neighbours off.
    fn keep_apart(&mut self) {
        let mut likely = std::mem::take(&mut self.likely);
        likely.sort_unstable();
        let parts = crowd::far_apart(&likely, self.reach(), APART);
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
        files.truncate(match self.runner.engine.loads_share() {
            true => MOST_FILES_SHARED,
            false => MOST_FILES,
        });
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
        let (noticing, by) = self.failed(&loads, &self.tests_in(&loads));
        let tests = quick_tests(&noticing, &by, self.reach());
        let (many, few): (Vec<Load>, _) =
            noticing.into_iter().partition(|(_, ids)| ids.len() > BLOCK);
        let blocks: Vec<Load> = many.iter().flat_map(|load| split(load, BLOCK)).collect();
        loads = self.failed(&blocks, &tests).0;
        loads.extend::<Vec<Load>>(few);
        loads = loads.iter().flat_map(|load| split(load, 1)).collect();
        // Where a load takes a process, in one of the files each: the next round
        // asks the others.
        if !self.runner.engine.loads_share() {
            let mut asked = HashSet::new();
            loads.retain(|(_, ids)| asked.insert(ids[0]));
        }
        self.alone(&loads, &tests)
    }

    fn tests_in(&self, loads: &[Load]) -> BTreeSet<String> {
        let files: BTreeSet<&String> = loads.iter().map(|(file, _)| file).collect();
        let files: Vec<String> = files.into_iter().cloned().collect();
        self.reach().tests_of(&files)
    }

    /// The mutants of `ids` noticed by the test files that noticed others of the
    /// same source file. Where a load costs little, that saves the runs that
    /// would find them, one for each expression around another.
    fn guess(&mut self, ids: &[usize]) -> HashSet<usize> {
        if !self.runner.engine.loads_share() {
            return HashSet::new();
        }
        let source = |id: &usize| self.reach().sites.get(id).map(|(file, _)| file);
        let mut noticing: BTreeMap<&String, BTreeSet<String>> = BTreeMap::new();
        for (id, tests) in &self.failed {
            let files = tests.iter().filter_map(|test| self.reach().part_of(test));
            if let Some(source) = source(id) {
                noticing.entry(source).or_default().extend(files);
            }
        }
        let files = |id: &usize| source(id).and_then(|source| noticing.get(source));
        let pairs = ids.iter().flat_map(|id| {
            files(id)
                .into_iter()
                .flatten()
                .map(|file| (file.clone(), *id))
        });
        let pairs: BTreeSet<(String, usize)> =
            pairs.filter(|pair| !self.guessed.contains(pair)).collect();
        self.guessed.extend(pairs.iter().cloned());
        let loads: Vec<Load> = pairs
            .into_iter()
            .map(|(file, id)| (file, vec![id]))
            .collect();
        let noticing = self.failed.values().flatten().cloned().collect();
        self.alone(&loads, &quick_tests(&loads, &noticing, self.reach()))
    }

    /// The mutants of `loads`, which have one each, that tests noticed.
    fn alone(&mut self, loads: &[Load], tests: &BTreeSet<String>) -> HashSet<usize> {
        let said = self.load(loads, tests);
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
        if self.runner.engine.loads_share() {
            return self.killed_again();
        }
        let part = |test: &String| self.reach().part_of(test);
        let parts: BTreeSet<String> = self.failed.values().flatten().filter_map(part).collect();
        let clean = |part| (part, vec![together::NO_MUTANT]);
        let clean: Vec<Load> = parts.into_iter().map(clean).collect();
        let tests = self.failed.values().flatten().cloned().collect();
        let sound = self.passing(&self.load(&clean, &tests), &clean);
        let killed = self.failed.iter().filter(|(_, tests)| {
            let mut parts = tests.iter().filter_map(part);
            parts.all(|part| sound.contains(&part))
        });
        killed.map(|(id, tests)| (*id, tests.clone())).collect()
    }

    /// Where loads share a process, one can fail for what another left behind:
    /// here a load with no mutant follows each. All of those have to pass, and the
    /// mutant's test to fail again.
    fn killed_again(&self) -> Passed {
        let part = |test: &String| self.reach().part_of(test);
        // The quickest test that failed is enough for each.
        let quickest = |(id, tests): (&usize, &BTreeSet<String>)| {
            Some((*id, quickest(tests, self.reach())?.clone()))
        };
        let by: BTreeMap<usize, String> = self.failed.iter().filter_map(quickest).collect();
        let tests: BTreeSet<String> = by.values().cloned().collect();
        let file = |(id, test): (&usize, &String)| Some((part(test)?, *id));
        let files: BTreeSet<(String, usize)> = by.iter().filter_map(file).collect();
        let both = |(file, id): (String, usize)| {
            [id, together::NO_MUTANT].map(|id| (file.clone(), vec![id]))
        };
        let loads: Vec<Load> = files.into_iter().flat_map(both).collect();
        let said = self.load(&loads, &tests);
        let sound = self.passing(&said, &loads);
        let again = |(id, tests): (&usize, &BTreeSet<String>)| {
            let mut failed = said.failed_with(*id, &self.reach().failing);
            failed.retain(|test| {
                tests.contains(test) && part(test).is_some_and(|file| sound.contains(&file))
            });
            (!failed.is_empty()).then_some((*id, failed))
        };
        self.failed.iter().filter_map(again).collect()
    }

    /// The test files of `loads` that passed in every load with no mutant.
    fn passing(&self, said: &Loads, loads: &[Load]) -> BTreeSet<String> {
        let files = loads.iter().map(|(file, _)| file);
        let passes = |file: &&String| !said.noticed(together::NO_MUTANT, file, self.reach());
        files.filter(passes).cloned().collect()
    }

    /// The loads whose tests (of `tests`) noticed something, with the mutants that
    /// took effect in them, and those tests.
    fn failed(&self, loads: &[Load], tests: &BTreeSet<String>) -> (Vec<Load>, BTreeSet<String>) {
        let said = self.load(loads, tests);
        let noticed = loads
            .iter()
            .filter(|(file, ids)| said.noticed(ids[0], file, self.reach()));
        let own = |(file, ids): &Load| (file.clone(), said.in_effect(ids, file));
        let by = |(_, ids): &Load| said.failed_with(ids[0], &self.reach().failing);
        let by = loads.iter().flat_map(by).collect();
        (noticed.map(own).collect(), by)
    }

    fn load(&self, loads: &[Load], tests: &BTreeSet<String>) -> Loads {
        let tag = format!("l{}", self.next_run());
        together::load(self.runner, self.options, loads, tests, &tag)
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

/// The tests of the files of `loads` that are quick together, and `noticing`,
/// those that failed.
fn quick_tests(loads: &[Load], noticing: &BTreeSet<String>, reach: &Reach) -> BTreeSet<String> {
    let files: BTreeSet<&String> = loads.iter().map(|(file, _)| file).collect();
    let mut quick = noticing.clone();
    for file in files {
        let tests = reach.tests_of(std::slice::from_ref(file));
        let mut tests: Vec<String> = tests.into_iter().collect();
        tests.sort_by_key(|test| reach.times.get(test));
        let mut taken = Duration::ZERO;
        quick.extend(tests.into_iter().take_while(|test| {
            taken += reach.times.get(test).copied().unwrap_or_default();
            taken <= MOST_TEST_TIME
        }));
    }
    quick
}

/// The quickest of `tests` whose file is known.
fn quickest<'t>(tests: &'t BTreeSet<String>, reach: &Reach) -> Option<&'t String> {
    let known = tests.iter().filter(|test| reach.part_of(test).is_some());
    known.min_by_key(|test| reach.times.get(*test))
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

    /// Tests of one file, but for `other`, that take these milliseconds.
    fn timed(tests: &[(&str, u64)]) -> Reach {
        let mut reach = Reach {
            whole_homes: true,
            ..Reach::default()
        };
        for (test, ms) in tests {
            let home = if *test == "other" { "b.ts" } else { "a.ts" };
            reach.home.insert(test.to_string(), home.into());
            let time = Duration::from_millis(*ms);
            reach.times.insert(test.to_string(), time);
        }
        reach
    }

    #[test]
    fn a_search_leaves_out_slow_tests_that_noticed_nothing() {
        let tests = [("slow", 1500), ("quick", 100), ("fair", 900), ("other", 10)];
        let reach = timed(&tests);
        let loads = [("a.ts".to_string(), vec![1]), ("a.ts".to_string(), vec![2])];
        let set = |tests: &[&str]| tests.iter().map(|t| t.to_string()).collect();
        let nothing: BTreeSet<String> = BTreeSet::new();
        let quick: BTreeSet<String> = set(&["fair", "quick"]);
        assert_eq!(quick_tests(&loads, &nothing, &reach), quick);
        let all: BTreeSet<String> = set(&["fair", "quick", "slow"]);
        assert_eq!(quick_tests(&loads, &set(&["slow"]), &reach), all);
    }

    #[test]
    fn a_kill_is_checked_with_the_quickest_test_that_failed() {
        let reach = timed(&[("a slow one", 1500), ("quick", 100)]);
        let failed = ["a slow one", "lost", "quick"].map(String::from).into();
        assert_eq!(quickest(&failed, &reach), Some(&"quick".to_string()));
        let lost = BTreeSet::from(["lost".to_string()]);
        assert_eq!(quickest(&lost, &reach), None, "its file is not known");
    }

    #[test]
    fn a_load_is_split_into_smaller_ones() {
        let file = || "a.ts".to_string();
        let loads = split(&(file(), vec![1, 2, 3]), 2);
        assert_eq!(loads, [(file(), vec![1, 2]), (file(), vec![3])]);
    }
}
