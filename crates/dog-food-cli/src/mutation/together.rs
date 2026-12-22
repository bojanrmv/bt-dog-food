//! Survivors confirmed side by side: one run loads their test files once per
//! mutant, each load in a process of its own with that mutant on from the
//! start, as in a run alone. What it saves is a run per survivor, one after
//! the other, while the runner's other processes wait.
//!
//! It only ever confirms: a mutant whose tests did not all pass here, for
//! whatever reason, still gets its run alone, and that one decides.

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
        let failed = |(mutant, test): &(usize, String)| *mutant == id && !failing.contains(test);
        !tests.is_empty()
            && files.iter().all(|file| self.ended.contains(&of(file)))
            && tests.iter().all(|test| self.passed.contains(&of(test)))
            && !self.failed.iter().any(failed)
    }
}

/// How long the tests of mutant `id` may take, the extra time apart.
fn time_of(id: usize, reach: &Reach, timeouts: &Timeouts) -> Duration {
    let limit = timeouts.limit(reach, reach.by_mutant.get(&id));
    limit.saturating_sub(timeouts.extra)
}

/// `survivors` in groups that each make one run in `jobs` processes.
fn groups(survivors: &[usize], reach: &Reach, options: &Options) -> Vec<Vec<usize>> {
    let most = MOST_TIME.mul_f64(options.timeouts.factor) * options.jobs.max(1) as u32;
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut time = Duration::ZERO;
    for id in survivors {
        let own = time_of(*id, reach, &options.timeouts);
        time += own;
        match groups.last_mut() {
            Some(group) if time <= most && group.len() < MOST => group.push(*id),
            _ => {
                time = own;
                groups.push(vec![*id]);
            }
        }
    }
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
    let runner = Runner::new(engine, reach, options)?;
    let mut groups = groups(survivors, reach, options);
    // One alone gains nothing here.
    groups.retain(|group| group.len() > 1);
    for (n, group) in groups.iter().enumerate() {
        let found = run(&runner, group, &format!("c{n}"));
        debug!(
            "together",
            "c{n}: {} of {} survivors confirmed",
            found.len(),
            group.len()
        );
        let few = found.len() * 2 < group.len();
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

/// The mutants of `group` that survived; none when the run did not work.
fn run(runner: &Runner, group: &[usize], tag: &str) -> Vec<usize> {
    let time = group
        .iter()
        .map(|id| time_of(*id, runner.reach, &runner.timeouts));
    let limit = time.sum::<Duration>() + runner.timeouts.extra;
    let ran = runner.within_budget(
        limit,
        |limit| runner.engine.confirm(group, runner.reach, limit, tag),
        |_| false,
    );
    match ran {
        Ok(Ran::Done(survived)) => survived,
        Ok(Ran::Skipped) => Vec::new(),
        Err(err) => {
            debug!("together", "{tag}: could not run: {err}");
            Vec::new()
        }
    }
}

/// The loads a run needs: each mutant with each of its test files.
pub fn plan(mutants: &[usize], files: &HashMap<usize, Vec<String>>) -> Vec<(String, usize)> {
    mutants
        .iter()
        .flat_map(|id| files[id].iter().map(|file| (file.clone(), *id)))
        .collect()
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
    fn a_load_is_planned_for_each_file_of_each_mutant() {
        let files = HashMap::from([
            (1, vec!["x".to_string(), "y".to_string()]),
            (2, vec!["x".to_string()]),
        ]);
        let plan = plan(&[1, 2], &files);
        let expected = [("x", 1), ("y", 1), ("x", 2)];
        assert_eq!(plan, expected.map(|(file, id)| (file.to_string(), id)));
    }
}
