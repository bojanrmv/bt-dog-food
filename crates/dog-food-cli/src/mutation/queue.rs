//! Which packs run when. Most mutants fail their quickest test, so each gets
//! one test first, and one that passes gets about twice as many each time it
//! comes back: a killed mutant's other tests never run, and the slowest tests
//! only run for what the quick ones miss.
//!
//! There are no rounds: a mutant whose pack is done waits only for a free
//! place, not for the other packs. Mutants that wait together are packed
//! together, so a place that comes free early costs no larger packs. Nor does
//! it wait for a slow test of its own pack: once its tests passed it goes on,
//! and when the slow test takes far longer than it should, so do the mutants
//! whose tests come after it. When no busy machine can be the reason, the pack
//! stops there, and the slow test's mutant runs alone, with all its time.
//!
//! Mutants that have to run alone do so while no pack waits for the place. One
//! whose test did not end goes before the packs: its run is likely the longest
//! there is, and started last it would be all that is left to wait for.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::Arc;
use std::time::Duration;

use super::attempts::Room;
use super::keep::Keep;
use super::worker::Quiet;
use super::{
    most_cut_short, next_tests, pack, pack_verdict, progress, resolve, settle_survivors, solo_done,
    Engine, Killers, Options, Pack, PackRun, PackVerdict, Ran, Reach, Resolved, RunResult, Runner,
    Solo, SoloRun, TestResults, Timeouts, PACK_TESTS,
};

/// A test that takes this much longer than twice its normal time may never end.
const LATE: Duration = Duration::from_secs(1);

/// One that takes this much longer, with a processor free for all of it, is
/// not worth waiting for.
const STUCK: Duration = Duration::from_secs(2);

/// A mutant that passed this many tests here most likely survives the others.
/// Where one run can have many such mutants on, they go there next.
const LIKELY: usize = 7;
/// From so many mutants on: fewer are done with their other tests here about as
/// soon as the runs with many on would be.
const MANY: usize = 2000;

/// The mutants the queue starts with, and the tests they passed before.
pub struct Start<'a> {
    pub reached: &'a [usize],
    pub tried: HashMap<usize, BTreeSet<String>>,
    /// Whether those that likely survive leave before they tried every test.
    pub early: bool,
}

/// What the queue left: the mutants for solo runs (each once), those of
/// them that need a fresh process, those that only have to be confirmed as
/// survivors, and per mutant the tests that ran and passed.
#[derive(Default)]
pub struct Packed {
    pub solo: BTreeSet<usize>,
    pub fresh: BTreeSet<usize>,
    /// Those whose test did not end in a pack, with a processor free all along.
    pub stuck: BTreeSet<usize>,
    pub survivors: Vec<usize>,
    pub tried: HashMap<usize, BTreeSet<String>>,
    /// Whether survivors left before they tried every test.
    pub early: bool,
}

/// What takes a place.
enum Job {
    Pack(Pack, Arc<AtomicBool>),
    Alone(Solo),
}

/// What the runs tell the queue, with their place.
enum News {
    /// A pack is slow: what it reported so far, and since when nothing came.
    Slow(usize, TestResults, Quiet),
    Pack(usize, Result<Ran<PackRun>, String>),
    Alone(usize, Alone),
}

struct Alone {
    id: usize,
    fresh: bool,
    run: Result<Ran<SoloRun>, String>,
    tag: String,
}

/// A pack that runs, without the mutants that went on before it was done.
struct Running {
    mutants: Vec<usize>,
    tests: BTreeMap<usize, BTreeSet<String>>,
    /// Whether mutants take turns in the same fixtures: one may leave behind
    /// what hides the next, so a pass does not count.
    turns: bool,
    seen: TestResults,
    /// Whether what it still has to say counts.
    wanted: Arc<AtomicBool>,
}

