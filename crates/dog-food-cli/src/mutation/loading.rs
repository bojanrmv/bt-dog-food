//! Mutants of code that runs while modules load, all on at once in one run.
//!
//! When a test fails, only the test files it failed in are loaded again, with
//! ever fewer mutants on, until it is clear which of them it noticed. The run
//! goes again without those. When every test passes, the others survive, but
//! first in runs that keep neighbours apart: one mutant could hide another in
//! the same expression or function.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use super::crowd::{self, Passed, APART};
use super::together::{self, Alone, Kind, Load, Loads};
use super::{Options, Reach, Runner, TestResults};

/// Fewer than this are as quick one at a time: to start with, and once some are
/// clear.
pub const FEWEST: usize = 8;
const FEWEST_LEFT: usize = 4;
/// How many of the test files that noticed something are searched at once, and
/// how many where a load costs no process.
const MOST_FILES: usize = 6;
const MOST_FILES_SHARED: usize = 32;
/// How many mutants a load of a test file has when it looks for the one its
/// tests notice, one size after the other, before each goes alone.
const BLOCKS: [usize; 2] = [64, 8];
/// Among more than so many, steps that leave out loads pay. Starting one takes as
/// long as many loads: fewer mutants go in few steps instead.
const MANY: usize = 256;
/// How long the tests of a file may take, without mutants, in loads that look for
/// the mutant a test noticed. The slowest ones are left out, but for those that
/// noticed something.
const MOST_TEST_TIME: Duration = Duration::from_secs(2);

/// Where so few test files notice something, a run goes on after a failure: it
/// tells every test that notices a mutant, and only those have to run again.
const FEW_FILES: usize = 16;
/// In so many parts a block is looked through for one mutant of a combination.
const PARTS: usize = 8;
/// How often the mutants of a run that decides go again without those a test
/// noticed.
const TRIES: usize = 8;
/// How many of these runs go on at once where test files share a process: their
/// slowest file leaves processors free.
const SIDE_BY_SIDE: usize = 2;

/// What came of a run, and the test files that noticed something.
type Noticed = (TestResults, BTreeSet<String>);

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
    /// What each test file reaches with no mutant on, for those asked so far.
    reached: HashMap<String, BTreeSet<usize>>,
    /// Mutants that a test notices only together with others.
    separate: Vec<usize>,
    /// The test files that ran with no mutant on, since nothing explained why they
    /// failed.
    asked: BTreeSet<String>,
    /// The tests that failed there. The search ends with the first ones: they have
    /// to be left out of all it does.
    unsteady: BTreeSet<String>,
    /// Whether the last run was noticed in at most [`FEW_FILES`].
    few: bool,
    runs: AtomicUsize,
    /// How many mutants the progress line has as decided by this search.
    told: usize,
}

/// What a search found.
pub struct Found {
    /// With the tests that passed.
    pub survived: Passed,
    /// With the tests that failed.
    pub killed: Passed,
    /// Tests that fail with no mutant on: the search ended early, for another one
    /// without them.
    pub unsteady: BTreeSet<String>,
}

/// Tries `mutants` all at once, where that takes less than one at a time. `tests`:
/// the ones that can notice them, where the engine knows.
pub fn at_once(
    runner: &Runner,
    options: &Options,
    mutants: &[Alone],
    tests: Option<BTreeSet<String>>,
) -> Found {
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
        reached: HashMap::new(),
        separate: Vec::new(),
        asked: BTreeSet::new(),
        unsteady: BTreeSet::new(),
        few: false,
        runs: AtomicUsize::new(0),
        told: 0,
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
            open.append(&mut search.separate);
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
    Found {
        survived: search.survived,
        killed,
        unsteady: search.unsteady,
    }
}

