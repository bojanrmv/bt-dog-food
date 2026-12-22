//! Many mutants on one test in one run: a runner that can repeat a test turns
//! another mutant on each time, so the test file and all it imports load once
//! (`assets/dgf-vitest-runner.mjs`). This says how much a run may hold, and
//! reads what came of it. dog-food's worker for C# does it for the first test of
//! mutants whose test has fixtures that take long to build.

use std::collections::{BTreeSet, HashMap};
use std::time::Duration;

use super::{Pack, Reach};

/// The most mutants on one test in a run.
const MOST_PER_TEST: usize = 100;
/// The most time the repeats of one test may take in a run, and those of all its
/// tests: loading the test file again costs about as much, and a run stopped at
/// its limit has less to do again.
const MOST_TIME_PER_TEST: Duration = Duration::from_secs(4);
const MOST_TIME: Duration = Duration::from_secs(10);
/// What an attempt costs besides the test: writing down what came of it.
const NOTING: Duration = Duration::from_millis(2);

/// What one more mutant on `test` costs: its attempt, and one with no mutant on
/// when it fails.
pub fn one_more(test: &str, reach: &Reach) -> Duration {
    (reach.times.get(test).copied().unwrap_or_default() + NOTING) * 2
}

/// Whether `pack` may also try a mutant on `tests`, where it already tries
/// others on some of them. Tests that leak state (`single`) take one mutant.
pub fn fits(
    pack: &Pack,
    tests: &BTreeSet<String>,
    reach: &Reach,
    single: &BTreeSet<String>,
) -> bool {
    let shared = || tests.iter().filter(|t| pack.used.contains_key(*t));
    let more: Duration = shared().map(|t| one_more(t, reach)).sum();
    pack.repeats + more <= MOST_TIME
        && shared().all(|test| {
            let mutants = pack.used[test] + 1;
            !single.contains(test)
                && !reach.queuing.contains(test)
                && mutants <= MOST_PER_TEST
                && one_more(test, reach) * mutants as u32 <= MOST_TIME_PER_TEST
        })
}

/// What came of each mutant on each test.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Attempts {
    /// Whether the test passed with the mutant on.
    pub ended: HashMap<(String, usize), bool>,
    /// The ones that had started and not ended when the run stopped.
    pub trying: BTreeSet<(String, usize)>,
    /// Tests that failed with no mutant on after an earlier attempt: they
    /// leave state behind, and stopped repeating.
    pub leaking: BTreeSet<String>,
    /// The ones that failed in a process where the test fails without a
    /// mutant too: only a new process can judge them.
    pub unsure: BTreeSet<(String, usize)>,
}

impl Attempts {
    /// Reads the runner's lines: what happened, the test, the mutant.
    pub fn read(text: &str) -> Attempts {
        let mut attempts = Attempts::default();
        for line in text.lines() {
            let Some((what, rest)) = line.split_once('\t') else {
                continue;
            };
            if what == "leak" {
                attempts.leaking.insert(rest.to_string());
            } else if let Some(pair) = pair(rest) {
                if what == "unsure" {
                    attempts.unsure.insert(pair.clone());
                }
                attempts.add(what, pair);
            }
        }
        // One whose failure was the leak's ended too, with nothing to say.
        let leaking = &attempts.leaking;
        attempts.trying.retain(|(test, _)| !leaking.contains(test));
        attempts
    }

    /// Takes in what the same run said later.
    pub fn extend(&mut self, later: Attempts) {
        self.ended.extend(later.ended);
        self.leaking.extend(later.leaking);
        self.unsure.extend(later.unsure);
        self.trying = later.trying;
    }

    fn add(&mut self, what: &str, pair: (String, usize)) {
        if what == "try" {
            self.trying.insert(pair);
            return;
        }
        self.trying.remove(&pair);
        // Two tests of one name: a failure of either counts.
        let passed = self.ended.entry(pair).or_insert(true);
        *passed = *passed && what == "pass";
    }
}

/// "test<TAB>mutant".
fn pair(text: &str) -> Option<(String, usize)> {
    let (test, id) = text.rsplit_once('\t')?;
    Some((test.to_string(), id.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_came_of_each_attempt_is_read() {
        let text = "try\ta > b\t1\nfail\ta > b\t1\ntry\ta > b\t2\npass\ta > b\t2\n\
                    try\tleaks\t1\npass\tleaks\t1\ntry\tleaks\t2\nleak\tleaks\n\
                    try\thangs\t3\ntry\thalf a li";
        let attempts = Attempts::read(text);
        let of = |test: &str, id| attempts.ended.get(&(test.to_string(), id)).copied();
        assert_eq!(of("a > b", 1), Some(false));
        assert_eq!(of("a > b", 2), Some(true));
        assert_eq!(of("leaks", 1), Some(true));
        assert_eq!(of("leaks", 2), None, "the leak's failure, not the mutant's");
        assert_eq!(attempts.leaking, ["leaks".to_string()].into());
        assert_eq!(attempts.trying, [("hangs".to_string(), 3)].into());
    }

    #[test]
    fn a_failure_only_a_new_process_can_judge_is_kept_apart() {
        let attempts = Attempts::read("try\ta\t1\nleak\ta\nunsure\ta\t1\n");
        let pair = ("a".to_string(), 1);
        assert_eq!(attempts.ended.get(&pair), Some(&false));
        assert!(attempts.unsure.contains(&pair) && attempts.trying.is_empty());
    }

    #[test]
    fn tests_of_one_name_kill_when_either_does() {
        let attempts = Attempts::read("fail\ta\t1\npass\ta\t1\n");
        assert!(!attempts.ended[&("a".to_string(), 1)]);
    }
}
