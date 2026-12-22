//! Which packs run when. Most mutants fail their quickest test, so each gets
//! one test first, and one that passes gets about twice as many each time it
//! comes back: a killed mutant's other tests never run, and the slowest tests
//! only run for what the quick ones miss.
//!
//! There are no rounds: a mutant whose pack is done waits only for a free
//! place, not for the other packs. Mutants that wait together are packed
//! together, so a place that comes free early costs no larger packs.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::mpsc::channel;

use super::{
    most_cut_short, next_tests, pack, progress, resolve, settle_survivors, Engine, Options, Pack,
    PackRun, Ran, Reach, Resolved, RunResult, Runner, PACK_TESTS,
};

/// What the packs left: the mutants for solo runs (each once), those of
/// them that need a fresh process, those that only have to be confirmed as
/// survivors, and per mutant the tests that ran and passed.
#[derive(Default)]
pub struct Packed {
    pub solo: BTreeSet<usize>,
    pub fresh: BTreeSet<usize>,
    pub survivors: Vec<usize>,
    pub tried: HashMap<usize, BTreeSet<String>>,
}

type Killers = HashMap<usize, Vec<String>>;

struct Queue<'a> {
    engine: &'a dyn Engine,
    reach: &'a Reach,
    result: &'a mut RunResult,
    killers: &'a mut Killers,
    /// Mutants that need more tests.
    ready: Vec<usize>,
    /// Packs that wait for a place.
    packs: VecDeque<Pack>,
    /// How often each mutant's pack was cut short.
    cut: HashMap<usize, u32>,
    /// Tests that carry one mutant per run.
    single: BTreeSet<String>,
    left: Packed,
}

/// Runs the reached mutants in packs until each is killed, has passed every
/// test that reaches it, or cannot be decided in a pack. A mutant is a
/// survivor only once every test that reaches it has passed; one the budget
/// or a failed run cut short keeps no outcome.
pub fn run(
    engine: &dyn Engine,
    reached: &[usize],
    reach: &Reach,
    options: &Options,
    result: &mut RunResult,
    killers: &mut Killers,
) -> Result<Packed, String> {
    let places = engine.places(options.jobs).max(1);
    progress(&format!(
        "{} mutants are reached by tests: first one test each, {places} test runs at a time",
        reached.len()
    ));
    let runner = Runner::new(engine, reach, options)?;
    let (outside, ready): (Vec<usize>, Vec<usize>) =
        reached.iter().partition(|id| reach.outside.contains(id));
    let mut queue = Queue {
        engine,
        reach,
        result,
        killers,
        ready,
        packs: VecDeque::new(),
        cut: HashMap::new(),
        single: BTreeSet::new(),
        left: Packed {
            solo: outside.into_iter().collect(),
            ..Packed::default()
        },
    };
    queue.work(&runner, places);
    let left = queue.left;
    let (started, again) = runner.finish();
    result.test_runs += started;
    result.retries += again;
    Ok(left)
}

impl Queue<'_> {
    /// Keeps every place busy while there is something to run.
    fn work(&mut self, runner: &Runner, places: usize) {
        let mut free: BTreeSet<usize> = (0..places).collect();
        let (sender, done) = channel();
        std::thread::scope(|scope| loop {
            while let Some((place, pack)) = self.next(&mut free) {
                let sender = sender.clone();
                scope.spawn(move || {
                    let run = runner.pack(&pack, &format!("p{place}"));
                    // Nobody listens any more only when the queue panicked.
                    let _ = sender.send((place, pack, run));
                });
            }
            if free.len() == places {
                return;
            }
            let Ok((place, pack, run)) = done.recv() else {
                return;
            };
            free.insert(place);
            self.settle(place, &pack, run);
        });
    }

    /// The next pack to run and its place, when there are both.
    fn next(&mut self, free: &mut BTreeSet<usize>) -> Option<(usize, Pack)> {
        let place = *free.first()?;
        if self.packs.is_empty() {
            self.fill();
        }
        let pack = self.packs.pop_front()?;
        free.remove(&place);
        Some((place, pack))
    }

    /// Packs the mutants that are ready with their next tests. One with no
    /// untried test left passed them all: a survivor.
    fn fill(&mut self) {
        let ready = std::mem::take(&mut self.ready);
        let next = next_tests(&ready, self.reach, &self.left.tried, 1);
        let (more, done): (Vec<usize>, Vec<usize>) =
            ready.into_iter().partition(|id| next.contains_key(id));
        let confirm = settle_survivors(self.engine, done, self.result);
        self.left.solo.extend(&confirm);
        self.left.survivors.extend(confirm);
        let repeating = self.engine.repeats_tests().then_some(&self.single);
        let packs = pack(&more, &next, self.reach, PACK_TESTS, repeating);
        if !more.is_empty() {
            debug!("packs", "{} mutants in {} packs", more.len(), packs.len());
        }
        self.packs.extend(packs);
    }

    /// Records what a pack's run said about its mutants. One that the budget
    /// skipped leaves them with nothing.
    fn settle(&mut self, place: usize, pack: &Pack, run: Result<Ran<PackRun>, String>) {
        match run {
            Ok(Ran::Done(run)) => {
                let tests = planned(pack);
                let found = resolve(pack, &tests, &run, &mut self.result.outcomes, self.killers);
                let timed_out = run.as_ref().is_none_or(|r| r.timed_out);
                debug!("packs", "p{place}: {}", found.summary(pack, timed_out));
                self.go_on(found, tests);
            }
            Ok(Ran::Skipped) => debug!("packs", "p{place}: skipped, no time left"),
            Err(err) => {
                debug!("packs", "p{place}: could not run: {err}");
                self.left.solo.extend(&pack.mutants);
            }
        }
    }

    /// Sends each mutant a pack did not kill where it goes next.
    fn go_on(&mut self, found: Resolved, mut tests: BTreeMap<usize, BTreeSet<String>>) {
        for id in found.passed {
            let passed = tests.remove(&id).unwrap_or_default();
            self.left.tried.entry(id).or_default().extend(passed);
            self.ready.push(id);
        }
        self.left.solo.extend(found.undecided);
        self.left.solo.extend(&found.fresh);
        self.left.fresh.extend(found.fresh);
        self.single.extend(found.leaking);
        for (id, ran) in found.cut_short {
            let times = self.cut.entry(id).or_insert(0);
            *times += 1;
            if *times > most_cut_short(self.engine) {
                self.left.solo.insert(id);
                continue;
            }
            self.left.tried.entry(id).or_default().extend(ran);
            self.ready.push(id);
        }
    }
}

/// The tests `pack` tries on each of its mutants.
pub fn planned(pack: &Pack) -> BTreeMap<usize, BTreeSet<String>> {
    let mut tests: BTreeMap<usize, BTreeSet<String>> = BTreeMap::new();
    for (test, id) in &pack.plan {
        tests.entry(*id).or_default().insert(test.clone());
    }
    tests
}
