//! Mutants that passed a few tests one at a time, and most likely survive the
//! others too, in rounds. Runs with many of them on take all the tests they still
//! need: each test that passes counts for all its mutants at once. One that fails
//! says that a mutant is noticed, not which one, so the packs try the mutants it
//! reaches one at a time, on those tests only. Then the rest goes round again.
//!
//! A mutant survives once each of its tests passed in such a run, in a new process
//! and with the mutant in effect. Those of one test file have to pass in the same
//! run: what the mutant leaves behind in one test can make the next fail. Mutants
//! close to each other in the code are never on together: one could hide the other.

use std::collections::{BTreeSet, HashMap};

use super::crowd::{self, Passed, APART, FEWEST};
use super::keep::Keep;
use super::queue::{self, Packed, Start};
use super::together::NO_MUTANT;
use super::{Engine, Killers, Options, Outcome, Reach, RunResult, Runner, TestResults};

/// After so many the rest gets runs of its own.
const MOST_ROUNDS: usize = 8;
/// How many of these runs go on at once: their slowest test file leaves
/// processors free.
const SIDE_BY_SIDE: usize = 2;

/// The mutants that are not decided, and the tests that passed with them on
/// among others.
struct Open<'a> {
    ids: BTreeSet<usize>,
    passed: Passed,
    /// The tests that did not pass in the last run each was in.
    failed: Passed,
    reach: &'a Reach,
}

impl Open<'_> {
    /// The tests mutant `id` still needs.
    fn missing(&self, id: usize) -> BTreeSet<String> {
        let all = self.reach.by_mutant.get(&id).into_iter().flatten();
        let passed = self.passed.get(&id);
        let open = |test: &&String| !passed.is_some_and(|passed| passed.contains(*test));
        all.filter(open).cloned().collect()
    }

    /// The mutants for the next runs with many on. A few that no such run had
    /// before are quicker in loads of their own.
    fn groups(&self) -> Vec<Vec<usize>> {
        let ids: Vec<usize> = self.ids.iter().copied().collect();
        let mut groups = crowd::far_apart(&ids, self.reach, APART);
        let went = |id: &usize| self.passed.contains_key(id);
        groups.retain(|group| group.len() >= FEWEST || group.iter().all(&went));
        groups
    }

    fn needed(&self, group: &[usize]) -> BTreeSet<String> {
        group.iter().flat_map(|id| self.missing(*id)).collect()
    }

    /// Takes in a run with all of `group` on.
    fn take_in(&mut self, group: &[usize], results: &TestResults) {
        let file = |test: &String| self.reach.part_of(test).unwrap_or(test.clone());
        for id in group {
            let passes = |test: &String| {
                results.outcome.get(test) == Some(&true) && results.activated(test, *id)
            };
            let (mut passed, failed): (BTreeSet<String>, BTreeSet<String>) =
                self.missing(*id).into_iter().partition(passes);
            let again: BTreeSet<String> = failed.iter().map(file).collect();
            passed.retain(|test| !again.contains(&file(test)));
            self.passed.entry(*id).or_default().extend(passed);
            self.failed.insert(*id, failed);
        }
    }

    /// Takes out the mutants that need no more tests.
    fn survivors(&mut self) -> Vec<usize> {
        let done = |id: &usize| self.missing(*id).is_empty();
        let done: Vec<usize> = self.ids.iter().copied().filter(done).collect();
        self.ids.retain(|id| !done.contains(id));
        done
    }

    /// What each mutant has to try alone, besides the tests it `tried`: those
    /// that failed with it and others on.
    fn alone(&self, tried: &HashMap<usize, BTreeSet<String>>) -> Reach {
        let tests = |id: &usize| {
            let mut tests = self.failed.get(id).cloned().unwrap_or_default();
            tests.extend(tried.get(id).into_iter().flatten().cloned());
            (*id, tests)
        };
        Reach {
            by_mutant: self.ids.iter().map(tests).collect(),
            ..self.reach.clone()
        }
    }
}

/// Decides those of `packed` that are likely to survive, where one run can have
/// many mutants on; the ones it cannot decide stay there.
pub fn settle(
    engine: &dyn Engine,
    packed: &mut Packed,
    reach: &Reach,
    options: &Options,
    result: &mut RunResult,
    killers: &mut Killers,
    keep: &mut Keep,
) -> Result<(), String> {
    if !packed.early {
        return Ok(());
    }
    let runner = Runner::new(engine, reach, options);
    let mut open = Open {
        ids: packed.survivors.iter().copied().collect(),
        passed: Passed::new(),
        failed: Passed::new(),
        reach,
    };
    for round in 0..MOST_ROUNDS {
        let before = open.ids.len();
        let groups = open.groups();
        if groups.is_empty() {
            break;
        }
        all_at_once(&runner, &mut open, groups, options.jobs, round);
        let survivors = open.survivors();
        debug!(
            "together",
            "round {round}: {} of {before} likely survivors confirmed",
            survivors.len()
        );
        for id in survivors {
            result.outcomes.insert(id, Outcome::Survived);
            result.passed.insert(id, reach.by_mutant[&id].clone());
            packed.solo.remove(&id);
        }
        keep(result, killers);
        one_at_a_time(&mut open, engine, packed, options, result, killers, keep)?;
        if open.ids.len() == before {
            break;
        }
    }
    packed.survivors = open.ids.into_iter().collect();
    let (started, _) = runner.finish();
    result.test_runs += started;
    Ok(())
}