struct Queue<'a> {
    engine: &'a dyn Engine,
    reach: &'a Reach,
    result: &'a mut RunResult,
    killers: &'a mut Killers,
    /// Mutants that need more tests.
    ready: Vec<usize>,
    /// Packs that wait for a place.
    packs: VecDeque<Pack>,
    /// The packs that run, by place.
    running: HashMap<usize, Running>,
    /// Whether mutants that have to run alone do so here: not where one run
    /// can confirm many of them, or more runs fit once the packs are done.
    alone: bool,
    /// Those of them whose test did not end.
    endless: BTreeSet<usize>,
    timeouts: Timeouts,
    /// Mutants that wait for one new process with many of them on, after the packs.
    held: HashSet<usize>,
    /// How long a run alone may take, for the mutants asked about so far.
    alone_takes: HashMap<usize, Duration>,
    /// How often each mutant's pack was cut short.
    cut: HashMap<usize, u32>,
    /// Tests that carry one mutant per run.
    single: BTreeSet<String>,
    /// Whether the first test of several mutants can try them all in one
    /// lifetime of its fixtures.
    shares: bool,
    /// The mutants that passed their first test there.
    shared: BTreeSet<usize>,
    left: Packed,
    /// How much a pack may hold.
    room: Room,
    /// How many tests each mutant had passed at the start, where those that pass
    /// a few more leave the queue.
    enough: Option<HashMap<usize, usize>>,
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
    keep: &mut Keep,
) -> Result<Packed, String> {
    progress(&format!(
        "{} mutants are reached by tests: first one test each, {} test runs at a time",
        reached.len(),
        engine.places(options.jobs).max(1)
    ));
    let start = Start {
        reached,
        tried: HashMap::new(),
        early: engine.confirms_together() && reached.len() >= MANY,
    };
    go_on(engine, start, reach, options, result, killers, keep)
}

/// As [`run`], for mutants that passed some tests.
pub fn go_on(
    engine: &dyn Engine,
    start: Start,
    reach: &Reach,
    options: &Options,
    result: &mut RunResult,
    killers: &mut Killers,
    keep: &mut Keep,
) -> Result<Packed, String> {
    let places = engine.places(options.jobs).max(1);
    let Start {
        reached,
        tried,
        early,
    } = start;
    let runner = Runner::new(engine, reach, options);
    let (outside, ready): (Vec<usize>, Vec<usize>) =
        reached.iter().partition(|id| reach.outside.contains(id));
    let batches = engine.batches(&outside, reach, options.jobs).into_iter();
    let held = batches.flat_map(|batch| batch.mutants).collect();
    let alone = engine.shares_fixtures(reach);
    let mut queue = Queue {
        engine,
        reach,
        result,
        killers,
        ready,
        packs: VecDeque::new(),
        running: HashMap::new(),
        alone: !engine.confirms_together() && places == options.jobs.max(1),
        held,
        endless: BTreeSet::new(),
        timeouts: options.timeouts,
        alone_takes: HashMap::new(),
        cut: HashMap::new(),
        shares: alone.is_some(),
        shared: BTreeSet::new(),
        single: alone.unwrap_or_default(),
        room: room(engine, options.jobs),
        enough: early.then(|| {
            let passed = |(id, tests): (&usize, &BTreeSet<String>)| (*id, tests.len());
            tried.iter().map(passed).collect()
        }),
        left: Packed {
            solo: outside.into_iter().collect(),
            tried,
            early,
            ..Packed::default()
        },
    };
    queue.work(&runner, places, keep);
    let left = queue.left;
    let (started, again) = runner.finish();
    result.test_runs += started;
    result.retries += again;
    Ok(left)
}

/// Test files run side by side where tests repeat, in `jobs` processes.
fn room(engine: &dyn Engine, jobs: usize) -> Room {
    match engine.repeats_tests() {
        true => Room {
            tests: usize::MAX,
            processes: Some(jobs.max(1) as u32),
        },
        false => Room {
            tests: PACK_TESTS,
            processes: None,
        },
    }
}

impl Running {
    /// The mutants whose test runs now.
    fn stuck(&self) -> Vec<usize> {
        let runs = |id: &usize| {
            let mut tests = self.tests[id].iter();
            tests.any(|test| self.seen.stopped_in(test, *id))
        };
        self.mutants.iter().copied().filter(runs).collect()
    }