impl Search<'_> {
    /// Has the progress line go on while the search does.
    fn tell(&mut self) {
        let found = self.survived.len() + self.failed.len();
        self.options.meter.decided_more(found - self.told);
        self.told = found;
    }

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
    /// mutant takes less here than in runs of its own. None once the search is over.
    fn fewest(&self, most: usize) -> usize {
        if !self.unsteady.is_empty() {
            usize::MAX
        } else if self.runner.engine.loads_share() {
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
    fn run(&self, ids: &[usize]) -> Option<Noticed> {
        self.run_tests(ids, self.scope(ids))
    }

    fn run_tests(&self, ids: &[usize], tests: Option<BTreeSet<String>>) -> Option<Noticed> {
        let tag = format!("b{}", self.next_run());
        let results = crowd::run(self.runner, ids, tests.as_ref(), &tag, !self.few)?;
        let files = noticed_in(&results, tests.as_ref(), self.reach());
        debug!(
            "together",
            "{tag}: {} mutants on at once were noticed in {} test files, by {:?}",
            ids.len(),
            files.len(),
            failed_of_run(&results, self.reach())
        );
        Some((results, files))
    }

    fn settle(&mut self, mut open: Vec<usize>) {
        self.few = false;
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
            let noticed = self.noticed(&open, &results, &files);
            self.tell();
            self.few = files.len() <= FEW_FILES;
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
    /// neighbours off. Where a test fails, the mutants it noticed are taken out,
    /// and the others go again.
    fn keep_apart(&mut self) {
        let mut likely = std::mem::take(&mut self.likely);
        likely.sort_unstable();
        let mut parts = crowd::far_apart(&likely, self.reach(), APART);
        self.few = true;
        for _ in 0..TRIES {
            if !self.unsteady.is_empty() {
                return;
            }
            let mut again = Vec::new();
            for (part, (results, files)) in self.decide(parts) {
                if files.is_empty() {
                    self.survived.extend(in_effect(&part, &results));
                    continue;
                }
                let noticed = self.noticed(&part, &results, &files);
                again.extend(without(part, &noticed));
                again.push(std::mem::take(&mut self.separate));
            }
            again.retain(|part| !part.is_empty());
            parts = again;
            self.tell();
        }
    }

    /// What came of a run with each of `parts`, some of them side by side.
    fn decide(&self, parts: Vec<Vec<usize>>) -> Vec<(Vec<usize>, Noticed)> {
        // A Vitest run has processes of its own for its test files.
        let engine = self.runner.engine;
        let places = match (engine.loads_share(), engine.confirms_together()) {
            (true, _) => SIDE_BY_SIDE.min(self.options.jobs.max(1)),
            (_, true) => 1,
            _ => self.options.jobs.max(1),
        };
        let run = |part: &Vec<usize>| Some((part.clone(), self.run_twice(part)?));
        let mut ran = Vec::new();
        for some in parts.chunks(places) {
            std::thread::scope(|scope| {
                let started: Vec<_> = some.iter().map(|p| scope.spawn(move || run(p))).collect();
                ran.extend(started.into_iter().filter_map(|run| run.join().ok()?));
            });
        }
        ran
    }

    /// As [`Search::run`]; the test files that failed run once more, since a test
    /// can fail now and then by itself.
    fn run_twice(&self, ids: &[usize]) -> Option<Noticed> {
        let (mut results, files) = self.run(ids)?;
        if files.is_empty() {
            return Some((results, files));
        }
        let files: Vec<String> = files.into_iter().collect();
        let (again, files) = self.run_tests(ids, Some(self.reach().tests_of(&files)))?;
        results.outcome.extend(again.outcome);
        let on = results.activated.get_or_insert_default();
        on.extend(again.activated.into_iter().flatten());
        Some((results, files))
    }

    /// Those of `files` that a search asks: the quickest.
    fn searched(&self, files: &BTreeSet<String>) -> Vec<String> {
        let mut files: Vec<String> = files.iter().cloned().collect();
        let time = |file: &String| {
            let tests = self.reach().tests_of(std::slice::from_ref(file));
            self.runner.timeouts.limit(self.reach(), Some(&tests))
        };
        files.sort_by_cached_key(time);
        files.truncate(match self.runner.engine.loads_share() {
            true => MOST_FILES_SHARED,
            false => MOST_FILES,
        });
        files
    }

    /// The mutants of `open` that tests of `files` notice, after a run of all of
    /// them with these `results`, and those that go on `separate` from the others.
    fn noticed(
        &mut self,
        open: &[usize],
        results: &TestResults,
        files: &BTreeSet<String>,
    ) -> HashSet<usize> {
        let files = self.searched(files);
        let failed_in: BTreeSet<String> = files.iter().cloned().collect();
        let whole = |file: String| (file, open.to_vec());
        let mut loads: Vec<Load> = files.into_iter().map(whole).collect();
        let many = open.len() > MANY;
        self.note_reached(&loads);
        if !self.unsteady.is_empty() {
            return HashSet::new();
        }
        loads = self.narrowed(loads);
        // All at once, to see which take effect there, then fewer and fewer.
        let mut tests = self.tests_in(&loads);
        if self.few {
            tests = failed_of(&tests, results, self.reach());
        }
        let (noticing, by) = self.failed(&loads, &tests);
        if !self.few {
            tests = quick_tests(&noticing, &by, self.reach());
        }
        let sizes = &BLOCKS[usize::from(!many)..];
        let (blocks, lost) = small_ones(noticing, sizes, |blocks| self.failed(blocks, &tests).0);
        let mut noticed = self.each_alone(&blocks, many, &tests);
        let blocks = [blocks, lost].concat();
        self.find_unsteady(not_explained(failed_in, &blocks, &noticed));
        if !self.unsteady.is_empty() {
            return noticed;
        }
        let separate = self.one_of_each(blocks, &noticed, &tests);
        noticed.extend(&separate);
        self.separate.extend(separate);
        noticed
    }

    /// The mutants of `blocks` that `tests` notice with each on alone. Files that
    /// import the same code notice the same ones: among `many`, each is asked of
    /// one file, and the others only where that explains nothing.
    fn each_alone(
        &mut self,
        blocks: &[Load],
        many: bool,
        tests: &BTreeSet<String>,
    ) -> HashSet<usize> {
        if !many {
            let each: Vec<Load> = blocks.iter().flat_map(|load| split(load, 1)).collect();
            return self.alone(&each, tests);
        }
        let mut noticed = self.alone(&once_each(blocks), tests);
        let rest = unexplained(blocks, &noticed);
        if !rest.is_empty() {
            noticed.extend(self.alone(&rest, tests));
        }
        noticed
    }

    /// Has `files`, which failed for no reason seen, run twice with no mutant on: a
    /// test that fails both times is not steady. Each file is asked once.
    fn find_unsteady(&mut self, mut files: BTreeSet<String>) {
        files.retain(|file| self.asked.insert(file.clone()));
        if files.is_empty() {
            return;
        }
        let files: Vec<String> = files.into_iter().collect();
        let mut failed = self.reach().tests_of(&files);
        let tests = failed.clone();
        for _ in 0..2 {
            let tag = format!("b{}", self.next_run());
            let clean = [together::NO_MUTANT];
            let ran = crowd::run(self.runner, &clean, Some(&tests), &tag, false);
            let outcome = ran.map(|ran| ran.outcome).unwrap_or_default();
            failed.retain(|test| {
                outcome.get(test) == Some(&false) && !self.reach().failing.contains(test)
            });
            if failed.is_empty() {
                return;
            }
        }
        debug!("together", "these fail with no mutant on: {failed:?}");
        self.unsteady = failed;
    }

    /// One mutant of each combination that a file notices, of the `blocks` where
    /// none of those `noticed` alone is.
    fn one_of_each(
        &self,
        blocks: Vec<Load>,
        noticed: &HashSet<usize>,
        tests: &BTreeSet<String>,
    ) -> HashSet<usize> {
        let mut found = HashSet::new();
        let mut open = combinations(blocks, noticed);
        while !open.is_empty() {
            let first = |n: usize| together::NO_MUTANT + 1 + n * PARTS;
            let loads = open
                .iter()
                .enumerate()
                .flat_map(|(n, one)| one.loads(first(n)));
            let said = self.load(&loads.collect::<Vec<Load>>(), Kind::Shared(tests));
            for (n, one) in open.iter_mut().enumerate() {
                let file = one.file.clone();
                one.narrow(|part| !said.noticed(first(n) + part, &file, self.reach()));
            }
            let (one, more): (Vec<Suspects>, _) =
                open.into_iter().partition(|one| one.among.len() == 1);
            found.extend(one.into_iter().map(|one| one.among[0]));
            open = more;
        }
        found
    }

    /// Where loads share a process, finds out what the files of `loads` reach. A
    /// failed test ends its file, so a load with mutants on tells only of those
    /// that took effect before.
    fn note_reached(&mut self, loads: &[Load]) {
        if !self.runner.engine.loads_share() {
            return;
        }
        let new = loads.iter().map(|(file, _)| file);
        let new = new.filter(|file| !self.reached.contains_key(*file));
        let new: Vec<Load> = new
            .map(|file| (file.clone(), vec![together::NO_MUTANT]))
            .collect();
        let said = self.load(&new, Kind::Reach(&self.tests_in(&new)));
        let mut failed = BTreeSet::new();
        for (file, _) in new {
            if said.noticed(together::NO_MUTANT, &file, self.reach()) {
                failed.insert(file.clone());
            }
            let reached = said.reached(&file);
            self.reached.insert(file, reached);
        }
        self.find_unsteady(failed);
    }

    /// The mutants of `loads` that their files can notice, where that is known.
    fn narrowed(&self, loads: Vec<Load>) -> Vec<Load> {
        let apart = self.runner.engine.loads_apart();
        let own = |(file, ids): Load| {
            let reached = self.reached.get(&file).filter(|ids| !ids.is_empty());
            let ids = match reached {
                Some(reached) => ids.into_iter().filter(|id| reached.contains(id)).collect(),
                None if apart => {
                    let loading = self.of(&ids).filter(|one| one.files.contains(&file));
                    loading.map(|one| one.id).collect()
                }
                None => ids,
            };
            (file, ids)
        };
        let mut loads: Vec<Load> = loads.into_iter().map(own).collect();
        loads.retain(|(_, ids)| !ids.is_empty());
        loads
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
        let said = self.load(loads, Kind::Shared(tests));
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
        let sound = self.passing(&self.load(&clean, Kind::Shared(&tests)), &clean);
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
        let said = self.load(&loads, Kind::Shared(&tests));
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
        let said = self.load(loads, Kind::Shared(tests));
        let noticed = loads
            .iter()
            .filter(|(file, ids)| said.noticed(ids[0], file, self.reach()));
        let own = |(file, ids): &Load| match self.reached.get(file) {
            Some(reached) if !reached.is_empty() => (file.clone(), ids.clone()),
            _ => (file.clone(), said.in_effect(ids, file)),
        };
        let by = |(_, ids): &Load| said.failed_with(ids[0], &self.reach().failing);
        let by = loads.iter().flat_map(by).collect();
        (noticed.map(own).collect(), by)
    }

    fn load(&self, loads: &[Load], kind: Kind) -> Loads {
        let tag = format!("l{}", self.next_run());
        together::load(self.runner, self.options, loads, kind, &tag)
    }
}

/// The loads of a few mutants of which a test notices something, after loads of
/// ever fewer mutants: `noticing` says which of those had it. Last, the ones where
/// none of their parts had: it takes mutants of several.
fn small_ones(
    mut loads: Vec<Load>,
    sizes: &[usize],
    noticing: impl Fn(&[Load]) -> Vec<Load>,
) -> (Vec<Load>, Vec<Load>) {
    let mut lost = Vec::new();
    for &most in sizes {
        let (many, few): (Vec<Load>, _) = loads.into_iter().partition(|(_, ids)| ids.len() > most);
        let blocks: Vec<Load> = many.iter().flat_map(|load| split(load, most)).collect();
        loads = few;
        if !blocks.is_empty() {
            let found = noticing(&blocks);
            let has_part = |(file, ids): &Load| {
                let mut parts = found.iter().filter(|(of, _)| of == file);
                parts.any(|(_, part)| part.iter().any(|id| ids.contains(id)))
            };
            lost.extend(many.into_iter().filter(|load| !has_part(load)));
            loads.extend(found);
        }
    }
    (loads, lost)
}

/// Those of `tests` that failed, and those in files of which none did: something
/// else happened there.
fn failed_of(tests: &BTreeSet<String>, results: &TestResults, reach: &Reach) -> BTreeSet<String> {
    let failed = |test: &&String| {
        results.outcome.get(*test) == Some(&false) && !reach.failing.contains(*test)
    };
    let known: BTreeSet<String> = tests.iter().filter(failed).cloned().collect();
    let files: BTreeSet<Option<String>> = known.iter().map(|test| reach.part_of(test)).collect();
    let other = tests
        .iter()
        .filter(|test| !files.contains(&reach.part_of(test)));
    known.iter().chain(other).cloned().collect()
}

/// The `blocks` with a failed test that none of the `noticed` mutants explains:
/// only several of the block together are noticed.
fn combinations(blocks: Vec<Load>, noticed: &HashSet<usize>) -> Vec<Suspects> {
    let mut seen = HashSet::new();
    let open = blocks.into_iter().filter(|(_, ids)| {
        ids.len() > 1 && !ids.iter().any(|id| noticed.contains(id)) && seen.insert(ids.clone())
    });
    open.map(|(file, ids)| Suspects {
        file,
        among: ids.clone(),
        on: ids,
    })
    .collect()
}

/// Mutants that a test file notices together, and `among` which one of them is.
struct Suspects {
    file: String,
    on: Vec<usize>,
    among: Vec<usize>,
}

impl Suspects {
    fn parts(&self) -> std::slice::Chunks<'_, usize> {
        self.among.chunks(self.among.len().div_ceil(PARTS))
    }

    /// One load without each of the parts, told apart by a mutant that nothing
    /// has, from `first` on.
    fn loads(&self, first: usize) -> Vec<Load> {
        let without = |(n, part): (usize, &[usize])| {
            let others = self.on.iter().filter(|id| !part.contains(id));
            let ids = std::iter::once(first + n).chain(others.copied());
            (self.file.clone(), ids.collect())
        };
        self.parts().enumerate().map(without).collect()
    }

    /// Goes on in the first part without which the file `passes`, or in half.
    fn narrow(&mut self, passes: impl Fn(usize) -> bool) {
        let mut parts = self.parts().enumerate();
        let needed = parts
            .find(|(n, _)| passes(*n))
            .map(|(_, part)| part.to_vec());
        let half = || self.among[self.among.len() / 2..].to_vec();
        self.among = needed.unwrap_or_else(half);
    }
}

/// Each mutant of `blocks` alone, in the first of their files that has it.
fn once_each(blocks: &[Load]) -> Vec<Load> {
    let mut asked = HashSet::new();
    let mut loads: Vec<Load> = blocks.iter().flat_map(|load| split(load, 1)).collect();
    loads.retain(|(_, ids)| asked.insert(ids[0]));
    loads
}

/// Those of `files` with no `noticed` mutant in their `blocks`.
fn not_explained(
    mut files: BTreeSet<String>,
    blocks: &[Load],
    noticed: &HashSet<usize>,
) -> BTreeSet<String> {
    let explained = |(_, ids): &&Load| ids.iter().any(|id| noticed.contains(id));
    for (file, _) in blocks.iter().filter(explained) {
        files.remove(file);
    }
    files
}

/// The mutants alone that [`once_each`] did not ask, of the `blocks` that have
/// none of those it found to be `noticed`.
fn unexplained(blocks: &[Load], noticed: &HashSet<usize>) -> Vec<Load> {
    let asked: HashSet<Load> = once_each(blocks).into_iter().collect();
    let open = blocks
        .iter()
        .filter(|(_, ids)| !ids.iter().any(|id| noticed.contains(id)));
    let mut loads: Vec<Load> = open.flat_map(|load| split(load, 1)).collect();
    loads.retain(|load| !asked.contains(load));
    loads
}

/// The runs that go on after one with `part`, of which tests noticed `noticed`:
/// when no single one was, only several together are.
fn without(mut part: Vec<usize>, noticed: &HashSet<usize>) -> Vec<Vec<usize>> {
    if noticed.is_empty() {
        let half = |first| part.iter().skip(first).step_by(2).copied().collect();
        return if part.len() > 1 {
            vec![half(0), half(1)]
        } else {
            Vec::new()
        };
    }
    part.retain(|id| !noticed.contains(id));
    if part.is_empty() {
        Vec::new()
    } else {
        vec![part]
    }
}

/// `load` in loads of at most `most` mutants.
fn split((file, ids): &Load, most: usize) -> Vec<Load> {
    let some = ids.chunks(most);
    some.map(|ids| (file.clone(), ids.to_vec())).collect()
}

/// The first tests that failed in a run, for the debug log.
fn failed_of_run<'r>(results: &'r TestResults, reach: &Reach) -> Vec<&'r String> {
    let failed = results.outcome.iter().filter(|(_, passed)| !**passed);
    let mut failed: Vec<&String> = failed.map(|(test, _)| test).collect();
    failed.retain(|test| !reach.failing.contains(*test));
    failed.sort_unstable();
    failed.truncate(6);
    failed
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
    use super::super::tests::options;
    use super::super::{Engine, Outcome, Pack, PackRun, Round, RunResult, SoloRun, TestRun};
    use super::*;
    use crate::mutation::{exec, settle_modules, Budget, BuildError, FileMutants};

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
    fn a_few_noticed_mutants_among_many_take_few_loads() {
        let tried = std::cell::Cell::new(0);
        let noticing = |loads: &[Load]| {
            tried.set(tried.get() + loads.len());
            let noticed = |(_, ids): &&Load| ids.contains(&70) || ids.contains(&600);
            loads.iter().filter(noticed).cloned().collect()
        };
        let many = ("a.ts".to_string(), (0..640).collect());
        let few = ("b.ts".to_string(), vec![70, 71]);
        let (left, lost) = small_ones(vec![many, few.clone()], &BLOCKS, noticing);
        assert!(lost.is_empty());
        let first = ("a.ts".to_string(), (64..72).collect());
        let second = ("a.ts".to_string(), (600..608).collect());
        assert_eq!(left, [few, first, second]);
        assert_eq!(tried.get(), 10 + 16, "80 in blocks of 8 alone");
    }

    #[test]
    fn a_load_with_none_of_its_parts_noticed_is_not_lost() {
        let both = |loads: &[Load]| {
            let noticed = |(_, ids): &&Load| ids.contains(&3) && ids.contains(&30);
            loads.iter().filter(noticed).cloned().collect()
        };
        let load = ("a.ts".to_string(), (0..100).collect());
        let part = ("a.ts".to_string(), (0..64).collect());
        assert_eq!(
            small_ones(vec![load], &BLOCKS, both),
            (Vec::new(), vec![part])
        );
    }

    #[test]
    fn files_that_notice_the_same_mutant_are_not_all_asked() {
        let load = |file: &str, ids: &[usize]| (file.to_string(), ids.to_vec());
        let blocks = [
            load("a.ts", &[1, 2]),
            load("b.ts", &[1, 2, 3]),
            load("c.ts", &[2, 4]),
        ];
        let one = |file: &str, id: usize| load(file, &[id]);
        let first = [
            one("a.ts", 1),
            one("a.ts", 2),
            one("b.ts", 3),
            one("c.ts", 4),
        ];
        assert_eq!(once_each(&blocks), first);
        // 1 is what a and b noticed; for c, it can only be 2.
        let rest = unexplained(&blocks, &HashSet::from([1]));
        assert_eq!(rest, [one("c.ts", 2)]);
        assert!(unexplained(&blocks, &HashSet::from([2])).is_empty());
    }

    #[test]
    fn only_the_tests_that_failed_run_again() {
        let reach = timed(&[("a", 1), ("b", 1), ("old", 1), ("other", 1)]);
        let reach = Reach {
            failing: BTreeSet::from(["old".to_string()]),
            ..reach
        };
        let tests: BTreeSet<String> = reach.home.keys().cloned().collect();
        let ran = results(&[("a", true), ("b", false), ("old", false)], &[]);
        let again = failed_of(&tests, &ran, &reach);
        let expected = ["b", "other"].map(String::from);
        assert_eq!(again, BTreeSet::from(expected), "other did not report");
    }

    #[test]
    fn one_mutant_of_a_combination_is_found_in_a_few_steps() {
        let load = |file: &str, ids: &[usize]| (file.to_string(), ids.to_vec());
        let blocks = vec![
            load("a.ts", &[1, 2, 3]),
            load("b.ts", &(10..70).collect::<Vec<_>>()),
            load("c.ts", &(10..70).collect::<Vec<_>>()),
            load("d.ts", &[8]),
        ];
        let mut found = combinations(blocks, &HashSet::from([2]));
        assert_eq!(found.len(), 1, "2 explains a, and c is as b");
        let one = &mut found[0];
        // 20 and 50 together are noticed.
        let mut steps = 0;
        while one.among.len() > 1 {
            let loads = one.loads(1000);
            let passes = |n: usize| !(loads[n].1.contains(&20) && loads[n].1.contains(&50));
            assert!(loads.len() <= PARTS && loads[1].1[0] == 1001);
            one.narrow(passes);
            steps += 1;
        }
        assert_eq!((one.among[0], steps), (20, 2));
    }

    #[test]
    fn half_of_two_combinations_goes() {
        let mut one = Suspects {
            file: "a.ts".into(),
            on: vec![1, 2, 3, 4],
            among: vec![1, 2, 3, 4],
        };
        one.narrow(|_| false);
        assert_eq!(one.among, [3, 4]);
    }

    #[test]
    fn the_others_of_a_run_go_again_without_the_noticed_ones() {
        let noticed = |ids: &[usize]| ids.iter().copied().collect::<HashSet<usize>>();
        assert_eq!(without(vec![1, 5, 9], &noticed(&[5])), [vec![1, 9]]);
        assert!(without(vec![5], &noticed(&[5])).is_empty());
        let halves = without(vec![1, 5, 9], &noticed(&[]));
        assert_eq!(
            halves,
            [vec![1, 9], vec![5]],
            "only two together are noticed"
        );
        assert!(without(vec![5], &noticed(&[])).is_empty());
    }

    #[test]
    fn a_load_is_split_into_smaller_ones() {
        let file = || "a.ts".to_string();
        let loads = split(&(file(), vec![1, 2, 3]), 2);
        assert_eq!(loads, [(file(), vec![1, 2]), (file(), vec![3])]);
    }

    /// Ten test files, `f0.ts` to `f9.ts`, with six tests each, that share a
    /// process and all load the mutants. A file ends at its first failure, but
    /// where a run is asked to go on.
    #[derive(Default)]
    struct World {
        /// The tests that notice some of these mutants, when all of them are on.
        noticed: Vec<(Vec<usize>, String)>,
        /// Fails once by itself, in a run with this many mutants or fewer.
        flaky: Option<(String, usize)>,
        /// Fails in every run, and in loads too or not.
        unsteady: Option<(String, bool)>,
        failed: AtomicUsize,
        crowds: AtomicUsize,
        steps: AtomicUsize,
        loads: AtomicUsize,
    }

    fn tests_in(file: usize) -> impl Iterator<Item = String> {
        (0..6).map(move |test| format!("f{file}t{test}"))
    }

    impl World {
        fn passes(&self, test: &str, on: &[usize]) -> bool {
            let mut noticing = self.noticed.iter().filter(|(_, by)| by == test);
            !noticing.any(|(ids, _)| ids.iter().all(|id| on.contains(id)))
        }

        fn fails_by_itself(&self, test: &str, on: &[usize]) -> bool {
            let flaky = |(name, most): &(String, usize)| name == test && on.len() <= *most;
            self.flaky.as_ref().is_some_and(flaky)
                && self.failed.fetch_add(1, Ordering::Relaxed) == 0
        }

        /// Runs `tests`, which are in order.
        fn run(&self, on: &[usize], tests: &BTreeSet<String>, stops: bool) -> TestResults {
            let mut ran = TestResults::default();
            let mut over = BTreeSet::new();
            for test in tests {
                if over.contains(&test[..2]) {
                    continue;
                }
                let passed = self.passes(test, on) && !self.fails_by_itself(test, on);
                if stops && !passed {
                    over.insert(&test[..2]);
                }
                ran.outcome.insert(test.clone(), passed);
            }
            ran.activated = Some(on.iter().map(|id| (String::new(), *id)).collect());
            ran
        }
    }

    impl Engine for World {
        fn build(&self, _: Round, _: Budget) -> Result<(), BuildError> {
            Ok(())
        }
        fn locate(&self, _: &[FileMutants], _: &[String]) -> exec::Located {
            exec::Located::default()
        }
        fn reach(&self, _: Budget) -> Result<Option<Reach>, String> {
            Ok(None)
        }
        fn pack(&self, _: &Pack, _: &Reach, _: Duration, _: &str) -> Result<PackRun, String> {
            Ok(None)
        }
        fn solo(
            &self,
            _: usize,
            _: &Reach,
            _: bool,
            _: Duration,
            _: &str,
        ) -> Result<SoloRun, String> {
            Ok((TestRun::Passed, TestResults::default()))
        }
        fn crowd(
            &self,
            on: &[usize],
            tests: Option<&BTreeSet<String>>,
            _: &Reach,
            _: Duration,
            _: &str,
            stops: bool,
        ) -> Result<Option<SoloRun>, String> {
            self.crowds.fetch_add(1, Ordering::Relaxed);
            let all = || (0..10).flat_map(tests_in).collect();
            let tests = tests.cloned().unwrap_or_else(all);
            let mut ran = self.run(on, &tests, stops);
            if let Some((test, _)) = &self.unsteady {
                ran.outcome
                    .entry(test.clone())
                    .and_modify(|passed| *passed = false);
            }
            Ok(Some((TestRun::Passed, ran)))
        }
        fn load_alone(
            &self,
            loads: &[Load],
            _: &Reach,
            _: usize,
            kind: Kind,
            _: Duration,
            _: &str,
        ) -> Result<Loads, String> {
            self.loads.fetch_add(loads.len(), Ordering::Relaxed);
            self.steps.fetch_add(1, Ordering::Relaxed);
            let mut said = Loads::default();
            for (file, ids) in loads {
                if let Kind::Reach(_) = kind {
                    let on: Vec<String> = (0..400).map(|id| format!("on\t{id}\t{file}")).collect();
                    said.extend(Loads::read(&on.join("\n")));
                }
                let own = |test: &&String| file.starts_with(&test[..2]);
                let tests = kind.tests().unwrap().iter().filter(own).cloned().collect();
                let mut ran = self.run(ids, &tests, true);
                if let Some((test, true)) = &self.unsteady {
                    ran.outcome
                        .entry(test.clone())
                        .and_modify(|passed| *passed = false);
                }
                let passed = ran.outcome.values().all(|passed| *passed);
                said.extend(Loads::of(ids, file, passed, &ran));
            }
            Ok(said)
        }
        fn confirms_together(&self) -> bool {
            true
        }
        fn loads_share(&self) -> bool {
            true
        }
        fn test_projects(&self) -> Vec<String> {
            Vec::new()
        }
    }

    /// The mutants of `mutants` that were killed; the others survive.
    fn killed_in(world: &World, mutants: usize) -> BTreeSet<usize> {
        let mut reach = Reach {
            whole_homes: true,
            outside: (0..mutants).collect(),
            ..Reach::default()
        };
        for file in 0..10 {
            for test in tests_in(file) {
                reach.home.insert(test, format!("f{file}.ts"));
            }
        }
        for id in 0..mutants {
            reach.sites.insert(id, ("a.ts".into(), id * 2..id * 2 + 1));
        }
        let ids: Vec<usize> = (0..mutants).collect();
        let (options, mut result) = (options("".as_ref()), RunResult::default());
        let mut killers = HashMap::new();
        let mut reach = std::borrow::Cow::Owned(reach);
        settle_modules(world, &ids, &mut reach, &options, &mut result, &mut killers).unwrap();
        let unsteady = world.unsteady.iter().map(|(test, _)| test.clone());
        assert_eq!(reach.failing, unsteady.collect());
        assert_eq!(
            result.outcomes.len(),
            mutants,
            "none needs a run of its own"
        );
        let with = |outcome| {
            let own = result
                .outcomes
                .iter()
                .filter(move |(_, was)| **was == outcome);
            own.map(|(id, _)| *id).collect::<BTreeSet<usize>>()
        };
        let killed = with(Outcome::Killed);
        assert_eq!(killed.len() + with(Outcome::Survived).len(), mutants);
        killed
    }

    #[test]
    fn mutants_that_different_tests_of_a_file_notice_are_found_at_once() {
        // Every test of two files notices another mutant.
        let noticed = (0..12).map(|n| (vec![n * 31], format!("f{}t{}", n / 6, n % 6)));
        let world = World {
            noticed: noticed.collect(),
            ..World::default()
        };
        let expected: BTreeSet<usize> = (0..12).map(|n| n * 31).collect();
        assert_eq!(killed_in(&world, 400), expected);
        // To see the first ones, the others, and none; and four or more to decide.
        let runs = world.crowds.load(Ordering::Relaxed);
        assert!(runs <= 8, "{runs} runs");
    }

    #[test]
    fn a_few_mutants_are_searched_in_few_steps() {
        let noticed = (0..12).map(|n| (vec![n * 9], format!("f{}t{}", n / 6, n % 6)));
        let world = World {
            noticed: noticed.collect(),
            ..World::default()
        };
        assert_eq!(killed_in(&world, 120).len(), 12);
        // All of a file, eight, and one, for both runs that notice something;
        // and the check of the kills.
        let steps = world.steps.load(Ordering::Relaxed);
        assert!(steps <= 7, "{steps} steps");
    }

    #[test]
    fn mutants_noticed_only_together_survive_without_many_runs() {
        let world = World {
            noticed: vec![
                (vec![20], "f1t1".into()),
                (vec![101, 102], "f2t0".into()),
                (vec![204, 212], "f3t5".into()),
            ],
            ..World::default()
        };
        assert_eq!(killed_in(&world, 400), BTreeSet::from([20]));
        let runs = world.crowds.load(Ordering::Relaxed);
        assert!(runs <= 12, "{runs} runs");
    }

    #[test]
    fn a_test_that_fails_without_a_mutant_too_is_left_out() {
        for in_loads in [true, false] {
            let world = World {
                noticed: vec![(vec![20], "f1t1".into()), (vec![300], "f6t0".into())],
                unsteady: Some(("f4t2".into(), in_loads)),
                ..World::default()
            };
            assert_eq!(killed_in(&world, 400), BTreeSet::from([20, 300]));
            let runs = world.crowds.load(Ordering::Relaxed);
            assert!(runs <= 12, "{runs} runs");
        }
    }

    #[test]
    fn a_test_that_fails_once_by_itself_leaves_nobody_undecided() {
        let world = World {
            flaky: Some(("f4t2".into(), 200)),
            ..World::default()
        };
        assert!(killed_in(&world, 400).is_empty());
        assert_eq!(world.loads.load(Ordering::Relaxed), 0);
    }
}