/// Runs the open mutants with the tests they miss, many on in each run.
fn all_at_once(
    runner: &Runner,
    open: &mut Open,
    groups: Vec<Vec<usize>>,
    jobs: usize,
    round: usize,
) {
    let groups: Vec<(usize, Vec<usize>)> = groups.into_iter().enumerate().collect();
    for some in groups.chunks(SIDE_BY_SIDE.min(jobs.max(1))) {
        let run = |(n, group): &(usize, Vec<usize>)| {
            let tests = open.needed(group);
            // A run notes what took effect only where it has several on.
            let on = [&group[..], &[NO_MUTANT]].concat();
            crowd::run(runner, &on, Some(&tests), &format!("r{round}-{n}"), false)
        };
        let ran: Vec<Option<TestResults>> = std::thread::scope(|scope| {
            let started: Vec<_> = some
                .iter()
                .map(|one| scope.spawn(move || run(one)))
                .collect();
            let ended = started.into_iter().map(|run| run.join().ok().flatten());
            ended.collect()
        });
        for ((_, group), results) in some.iter().zip(ran) {
            if let Some(results) = results {
                open.take_in(group, &results);
            }
        }
    }
}

/// Tries the open mutants alone on a few of the tests that did not pass with them,
/// and takes out those that are killed or need a run of their own.
fn one_at_a_time(
    open: &mut Open,
    engine: &dyn Engine,
    packed: &mut Packed,
    options: &Options,
    result: &mut RunResult,
    killers: &mut Killers,
    keep: &mut Keep,
) -> Result<(), String> {
    let went = |id: &&usize| open.passed.contains_key(*id);
    let ids: Vec<usize> = open.ids.iter().filter(went).copied().collect();
    let tried = std::mem::take(&mut packed.tried);
    let start = Start {
        reached: &ids,
        tried: tried.clone(),
        early: true,
    };
    let reach = open.alone(&tried);
    let mut left = queue::go_on(engine, start, &reach, options, result, killers, keep)?;
    packed.tried = std::mem::take(&mut left.tried);
    let likely: BTreeSet<usize> = left.survivors.iter().copied().collect();
    let gone: BTreeSet<usize> = ids
        .iter()
        .filter(|id| !likely.contains(id))
        .copied()
        .collect();
    for id in &ids {
        if !left.solo.contains(id) {
            packed.solo.remove(id);
        }
    }
    packed.solo.extend(left.solo);
    packed.fresh.extend(left.fresh);
    packed.stuck.extend(left.stuck);
    open.ids.retain(|id| !gone.contains(id));
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use super::super::tests::{options, set};
    use super::super::{Pack, PackRun, Round, SoloRun, TestRun};
    use super::*;
    use crate::mutation::{exec, Budget, BuildError, FileMutants};

    /// Mutants of which some tests notice some, in any run that has them on.
    #[derive(Default)]
    struct World {
        /// The tests that notice each.
        noticed: HashMap<usize, BTreeSet<String>>,
        /// Those that never take effect in a run with others.
        off: BTreeSet<usize>,
        /// One that makes the second test fail after the first, in a run of both.
        leaves: Option<(usize, [String; 2])>,
        /// The tests of the runs with many on, and what packs tried.
        crowds: Mutex<Vec<(Vec<usize>, BTreeSet<String>)>>,
        packs: Mutex<Vec<(String, usize)>>,
    }

    impl World {
        fn passes(&self, test: &str, id: usize) -> bool {
            !self.noticed.get(&id).is_some_and(|by| by.contains(test))
        }

        fn fails_after(&self, test: &str, on: &[usize], tests: &BTreeSet<String>) -> bool {
            let after = |(id, [first, second]): &(usize, [String; 2])| {
                on.contains(id) && test == second && tests.contains(first)
            };
            self.leaves.as_ref().is_some_and(after)
        }

        fn alone(&self, id: usize) -> usize {
            let tried = self.packs.lock().unwrap();
            tried.iter().filter(|(_, tried)| *tried == id).count()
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
        fn pack(&self, pack: &Pack, _: &Reach, _: Duration, _: &str) -> Result<PackRun, String> {
            self.packs.lock().unwrap().extend(pack.plan.clone());
            let outcome = |(test, id): &(String, usize)| (test.clone(), self.passes(test, *id));
            let mut results = TestResults::of(pack.plan.iter().map(outcome).collect());
            results.activated = Some(pack.plan.iter().cloned().collect());
            Ok(Some(results))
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
            _: bool,
        ) -> Result<Option<SoloRun>, String> {
            let tests = tests.cloned().unwrap_or_default();
            let passes = |test: &String| {
                on.iter().all(|id| self.passes(test, *id)) && !self.fails_after(test, on, &tests)
            };
            let outcome = tests.iter().map(|test| (test.clone(), passes(test)));
            let mut results = TestResults::of(outcome.collect());
            let on_in = |test: &String| {
                let on = on.iter().filter(|id| !self.off.contains(id));
                on.map(|id| (test.clone(), *id)).collect::<Vec<_>>()
            };
            results.activated = Some(tests.iter().flat_map(on_in).collect());
            let mutants = on.iter().filter(|id| **id != NO_MUTANT).copied();
            self.crowds.lock().unwrap().push((mutants.collect(), tests));
            Ok(Some((TestRun::Passed, results)))
        }
        fn confirms_survivors(&self) -> bool {
            true
        }
        fn confirms_together(&self) -> bool {
            true
        }
        fn test_projects(&self) -> Vec<String> {
            Vec::new()
        }
    }

    fn name(test: usize) -> String {
        format!("t{test:02}")
    }

    /// So many `mutants`, each reached by tests t00 to t29, which passed t00.
    fn settled(world: &World, mutants: usize) -> (RunResult, Packed) {
        let mut reach = Reach {
            whole_homes: true,
            ..Reach::default()
        };
        let tests: BTreeSet<String> = (0..30).map(name).collect();
        for (n, test) in tests.iter().enumerate() {
            let time = Duration::from_millis(n as u64 + 1);
            reach.times.insert(test.clone(), time);
            // Three test files.
            reach
                .home
                .insert(test.clone(), format!("{}.ts", &test[..2]));
        }
        for id in 0..mutants {
            reach.by_mutant.insert(id, tests.clone());
            reach.sites.insert(id, ("a.ts".into(), id * 2..id * 2 + 1));
        }
        let ids = || 0..mutants;
        let mut packed = Packed {
            solo: ids().collect(),
            survivors: ids().collect(),
            tried: ids().map(|id| (id, set(&["t00"]))).collect(),
            early: true,
            ..Packed::default()
        };
        let mut result = RunResult::default();
        let (options, mut killers) = (options("".as_ref()), Killers::new());
        let keep: &mut Keep = &mut |_, _| ();
        settle(
            world,
            &mut packed,
            &reach,
            &options,
            &mut result,
            &mut killers,
            keep,
        )
        .unwrap();
        (result, packed)
    }

    fn with(result: &RunResult, outcome: Outcome) -> BTreeSet<usize> {
        let mut found = result.outcomes.clone();
        found.retain(|_, was| *was == outcome);
        found.into_keys().collect()
    }

    #[test]
    fn those_that_a_late_test_notices_are_killed_and_the_others_survive() {
        let noticed = [(3, set(&["t29"])), (11, set(&["t12", "t20"]))].into();
        let world = World {
            noticed,
            ..World::default()
        };
        let (result, packed) = settled(&world, 20);
        assert_eq!(with(&result, Outcome::Killed), BTreeSet::from([3, 11]));
        assert_eq!(with(&result, Outcome::Survived).len(), 18);
        assert!(packed.solo.is_empty() && packed.survivors.is_empty());
        // Only what failed is tried alone, and only that again with many on.
        assert_eq!(world.alone(0), 0, "none of its tests failed");
        assert!(world.alone(7) <= 3, "on with 3 or 11, not with both");
        let crowds = world.crowds.lock().unwrap();
        let again = crowds.iter().filter(|(_, tests)| tests.len() < 30);
        assert!(again.clone().count() > 0);
        assert!(again.into_iter().all(|(_, tests)| tests.len() <= 20));
    }

    #[test]
    fn what_one_leaves_behind_in_a_file_does_not_go_unseen() {
        let world = World {
            leaves: Some((6, [name(13), name(17)])),
            ..World::default()
        };
        let (result, packed) = settled(&world, 20);
        assert!(!result.outcomes.contains_key(&6), "it is never confirmed");
        assert!(packed.solo.contains(&6), "a run of its own decides");
        let survived = with(&result, Outcome::Survived).len();
        assert!(
            survived >= 15,
            "{survived}: the others of its run at most wait"
        );
    }

    #[test]
    fn a_few_mutants_stay_for_loads_of_their_own() {
        let world = World::default();
        let (result, packed) = settled(&world, 12);
        assert!(result.outcomes.is_empty());
        assert_eq!(packed.survivors.len(), 12, "three in each of four runs");
        assert!(world.crowds.lock().unwrap().is_empty());
    }

    #[test]
    fn neighbours_are_never_on_together() {
        let world = World::default();
        settled(&world, 20);
        for (on, _) in world.crowds.lock().unwrap().iter() {
            assert!(on.windows(2).all(|two| two[1] - two[0] >= APART), "{on:?}");
        }
    }

    #[test]
    fn one_that_never_took_effect_is_left_for_a_run_of_its_own() {
        let world = World {
            off: BTreeSet::from([5]),
            ..World::default()
        };
        let (result, packed) = settled(&world, 20);
        assert_eq!(with(&result, Outcome::Survived).len(), 19);
        assert_eq!(packed.survivors, [5]);
        assert_eq!(packed.solo, BTreeSet::from([5]));
    }
}