    /// Takes out the mutants whose tests passed and, when the running test is
    /// `late`, those whose tests come after it.
    fn leave(&mut self, late: bool, found: &mut Resolved) {
        let (tests, seen) = (&self.tests, &self.seen);
        self.mutants
            .retain(|&id| match pack_verdict(&tests[&id], id, seen) {
                PackVerdict::Passed => {
                    found.passed.push(id);
                    false
                }
                PackVerdict::CutShort(ran) if late => {
                    found.cut_short.push((id, ran));
                    false
                }
                _ => true,
            });
    }
}

impl Queue<'_> {
    /// Keeps every place busy while there is something to run.
    fn work(&mut self, runner: &Runner, places: usize, keep: &mut Keep) {
        let mut free: BTreeSet<usize> = (0..places).collect();
        let (sender, news) = channel();
        std::thread::scope(|scope| loop {
            while let Some((place, job)) = self.next(&mut free) {
                let sender = sender.clone();
                scope.spawn(move || {
                    // Nobody listens any more only when the queue panicked.
                    let _ = sender.send(run_job(runner, place, job, &sender));
                });
            }
            if free.len() == places {
                return;
            }
            let Ok(news) = news.recv() else {
                return;
            };
            free.extend(self.take_in(news));
            keep(self.result, self.killers);
        });
    }

    /// Takes in what a run told; its place when it is done.
    fn take_in(&mut self, news: News) -> Option<usize> {
        match news {
            News::Slow(place, results, quiet) => {
                self.hear(place, results, quiet);
                None
            }
            News::Pack(place, run) => {
                self.settle(place, run);
                Some(place)
            }
            News::Alone(place, alone) => {
                self.settle_alone(alone);
                Some(place)
            }
        }
    }

    /// The next thing to run and its place, when there are both.
    fn next(&mut self, free: &mut BTreeSet<usize>) -> Option<(usize, Job)> {
        let place = *free.first()?;
        if self.packs.is_empty() {
            self.fill();
        }
        let job = match self.endless.pop_first() {
            Some(id) => self.run_alone(id),
            None => self.next_pack(place).or_else(|| self.next_alone())?,
        };
        free.remove(&place);
        Some((place, job))
    }

    fn next_pack(&mut self, place: usize) -> Option<Job> {
        let pack = self.packs.pop_front()?;
        let running = Running {
            mutants: pack.mutants.clone(),
            tests: planned(&pack),
            turns: self.shares && pack.used.values().any(|mutants| *mutants > 1),
            seen: TestResults::default(),
            wanted: Arc::new(AtomicBool::new(true)),
        };
        let wanted = running.wanted.clone();
        self.running.insert(place, running);
        Some(Job::Pack(pack, wanted))
    }

    /// The mutant whose run alone takes longest: started last, it would be all
    /// that is left to wait for.
    fn next_alone(&mut self) -> Option<Job> {
        if !self.alone {
            return None;
        }
        let (timeouts, reach) = (self.timeouts, self.reach);
        let mut longest = None;
        let free = self.left.solo.iter().filter(|id| !self.held.contains(id));
        for &id in free {
            let takes = *self
                .alone_takes
                .entry(id)
                .or_insert_with(|| timeouts.limit_alone(reach, id));
            longest = longest.max(Some((takes, Reverse(id))));
        }
        let (_, Reverse(id)) = longest?;
        Some(self.run_alone(id))
    }

    fn run_alone(&mut self, id: usize) -> Job {
        self.left.solo.remove(&id);
        self.left.survivors.retain(|survivor| *survivor != id);
        let fresh = self.left.fresh.remove(&id) || self.engine.keeps_state(id);
        Job::Alone(Solo {
            id,
            fresh,
            stuck: self.left.stuck.contains(&id),
        })
    }

    /// Packs the mutants that are ready with their next tests. One with no
    /// untried test left passed them all: a survivor.
    fn fill(&mut self) {
        let ready = std::mem::take(&mut self.ready);
        let (mut done, ready): (Vec<usize>, _) =
            ready.into_iter().partition(|id| self.likely_survives(*id));
        let (first, later) = self.first_timers(ready);
        done.extend(self.pack_next(&first, 1, self.shares));
        // Two tests for those whose pass did not count: that test again, and another one.
        done.extend(self.pack_next(&later, if self.shares { 2 } else { 1 }, false));
        let confirm = settle_survivors(self.engine, done, self.result);
        self.left.solo.extend(&confirm);
        self.left.survivors.extend(confirm);
    }

    fn likely_survives(&self, id: usize) -> bool {
        let passed = self.left.tried.get(&id).map_or(0, BTreeSet::len);
        self.enough
            .as_ref()
            .is_some_and(|before| passed >= before.get(&id).copied().unwrap_or_default() + LIKELY)
    }

    /// The mutants that may share fixtures: a pass there does not count, so it is only worth it for their first test, which kills most.
    fn first_timers(&self, ready: Vec<usize>) -> (Vec<usize>, Vec<usize>) {
        let first = |id: &usize| !self.left.tried.contains_key(id) && !self.shared.contains(id);
        match self.shares {
            true => ready.into_iter().partition(first),
            false => (Vec::new(), ready),
        }
    }

    /// Packs `mutants` with their next tests, at least `count` for each;
    /// returns those that have none.
    fn pack_next(&mut self, mutants: &[usize], count: usize, share: bool) -> Vec<usize> {
        let alone = share.then_some(&self.single);
        let homes = self.reach.cost_of_homes(self.engine.whole_files().as_ref());
        let next = next_tests(mutants, self.reach, &self.left.tried, count, alone, &homes);
        let (more, done): (Vec<usize>, Vec<usize>) =
            mutants.iter().partition(|id| next.contains_key(id));
        let repeats = share || self.engine.repeats_tests();
        let repeating = repeats.then_some(&self.single);
        let packs = pack(&more, &next, self.reach, self.room, repeating);
        if !more.is_empty() {
            let turns = if share {
                ", taking turns in slow fixtures"
            } else {
                ""
            };
            debug!(
                "packs",
                "{} mutants in {} packs{turns}",
                more.len(),
                packs.len()
            );
        }
        self.packs.extend(packs);
        done
    }

    /// Takes in what a slow pack reported so far. Mutants that need not wait
    /// for the rest go on; what the pack still says about them does not count.
    fn hear(&mut self, place: usize, results: TestResults, quiet: Quiet) {
        let Some(running) = self.running.get_mut(&place) else {
            return;
        };
        running.seen.add(results);
        running.seen.timed_out = true;
        let running_now = &running.seen.running;
        let times = running_now.iter().filter_map(|t| self.reach.times.get(t));
        let normal = times.max().copied().unwrap_or_default() * 2;
        let runs = !running_now.is_empty();
        let free = quiet.time.mul_f64(f64::from(quiet.free) / 100.0);
        if runs && free > normal + STUCK {
            debug!("packs", "p{place}: stuck, stopped before its time limit");
            running.wanted.store(false, Ordering::Relaxed);
            let seen = running.seen.clone();
            self.left.stuck.extend(running.stuck());
            self.settle(place, Ok(Ran::Done(Some(seen))));
            return;
        }
        let late = runs && quiet.time > normal + LATE;
        let mut found = Resolved::default();
        running.leave(late, &mut found);
        let gone = found.passed.len() + found.cut_short.len();
        if gone > 0 {
            debug!("packs", "p{place}: slow, {gone} mutants go on without it");
            let (mut tests, turns) = (running.tests.clone(), running.turns);
            self.go_on(found, &mut tests, turns);
        }
    }

    /// Records what a pack's run said about its mutants. One that the budget
    /// skipped leaves them with nothing.
    fn settle(&mut self, place: usize, run: Result<Ran<PackRun>, String>) {
        let Some(mut pack) = self.running.remove(&place) else {
            return;
        };
        match run {
            Ok(Ran::Done(run)) => {
                let outcomes = &mut self.result.outcomes;
                let found = resolve(&pack.mutants, &pack.tests, &run, outcomes, self.killers);
                let timed_out = run.as_ref().is_none_or(|r| r.timed_out);
                let tests = pack.tests.values().map(BTreeSet::len).sum();
                let summary = found.summary(tests, pack.mutants.len(), timed_out);
                debug!("packs", "p{place}: {summary}");
                self.go_on(found, &mut pack.tests, pack.turns);
            }
            Ok(Ran::Skipped) => debug!("packs", "p{place}: skipped, no time left"),
            Err(err) => {
                debug!("packs", "p{place}: could not run: {err}");
                self.left.solo.extend(&pack.mutants);
            }
        }
    }

    /// Records a run alone. One that cannot be trusted is followed by one in a
    /// fresh process, which is final.
    fn settle_alone(&mut self, alone: Alone) {
        let Alone {
            id,
            fresh,
            run,
            tag,
        } = alone;
        let (engine, reach) = (self.engine, self.reach);
        let again = solo_done(engine, id, run, &tag, reach, self.result, self.killers);
        if again.is_some() && !fresh {
            self.left.solo.insert(id);
            self.left.fresh.insert(id);
        }
    }

    /// Sends each mutant a pack did not kill where it goes next.
    fn go_on(
        &mut self,
        found: Resolved,
        tests: &mut BTreeMap<usize, BTreeSet<String>>,
        turns: bool,
    ) {
        for id in found.passed {
            if turns {
                self.shared.insert(id);
                self.ready.push(id);
                continue;
            }
            let passed = tests.remove(&id).unwrap_or_default();
            self.left.tried.entry(id).or_default().extend(passed);
            self.ready.push(id);
        }
        if self.alone {
            self.endless.extend(&found.undecided);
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

fn run_job(runner: &Runner, place: usize, job: Job, news: &Sender<News>) -> News {
    match job {
        Job::Pack(pack, wanted) => {
            let run = runner.pack(&pack, &format!("p{place}"), &|results, quiet| {
                let _ = news.send(News::Slow(place, results, quiet));
                wanted.load(Ordering::Relaxed)
            });
            News::Pack(place, run)
        }
        Job::Alone(solo) => {
            let (run, tag) = runner.solo(solo);
            News::Alone(
                place,
                Alone {
                    id: solo.id,
                    fresh: solo.fresh,
                    run,
                    tag,
                },
            )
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

#[cfg(test)]
mod tests {
    use super::super::tests::{passed, set, timed_reach, Fake};
    use super::*;
    use crate::mutation::TestRun;

    /// Calls `check` with a queue that runs one pack of mutants 1 to 4 (tests
    /// A to D).
    fn with_pack<T>(check: impl FnOnce(&mut Queue) -> T) -> T {
        let fake = Fake {
            pack: Box::new(|_| Ok(None)),
            solo: Box::new(|_| Ok((TestRun::Passed, TestResults::default()))),
            calls: std::sync::Mutex::new(Vec::new()),
            stateful: Vec::new(),
        };
        let reach = timed_reach(&[(1, &["A"]), (2, &["B"]), (3, &["C"]), (4, &["D"])]);
        let running = Running {
            mutants: vec![1, 2, 3, 4],
            tests: reach.by_mutant.clone().into_iter().collect(),
            turns: false,
            seen: TestResults::default(),
            wanted: Arc::new(AtomicBool::new(true)),
        };
        check(&mut Queue {
            engine: &fake,
            reach: &reach,
            result: &mut RunResult::default(),
            killers: &mut Killers::new(),
            ready: Vec::new(),
            packs: VecDeque::new(),
            running: HashMap::from([(0, running)]),
            alone: true,
            held: HashSet::new(),
            endless: BTreeSet::new(),
            timeouts: Timeouts::default(),
            alone_takes: HashMap::new(),
            cut: HashMap::new(),
            shares: false,
            shared: BTreeSet::new(),
            single: BTreeSet::new(),
            room: room(&fake, 1),
            enough: None,
            left: Packed::default(),
        })
    }

    /// When the pack is stopped on `results`: the mutants that go on, and
    /// those that run alone.
    fn hears(results: &TestResults, quiet: Quiet) -> Option<(Vec<usize>, Vec<usize>)> {
        with_pack(|queue| {
            let wanted = queue.running[&0].wanted.clone();
            queue.hear(0, results.clone(), quiet);
            queue.ready.sort_unstable();
            let alone = queue.left.solo.iter().copied().collect();
            (!wanted.load(Ordering::Relaxed)).then(|| (queue.ready.clone(), alone))
        })
    }

    /// What goes on and what stays when the pack had `results` and then
    /// nothing for `time`, on a busy machine; and what is left at its end.
    fn go_on_after(results: &TestResults, time: Duration) -> (Vec<usize>, Vec<usize>, Packed) {
        with_pack(|queue| {
            queue.hear(0, results.clone(), Quiet { time, free: 0 });
            let went = std::mem::take(&mut queue.ready);
            let stayed = queue.running[&0].mutants.clone();
            // The pack hits its time limit: only those that stayed are its to say.
            let end = TestResults {
                timed_out: true,
                ..results.clone()
            };
            queue.settle(0, Ok(Ran::Done(Some(end))));
            assert!(queue.ready.iter().all(|id| !went.contains(id)));
            (went, stayed, std::mem::take(&mut queue.left))
        })
    }

    #[test]
    fn mutants_leave_a_slow_pack_when_nothing_of_theirs_is_left_in_it() {
        // 1 passed, 2 is killed, 3 runs, and 4 comes after it.
        let mut results = passed(&["A"]);
        results.outcome.insert("B".into(), false);
        results.running = set(&["C"]);
        let (went, stayed, left) = go_on_after(&results, Duration::from_millis(500));
        assert_eq!((went, stayed), (vec![1], vec![2, 3, 4]));
        assert_eq!(left.tried[&1], set(&["A"]));
        // C takes 30 ms without a mutant: after a second and that twice, 4 goes too.
        let (went, stayed, left) = go_on_after(&results, Duration::from_secs(2));
        assert_eq!((went, stayed), (vec![1, 4], vec![2, 3]));
        assert_eq!(left.solo, BTreeSet::from([3]));
    }

    #[test]
    fn a_mutant_that_waits_for_others_does_not_run_alone() {
        with_pack(|queue| {
            queue.left.solo = BTreeSet::from([2, 3]);
            queue.held = HashSet::from([3]);
            let next = queue.next_alone();
            assert!(matches!(next, Some(Job::Alone(solo)) if solo.id == 2));
            assert!(queue.next_alone().is_none());
        });
    }

    #[test]
    fn the_longest_run_alone_starts_first() {
        let order = with_pack(|queue| {
            // C takes longest, then B, then A.
            queue.left.solo = BTreeSet::from([1, 2, 3]);
            let next = || match queue.next_alone()? {
                Job::Alone(solo) => Some(solo.id),
                Job::Pack(..) => None,
            };
            std::iter::from_fn(next).collect::<Vec<_>>()
        });
        assert_eq!(order, [3, 2, 1]);
    }

    #[test]
    fn a_failure_that_waits_for_its_check_keeps_its_mutant_in_the_pack() {
        let mut results = passed(&["A", "D"]);
        results.checking = set(&["B", "C"]);
        let (went, stayed, _) = go_on_after(&results, Duration::from_secs(60));
        assert_eq!((went, stayed), (vec![1, 4], vec![2, 3]));
    }

    #[test]
    fn a_pack_whose_test_is_stuck_ends_at_once_unless_the_machine_is_busy() {
        let mut results = passed(&["A"]);
        results.running = set(&["B"]);
        let quiet = |free| Quiet {
            time: Duration::from_secs(4),
            free,
        };
        assert_eq!(hears(&results, quiet(0)), None);
        assert_eq!(hears(&results, quiet(40)), None);
        // Mutant 2 runs alone; the others go on.
        assert_eq!(hears(&results, quiet(80)), Some((vec![1, 3, 4], vec![2])));
        with_pack(|queue| {
            queue.hear(0, results.clone(), quiet(80));
            assert_eq!(queue.left.stuck, BTreeSet::from([2]));
            let Job::Alone(solo) = queue.run_alone(2) else {
                panic!("a pack");
            };
            assert!(solo.stuck, "one more run that does not end is enough");
        });
        // In the kill check, no test is stuck.
        results.checking = std::mem::take(&mut results.running);
        assert_eq!(hears(&results, quiet(100)), None);
    }

    #[test]
    fn a_pass_without_the_mutant_does_not_let_it_leave() {
        let mut results = passed(&["A"]);
        results.activated = Some(BTreeSet::new());
        results.running = set(&["B", "C", "D"]);
        let (went, ..) = go_on_after(&results, Duration::from_secs(60));
        assert!(went.is_empty());
    }
}
