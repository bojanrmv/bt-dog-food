//! Runs alone, many in one run: it loads test files once per mutant, each load
//! in a process of its own with that mutant on from the start. What it saves
//! is a run per mutant, one after the other, while the runner's other
//! processes wait.
//!
//! Two kinds of mutants need it. Survivors of the packs are confirmed; one
//! whose tests did not all pass here, for whatever reason, still gets its run
//! alone, and that one decides. Mutants reached while modules load can be tried
//! no other way: these survive here as well, and are killed when the same test
//! fails in two loads and its file passes with no mutant.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::Duration;

use super::{Engine, Options, Outcome, Ran, Reach, RunResult, Runner, Timeouts};

/// The most survivors in one run, and the most time their tests may take in
/// each of the run's processes: a run that has to stop loses little.
const MOST: usize = 100;
const MOST_TIME: Duration = Duration::from_secs(10);

/// What the loads of a run said, as dgf's runner writes it down.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Loads {
    passed: HashSet<(usize, String)>,
    failed: HashSet<(usize, String)>,
    /// The (mutant, test file) pairs whose load ran to its end.
    ended: HashSet<(usize, String)>,
}

impl Loads {
    /// Reads "what<TAB>mutant<TAB>test or file" lines.
    pub fn read(text: &str) -> Loads {
        let mut loads = Loads::default();
        for line in text.lines() {
            let mut parts = line.splitn(3, '\t');
            let (Some(what), Some(id), Some(name)) = (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            let Ok(id) = id.parse() else {
                continue;
            };
            match what {
                "pass" => loads.passed.insert((id, name.to_string())),
                "fail" => loads.failed.insert((id, name.to_string())),
                "end" => loads.ended.insert((id, name.to_string())),
                _ => false,
            };
        }
        loads
    }

    /// The tests that failed with mutant `id` on, but for the `failing` ones.
    fn failed_with(&self, id: usize, failing: &BTreeSet<String>) -> BTreeSet<String> {
        let own = self.failed.iter().filter(|(mutant, _)| *mutant == id);
        let tests = own.map(|(_, test)| test.clone());
        tests.filter(|test| !failing.contains(test)).collect()
    }

    fn passed_with(&self, id: usize) -> BTreeSet<String> {
        let own = self.passed.iter().filter(|(mutant, _)| *mutant == id);
        own.map(|(_, test)| test.clone()).collect()
    }

    /// Whether every load of `files` with mutant `id` on came to its end.
    fn all_ended(&self, id: usize, files: &[String]) -> bool {
        let ended = |file: &String| self.ended.contains(&(id, file.clone()));
        !files.is_empty() && files.iter().all(ended)
    }

    /// Whether mutant `id` survived `tests`: every load of its `files` ended,
    /// each of the tests passed, and no other test of the files failed, but
    /// for those that fail without a mutant.
    pub fn survived(
        &self,
        id: usize,
        tests: &BTreeSet<String>,
        files: &[String],
        failing: &BTreeSet<String>,
    ) -> bool {
        let of = |name: &String| (id, name.clone());
        !tests.is_empty()
            && self.all_ended(id, files)
            && tests.iter().all(|test| self.passed.contains(&of(test)))
            && self.failed_with(id, failing).is_empty()
    }
}

/// The tests mutant `id` needs, but for one reached while modules load: any test
/// of the files that loaded it can notice that one.
fn needed(id: usize, reach: &Reach) -> Option<&BTreeSet<String>> {
    let outside = reach.outside.contains(&id);
    reach.by_mutant.get(&id).filter(|_| !outside)
}

/// A mutant to run alone with others, and the test files it needs.
struct Alone {
    id: usize,
    files: Vec<String>,
    /// How long their tests may take, the extra time apart.
    time: Duration,
}

impl Alone {
    fn of(id: usize, engine: &dyn Engine, reach: &Reach, timeouts: &Timeouts) -> Alone {
        let files = engine.files_noticing(id, reach);
        let holds = |home: &String| files.contains(&home.replace('\\', "/"));
        let time = match needed(id, reach) {
            Some(tests) => timeouts.limit_in(reach, Some(tests), engine.whole_files().as_ref()),
            None => {
                let tests = reach.home.iter().filter(|(_, home)| holds(home));
                let tests = tests.map(|(test, _)| test.clone()).collect();
                timeouts.limit(reach, Some(&tests))
            }
        };
        Alone {
            id,
            time: time.saturating_sub(timeouts.extra),
            files,
        }
    }
}

/// `mutants` in groups that each make one run in `jobs` processes.
fn groups(mutants: Vec<Alone>, options: &Options) -> Vec<Vec<Alone>> {
    let most = MOST_TIME.mul_f64(options.timeouts.factor) * options.jobs.max(1) as u32;
    let mut groups: Vec<Vec<Alone>> = Vec::new();
    let mut time = Duration::ZERO;
    for one in mutants {
        time += one.time;
        match groups.last_mut() {
            Some(group) if time <= most && group.len() < MOST => group.push(one),
            _ => {
                time = one.time;
                groups.push(vec![one]);
            }
        }
    }
    // One alone gains nothing here.
    groups.retain(|group| group.len() > 1);
    groups
}

/// Runs `survivors` of the packs side by side and records the ones that
/// survived again; returns those. Stops when a run confirms few of its
/// mutants: their tests do not get along with copies of themselves.
pub fn confirm(
    engine: &dyn Engine,
    survivors: &[usize],
    reach: &Reach,
    options: &Options,
    result: &mut RunResult,
) -> Result<BTreeSet<usize>, String> {
    let mut confirmed = BTreeSet::new();
    if !engine.confirms_together() {
        return Ok(confirmed);
    }
    let runner = Runner::new(engine, reach, options);
    let alone = |id: &usize| Alone::of(*id, engine, reach, &options.timeouts);
    let groups = groups(survivors.iter().map(alone).collect(), options);
    for (n, group) in groups.iter().enumerate() {
        let loads = run(&runner, group, &[], &format!("c{n}"));
        let survived = |one: &&Alone| {
            let tests = &reach.by_mutant[&one.id];
            loads.survived(one.id, tests, &one.files, &reach.failing)
        };
        let found: Vec<usize> = group.iter().filter(survived).map(|one| one.id).collect();
        debug!(
            "together",
            "c{n}: {} of {} survivors confirmed",
            found.len(),
            group.len()
        );
        let few = found.len() * 2 < group.len();
        options.meter.decided_more(found.len());
        confirmed.extend(found);
        if few {
            break;
        }
    }
    for id in &confirmed {
        result.outcomes.insert(*id, Outcome::Survived);
        result.passed.insert(*id, reach.by_mutant[id].clone());
    }
    let (started, _) = runner.finish();
    result.test_runs += started;
    Ok(confirmed)
}

/// The mutant of a load with none: no switch has it.
const NO_MUTANT: usize = 1 << 31;

/// Runs the mutants of `solo` that are reached while modules load, many in one
/// run, and records what came of them; returns the ones that are decided. Each
/// test file loads its modules itself here, so the files that loaded a mutant
/// without mutants are all that can notice it.
pub fn modules(
    engine: &dyn Engine,
    solo: &[usize],
    reach: &Reach,
    options: &Options,
    result: &mut RunResult,
    killers: &mut HashMap<usize, Vec<String>>,
) -> Result<BTreeSet<usize>, String> {
    if options.no_mix || !engine.loads_apart() {
        return Ok(BTreeSet::new());
    }
    let runner = Runner::new(engine, reach, options);
    let known: Vec<Alone> = solo
        .iter()
        .filter(|id| reach.outside.contains(id))
        .map(|id| Alone::of(*id, engine, reach, &options.timeouts))
        .filter(|one| !one.files.is_empty())
        .collect();
    let (survived, failed) = survivors_of_loading(&runner, groups(known, options));
    let failed_by: Tests = failed
        .iter()
        .map(|(one, tests)| (one.id, tests.clone()))
        .collect();
    let failed = failed.into_iter().map(|(one, _)| one).collect();
    let killed = killed_again(&runner, &groups(failed, options), &failed_by);
    debug!(
        "together",
        "mutants reached while modules load: {} survived and {} killed in runs of many",
        survived.len(),
        killed.len()
    );
    let decided = survived.keys().chain(killed.keys()).copied().collect();
    for (id, passed) in survived {
        result.outcomes.insert(id, Outcome::Survived);
        result.passed.insert(id, passed);
    }
    for (id, tests) in killed {
        result.outcomes.insert(id, Outcome::Killed);
        killers.insert(id, tests);
    }
    let (started, _) = runner.finish();
    result.test_runs += started;
    Ok(decided)
}

/// Mutant to tests.
type Tests = HashMap<usize, BTreeSet<String>>;

/// The mutants whose loads all ended, with the tests that passed, and those
/// with a test that failed.
fn survivors_of_loading(
    runner: &Runner,
    groups: Vec<Vec<Alone>>,
) -> (Tests, Vec<(Alone, BTreeSet<String>)>) {
    let (mut survived, mut failed) = (HashMap::new(), Vec::new());
    for (n, group) in groups.into_iter().enumerate() {
        let loads = run(runner, &group, &[], &format!("m{n}"));
        for one in group {
            let by = loads.failed_with(one.id, &runner.reach.failing);
            let passed = loads.passed_with(one.id);
            if !by.is_empty() {
                failed.push((one, by));
            } else if loads.all_ended(one.id, &one.files) && !passed.is_empty() {
                survived.insert(one.id, passed);
            }
        }
    }
    (survived, failed)
}

/// The mutants a test of `failed_by` fails with in a second load as well,
/// while its files pass with no mutant, and those tests.
fn killed_again(
    runner: &Runner,
    groups: &[Vec<Alone>],
    failed_by: &Tests,
) -> HashMap<usize, Vec<String>> {
    let mut killed = HashMap::new();
    for (n, group) in groups.iter().enumerate() {
        let files: BTreeSet<&String> = group.iter().flat_map(|one| &one.files).collect();
        let clean: Vec<(String, usize)> =
            files.into_iter().map(|f| (f.clone(), NO_MUTANT)).collect();
        let loads = run(runner, group, &clean, &format!("k{n}"));
        for one in group {
            let again = loads.failed_with(one.id, &runner.reach.failing);
            let by: Vec<String> = again.intersection(&failed_by[&one.id]).cloned().collect();
            if !by.is_empty() && loads.all_ended(NO_MUTANT, &one.files) {
                killed.insert(one.id, by);
            }
        }
    }
    killed
}

/// What came of the loads of `group`, and of `others`; nothing when the run
/// did not work.
fn run(runner: &Runner, group: &[Alone], others: &[(String, usize)], tag: &str) -> Loads {
    let own = group
        .iter()
        .flat_map(|one| one.files.iter().map(|file| (file.clone(), one.id)));
    let loads: Vec<(String, usize)> = own.chain(others.iter().cloned()).collect();
    let tests = group.iter().map(|one| one.id);
    let tests = tests
        .filter_map(|id| Some((id, needed(id, runner.reach)?)))
        .collect();
    // The others take no longer than the mutants whose files they are.
    let time: Duration = group.iter().map(|one| one.time).sum();
    let limit = time * if others.is_empty() { 1 } else { 2 } + runner.timeouts.extra;
    let ran = runner.within_budget(
        limit,
        |limit| runner.engine.load_alone(&loads, &tests, limit, tag),
        |_| false,
    );
    match ran {
        Ok(Ran::Done(loads)) => loads,
        Ok(Ran::Skipped) => Loads::default(),
        Err(err) => {
            debug!("together", "{tag}: could not run: {err}");
            Loads::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn a_mutant_survives_only_when_every_load_ended_and_every_test_passed() {
        let text = "pass\t1\ta\npass\t1\tb\nend\t1\tx.ts\nend\t1\ty.ts\n\
                    pass\t2\ta\nfail\t2\tb\nend\t2\tx.ts\n\
                    pass\t3\ta\n\
                    pass\t4\ta\nfail\t4\tother\nend\t4\tx.ts\n\
                    pass\t5\ta\nend\t5\tx.ts\nhalf a li";
        let loads = Loads::read(text);
        let x = ["x.ts".to_string()];
        let both = ["x.ts".to_string(), "y.ts".to_string()];
        let survived = |id, tests: &[&str], files: &[String]| {
            loads.survived(id, &set(tests), files, &BTreeSet::new())
        };
        assert!(survived(1, &["a", "b"], &both));
        assert!(!survived(2, &["a", "b"], &x), "a test failed");
        assert!(!survived(3, &["a"], &x), "the load did not end");
        assert!(!survived(4, &["a"], &x), "another test of the file failed");
        assert!(loads.survived(4, &set(&["a"]), &x, &set(&["other"])));
        assert!(!survived(5, &["a", "b"], &x), "a test did not report");
        assert!(!survived(5, &["a"], &both), "a file did not load");
        assert!(!survived(6, &["a"], &x), "nothing said about it");
        assert!(!survived(5, &[], &x), "no tests, nothing confirmed");
    }

    #[test]
    fn a_mutant_of_a_module_needs_its_loads_ended_or_a_test_that_failed() {
        let text = "pass\t1\ta\nend\t1\tx.ts\n\
                    pass\t2\ta\nfail\t2\tb\nfail\t2\told\n";
        let loads = Loads::read(text);
        let files = ["x.ts".to_string()];
        assert!(loads.all_ended(1, &files) && !loads.all_ended(2, &files));
        assert!(!loads.all_ended(1, &[]), "no file known");
        assert_eq!(loads.failed_with(2, &set(&["old"])), set(&["b"]));
        assert_eq!(loads.passed_with(1), set(&["a"]));
        assert!(loads.failed_with(1, &set(&[])).is_empty());
    }
}
