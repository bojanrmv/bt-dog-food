//! `dgf mutate --run`: the mutation engine.
//!
//! 1. Work out what each language's run needs (`scope`): the test projects
//!    and their filters, the folders to copy, the fingerprints for the cache.
//! 2. Copy those folders to a sandbox and rewrite the chosen functions so
//!    every mutant has a switch (`sandbox`).
//! 3. Build once (C#; `build` takes broken mutants out) and run the tests once
//!    with no mutant active, recording which test reaches which mutant (`Reach`).
//! 4. Pack mutants into test runs: inside one run every test carries at most
//!    one mutant, so mutants reached by different tests share a run (`pack`).
//! 5. Run the packs in parallel; a mutant whose tests did not all report, or
//!    that code outside any test reaches, gets a run of its own (`solo`).
//!
//! Results are cached per mutant (`cache`). A time budget stops the run
//! cleanly: what was tested is kept, the rest is reported as untested.

mod attempts;
mod build;
pub mod cache;
mod check;
mod crowd;
mod dotnet;
mod evidence;
mod exec;
mod keep;
mod loading;
pub mod log;
pub mod meter;
mod names;
mod node;
pub mod priority;
pub mod projects;
mod queue;
mod rounds;
mod sandbox;
mod scope;
mod together;
mod types;
mod warm;
mod worker;

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use keep::{Keep, Keeper};
use meter::Meter;
use queue::Packed;
use serde::Serialize;

use crate::config::SandboxMode;
use crate::mutate::Target;
pub use projects::TestSelection;
use sandbox::FileMutants;
use scope::Scope;

/// What happened to one mutant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Outcome {
    /// A test failed: the tests notice this change.
    Killed,
    /// Every test passed: a gap in the tests.
    Survived,
    /// The tests ran too long (often an endless loop); counts as killed.
    Timeout,
    /// No test runs this code at all.
    NoCoverage,
    /// The mutant does not compile; not counted.
    CompileError,
    /// The test run crashed before its tests reported; not counted.
    RuntimeError,
    /// Turned off by a `dgf-disable` comment, `ignore_methods` or
    /// `[ExcludeFromCodeCoverage]`: not tested, not counted.
    Ignored,
}

impl Outcome {
    /// Whether the outcome counts in the mutation score.
    pub fn counts(self) -> bool {
        !matches!(
            self,
            Outcome::CompileError | Outcome::RuntimeError | Outcome::Ignored
        )
    }

    /// A survivor: no test noticed the mutant.
    pub fn undetected(self) -> bool {
        matches!(self, Outcome::Survived | Outcome::NoCoverage)
    }

    /// What `--rerun-survivors` tests again: survivors and crashed runs.
    pub fn retested_on_rerun(self) -> bool {
        self.undetected() || self == Outcome::RuntimeError
    }

    /// Whether the outcome is worth caching: an ignored mutant was not
    /// tested. A crash is kept too, so a render in another format does not
    /// test it again; `--rerun-survivors` does.
    fn is_cached(self) -> bool {
        self != Outcome::Ignored
    }
}

pub struct Options {
    pub root: PathBuf,
    pub jobs: usize,
    pub use_cache: bool,
    pub cache_dir: PathBuf,
    pub tests: TestSelection,
    pub sandbox: SandboxMode,
    /// Where the sandboxes are kept, when not in the temp folder.
    pub sandbox_dir: Option<PathBuf>,
    pub budget: Budget,
    pub timeouts: Timeouts,
    /// `dotnet build -m:N`.
    pub build_jobs: Option<usize>,
    /// Builds and tests at below-normal priority.
    pub low_priority: bool,
    /// Test cached survivors again.
    pub rerun_survivors: bool,
    /// One mutant per test run.
    pub no_mix: bool,
    /// Report the cached results only; test nothing (`--cached`).
    pub cached_only: bool,
    /// Shows how far the run is.
    pub meter: Meter,
}

/// When a test run counts as hanging: (startup +
/// the time its tests took without mutants) × `factor` + `extra`.
#[derive(Debug, Clone, Copy)]
pub struct Timeouts {
    pub factor: f64,
    pub extra: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Timeouts {
            factor: 1.5,
            extra: Duration::from_millis(5000),
        }
    }
}

impl Timeouts {
    /// The limit for a run of `tests` (every test when `None`). Where a run
    /// takes every test of the homes it is given (`Reach::whole_homes`), all
    /// of their tests count, not only `tests`.
    fn limit(&self, reach: &Reach, tests: Option<&BTreeSet<String>>) -> Duration {
        self.limit_in(reach, tests, None)
    }

    /// The limit for a run of mutant `id` alone. One that code outside any
    /// test reaches may need every test.
    fn limit_alone(&self, reach: &Reach, id: usize) -> Duration {
        let tests = (!reach.outside.contains(&id))
            .then(|| reach.by_mutant.get(&id))
            .flatten();
        self.limit(reach, tests)
    }

    /// As `limit`, where only the homes in `whole` run every test (all of them
    /// when `None`).
    fn limit_in(
        &self,
        reach: &Reach,
        tests: Option<&BTreeSet<String>>,
        whole: Option<&BTreeSet<String>>,
    ) -> Duration {
        let chosen: Vec<&String> = match tests {
            Some(tests) => tests.iter().collect(),
            None => reach.times.keys().collect(),
        };
        let homes: BTreeSet<&String> = chosen.iter().filter_map(|t| reach.home.get(*t)).collect();
        let startup: Duration = homes.iter().filter_map(|h| reach.startup.get(*h)).sum();
        let is_whole = |home: &String| {
            reach.whole_homes && tests.is_some() && whole.is_none_or(|w| w.contains(home))
        };
        let (every, own): (BTreeSet<&String>, _) = homes.iter().partition(|home| is_whole(home));
        let own: BTreeSet<&String> = own;
        let alone = chosen.iter().filter(|t| match reach.home.get(**t) {
            Some(home) => own.contains(home),
            None => every.is_empty(),
        });
        let time = alone.filter_map(|t| reach.times.get(*t)).sum::<Duration>()
            + reach.time_of_homes(&every);
        // Built for the run, and again for the kill check.
        let fixtures = reach.fixtures_of(&chosen) * 2;
        (startup + time + fixtures).mul_f64(self.factor) + self.extra
    }

    /// Whether a run stopped at its `limit` had what it normally needs, with
    /// a processor free for `free` percent of its time: the time its tests
    /// take without mutants, and a quarter of the extra time. Then it is endless,
    /// or so slow by itself that it counts as that.
    fn is_endless(&self, limit: Duration, free: u8) -> bool {
        let normal = limit
            .saturating_sub(self.extra)
            .div_f64(self.factor.max(1.0));
        free > 0 && limit.mul_f64(f64::from(free) / 100.0) >= normal + self.extra / 4
    }
}

/// When the run has to stop (`--max-minutes`).
#[derive(Debug, Clone, Copy, Default)]
pub struct Budget {
    deadline: Option<Instant>,
}

impl Budget {
    /// No limit for `None`, and for 0: that switches off what dgf.toml sets.
    pub fn minutes(minutes: Option<f64>) -> Budget {
        let limited = minutes.filter(|m| *m > 0.0);
        Budget {
            deadline: limited.map(|m| Instant::now() + Duration::from_secs_f64(m * 60.0)),
        }
    }

    pub fn spent(&self) -> bool {
        self.deadline.is_some_and(|d| Instant::now() >= d)
    }

    /// `wanted`, or less when the budget ends sooner.
    pub fn limit(&self, wanted: Duration) -> Duration {
        self.deadline.map_or(wanted, |d| {
            wanted.min(d.saturating_duration_since(Instant::now()))
        })
    }
}

/// The step a run was in when the budget ran out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Untested {
    /// Building the sandbox.
    Build,
    /// The test run that records which test reaches which mutant.
    Baseline,
    /// The mutant's own test runs had not started or finished.
    TestRuns,
    /// No Vitest or Jest package above the file: nothing can test it.
    NoRunner,
    /// `--cached`: no cached result, and nothing was tested.
    NotCached,
    /// The run of its language failed (the error is in `RunResult::failed`).
    Failed,
    /// Its own test run could not start or be set up (a run folder that
    /// could not be cleared, a worker that would not start); the error is
    /// in `RunResult::run_errors`. Not the budget's doing.
    RunError,
    /// No test that ran reaches it, and a test project left out of the run
    /// (it did not build or could not run) uses its code.
    SkippedProject,
    /// Every test that reaches it fails without any mutant (in the sandbox,
    /// a test that reads a file the sandbox does not have), so none can judge it.
    FailingTests,
    /// Left out of the build: an error that names no mutant came back, and
    /// the builds ran out before the search for its cause reached it.
    BuildSearch,
}

#[derive(Default)]
pub struct RunResult {
    pub outcomes: HashMap<usize, Outcome>,
    /// Mutants whose outcome came from the cache.
    pub cached: HashSet<usize>,
    /// Mutants the budget left untested, and the step that did not finish.
    pub untested: BTreeMap<usize, Untested>,
    pub sandboxes: Vec<PathBuf>,
    pub test_projects: Vec<String>,
    pub prepare: Duration,
    pub build: Duration,
    pub baseline: Duration,
    pub mutants: Duration,
    /// Test runs started for mutants (packs plus solo runs).
    pub test_runs: usize,
    /// Of those, second runs of a solo run that timed out (a busy machine
    /// or an endless loop: the second, longer run tells them apart).
    pub retries: usize,
    /// Tests that fail without mutants, left out.
    pub set_aside: Vec<String>,
    /// Tests that passed in the run without mutants and failed without one later,
    /// left out from there on.
    pub unsteady: BTreeSet<String>,
    /// Killed in a run whose tests did not all report (the test host crashed
    /// or was stopped): a failing test decided it, but the crash may have.
    pub crash_kills: BTreeSet<usize>,
    /// Survived without a run: tests reach it, but in the run without
    /// mutants its value never differed from the original's in any of them.
    pub unchanged: BTreeSet<usize>,
    /// Runtime errors: what the run's output said as it ended.
    pub crash_reasons: HashMap<usize, String>,
    /// Mutants whose test run could not start, and the error.
    pub run_errors: HashMap<usize, String>,
    /// Mutants left undecided with some tests run: (tests that ran and
    /// passed, tests that reach it). A mutant cut short by the budget or a
    /// failed run is not a survivor; this is the evidence it has.
    pub partial: HashMap<usize, (usize, usize)>,
    /// Languages whose run failed, and why; the others' results still count.
    pub failed: Vec<String>,
    /// Things the reader should know, such as a fallback to a full sandbox.
    pub notes: Vec<String>,
    /// Per tested mutant, up to three tests that reach it ("name (file)").
    pub reached: HashMap<usize, Vec<String>>,
    /// Per tested mutant, the files of every test that reaches it.
    pub reached_files: HashMap<usize, BTreeSet<String>>,
    /// Per survivor this run tested: the tests that ran with it and passed.
    pub passed: HashMap<usize, BTreeSet<String>>,
    /// With `--rerun-survivors`: the survivors the cache had that this run
    /// tested again.
    pub retested: BTreeSet<usize>,
    pub jobs: usize,
    /// When every result came from the cache: when the run whose timings
    /// are reported ended (seconds since 1970).
    pub timings_from: Option<u64>,
}

impl RunResult {
    /// Whether `--max-minutes` stopped the run.
    pub fn budget_hit(&self) -> bool {
        self.untested.values().any(|step| step.by_budget())
    }
}

impl Untested {
    /// Whether the budget stopped this mutant (as against something that
    /// could not be tested however long the run had).
    pub fn by_budget(self) -> bool {
        !matches!(
            self,
            Untested::NoRunner
                | Untested::NotCached
                | Untested::Failed
                | Untested::RunError
                | Untested::SkippedProject
                | Untested::FailingTests
                | Untested::BuildSearch
        )
    }
}

/// Which tests reach which mutant, from the run with no mutant active.
#[derive(Debug, Default, Clone)]
pub struct Reach {
    pub by_mutant: HashMap<usize, BTreeSet<String>>,
    /// Mutants reached outside any test (static setup, module load): they run
    /// with every test.
    pub outside: HashSet<usize>,
    /// For those reached in code that runs once (a static constructor, a
    /// lazy fill): the tests that code ran in. Their classes go first in the
    /// mutant's own run.
    pub outside_in: HashMap<usize, BTreeSet<String>>,
    /// TypeScript: the test files that loaded a mutant outside any test
    /// (relative to the package): its solo run needs only them.
    pub outside_files: HashMap<usize, BTreeSet<String>>,
    /// Where each test lives: its test project (C#) or test file (TypeScript).
    pub home: HashMap<String, String>,
    /// Where each mutant's code is.
    pub sites: HashMap<usize, crowd::Site>,
    /// Each test's source files, relative to the repository, when known.
    pub files: HashMap<String, Vec<String>>,
    /// Tests that fail with no mutant active: left out of every decision.
    pub failing: BTreeSet<String>,
    /// Tests that failed with no mutant active and passed when run again.
    pub flaky: BTreeSet<String>,
    /// Tests that leave state behind for the next test of their home when they
    /// fail (a mock's queued value): they share a run with no other mutated test
    /// of that home.
    pub queuing: BTreeSet<String>,
    pub duration: Duration,
    /// Each test's time in the run without mutants.
    pub times: HashMap<String, Duration>,
    /// How often tests reach mutants, where that is often.
    pub hits: exec::Hits,
    /// What one more test run with a test costs besides the test (the fixtures
    /// it needs), where the runner tells.
    pub again: HashMap<String, Duration>,
    /// Per test home (project or file): what a run of it takes besides its
    /// tests (starting the test host, discovery).
    pub startup: HashMap<String, Duration>,
    /// Mutants whose switch worked out their value next to the original's
    /// in the run without mutants, in every test that reached them
    /// ([`dog_food_core::Mutant::probe`]).
    pub probed: HashSet<usize>,
    /// For those: the tests in which their value differed from the original's.
    pub changed: HashMap<usize, BTreeSet<String>>,
    /// The test that killed a mutant in an earlier run: tried first.
    pub first: HashMap<usize, String>,
    /// TypeScript: a run takes every test of the test files it is given, not
    /// only the tests it is for, and every test is listed under two names.
    pub whole_homes: bool,
}

/// Mutants share a lifetime of a test's fixtures when these take at least this long.
const SLOW_FIXTURES: Duration = Duration::from_millis(100);

impl Reach {
    /// What a test runs with when little runs: its test file (TypeScript), or
    /// its class (C#).
    fn part_of(&self, test: &str) -> Option<String> {
        let home = self.home.get(test)?;
        Some(match self.whole_homes {
            true => home.replace('\\', "/"),
            false => dotnet::class_of_test(test),
        })
    }

    /// The tests of `parts`.
    fn tests_of(&self, parts: &[String]) -> BTreeSet<String> {
        let own = |test: &&String| self.part_of(test).is_some_and(|part| parts.contains(&part));
        self.home.keys().filter(own).cloned().collect()
    }

    /// What the fixtures of `tests` take, where the test framework tells. The
    /// tests of a collection share theirs, and have the same time for it.
    fn fixtures_of(&self, tests: &[&String]) -> Duration {
        if self.whole_homes {
            return Duration::ZERO;
        }
        let fixtures = tests.iter().filter_map(|test| {
            let again = self.again.get(*test)?;
            Some((self.home.get(*test), *again))
        });
        let each: BTreeSet<(Option<&String>, Duration)> = fixtures.collect();
        each.into_iter().map(|(_, again)| again).sum()
    }

    /// The test files with a test that queues a mock's next value.
    fn queuing_homes(&self) -> BTreeSet<&String> {
        let homes = self.queuing.iter().filter_map(|test| self.home.get(test));
        homes.collect()
    }

    /// The tests that share a run with no other mutated test of their file. A
    /// runner that repeats tests uses up what a test queued and left behind,
    /// but not where one cannot repeat (the ones in `repeating`).
    fn leaky<'r>(&'r self, repeating: Option<&'r BTreeSet<String>>) -> BTreeSet<&'r String> {
        let Some(single) = repeating else {
            return self.queuing.iter().collect();
        };
        let homes = self.queuing_homes();
        let queues = |test: &&String| self.home.get(*test).is_some_and(|h| homes.contains(h));
        single.iter().filter(queues).collect()
    }

    /// Where some tests have fixtures that take long to build: the others.
    fn without_slow_fixtures(&self) -> Option<BTreeSet<String>> {
        let slow = |test: &&String| self.again.get(*test).is_some_and(|a| *a >= SLOW_FIXTURES);
        let others: BTreeSet<String> = self.times.keys().filter(|t| !slow(t)).cloned().collect();
        (others.len() < self.times.len()).then_some(others)
    }

    /// What every test of `homes` took together without mutants, where each
    /// test is listed under two names (`whole_homes`).
    fn time_of_homes(&self, homes: &BTreeSet<&String>) -> Duration {
        let both_names: Duration = self
            .times
            .iter()
            .filter(|(test, _)| self.home.get(*test).is_some_and(|h| homes.contains(h)))
            .map(|(_, time)| *time)
            .sum();
        both_names / 2
    }

    /// What a run with a test of a home takes for the home's other tests: nothing
    /// where they are left out, so only the homes in `whole` are here, or all.
    fn cost_of_homes(&self, whole: Option<&BTreeSet<String>>) -> HashMap<&String, Duration> {
        let mut costs: HashMap<&String, Duration> = HashMap::new();
        if !self.whole_homes {
            return costs;
        }
        for (test, time) in &self.times {
            let home = self.home.get(test);
            if let Some(home) = home.filter(|h| whole.is_none_or(|w| w.contains(*h))) {
                // Each test is listed under two names.
                *costs.entry(home).or_default() += *time / 2;
            }
        }
        costs
    }

    /// The probed mutants that tests reach but whose value no test changed:
    /// they behave the same in every test, so they survive without a run.
    /// Every other probed mutant keeps only the tests that changed its value,
    /// the only ones that can notice it.
    fn unchanged(&mut self) -> BTreeSet<usize> {
        let mut unchanged = BTreeSet::new();
        for id in &self.probed {
            if self.outside.contains(id) {
                continue;
            }
            let Some(tests) = self.by_mutant.get_mut(id) else {
                continue;
            };
            let changed = self.changed.get(id);
            tests.retain(|t| changed.is_some_and(|c| c.contains(t)));
            if tests.is_empty() {
                self.by_mutant.remove(id);
                unchanged.insert(*id);
            }
        }
        unchanged
    }

    /// Takes the tests that `passed` says a mutant passed, as they are now,
    /// from what reaches it. Not for a mutant reached outside any test, which
    /// runs with every test, nor one `mixed` says depends on what else ran.
    fn leave_out_passed(
        &mut self,
        passed: &HashMap<usize, Vec<u64>>,
        prints: &evidence::Prints,
        mixed: impl Fn(usize) -> bool,
    ) -> HashMap<usize, BTreeSet<String>> {
        let mut left_out = HashMap::new();
        for (id, known) in passed {
            if self.outside.contains(id) || mixed(*id) {
                continue;
            }
            let Some(tests) = self.by_mutant.get(id) else {
                continue;
            };
            let skipped: BTreeSet<String> = prints
                .groups(tests, self)
                .into_iter()
                .filter(|group| known.contains(&group.print))
                .flat_map(|group| group.tests)
                .cloned()
                .collect();
            if let Some(tests) = self.by_mutant.get_mut(id).filter(|_| !skipped.is_empty()) {
                tests.retain(|t| !skipped.contains(t));
                left_out.insert(*id, skipped);
            }
        }
        left_out
    }

    /// Leaves out the tests that fail anyway: they cannot tell a mutant apart.
    fn set_aside_failing(&mut self) {
        let failing = &self.failing;
        for tests in self.by_mutant.values_mut() {
            tests.retain(|t| !failing.contains(t));
        }
        self.by_mutant.retain(|_, tests| !tests.is_empty());
    }
}

fn failing_tests(outcome: &HashMap<String, bool>) -> BTreeSet<String> {
    outcome
        .iter()
        .filter(|(_, passed)| !**passed)
        .map(|(test, _)| test.clone())
        .collect()
}

/// The baseline run must have run tests: when nothing reported, or it ran
/// for an hour, there is nothing to compare mutants with. When half the
/// tests or more fail without any mutant, the results would say little, so
/// the run stops.
/// When no test reported, the error quotes what the run's output in
/// `folder` said: a compile or type error is then one read away.
fn check_baseline(
    status: TestRun,
    outcome: &HashMap<String, bool>,
    folder: Option<&std::path::Path>,
) -> Result<(), String> {
    if matches!(status, TestRun::TimedOut | TestRun::Crashed) || outcome.is_empty() {
        return Err(match folder.and_then(exec::crash_reason) {
            Some(said) => {
                format!("the tests did not run without mutants; the run's output said: {said}")
            }
            None => {
                "the tests did not run without mutants; run them once yourself to see why".into()
            }
        });
    }
    let failing = outcome.values().filter(|passed| !**passed).count();
    if failing * 2 >= outcome.len() {
        return Err(format!(
            "{failing} of {} tests fail without any mutant; fix them or leave them out with --test-filter",
            outcome.len()
        ));
    }
    Ok(())
}

/// Mutants that share one test run: each test carries at most one mutant,
/// unless the runner repeats tests ([`attempts`]).
#[derive(Debug, Default)]
pub struct Pack {
    pub plan: Vec<(String, usize)>,
    pub mutants: Vec<usize>,
    /// Each test, and how many of the mutants it carries.
    used: HashMap<String, usize>,
    /// How long the repeats of tests that carry several take.
    repeats: Duration,
    /// The same for each test file.
    homes: HashMap<String, Duration>,
    /// How long its tests take once each, with the loading of their files.
    work: Duration,
}

impl Pack {
    /// What `tests` add to `work`.
    fn more_work(&self, tests: &BTreeSet<String>, reach: &Reach) -> Duration {
        let new = || tests.iter().filter(|t| !self.used.contains_key(*t));
        let homes: BTreeSet<&str> = new().map(|t| attempts::home_of(t, reach)).collect();
        let loads = homes.into_iter().filter(|h| !self.homes.contains_key(*h));
        let loads: Duration = loads.filter_map(|h| reach.startup.get(h)).sum();
        loads + new().filter_map(|t| reach.times.get(t)).sum::<Duration>()
    }
}

/// Result of one test run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestRun {
    Passed,
    Failed,
    TimedOut,
    /// The test host ended before every test it was asked for reported:
    /// the results it did report are partial.
    Crashed,
}

/// Per-test results of a pack: `None` when the whole run timed out.
pub type PackRun = Option<TestResults>;

/// What one test run reported.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TestResults {
    /// Each test → whether it passed.
    pub outcome: HashMap<String, bool>,
    /// Failed tests that fail without their mutant too (the kill check):
    /// failed by state the test process carries, not by the mutant.
    pub polluted: BTreeSet<String>,
    /// The (test, mutant) pairs whose planned mutant took effect in that
    /// test; `None` when the run cannot tell (a runner without the check).
    /// A planned pair not here ran the original code: its pass says nothing.
    pub activated: Option<BTreeSet<(String, usize)>>,
    /// The (test, mutant) pairs stopped because the test reached the mutant
    /// far more often than without mutants: an endless loop.
    pub endless: BTreeSet<(String, usize)>,
    /// What came of each mutant on each test, when the run repeated tests:
    /// `outcome` then says nothing about the planned ones.
    pub attempts: Option<attempts::Attempts>,
    /// The run stopped at its time limit; these results are what it reported first.
    pub timed_out: bool,
    /// Tests that had started and not reported when it stopped.
    pub running: BTreeSet<String>,
    /// While it still runs: tests that failed and wait for the kill check.
    pub checking: BTreeSet<String>,
    /// When it stopped at its time limit: for how much of its time nothing can
    /// have slowed it, in percent. A processor was free then, or it waited for
    /// something that never came (a lock, a task nobody completes).
    pub free: u8,
}

/// Hears what a pack's run reported while it still runs, and for how long
/// nothing has come from it; says whether the rest is still wanted.
pub type Heard<'a> = dyn Fn(TestResults, worker::Quiet) -> bool + Sync + 'a;

impl TestResults {
    /// Takes in what the same run reported later.
    fn add(&mut self, later: TestResults) {
        self.outcome.extend(later.outcome);
        self.polluted.extend(later.polluted);
        self.endless.extend(later.endless);
        match (&mut self.activated, later.activated) {
            (Some(known), Some(more)) => known.extend(more),
            (known, more) => *known = more,
        }
        match (&mut self.attempts, later.attempts) {
            (Some(known), Some(more)) => known.extend(more),
            (known, more) => *known = more,
        }
        self.running = later.running;
        self.checking = later.checking;
    }

    pub fn of(outcome: HashMap<String, bool>) -> TestResults {
        TestResults {
            outcome,
            ..TestResults::default()
        }
    }

    /// Whether the run shows that `test` ran mutant `id` mutated: it took
    /// effect, or the run cannot tell.
    fn activated(&self, test: &str, id: usize) -> bool {
        self.activated
            .as_ref()
            .is_none_or(|pairs| pairs.contains(&(test.to_string(), id)))
    }

    /// Whether mutant `id` was stopped in an endless loop in one of `tests`,
    /// and in no test that fails without it too.
    fn endless<'t>(&self, tests: impl IntoIterator<Item = &'t String>, id: usize) -> bool {
        tests
            .into_iter()
            .any(|t| self.endless.contains(&(t.clone(), id)) && !self.polluted(t, id))
    }

    /// Whether `test` passed with mutant `id` on, when it ended.
    fn passed(&self, test: &str, id: usize) -> Option<bool> {
        match &self.attempts {
            Some(attempts) => attempts.ended.get(&(test.to_string(), id)).copied(),
            None => self.outcome.get(test).copied(),
        }
    }

    /// Whether the failure of `test` with mutant `id` on was not the mutant's:
    /// where tests repeat, when the mutant never took effect, or the test
    /// fails without it in a run of its own.
    fn polluted(&self, test: &str, id: usize) -> bool {
        match &self.attempts {
            Some(attempts) => {
                !self.activated(test, id) || attempts.unsure.contains(&(test.to_string(), id))
            }
            None => self.polluted.contains(test),
        }
    }

    /// Whether the run stopped in `test` with mutant `id` on.
    fn stopped_in(&self, test: &str, id: usize) -> bool {
        match &self.attempts {
            Some(attempts) => attempts.trying.contains(&(test.to_string(), id)),
            None => !self.timed_out || self.running.contains(test) || self.checking.contains(test),
        }
    }
}

/// A solo run: how the run ended and what it reported.
pub type SoloRun = (TestRun, TestResults);

/// A mutant's verdict from a solo run.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    /// The outcome, and the tests that killed it.
    Decided(Outcome, Vec<String>),
    /// The run cannot be trusted either way, and a fresh process can: its
    /// only kills are polluted, or its planned mutant never took effect.
    Fresh,
}

/// A mutant's verdict from a solo run. A test that passes without mutants
/// failed: killed, unless the kill check found the failure is the process's,
/// not the mutant's. Tests that fail anyway do not count. A run whose host
/// ended before its tests reported, or that reported no test at all,
/// crashed: a runtime error. A pass whose mutant never took effect in one
/// of its `planned` tests, or a kill the check pinned on the process, needs
/// a fresh process.
fn solo_outcome(
    (status, results): &SoloRun,
    failing: &BTreeSet<String>,
    planned: Option<(&BTreeSet<String>, usize)>,
) -> Verdict {
    if ran_too_long(*status, results, planned) {
        return Verdict::Decided(Outcome::Timeout, Vec::new());
    }
    let failed: Vec<&String> = results
        .outcome
        .iter()
        .filter(|(test, passed)| !**passed && !failing.contains(*test))
        .map(|(test, _)| test)
        .collect();
    let killers: Vec<String> = failed
        .iter()
        .filter(|t| !results.polluted.contains(**t))
        .map(|t| t.to_string())
        .collect();
    if !killers.is_empty() {
        return Verdict::Decided(Outcome::Killed, killers);
    }
    if !failed.is_empty() {
        return Verdict::Fresh;
    }
    if crashed(*status, results) {
        return Verdict::Decided(Outcome::RuntimeError, Vec::new());
    }
    let inert = planned.is_some_and(|(tests, id)| tests.iter().any(|t| !results.activated(t, id)));
    if inert {
        return Verdict::Fresh;
    }
    Verdict::Decided(Outcome::Survived, Vec::new())
}

/// The run went past its time limit, or the mutant was stopped in an endless loop.
fn ran_too_long(
    status: TestRun,
    results: &TestResults,
    planned: Option<(&BTreeSet<String>, usize)>,
) -> bool {
    status == TestRun::TimedOut || planned.is_some_and(|(tests, id)| results.endless(tests, id))
}

/// The run said its host crashed, or no test reported. A failed run with
/// tests missing is not a crash by itself: a worker skips a killed mutant's
/// other tests.
fn crashed(status: TestRun, results: &TestResults) -> bool {
    status == TestRun::Crashed || results.outcome.is_empty()
}

/// Why a build did not succeed.
#[derive(Debug)]
pub enum BuildError {
    /// The compiler's error lines.
    Errors(Vec<String>),
    /// The time budget ran out while building.
    OutOfTime,
}

/// Which projects a build compiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Round {
    /// Everything the tests need.
    All,
    /// Only the projects with mutants (and whatever is out of date below them).
    Mutated,
}

/// Mutants to try all at once, and the tests that can notice them, where the
/// engine knows those better than their test files say.
pub struct Batch {
    pub mutants: Vec<usize>,
    pub tests: Option<BTreeSet<String>>,
}

/// What a language needs to provide.
pub trait Engine: Sync {
    /// Builds the sandbox.
    fn build(&self, round: Round, budget: Budget) -> Result<(), BuildError>;
    /// What compiler errors say about the mutants.
    fn locate(&self, files: &[FileMutants], errors: &[String]) -> exec::Located;
    /// Runs every test with no mutant active and records reach; `None` when
    /// the budget ran out first.
    fn reach(&self, budget: Budget) -> Result<Option<Reach>, String>;
    fn pack(
        &self,
        pack: &Pack,
        reach: &Reach,
        limit: Duration,
        tag: &str,
    ) -> Result<PackRun, String>;
    /// As [`Engine::pack`]; `heard` is told what the run reported so far while
    /// one of its tests is slow, where the runner can tell.
    fn pack_telling(
        &self,
        pack: &Pack,
        reach: &Reach,
        limit: Duration,
        tag: &str,
        _heard: &Heard,
    ) -> Result<PackRun, String> {
        self.pack(pack, reach, limit, tag)
    }
    /// Runs `mutant` alone: with every test that reaches it, in a warm test
    /// process; or, when `fresh` or the mutant is reached outside any test,
    /// in a new process with the mutant on from the start, which stops at
    /// the first failing test.
    fn solo(
        &self,
        mutant: usize,
        reach: &Reach,
        fresh: bool,
        limit: Duration,
        tag: &str,
    ) -> Result<SoloRun, String>;
    fn test_projects(&self) -> Vec<String>;
    /// Compile checks in memory for the mutated files, when this language has
    /// them: the search for mutants that do not compile then takes one build.
    fn checker(&self, _files: &[sandbox::FileMutants]) -> Option<check::Checker> {
        None
    }
    /// Starts looking for the mutants in `files` that do not type-check, where
    /// nothing that builds or runs the tests would say so.
    fn type_check(&self, _files: &[FileMutants]) -> Result<Option<types::TypeCheck>, String> {
        Ok(None)
    }
    /// Whether a mutant that survived its packs runs once more alone before
    /// it counts: other mutants in a pack can leave state behind that hides
    /// it, and this runner has no check that catches that.
    fn confirms_survivors(&self) -> bool {
        false
    }
    /// Whether `mutant` is in code whose effect depends on state the test
    /// process keeps between runs (a static value filled on first use): in a
    /// warm process an earlier run can hide it, so only a fresh one can say
    /// that it survives.
    fn keeps_state(&self, _mutant: usize) -> bool {
        false
    }
    /// The tests that turned out to fail with no mutant on, after they passed in the
    /// run without mutants.
    fn unsteady(&self) -> BTreeSet<String> {
        BTreeSet::new()
    }
    /// Where a run given a test file leaves out the tests it is not for: the files
    /// (as in `Reach::home`) where it cannot. `None` when it never does.
    fn whole_files(&self) -> Option<BTreeSet<String>> {
        None
    }

    /// Whether a run can try several mutants on one test, one after the other
    /// ([`attempts`]).
    fn repeats_tests(&self) -> bool {
        false
    }

    /// Where the first test of several mutants can try them in one lifetime of
    /// its fixtures, which take long to build: the tests that cannot.
    fn shares_fixtures(&self, _reach: &Reach) -> Option<BTreeSet<String>> {
        None
    }

    /// How many test runs do their work at once, of the `jobs` there may be.
    fn places(&self, jobs: usize) -> usize {
        jobs
    }

    /// Whether one run can hold several mutants' runs alone, each in a process
    /// of its own ([`Engine::load_alone`]).
    fn confirms_together(&self) -> bool {
        false
    }

    /// Those of `mutants`, which are reached outside any test, for which one new
    /// process with many of them on from its start ([`Engine::crowd`]) is quicker
    /// than one for each of them. None where nothing tells which took effect.
    fn batches(&self, mutants: &[usize], _reach: &Reach, _jobs: usize) -> Vec<Batch> {
        let enough = self.confirms_together() && mutants.len() >= loading::FEWEST;
        let all = || Batch {
            mutants: mutants.to_vec(),
            tests: None,
        };
        enough.then(all).into_iter().collect()
    }

    /// Whether, besides, every test file loads its modules itself in any run, so
    /// that the run without mutants told all the files that load a mutant.
    fn loads_apart(&self) -> bool {
        false
    }

    /// Whether loads can share processes, with new modules for each: much
    /// quicker, but a test can see what an earlier load left behind, so what they
    /// say needs to be checked.
    fn loads_share(&self) -> bool {
        false
    }

    /// One run with all of `mutants` on from the start, of `tests` or of every
    /// test, which also says which of them took effect; `None` where a run
    /// takes one mutant. `stops`: a test file is over once a test of it failed.
    fn crowd(
        &self,
        _mutants: &[usize],
        _tests: Option<&BTreeSet<String>>,
        _reach: &Reach,
        _limit: Duration,
        _tag: &str,
        _stops: bool,
    ) -> Result<Option<SoloRun>, String> {
        Ok(None)
    }

    /// Loads test files in one run, each load in a process of its own with its
    /// mutants on from the start; what came of them, however the run ended. A
    /// mutant that tests reach needs only those of its files. `kind`: how.
    fn load_alone(
        &self,
        _loads: &[together::Load],
        _reach: &Reach,
        _jobs: usize,
        _kind: together::Kind,
        _limit: Duration,
        _tag: &str,
    ) -> Result<together::Loads, String> {
        Ok(together::Loads::default())
    }

    /// The test files that can notice `mutant`; none when they are not known.
    fn files_noticing(&self, _mutant: usize, _reach: &Reach) -> Vec<String> {
        Vec::new()
    }
    /// Why the run tagged `tag` ended without reporting its tests, from its
    /// output.
    fn crash_reason(&self, _tag: &str) -> Option<String> {
        None
    }
    /// What the reader should know about how the tests ran (a test project
    /// that ran without the worker, and why).
    fn notes(&self) -> Vec<String> {
        Vec::new()
    }
    /// After a build of everything failed with no mutant in the sandbox
    /// (`errors`), leaves out the test projects that do not build, so the
    /// others still run. False when none could be left out: every test
    /// project fails, or the code under test itself does not build.
    fn drop_broken(&mut self, _errors: &[String], _budget: Budget) -> bool {
        false
    }
    /// Whether this engine's build ends with the run of every test without
    /// mutants, which [`Engine::reach`] then reads instead of running it: the
    /// test runner is what builds the tests, and its errors are the build's.
    fn runs_tests_to_build(&self) -> bool {
        false
    }
    /// Whether a test project left out of the run (it did not build or could
    /// not run) uses the code in `relative` (a path in the sandbox).
    fn skipped_may_reach(&self, _relative: &std::path::Path) -> bool {
        false
    }
}

/// How often a mutant goes back in the packs after a run hit its time limit
/// in another mutant's test, before it gets a solo run.
const CUT_SHORT: u32 = 3;
/// The same where tests repeat: a run holds many more mutants then, and each one
/// that never ends cuts all the others short.
const CUT_SHORT_REPEATING: u32 = 10;

/// Most tests in one pack, so a run stays short enough to repeat.
const PACK_TESTS: usize = 200;

pub fn run(targets: &mut [Target], options: &Options) -> Result<RunResult, String> {
    if let Some(dir) = &options.sandbox_dir {
        sandbox::keep_in(dir, &options.root)?;
    }
    number(targets);
    let mut result = RunResult {
        jobs: options.jobs,
        ..RunResult::default()
    };
    result.outcomes.extend(ignored(targets));
    let mut cache = cache::Cache::load(&options.cache_dir);
    cache.rerun = options.rerun_survivors;
    let mut finished = 0;
    for language in [sandbox::Kind::CSharp, sandbox::Kind::Node] {
        let failures = result.failed.len();
        if run_one(language, targets, options, &mut cache, &mut result)
            && result.failed.len() == failures
        {
            finished += 1;
        }
        // The next language can take hours.
        cache.save()?;
    }
    note_filtered(targets, options, &mut result);
    timings(targets, options, &mut cache, &mut result);
    cache.save()?;
    answer(result, finished)
}

/// With no language finished, the failures are the whole answer: each of
/// them, not only the first.
fn answer(result: RunResult, finished: usize) -> Result<RunResult, String> {
    if finished == 0 && !result.failed.is_empty() {
        return Err(result.failed.join("\n"));
    }
    Ok(result)
}

/// One language's mutants: from the cache where it has them, the rest
/// tested, and what this run learned stored. False when the language has
/// no mutants or its tests could not be set up.
fn run_one(
    language: sandbox::Kind,
    targets: &[Target],
    options: &Options,
    cache: &mut cache::Cache,
    result: &mut RunResult,
) -> bool {
    let pending = pending(language, targets, options, result);
    if pending.is_empty() {
        return false;
    }
    let scope = match Scope::new(language, &pending, options) {
        Ok(scope) => scope,
        Err(err) => {
            failed(language, err, &pending, result);
            return false;
        }
    };
    if options.use_cache {
        from_cache(cache, &pending, &scope, options, result);
    }
    let mut earlier = cache::Learned::default();
    if options.use_cache {
        earlier = cache.earlier(&pending, &scope);
    }
    if options.rerun_survivors {
        earlier.passed.clear();
    }
    let learned = test_open(language, &scope, &pending, options, earlier, cache, result);
    store(cache, &pending, &scope, &learned, result);
    note_left_out(&scope, &pending, result);
    true
}

/// The targets in `language`; for TypeScript and JavaScript, only those with a test runner.
fn pending<'a>(
    language: sandbox::Kind,
    targets: &'a [Target],
    options: &Options,
    result: &mut RunResult,
) -> Vec<&'a Target> {
    let pending: Vec<&Target> = targets
        .iter()
        .filter(|t| sandbox::Kind::of(&t.path) == Some(language))
        .collect();
    if language == sandbox::Kind::Node {
        return with_runner(pending, options, result);
    }
    pending
}

/// The outcomes the cache has for these mutants and tests.
fn from_cache(
    cache: &mut cache::Cache,
    pending: &[&Target],
    scope: &Scope,
    options: &Options,
    result: &mut RunResult,
) {
    let mut found = cache.lookup(pending, scope);
    // A survivor already tested again against these tests is not
    // tested a third time: renders of other formats stay cheap.
    let rechecked = if options.rerun_survivors {
        cache.rechecked(pending, scope)
    } else {
        HashSet::new()
    };
    let retest: Vec<usize> = found
        .iter()
        .filter(|(id, outcome)| {
            options.rerun_survivors && outcome.retested_on_rerun() && !rechecked.contains(id)
        })
        .map(|(id, _)| *id)
        .collect();
    found.retain(|id, _| !result.outcomes.contains_key(id) && !retest.contains(id));
    result.retested.extend(retest);
    let kept = found.keys().filter(|id| rechecked.contains(id)).count();
    if kept > 0 {
        result.notes.push(format!("--rerun-survivors: {kept} survivors (marked `cached`) were already tested again, and neither the test files of the chosen test projects nor the test filter changed since, so they come from the cache; tests added in another project or outside the filter count only once the filter or test projects include them (or with --no-cache)"));
    }
    result.cached.extend(found.keys().copied());
    let mut tests = cache.reached_tests(pending, scope);
    tests.retain(|id, _| found.contains_key(id));
    result.reached.extend(tests);
    result.outcomes.extend(found);
}

/// Tests the mutants without an outcome yet (none with `--cached`), and
/// says which test killed which.
fn test_open(
    language: sandbox::Kind,
    scope: &Scope,
    pending: &[&Target],
    options: &Options,
    earlier: cache::Learned,
    cache: &mut cache::Cache,
    result: &mut RunResult,
) -> cache::Learned {
    let open: Vec<usize> = pending
        .iter()
        .flat_map(|t| &t.mutants)
        .map(|m| m.id)
        .filter(|id| !result.outcomes.contains_key(id))
        .collect();
    if open.is_empty() {
        return cache::Learned::default();
    }
    if options.cached_only {
        result.notes.push(format!(
            "--cached: {} mutants have no cached result and were not tested; run without --cached to test them",
            open.len()
        ));
        result
            .untested
            .extend(open.iter().map(|id| (*id, Untested::NotCached)));
        return cache::Learned::default();
    }
    let all = pending.iter().flat_map(|t| &t.mutants);
    let cached = all.filter(|m| result.cached.contains(&m.id)).count();
    let total = pending.iter().map(|t| t.mutants.len()).sum::<usize>();
    progress(&to_test(open.len(), cached, total - open.len() - cached));
    // Before the sandbox copies them: a test file edited during the run is
    // not the one that ran.
    scope.prints();
    run_language(scope, pending, options, earlier, cache, result).unwrap_or_else(|err| {
        failed(language, err, pending, result);
        cache::Learned::default()
    })
}

/// How many mutants a run tests, and why it does not test the others.
fn to_test(open: usize, cached: usize, left_out: usize) -> String {
    let mut text = format!("testing {open} mutants");
    if cached > 0 {
        text.push_str(&format!("; {cached} come from the cache, as neither their code nor their tests changed (--cached tests nothing)"));
    }
    if left_out > 0 {
        text.push_str(&format!("; {left_out} are ignored"));
    }
    text
}

/// Stores what this run tested: cached outcomes keep the evidence they have.
fn store(
    cache: &mut cache::Cache,
    pending: &[&Target],
    scope: &Scope,
    learned: &cache::Learned,
    result: &RunResult,
) {
    cache.store(
        pending,
        scope,
        &fresh_outcomes(result),
        learned,
        &result.reached_files,
        &result.reached,
    );
}

/// The outcomes this run found itself.
fn fresh_outcomes(result: &RunResult) -> HashMap<usize, Outcome> {
    let outcomes = result.outcomes.iter();
    outcomes
        .filter(|(id, _)| !result.cached.contains(id))
        .map(|(id, outcome)| (*id, *outcome))
        .collect()
}

/// Records that `language`'s run failed: its mutants without a result stay
/// untested, and the other language's results are still reported.
fn failed(language: sandbox::Kind, err: String, pending: &[&Target], result: &mut RunResult) {
    for m in pending.iter().flat_map(|t| &t.mutants) {
        if !result.outcomes.contains_key(&m.id) {
            result.untested.insert(m.id, Untested::Failed);
        }
    }
    let name = match language {
        sandbox::Kind::CSharp => "C#",
        sandbox::Kind::Node => "TypeScript/JavaScript",
    };
    let failure = format!("the {name} run failed: {err}");
    result.notes.push(format!(
        "{failure}; its mutants are listed as not tested, and the results above are the other language's"
    ));
    result.failed.push(failure);
}

/// Mutants no test reaches may be reached by a test project the run left out.
fn note_left_out(scope: &Scope, targets: &[&Target], result: &mut RunResult) {
    if scope.left_out.is_empty() {
        return;
    }
    let unreached = targets
        .iter()
        .flat_map(|t| &t.mutants)
        .filter(|m| result.outcomes.get(&m.id) == Some(&Outcome::NoCoverage))
        .count();
    if unreached > 0 {
        // A filter naming a project wins over exclude_test_projects, but then
        // only named projects run: name the ones that ran as well.
        let flags: Vec<String> = scope
            .tests
            .iter()
            .map(|t| t.name())
            .chain(scope.left_out.iter().cloned())
            .map(|name| format!("--test-filter \"{name}:FullyQualifiedName~.\""))
            .collect();
        result.notes.push(format!(
            "{unreached} mutants no test reaches, but these test projects use the mutated code and did not run (test_projects, exclude_test_projects or a filter for another project): {}; their tests may reach them. To run them with the others: {} (narrow each filter as needed)",
            scope.left_out.join(", "),
            flags.join(" ")
        ));
    }
}

/// A test project whose filter selected no test makes every mutant only it
/// reaches look untested: say so, with the filter.
fn note_empty_filters(scope: &Scope, reach: &Reach, result: &mut RunResult) {
    let empty: Vec<String> = scope
        .tests
        .iter()
        .filter(|t| !reach.home.values().any(|home| *home == t.assembly))
        .filter_map(|t| t.filter.as_ref().map(|f| format!("{} ({f})", t.name())))
        .collect();
    if !empty.is_empty()
        && result
            .notes
            .iter()
            .all(|n| !n.contains("has no `Project:` prefix"))
    {
        result.notes.push(format!(
            "these test projects ran no test under their filter: {}; check the filter (stray quotes, a class name that changed), since mutants only they reach look untested",
            empty.join(", ")
        ));
    }
}

/// A baseline that ran no test says why it may have: test projects that
/// use the mutated code but were left out, and the filters of those that ran.
fn with_test_hint(err: String, scope: &Scope) -> String {
    let mut out = err;
    if !scope.left_out.is_empty() {
        out.push_str(&format!(
            "; these test projects use the mutated code but did not run: {} (a `--test-filter \"<Project>:<filter>\"` naming one runs it even when dgf.toml excludes it)",
            scope.left_out.join(", ")
        ));
    }
    let filtered: Vec<String> = scope
        .tests
        .iter()
        .filter_map(|t| t.filter.as_ref().map(|f| format!("{}: {f}", t.name())))
        .collect();
    if !filtered.is_empty() {
        out.push_str(&format!(
            "; the filters used: {} (a filter that matches no test, such as one with stray quotes, runs nothing)",
            filtered.join("; ")
        ));
    }
    out
}

/// A filter without `Project:` runs in every test project that uses the
/// mutated code; the ones where it matched no test only cost a test host
/// start each. Says which, and the flag when the filter is a project's name.
fn note_idle_projects(scope: &Scope, reach: &Reach, options: &Options, result: &mut RunResult) {
    let names: Vec<String> = scope.tests.iter().map(|t| t.name()).collect();
    let global: Vec<&String> = options
        .tests
        .filters
        .iter()
        .filter(|f| {
            f.split_once(':')
                .is_none_or(|(project, _)| !names.iter().any(|n| n == project.trim()))
        })
        .collect();
    if global.is_empty() {
        return;
    }
    let idle: Vec<String> = scope
        .tests
        .iter()
        .filter(|t| !reach.home.values().any(|home| *home == t.assembly))
        .map(|t| t.name())
        .collect();
    if idle.is_empty() {
        return;
    }
    let named = global
        .iter()
        .find(|f| names.iter().any(|n| n == f.trim()))
        .map(|f| {
            format!(
                "; `{f}` is a test project's name: to run only that project, pass `--test-filter \"{}:FullyQualifiedName~.\"`",
                f.trim()
            )
        })
        .unwrap_or_default();
    result.notes.push(format!(
        "the test filter ({}) has no `Project:` prefix, so it ran in every test project that uses the mutated code; these ran no test under it and only cost a start each: {}{named}",
        global.iter().map(|f| f.as_str()).collect::<Vec<_>>().join(", "),
        idle.join(", ")
    ));
}

/// Mutants no test reached under a test filter may only be outside the
/// filter: a filter on a class or a file misses the sibling classes.
fn note_filtered(targets: &[Target], options: &Options, result: &mut RunResult) {
    if options.tests.filters.is_empty() {
        return;
    }
    let unreached = targets
        .iter()
        .flat_map(|t| &t.mutants)
        .filter(|m| result.outcomes.get(&m.id) == Some(&Outcome::NoCoverage))
        .count();
    if unreached > 0 {
        result.notes.push(format!(
            "{unreached} mutants no test reached under the test filter ({}); a filter on one class or file misses tests in sibling classes (OrderSenderTests next to OrderTests): widen it to the namespace before writing tests for them",
            options.tests.filters.join(", ")
        ));
    }
}

/// Remembers how long a run that tested everything itself took; a run that
/// took everything from the cache reports those timings instead of zeros.
fn timings(
    targets: &[Target],
    options: &Options,
    cache: &mut cache::Cache,
    result: &mut RunResult,
) {
    let Some(key) = cache::run_key(targets, &options.root) else {
        return;
    };
    let ms = |d: Duration| d.as_millis() as u64;
    if result.sandboxes.is_empty() {
        let Some(earlier) = cache.timings(&key).filter(|_| !result.cached.is_empty()) else {
            return;
        };
        result.prepare = Duration::from_millis(earlier.prepare_ms);
        result.build = Duration::from_millis(earlier.build_ms);
        result.baseline = Duration::from_millis(earlier.baseline_ms);
        result.mutants = Duration::from_millis(earlier.mutants_ms);
        result.test_runs = earlier.test_runs;
        result.timings_from = Some(earlier.at);
        result.notes.push(format!(
            "every result came from the cache; the timings are those of the run that tested them ({} UTC)",
            crate::history::utc(earlier.at)
        ));
    } else if result.cached.is_empty() && !result.budget_hit() {
        cache.remember_timings(
            key,
            cache::Timings {
                prepare_ms: ms(result.prepare),
                build_ms: ms(result.build),
                baseline_ms: ms(result.baseline),
                mutants_ms: ms(result.mutants),
                test_runs: result.test_runs,
                at: crate::report::now(),
            },
        );
    }
}

/// The TypeScript/JavaScript targets that have a Vitest or Jest package
/// above them. The others cannot be tested: their mutants are left untested,
/// with a note per file, and the rest of the run goes on.
fn with_runner<'a>(
    pending: Vec<&'a Target>,
    options: &Options,
    result: &mut RunResult,
) -> Vec<&'a Target> {
    let root = crate::discover::absolute(&options.root);
    let (kept, orphans): (Vec<&Target>, Vec<&Target>) = pending
        .into_iter()
        .partition(|t| node::package_of(&crate::discover::absolute(&t.path), &root).is_some());
    let mut per_file: BTreeMap<&str, usize> = BTreeMap::new();
    for mutant in orphans
        .iter()
        .flat_map(|t| t.mutants.iter().map(move |m| (t.file.as_str(), m)))
        .filter(|(_, m)| !result.outcomes.contains_key(&m.id))
        .map(|(file, m)| {
            *per_file.entry(file).or_default() += 1;
            m
        })
    {
        result.untested.insert(mutant.id, Untested::NoRunner);
    }
    for (file, count) in per_file {
        result.notes.push(format!(
            "{file}: no package.json with vitest or jest above it, so its {count} mutants were not tested"
        ));
    }
    kept
}

/// Mutants turned off in the code or the settings: never tested.
fn ignored(targets: &[Target]) -> impl Iterator<Item = (usize, Outcome)> + '_ {
    targets
        .iter()
        .flat_map(|t| &t.mutants)
        .filter(|m| m.ignored.is_some())
        .map(|m| (m.id, Outcome::Ignored))
}

/// Whether mutants in this file can be run: C#, TypeScript or JavaScript.
pub fn runnable(path: &std::path::Path) -> bool {
    sandbox::Kind::of(path).is_some()
}

/// Gives every mutant an id that is unique across files.
fn number(targets: &mut [Target]) {
    for (id, mutant) in targets
        .iter_mut()
        .flat_map(|t| t.mutants.iter_mut())
        .enumerate()
    {
        mutant.id = id;
    }
}

/// A prepared sandbox and the engine that builds and tests it.
struct Prepared {
    sandbox: sandbox::Sandbox,
    engine: Box<dyn Engine>,
    files: Vec<FileMutants>,
}

fn prepare(
    scope: &Scope,
    roots: &[PathBuf],
    targets: &[&Target],
    options: &Options,
    outcomes: &HashMap<usize, Outcome>,
) -> Result<Prepared, String> {
    let files = sandbox::group(targets, &options.root, outcomes)?;
    progress(&format!(
        "bringing the sandbox up to date ({} files with mutants, {} folders)",
        files.len(),
        roots.len()
    ));
    let sandbox = sandbox::prepare(scope.kind, &scope.root, roots, &files)?;
    let engine: Box<dyn Engine> = match scope.kind {
        sandbox::Kind::CSharp => Box::new(dotnet::Dotnet::prepare(
            &sandbox.dir,
            &files,
            &scope.tests,
            scope.build,
            build_args(options),
            options.jobs,
        )?),
        sandbox::Kind::Node => Box::new(node::NodeTests::prepare(
            &sandbox.dir,
            &files,
            options.jobs,
            options.budget,
        )?),
    };
    Ok(Prepared {
        sandbox,
        engine,
        files,
    })
}

/// `dotnet build` arguments from the options.
fn build_args(options: &Options) -> Vec<String> {
    let mut args: Vec<String> = options
        .build_jobs
        .map(|n| format!("-m:{n}"))
        .into_iter()
        .collect();
    if options.low_priority {
        args.push("-lowPriority:true".into());
    }
    args
}

/// Builds, records reach and tests the open mutants of one language, less
/// what `earlier` runs already tell; returns what to remember about them.
fn run_language(
    scope: &Scope,
    targets: &[&Target],
    options: &Options,
    earlier: cache::Learned,
    cache: &mut cache::Cache,
    result: &mut RunResult,
) -> Result<cache::Learned, String> {
    let started = Instant::now();
    let budget = options.budget;
    let mut prepared = prepare(scope, &scope.roots, targets, options, &result.outcomes)?;
    result.prepare += started.elapsed();
    log_start(&prepared, scope, options, started);
    // It takes about as long as the tests do without mutants, next to them.
    let types = start_type_check(&prepared, result);
    let built = Instant::now();
    progress(&format!(
        "building the sandbox (preparing it took {:.1} s)",
        secs(started)
    ));
    // A test project that does not build in a sandbox with only the tested
    // projects may build in a full one: it is only left out of a full one.
    let full = scope.roots.as_slice() == std::slice::from_ref(&scope.root);
    let mut left_out = HashSet::new();
    let mut status = build::build(
        &mut prepared,
        scope.kind,
        &mut result.outcomes,
        budget,
        full,
        &mut left_out,
    );
    if status.is_err() && !full {
        result.notes.push("the sandbox with only the tested projects did not build, so the whole repository was copied; set `sandbox = \"full\"` in [mutate] to skip the first attempt".into());
        drop(prepared);
        prepared = prepare(
            scope,
            std::slice::from_ref(&scope.root),
            targets,
            options,
            &result.outcomes,
        )?;
        left_out.clear();
        status = build::build(
            &mut prepared,
            scope.kind,
            &mut result.outcomes,
            budget,
            true,
            &mut left_out,
        );
    }
    result.build += built.elapsed();
    mark_left_out(left_out, result);
    debug!("build", "{:.1} s, {}", secs(built), build_text(&status));
    result.sandboxes.push(prepared.sandbox.dir.clone());
    result.test_projects.extend(prepared.engine.test_projects());
    // What the engine noted so far (a test project left out, compile checks
    // that did not run) is told however the run ends.
    let status = status.inspect_err(|_| result.notes.extend(prepared.engine.notes()))?;
    if status == build::Built::OutOfTime {
        result.notes.extend(prepared.engine.notes());
        mark_untested(&prepared.files, result, Untested::Build);
        return Ok(cache::Learned::default());
    }
    let in_build = prepared.engine.runs_tests_to_build();
    tell_reach_starts(in_build, built, started);
    let reached = prepared.engine.reach(budget);
    if !matches!(reached, Ok(Some(_))) {
        result.notes.extend(prepared.engine.notes());
    }
    let Some(mut reach) = reached.map_err(|err| with_test_hint(err, scope))? else {
        mark_untested(&prepared.files, result, Untested::Baseline);
        return Ok(cache::Learned::default());
    };
    add_baseline_time(result, reach.duration, in_build);
    progress(&format!(
        "the tests took {:.1} s (test projects run side by side); by test home: {}",
        reach.duration.as_secs_f64(),
        home_times(&reach)
    ));
    note_idle_projects(scope, &reach, options, result);
    note_empty_filters(scope, &reach, result);
    let judged_by_failing = only_failing_reach(&reach);
    note_failing(&reach, judged_by_failing.len(), result);
    reach.set_aside_failing();
    settle_unchanged(&mut reach, result);
    if let Some(types) = types {
        types.finish(budget, result);
    }
    reach.first = earlier.killer;
    reach.sites = sites(&prepared.files);
    let engine = prepared.engine.as_ref();
    let skipped = skip_passed(&mut reach, earlier.passed, scope, engine, result);
    let tested = Instant::now();
    let candidates: Vec<usize> = prepared
        .files
        .iter()
        .flat_map(|f| f.mutants.iter().map(|m| m.id))
        .filter(|id| !result.outcomes.contains_key(id))
        .collect();
    let keeper = Keeper {
        cache,
        targets,
        scope,
        engine,
        reach: &reach,
    };
    let mut save = keeper.now_and_then();
    let before = result.outcomes.len();
    let mut keep = |result: &RunResult, killers: &Killers| {
        options.meter.decided(result.outcomes.len() - before);
        save(result, killers);
    };
    let killers = options.meter.during(candidates.len(), || {
        test_mutants(engine, &candidates, &reach, options, result, &mut keep)
    })?;
    drop(save);
    result.mutants += tested.elapsed();
    count_skipped(skipped, &mut reach, result);
    log_end(&candidates, result, tested);
    log_survivors(&prepared.files, &reach, result);
    untested_by_skipped(&prepared, &candidates, result);
    untested_by_failing(judged_by_failing, result);
    result.notes.extend(prepared.engine.notes());
    result.notes.extend(unsteady_note(&result.unsteady));
    mark_untested(&prepared.files, result, Untested::TestRuns);
    let engine = prepared.engine.as_ref();
    Ok(learned(&reach, scope, engine, result, &killers))
}

/// Which tests turned out to fail without a mutant, each under one name.
fn unsteady_note(unsteady: &BTreeSet<String>) -> Option<String> {
    let grouped = unsteady.iter().filter(|test| test.contains(" > "));
    let also: BTreeSet<String> = grouped.map(|test| test.replace(" > ", " ")).collect();
    let tests: Vec<&String> = unsteady.iter().filter(|t| !also.contains(*t)).collect();
    (!tests.is_empty()).then(|| {
        format!(
            "{} tests passed in the run without mutants and fail without one when only their file runs; they kill no mutant: {tests:?}",
            tests.len()
        )
    })
}

/// What to remember about the mutants besides their outcomes.
fn learned(
    reach: &Reach,
    scope: &Scope,
    engine: &dyn Engine,
    result: &RunResult,
    killers: &Killers,
) -> cache::Learned {
    cache::Learned {
        passed: passed_prints(reach, scope, engine, result),
        killer: quickest_killers(killers, reach),
        killed_by: killer_files(killers, reach),
    }
}

/// The tests that killed each mutant.
type Killers = HashMap<usize, Vec<String>>;

/// Takes the tests that survivors of an earlier run passed, and that did not
/// change since, out of `reach`; a mutant with no other test is a survivor
/// again. Returns those tests.
fn skip_passed(
    reach: &mut Reach,
    mut passed: HashMap<usize, Vec<u64>>,
    scope: &Scope,
    engine: &dyn Engine,
    result: &mut RunResult,
) -> HashMap<usize, BTreeSet<String>> {
    passed.retain(|id, _| !result.outcomes.contains_key(id));
    let skipped = reach.leave_out_passed(&passed, scope.prints(), |id| engine.keeps_state(id));
    let settled: Vec<usize> = skipped
        .keys()
        .copied()
        .filter(|id| reach.by_mutant[id].is_empty())
        .collect();
    if !skipped.is_empty() {
        progress(&format!(
            "{} survivors of an earlier run skip the tests they passed that did not change; {} of them have no other test",
            skipped.len(),
            settled.len()
        ));
    }
    for id in settled {
        result.outcomes.insert(id, Outcome::Survived);
    }
    skipped
}

/// Puts the `skipped` tests back into what the run says about each mutant:
/// they reach it, and they passed.
fn count_skipped(
    skipped: HashMap<usize, BTreeSet<String>>,
    reach: &mut Reach,
    result: &mut RunResult,
) {
    for (id, tests) in skipped {
        if let Some((ran, of)) = result.partial.get_mut(&id) {
            *ran += tests.len();
            *of += tests.len();
        }
        if result.outcomes.get(&id) == Some(&Outcome::Survived) {
            let passed = result.passed.entry(id).or_default();
            passed.extend(tests.iter().cloned());
        }
        reach.by_mutant.entry(id).or_default().extend(tests);
        record_reach(&[id], reach, result);
    }
}

/// For each survivor, prints of the tests that passed with it, by test file:
/// every test that reaches it, or it would not be one.
fn passed_prints(
    reach: &Reach,
    scope: &Scope,
    engine: &dyn Engine,
    result: &RunResult,
) -> HashMap<usize, Vec<u64>> {
    let survived = |id: &usize| result.outcomes.get(id) == Some(&Outcome::Survived);
    let alone = |id: &usize| reach.outside.contains(id) || engine.keeps_state(*id);
    reach
        .by_mutant
        .iter()
        .filter(|(id, _)| survived(id) && !alone(id))
        .map(|(id, tests)| {
            let groups = scope.prints().groups(tests, reach);
            (*id, groups.iter().map(|g| g.print).collect())
        })
        .collect()
}

/// Of the tests that killed each mutant, the quickest.
fn quickest_killers(
    killers: &HashMap<usize, Vec<String>>,
    reach: &Reach,
) -> HashMap<usize, String> {
    let time = |test: &&String| reach.times.get(*test).copied().unwrap_or(Duration::MAX);
    killers
        .iter()
        .filter_map(|(id, tests)| Some((*id, tests.iter().min_by_key(time)?.clone())))
        .collect()
}

/// Starts the type check; a check that cannot start is said in a note.
fn start_type_check(prepared: &Prepared, result: &mut RunResult) -> Option<types::TypeCheck> {
    prepared
        .engine
        .type_check(&prepared.files)
        .unwrap_or_else(|err| {
            result.notes.push(types::not_checked(&err));
            None
        })
}

/// Says that the run without mutants starts, unless the build ended with it
/// (`in_build`) and said so.
fn tell_reach_starts(in_build: bool, built: Instant, started: Instant) {
    if !in_build {
        progress(&format!(
            "running the tests once to see which test reaches which mutant (the build took {:.1} s; {:.1} s so far)",
            secs(built),
            secs(started)
        ));
    }
}

/// Counts the time of the run without mutants. When the build ended with
/// that run, the build's time is what it took before it.
fn add_baseline_time(result: &mut RunResult, baseline: Duration, in_build: bool) {
    result.baseline += baseline;
    if in_build {
        result.build = result.build.saturating_sub(baseline);
    }
}

/// A mutant no test that ran reaches, in code a skipped test project uses,
/// is not tested rather than without tests: that project's tests may reach
/// it. Not stored either, so the next run, with the project fixed, tests it.
fn untested_by_skipped(prepared: &Prepared, candidates: &[usize], result: &mut RunResult) {
    let candidates: HashSet<usize> = candidates.iter().copied().collect();
    let unreached: Vec<usize> = prepared
        .files
        .iter()
        .filter(|file| prepared.engine.skipped_may_reach(&file.relative))
        .flat_map(|file| file.mutants.iter().map(|m| m.id))
        .filter(|id| {
            candidates.contains(id) && result.outcomes.get(id) == Some(&Outcome::NoCoverage)
        })
        .collect();
    for id in unreached {
        result.outcomes.remove(&id);
        result.untested.insert(id, Untested::SkippedProject);
    }
}

fn log_start(prepared: &Prepared, scope: &Scope, options: &Options, started: Instant) {
    log::open(&exec::runs_folder(&prepared.sandbox.dir).join("dgf-mutate.log"));
    debug!(
        "run",
        "dgf {} {:?}: {} mutants in {} files, jobs {}{}, sandbox {}, prepared in {:.1} s",
        env!("CARGO_PKG_VERSION"),
        scope.kind,
        prepared
            .files
            .iter()
            .map(|f| f.mutants.len())
            .sum::<usize>(),
        prepared.files.len(),
        options.jobs,
        if options.low_priority {
            " at low priority"
        } else {
            ""
        },
        prepared.sandbox.dir.display(),
        secs(started)
    );
}

fn build_text(status: &Result<build::Built, String>) -> String {
    match status {
        Ok(build::Built::OutOfTime) => "out of time".to_string(),
        Ok(_) => "built".to_string(),
        Err(err) => format!("failed: {err}"),
    }
}

/// The mutants whose value no test changed: they survive without a run.
fn settle_unchanged(reach: &mut Reach, result: &mut RunResult) {
    let reaching: HashMap<usize, Vec<String>> = reach
        .probed
        .iter()
        .map(|id| (*id, reaching_tests(reach, *id)))
        .collect();
    let unchanged = reach.unchanged();
    debug!(
        "reach",
        "{:.1} s; {} tests ({} failing without mutants), {} mutants reached by tests, {} outside any test, {} checked for a change of value, {} never changed (survive without a run)",
        reach.duration.as_secs_f64(),
        reach.times.len(),
        reach.failing.len(),
        reach.by_mutant.len(),
        reach.outside.len(),
        reach.probed.len(),
        unchanged.len()
    );
    for id in &unchanged {
        result.outcomes.insert(*id, Outcome::Survived);
        result.unchanged.insert(*id);
        if let Some(tests) = reaching.get(id) {
            result.reached.insert(*id, tests.clone());
        }
    }
}

fn log_end(candidates: &[usize], result: &RunResult, tested: Instant) {
    let mut tally: BTreeMap<String, usize> = BTreeMap::new();
    for outcome in candidates.iter().filter_map(|id| result.outcomes.get(id)) {
        *tally.entry(format!("{outcome:?}")).or_default() += 1;
    }
    debug!(
        "mutants",
        "{:.1} s, {} test runs ({} second runs after a timeout): {tally:?}",
        secs(tested),
        result.test_runs,
        result.retries
    );
    if let Some(peak) = log::peak_memory() {
        debug!(
            "memory",
            "dgf itself: peak working set {:.0} MB",
            peak as f64 / 1048576.0
        );
    }
    if let Some(path) = log::path() {
        progress(&format!("debug log: {}", path.display()));
    }
}

/// One line per survivor this run found, with the tests that let it live.
fn log_survivors(files: &[FileMutants], reach: &Reach, result: &RunResult) {
    for file in files {
        for mutant in &file.mutants {
            if result.outcomes.get(&mutant.id) == Some(&Outcome::Survived) {
                let ran = result.passed.get(&mutant.id);
                debug!("survivor", "{}", survivor_line(file, mutant, ran, reach));
            }
        }
    }
}

/// Most tests or files a survivor's line names.
const NAMED_TESTS: usize = 50;

/// Where a survivor is, and the tests that ran with it (`ran`; `None` when it
/// needed no run), those that reach it apart.
fn survivor_line(
    file: &FileMutants,
    mutant: &dog_food_core::Mutant,
    ran: Option<&BTreeSet<String>>,
    reach: &Reach,
) -> String {
    let change = format!(
        "mutant {} {}:{}:{} {:?} -> {:?} ({})",
        mutant.id,
        file.relative.to_string_lossy().replace('\\', "/"),
        mutant.line,
        mutant.column,
        mutant.original,
        mutant.replacement,
        mutant.mutator
    );
    let Some(ran) = ran else {
        return format!("{change}: no run, its value never differed from the original's in any test that reaches it");
    };
    let homes: BTreeSet<&String> = ran.iter().filter_map(|t| reach.home.get(t)).collect();
    let none = BTreeSet::new();
    let reaching = reach.by_mutant.get(&mutant.id).unwrap_or(&none);
    let mut line = format!(
        "{change}: {} tests ran and passed, in {}; of those that reach it: {}",
        one_spelling(ran).len(),
        some_of(&homes.into_iter().collect::<Vec<_>>()),
        some_of(&one_spelling(&(reaching & ran)))
    );
    let missing = reaching - ran;
    if !missing.is_empty() {
        line.push_str(&format!(
            "; did not run: {}",
            some_of(&one_spelling(&missing))
        ));
    }
    line
}

/// The first `NAMED_TESTS` of `names`, and how many more there are.
fn some_of(names: &[&String]) -> String {
    let shown: Vec<&str> = names.iter().take(NAMED_TESTS).map(|n| n.as_str()).collect();
    match names.len() - shown.len() {
        0 if names.is_empty() => "none".to_string(),
        0 => shown.join(", "),
        more => format!("{} and {more} more", shown.join(", ")),
    }
}

/// Each test home's (project or file) time in the baseline run, slowest
/// first: its tests plus its startup. Shows which project a long run waits on.
fn home_times(reach: &Reach) -> String {
    let mut by_home: HashMap<&str, Duration> = HashMap::new();
    for (test, time) in &reach.times {
        if let Some(home) = reach.home.get(test) {
            *by_home.entry(home.as_str()).or_default() += *time;
        }
    }
    for (home, startup) in &reach.startup {
        *by_home.entry(home.as_str()).or_default() += *startup;
    }
    let mut homes: Vec<(&str, Duration)> = by_home.into_iter().collect();
    homes.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    let shown: Vec<String> = homes
        .iter()
        .take(8)
        .map(|(home, time)| format!("{home} {:.1} s", time.as_secs_f64()))
        .collect();
    let more = homes.len().saturating_sub(shown.len());
    let tail = if more > 0 {
        format!(" and {more} more")
    } else {
        String::new()
    };
    format!("{}{tail}", shown.join(", "))
}

/// Mutants the build left out untested (see [`build::build`]): not judged,
/// and not stored, so the next run tries them again.
fn mark_left_out(left_out: HashSet<usize>, result: &mut RunResult) {
    for id in left_out {
        result.untested.insert(id, Untested::BuildSearch);
    }
}

/// A mutant only failing tests reach has tests, which cannot judge it: not
/// tested rather than without tests, and not stored.
fn untested_by_failing(judged_by_failing: HashSet<usize>, result: &mut RunResult) {
    for id in judged_by_failing {
        if result.outcomes.get(&id) == Some(&Outcome::NoCoverage) {
            result.outcomes.remove(&id);
            result.untested.insert(id, Untested::FailingTests);
        }
    }
}

/// Mutants every test that reaches them fails without any mutant.
fn only_failing_reach(reach: &Reach) -> HashSet<usize> {
    reach
        .by_mutant
        .iter()
        .filter(|(_, tests)| !tests.is_empty() && tests.is_subset(&reach.failing))
        .map(|(id, _)| *id)
        .collect()
}

/// Tests that fail without any mutant, and the `lost` mutants only they reach.
fn note_failing(reach: &Reach, lost: usize, result: &mut RunResult) {
    if reach.failing.is_empty() && reach.flaky.is_empty() {
        return;
    }
    let failing = one_spelling(&reach.failing);
    if !failing.is_empty() {
        let names = &failing[..failing.len().min(5)];
        let note = format!(
            "{} tests fail without any mutant and are left out ({lost} mutants only they reach are listed as not tested): {names:?}",
            failing.len()
        );
        tellln!("note: {note}");
        result.notes.push(note);
    }
    result.set_aside.extend(reach.failing.iter().cloned());
    let flaky = one_spelling(&reach.flaky);
    if !flaky.is_empty() {
        let names = &flaky[..flaky.len().min(5)];
        let note = format!(
            "{} tests failed without any mutant and passed when run again, so they may depend on other tests or on timing: {names:?}; a kill by one of them is less certain",
            flaky.len()
        );
        tellln!("note: {note}");
        result.notes.push(note);
    }
}

/// `tests` with a name stored in both frameworks' spellings ("a > b" and
/// "a b") given once.
fn one_spelling(tests: &BTreeSet<String>) -> Vec<&String> {
    let twice: HashSet<String> = tests
        .iter()
        .filter(|test| test.contains(" > "))
        .map(|test| test.replace(" > ", " "))
        .collect();
    tests.iter().filter(|test| !twice.contains(*test)).collect()
}

/// Every mutant of `files` without an outcome was left untested at `step`.
fn mark_untested(files: &[FileMutants], result: &mut RunResult, step: Untested) {
    for mutant in files.iter().flat_map(|f| &f.mutants) {
        if !result.outcomes.contains_key(&mutant.id) {
            result.untested.entry(mutant.id).or_insert(step);
        }
    }
}

/// The repository files of each mutant's killing tests; empty when a
/// killing test's file is not known, so the cache relies on every test.
fn killer_files(killers: &Killers, reach: &Reach) -> HashMap<usize, Vec<String>> {
    killers
        .iter()
        .map(|(id, tests)| {
            let files: Option<Vec<&Vec<String>>> =
                tests.iter().map(|t| reach.files.get(t)).collect();
            let unique: BTreeSet<String> = files.into_iter().flatten().flatten().cloned().collect();
            (*id, unique.into_iter().collect())
        })
        .collect()
}

/// One line on stderr, so a long run shows where it is.
pub(super) fn progress(step: &str) {
    tellln!("  {step}...");
}

fn secs(since: Instant) -> f64 {
    since.elapsed().as_secs_f64()
}

pub use dog_food_core::fnv;

/// A run that the budget stopped or never started.
enum Ran<T> {
    Done(T),
    Skipped,
}

/// Tests every candidate: packs first, then solo runs for whatever packs
/// could not decide. Returns each killed mutant's killing tests.
fn test_mutants(
    engine: &dyn Engine,
    candidates: &[usize],
    reach: &Reach,
    options: &Options,
    result: &mut RunResult,
    keep: &mut Keep,
) -> Result<Killers, String> {
    let (reached, unreached): (Vec<usize>, Vec<usize>) = candidates
        .iter()
        .partition(|id| reach.by_mutant.contains_key(id) || reach.outside.contains(id));
    for id in unreached {
        result.outcomes.insert(id, Outcome::NoCoverage);
    }
    record_reach(&reached, reach, result);
    let mut killers = HashMap::new();
    let mut packed = if options.no_mix {
        Packed {
            solo: reached.iter().copied().collect(),
            ..Packed::default()
        }
    } else {
        queue::run(engine, &reached, reach, options, result, &mut killers, keep)?
    };
    rounds::settle(
        engine,
        &mut packed,
        reach,
        options,
        result,
        &mut killers,
        keep,
    )?;
    let Packed {
        mut solo,
        mut fresh,
        stuck,
        survivors,
        tried,
        ..
    } = packed;
    let confirmed = together::confirm(engine, &survivors, reach, options, result)?;
    keep(result, &killers);
    solo.retain(|id| !confirmed.contains(id));
    // One whose test did not end would keep the others from an answer.
    let left: Vec<usize> = solo
        .iter()
        .filter(|id| !stuck.contains(id))
        .copied()
        .collect();
    let mut steady = Cow::Borrowed(reach);
    let decided = settle_modules(engine, &left, &mut steady, options, result, &mut killers)?;
    let reach = &*steady;
    keep(result, &killers);
    solo.retain(|id| !decided.contains(id));
    fresh.extend(solo.iter().filter(|id| engine.keeps_state(**id)));
    let runner = Runner::new(engine, reach, options);
    // Solo runs in warm processes first; what they cannot be trusted on
    // (a kill the check pinned on the process, a mutant that never took
    // effect) runs once more in a fresh process, with the mutant on from
    // the start, which is final.
    let mut again = Vec::new();
    let solo: Vec<Solo> = solo
        .into_iter()
        .map(|id| Solo {
            id,
            fresh: fresh.contains(&id),
            stuck: stuck.contains(&id),
        })
        .collect();
    runner.solos(&solo, |id, run, tag| {
        again.extend(solo_done(
            engine,
            id,
            run,
            &tag,
            reach,
            result,
            &mut killers,
        ));
        keep(result, &killers);
    });
    let again: Vec<Solo> = again.into_iter().map(Solo::fresh).collect();
    runner.solos(&again, |id, run, tag| {
        solo_done(engine, id, run, &tag, reach, result, &mut killers);
        keep(result, &killers);
    });
    let (started, retries) = runner.finish();
    result.test_runs += started;
    result.retries += retries;
    note_partial(&reached, reach, &tried, result);
    note_passed(tried, result);
    Ok(killers)
}

/// How often the search among mutants of module code starts again without the tests
/// it found to fail with no mutant on.
const SEARCHES: usize = 4;

/// Tries the mutants of `solo` that are reached while modules load, many at a time;
/// returns the decided ones. Tests that turn out to fail with no mutant on are left
/// out from there on, as those that failed in the run without mutants.
fn settle_modules(
    engine: &dyn Engine,
    solo: &[usize],
    reach: &mut Cow<Reach>,
    options: &Options,
    result: &mut RunResult,
    killers: &mut Killers,
) -> Result<BTreeSet<usize>, String> {
    result.unsteady.extend(engine.unsteady());
    let mut decided = BTreeSet::new();
    let mut left = solo.to_vec();
    for _ in 0..SEARCHES {
        if !result.unsteady.is_subset(&reach.failing) {
            reach.to_mut().failing.extend(result.unsteady.clone());
        }
        let (found, unsteady) = together::modules(engine, &left, reach, options, result, killers)?;
        left.retain(|id| !found.contains(id));
        decided.extend(found);
        if unsteady.is_empty() {
            break;
        }
        result.unsteady.extend(unsteady);
    }
    Ok(decided)
}

/// Records what came of a solo run; returns the mutant when the run cannot
/// be trusted and a fresh process is needed. A run that could not start is
/// not the mutant's doing, and not the budget's: the mutant is left
/// untested, with the error.
fn solo_done(
    engine: &dyn Engine,
    id: usize,
    run: Result<Ran<SoloRun>, String>,
    tag: &str,
    reach: &Reach,
    result: &mut RunResult,
    killers: &mut HashMap<usize, Vec<String>>,
) -> Option<usize> {
    match run {
        Ok(Ran::Done(run)) => match solo_result(engine, id, &run, tag, reach, result) {
            Some(killed_by) => {
                killers.insert(id, killed_by);
            }
            None => return Some(id),
        },
        Ok(Ran::Skipped) => {}
        Err(err) => {
            debug!("solo", "{tag}: could not run: {err}");
            result.untested.insert(id, Untested::RunError);
            result.run_errors.insert(id, err);
        }
    }
    None
}

/// The tests that a survivor of the packs alone passed: a run of its own,
/// where there was one, said more.
fn note_passed(tried: HashMap<usize, BTreeSet<String>>, result: &mut RunResult) {
    for (id, tests) in tried {
        if result.outcomes.get(&id) == Some(&Outcome::Survived) {
            result.passed.entry(id).or_insert(tests);
        }
    }
}

/// The evidence a reached mutant has when it was left undecided: the tests
/// that ran and passed, of those that reach it.
fn note_partial(
    reached: &[usize],
    reach: &Reach,
    tried: &HashMap<usize, BTreeSet<String>>,
    result: &mut RunResult,
) {
    for id in reached {
        if result.outcomes.contains_key(id) || result.run_errors.contains_key(id) {
            continue;
        }
        if let Some(tests) = reach.by_mutant.get(id) {
            let ran = tried.get(id).map_or(0, BTreeSet::len);
            result.partial.insert(*id, (ran, tests.len()));
        }
    }
}

/// What a pack found for each of its mutants, besides the ones it killed.
#[derive(Debug, Default, PartialEq, Eq)]
struct Resolved {
    /// Every planned test passed and the mutant took effect in each. Not
    /// survivors yet: a mutant may have untried tests, and is a survivor
    /// only when none is left.
    passed: Vec<usize>,
    /// A planned test did not report, the run timed out, or the run could
    /// not start: for a solo run.
    undecided: Vec<usize>,
    /// The run cannot be trusted on these: their only kills are polluted,
    /// or their mutant never took effect in a planned test. For a solo run
    /// in a fresh process.
    fresh: Vec<usize>,
    /// The run hit its time limit in another mutant's test before these
    /// mutants' tests all ran, with the ones that did and passed: they go
    /// back in a later pack.
    cut_short: Vec<(usize, BTreeSet<String>)>,
    /// Tests that leave state behind when they repeat: they carry one mutant
    /// per run from here on.
    leaking: BTreeSet<String>,
}

impl Resolved {
    /// What came of `pack`, for the debug log.
    fn summary(&self, tests: usize, mutants: usize, timed_out: bool) -> String {
        let open = self.passed.len() + self.cut_short.len();
        let undecided = self.undecided.len() + self.fresh.len();
        format!(
            "{} tests, {} mutants: {} killed, {open} go on, {undecided} undecided{}",
            tests,
            mutants,
            mutants - open - undecided,
            if timed_out { " (timed out)" } else { "" }
        )
    }
}

/// Mutants with no untried test left, all of whose tried tests passed: survivors,
/// or, for a runner or a mutant that needs it, run alone first. Returns those.
fn settle_survivors(engine: &dyn Engine, done: Vec<usize>, result: &mut RunResult) -> Vec<usize> {
    let (confirm, survived): (Vec<usize>, Vec<usize>) = done
        .into_iter()
        .partition(|id| engine.confirms_survivors() || engine.keeps_state(*id));
    let survived = survived.into_iter().map(|id| (id, Outcome::Survived));
    result.outcomes.extend(survived);
    confirm
}

/// How often a mutant whose pack was cut short goes on in another pack, with
/// the tests that did run counted. Each timed-out pack gave up on the mutant whose
/// test was running, so this ends; the limit is for a run that keeps stopping anyway.
fn most_cut_short(engine: &dyn Engine) -> u32 {
    if engine.repeats_tests() {
        CUT_SHORT_REPEATING
    } else {
        CUT_SHORT
    }
}

/// Records a solo run's outcome, a crash that killed it, and why a run
/// crashed; returns the tests that killed it, or `None` when the run cannot
/// be trusted and the mutant needs a fresh process.
fn solo_result(
    engine: &dyn Engine,
    id: usize,
    run: &SoloRun,
    tag: &str,
    reach: &Reach,
    result: &mut RunResult,
) -> Option<Vec<String>> {
    let outside = reach.outside.contains(&id);
    let planned = (!outside)
        .then(|| reach.by_mutant.get(&id))
        .flatten()
        .map(|tests| (tests, id));
    let verdict = solo_outcome(run, &reach.failing, planned);
    debug!(
        "solo",
        "{tag}: mutant {id}{}, {} tests reported, run {:?}: {verdict:?}",
        if outside { " (outside any test)" } else { "" },
        run.1.outcome.len(),
        run.0
    );
    let Verdict::Decided(outcome, killed_by) = verdict else {
        return None;
    };
    if outcome == Outcome::Killed && crashed(run.0, &run.1) {
        result.crash_kills.insert(id);
    }
    if let Some(reason) = (outcome == Outcome::RuntimeError)
        .then(|| engine.crash_reason(tag))
        .flatten()
    {
        result.crash_reasons.insert(id, reason);
    }
    if outcome == Outcome::Survived {
        let passed = run.1.outcome.iter().filter(|(_, passed)| **passed);
        let passed = passed.map(|(test, _)| test.clone()).collect();
        result.passed.insert(id, passed);
    }
    result.outcomes.insert(id, outcome);
    Some(killed_by)
}

fn sites(files: &[FileMutants]) -> HashMap<usize, crowd::Site> {
    let of = |file: &FileMutants| {
        let path = file.relative.to_string_lossy().replace('\\', "/");
        let sites = file.mutants.iter();
        let sites = sites.map(|m| (m.id, (path.clone(), m.site_start..m.site_end)));
        sites.collect::<Vec<_>>()
    };
    files.iter().flat_map(of).collect()
}

/// Records which tests reach each mutant, then packs them (or, with
/// `--no-mix`, runs each alone).
fn record_reach(reached: &[usize], reach: &Reach, result: &mut RunResult) {
    for id in reached {
        result.reached.insert(*id, reaching_tests(reach, *id));
        result.reached_files.insert(*id, reaching_files(reach, *id));
    }
}

/// What a test that needs a pack to itself costs on top of its own time.
const NEEDS_A_PACK: Duration = Duration::from_secs(2);

/// The most that one more pack counts for, and what it counts for when the
/// runner does not tell: about what a warm Vitest run takes to load its files.
const ONE_MORE_PACK: Duration = Duration::from_millis(500);

/// Up to `count` tests per mutant that it has not `tried`, or one more than it
/// has: the cheapest,
/// where a test costs its time plus one more run for every mutant it already
/// carries (each one needs a pack of its own). The test that killed the mutant
/// in an earlier run goes before them. Where mutants share a test's fixtures,
/// `alone` names the tests that cannot: the others only cost their time again.
/// `homes` says what a test brings along (see [`Reach::cost_of_homes`]).
fn next_tests(
    mutants: &[usize],
    reach: &Reach,
    tried: &HashMap<usize, BTreeSet<String>>,
    count: usize,
    alone: Option<&BTreeSet<String>>,
    homes: &HashMap<&String, Duration>,
) -> HashMap<usize, BTreeSet<String>> {
    let none = BTreeSet::new();
    let untried = |id: &usize| -> Vec<&String> {
        let tried = tried.get(id).unwrap_or(&none);
        reach.by_mutant.get(id).map_or(Vec::new(), |tests| {
            tests.iter().filter(|t| !tried.contains(*t)).collect()
        })
    };
    let mut order: Vec<(usize, Vec<&String>)> = mutants
        .iter()
        .map(|id| (*id, untried(id)))
        .filter(|(_, tests)| !tests.is_empty())
        .collect();
    order.sort_by_key(|(id, tests)| (tests.len(), *id));
    let mut load: HashMap<&String, u32> = HashMap::new();
    let mut by_mutant = HashMap::new();
    for (id, tests) in order {
        let cost = |t: &String| {
            let time = reach.times.get(t).copied().unwrap_or_default();
            let shared = alone.is_some_and(|alone| !alone.contains(t));
            // Where a test can repeat, the runner uses up what it left behind.
            let queues = if reach.queuing.contains(t) && !reach.again.contains_key(t) {
                NEEDS_A_PACK
            } else {
                Duration::ZERO
            };
            let again = match reach.again.get(t) {
                _ if shared => attempts::one_more(t, reach),
                Some(again) => *again,
                None => ONE_MORE_PACK,
            };
            let more = again.min(ONE_MORE_PACK) * load.get(t).copied().unwrap_or(0);
            let brings = reach.home.get(t).and_then(|home| homes.get(home));
            let brings = brings.copied().unwrap_or_default();
            (
                reach.first.get(&id) != Some(t),
                time + queues + more + brings,
            )
        };
        let most = count.max(tried.get(&id).map_or(0, BTreeSet::len) + 1);
        let chosen = cheapest(tests, most, cost);
        for test in &chosen {
            *load.entry(*test).or_default() += 1;
        }
        by_mutant.insert(id, chosen.into_iter().cloned().collect::<BTreeSet<_>>());
    }
    by_mutant
}

/// The `most` tests with the lowest cost, the first ones of an equal cost.
fn cheapest<C: Ord>(tests: Vec<&String>, most: usize, cost: impl Fn(&String) -> C) -> Vec<&String> {
    if tests.len() <= most {
        return tests;
    }
    let costs = tests.iter().enumerate().map(|(place, t)| (cost(t), place));
    let mut costs: Vec<(C, usize)> = costs.collect();
    costs.select_nth_unstable(most);
    costs[..most]
        .iter()
        .map(|(_, place)| tests[*place])
        .collect()
}

/// Up to three tests that reach `mutant`, with their files: where a test
/// that notices it would go.
fn reaching_tests(reach: &Reach, mutant: usize) -> Vec<String> {
    let mut found: Vec<String> = reach
        .by_mutant
        .get(&mutant)
        .into_iter()
        .flatten()
        .take(3)
        .map(|test| match reach.files.get(test).and_then(|f| f.first()) {
            Some(file) => format!("{test} ({file})"),
            None => test.clone(),
        })
        .collect();
    if reach.outside.contains(&mutant) {
        found.push(OUTSIDE.to_string());
    }
    found
}

/// What reaches a mutant that runs outside any test.
const OUTSIDE: &str =
    "setup outside any test (static constructor, field initializer or module load), so every test runs it";

/// The files of the tests that reach `mutant`.
fn reaching_files(reach: &Reach, mutant: usize) -> BTreeSet<String> {
    reach
        .by_mutant
        .get(&mutant)
        .into_iter()
        .flatten()
        .filter_map(|test| reach.files.get(test))
        .flatten()
        .cloned()
        .collect()
}

/// A mutant that runs alone.
#[derive(Debug, Clone, Copy)]
struct Solo {
    id: usize,
    /// In a new process with the mutant on from the start.
    fresh: bool,
    /// Its test did not end in a pack, with a processor free all along.
    stuck: bool,
}

impl Solo {
    fn fresh(id: usize) -> Solo {
        Solo {
            id,
            fresh: true,
            stuck: false,
        }
    }
}

/// Runs packs and solo runs in parallel, within the budget.
struct Runner<'a> {
    engine: &'a dyn Engine,
    reach: &'a Reach,
    budget: Budget,
    timeouts: Timeouts,
    /// How many solo runs go on at once.
    places: usize,
    meter: &'a Meter,
    done: std::sync::atomic::AtomicUsize,
    again: std::sync::atomic::AtomicUsize,
}

impl<'a> Runner<'a> {
    fn new(engine: &'a dyn Engine, reach: &'a Reach, options: &'a Options) -> Runner<'a> {
        Runner {
            engine,
            reach,
            budget: options.budget,
            timeouts: options.timeouts,
            places: options.jobs.max(1),
            meter: &options.meter,
            done: std::sync::atomic::AtomicUsize::new(0),
            again: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn pack(&self, pack: &Pack, tag: &str, heard: &Heard) -> Result<Ran<PackRun>, String> {
        let tests: BTreeSet<String> = pack.plan.iter().map(|(t, _)| t.clone()).collect();
        // A test whose first attempt fails runs twice more.
        let checks = match self.engine.repeats_tests() {
            true => tests
                .iter()
                .map(|t| attempts::one_more(t, self.reach))
                .sum(),
            false => Duration::ZERO,
        };
        self.within_budget(
            self.timeouts
                .limit_in(self.reach, Some(&tests), self.engine.whole_files().as_ref())
                + (pack.repeats + checks).mul_f64(self.timeouts.factor),
            |limit| {
                self.engine
                    .pack_telling(pack, self.reach, limit, tag, heard)
            },
            |run| run.as_ref().is_none_or(|r| r.timed_out),
        )
    }

    /// A mutant's solo run and the tag of its last attempt.
    fn solo(&self, solo: Solo) -> (Result<Ran<SoloRun>, String>, String) {
        let Solo { id, fresh, stuck } = solo;
        let limit = self.timeouts.limit_alone(self.reach, id);
        let solo = |limit: Duration, tag: &str| {
            self.within_budget(
                limit,
                |limit| self.engine.solo(id, self.reach, fresh, limit, tag),
                |run| run.0 == TestRun::TimedOut,
            )
        };
        let tag = format!("s{id}{}", if fresh { "-fresh" } else { "" });
        self.confirmed(limit, tag, stuck, solo)
    }

    /// Each of the solo runs, told to `done` as it ends. The longest starts
    /// first: started last, it would be all that is left to wait for.
    fn solos(
        &self,
        solos: &[Solo],
        mut done: impl FnMut(usize, Result<Ran<SoloRun>, String>, String),
    ) {
        let mut solos = solos.to_vec();
        let takes = |solo: &Solo| self.timeouts.limit_alone(self.reach, solo.id);
        solos.sort_by_cached_key(|solo| std::cmp::Reverse(takes(solo)));
        let next = std::sync::atomic::AtomicUsize::new(0);
        let (sender, runs) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let (solos, next) = (&solos, &next);
            for _ in 0..self.places.min(solos.len()) {
                let sender = sender.clone();
                scope.spawn(move || loop {
                    let turn = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(&solo) = solos.get(turn) else {
                        return;
                    };
                    let (run, tag) = self.solo(solo);
                    // Nobody listens any more only when the receiver panicked.
                    let _ = sender.send((solo.id, run, tag));
                });
            }
            drop(sender);
            for (id, run, tag) in runs {
                done(id, run, tag);
            }
        });
    }

    /// A solo run and the tag of its last attempt. A busy machine makes slow
    /// runs, not endless ones: a timeout counts only when a run with four
    /// times the time (and at least 30 s more) also times out. (A run's
    /// processor time cannot tell the two apart: parallel tests, JIT and GC
    /// use processor time on many threads.) A run that had a processor free
    /// for longer than its tests take was not held back by the machine: the
    /// same limit once more settles it, as a file, a lock or a database may
    /// have been slow just then. Not when the mutant was `stuck` in a pack
    /// before: this was the second time. When a processor was free for a
    /// part of that, the machine may be quieter by now: the same limit again
    /// can settle that too.
    fn confirmed(
        &self,
        limit: Duration,
        mut tag: String,
        mut stuck: bool,
        solo: impl Fn(Duration, &str) -> Result<Ran<SoloRun>, String>,
    ) -> (Result<Ran<SoloRun>, String>, String) {
        let mut run = solo(limit, &tag);
        let longer = (limit * 4).max(limit + Duration::from_secs(30));
        for (more, name) in [(limit, "-again"), (longer, "-longer")] {
            let Some(free) = self.unsettled(&run, limit, &mut stuck) else {
                break;
            };
            if free > 0 || more > limit {
                self.again
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                tag.push_str(name);
                run = solo(more, &tag);
            }
        }
        (run, tag)
    }

    /// For a run that timed out and does not settle it: for how much of it, in
    /// percent, a processor was free. The second time the machine cannot be
    /// the reason (`stuck` the first time) settles it.
    fn unsettled(
        &self,
        run: &Result<Ran<SoloRun>, String>,
        limit: Duration,
        stuck: &mut bool,
    ) -> Option<u8> {
        let Ok(Ran::Done((TestRun::TimedOut, results))) = run else {
            return None;
        };
        let endless = self.timeouts.is_endless(limit, results.free);
        let before = std::mem::replace(stuck, *stuck || endless);
        (!(before && endless)).then_some(results.free)
    }

    /// Starts `run` only while there is budget left, and drops its result
    /// when the budget, not the mutant, stopped it.
    fn within_budget<T>(
        &self,
        limit: Duration,
        run: impl FnOnce(Duration) -> Result<T, String>,
        timed_out: impl Fn(&T) -> bool,
    ) -> Result<Ran<T>, String> {
        if self.budget.spent() {
            return Ok(Ran::Skipped);
        }
        let going = self.meter.run();
        let ran = run(self.budget.limit(limit))?;
        drop(going);
        self.done.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if timed_out(&ran) && self.budget.spent() {
            return Ok(Ran::Skipped);
        }
        Ok(Ran::Done(ran))
    }

    /// How many runs were started, and how many of them were second runs
    /// after a timeout.
    fn finish(self) -> (usize, usize) {
        (self.done.into_inner(), self.again.into_inner())
    }
}

/// Packs mutants with their `planned` tests so that within a pack no test
/// carries two mutants, filling the biggest mutants first. Where the runner
/// repeats tests, `repeating` names the ones that cannot: the others may carry
/// several mutants.
fn pack(
    mutants: &[usize],
    planned: &HashMap<usize, BTreeSet<String>>,
    reach: &Reach,
    room: attempts::Room,
    repeating: Option<&BTreeSet<String>>,
) -> Vec<Pack> {
    let mut ordered = mutants.to_vec();
    ordered.sort_by_key(|id| std::cmp::Reverse(planned[id].len()));
    let leaky = reach.leaky(repeating);
    let mut packs: Vec<Pack> = Vec::new();
    for id in ordered {
        let tests = &planned[&id];
        let fits = |p: &&mut Pack| {
            room.holds(p, tests, reach)
                && match repeating {
                    Some(single) => attempts::fits(p, tests, reach, single, room),
                    None => tests.iter().all(|t| !p.used.contains_key(t)),
                }
                && keeps_leaks_out(p, tests, reach, &leaky)
        };
        let index = match packs.iter_mut().position(|p| fits(&p)) {
            Some(index) => index,
            None => {
                packs.push(Pack::default());
                packs.len() - 1
            }
        };
        place(&mut packs[index], id, tests, reach);
    }
    packs
}

/// Whether `tests` can join `pack` without a test that can leave state behind
/// running next to another mutated test of its home.
fn keeps_leaks_out(
    pack: &Pack,
    tests: &BTreeSet<String>,
    reach: &Reach,
    leaky: &BTreeSet<&String>,
) -> bool {
    if leaky.is_empty() {
        return true;
    }
    tests.iter().all(|test| {
        let home = reach.home.get(test);
        let mut neighbours = pack.used.keys().filter(|u| reach.home.get(*u) == home);
        if leaky.contains(test) {
            neighbours.next().is_none()
        } else {
            !neighbours.any(|u| leaky.contains(u))
        }
    })
}

fn place(pack: &mut Pack, id: usize, tests: &BTreeSet<String>, reach: &Reach) {
    pack.mutants.push(id);
    pack.work += pack.more_work(tests, reach);
    for test in tests {
        let home = attempts::home_of(test, reach).to_string();
        let home = pack.homes.entry(home).or_default();
        let mutants = pack.used.entry(test.clone()).or_default();
        *mutants += 1;
        if *mutants > 1 {
            pack.repeats += attempts::one_more(test, reach);
            *home += attempts::one_more(test, reach);
        }
        pack.plan.push((test.clone(), id));
    }
}

/// Records which of a pack's `mutants` it killed, with their killing tests; the rest
/// passed their planned tests, could not be decided (a test did not
/// report, or the run timed out), or need a fresh process (their only
/// kills are polluted, or their mutant never took effect in a planned
/// test).
fn resolve(
    mutants: &[usize],
    planned: &BTreeMap<usize, BTreeSet<String>>,
    run: &PackRun,
    outcomes: &mut HashMap<usize, Outcome>,
    killers: &mut HashMap<usize, Vec<String>>,
) -> Resolved {
    let Some(results) = run else {
        return Resolved {
            undecided: mutants.to_vec(),
            ..Resolved::default()
        };
    };
    let attempts = results.attempts.as_ref();
    let mut found = Resolved {
        leaking: attempts.map_or_else(BTreeSet::new, |a| a.leaking.clone()),
        ..Resolved::default()
    };
    for &id in mutants {
        match pack_verdict(&planned[&id], id, results) {
            PackVerdict::Decided(outcome, killed_by) => {
                outcomes.insert(id, outcome);
                killers.insert(id, killed_by);
            }
            PackVerdict::Fresh => found.fresh.push(id),
            PackVerdict::CutShort(ran) => found.cut_short.push((id, ran)),
            PackVerdict::Undecided => found.undecided.push(id),
            PackVerdict::Passed => found.passed.push(id),
        }
    }
    found
}

/// What a pack's run says about one of its mutants.
enum PackVerdict {
    /// The outcome, and the tests that killed it.
    Decided(Outcome, Vec<String>),
    /// Only a fresh process can tell.
    Fresh,
    /// The run stopped before these tests' mutant was done: they did run.
    CutShort(BTreeSet<String>),
    Undecided,
    Passed,
}

fn pack_verdict(tests: &BTreeSet<String>, id: usize, results: &TestResults) -> PackVerdict {
    if results.endless(tests, id) {
        return PackVerdict::Decided(Outcome::Timeout, Vec::new());
    }
    // A failing test kills the mutant whatever the others do, so a run
    // may skip a killed mutant's other tests.
    let failed: Vec<&String> = tests
        .iter()
        .filter(|t| results.passed(t, id) == Some(false))
        .collect();
    let real: Vec<String> = failed
        .iter()
        .filter(|t| !results.polluted(t, id))
        .map(|t| t.to_string())
        .collect();
    if !real.is_empty() {
        return PackVerdict::Decided(Outcome::Killed, real);
    }
    if !failed.is_empty() {
        return PackVerdict::Fresh;
    }
    if tests.iter().any(|t| results.passed(t, id).is_none()) {
        return unreported(tests, id, results);
    }
    if tests.iter().any(|t| !results.activated(t, id)) {
        return PackVerdict::Fresh;
    }
    PackVerdict::Passed
}

/// A mutant some of whose tests never reported.
fn unreported(tests: &BTreeSet<String>, id: usize, results: &TestResults) -> PackVerdict {
    if tests.iter().any(|t| results.stopped_in(t, id)) {
        return PackVerdict::Undecided;
    }
    PackVerdict::CutShort(
        tests
            .iter()
            .filter(|t| results.passed(t, id).is_some() && results.activated(t, id))
            .cloned()
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::queue::run as packed;
    use super::*;

    /// The packs of `mutants` with every test that reaches them, and the
    /// mutants that run alone.
    fn pack(
        mutants: &[usize],
        reach: &Reach,
        max_tests: usize,
        repeating: Option<&BTreeSet<String>>,
    ) -> (Vec<Pack>, Vec<usize>) {
        let (alone, packed): (Vec<usize>, Vec<usize>) =
            mutants.iter().partition(|id| reach.outside.contains(id));
        let room = attempts::Room {
            tests: max_tests,
            processes: None,
        };
        let packs = super::pack(&packed, &reach.by_mutant, reach, room, repeating);
        (packs, alone)
    }

    /// What `run` says about `pack`, whose plan is every test that reaches it.
    fn resolve(
        pack: &Pack,
        reach: &Reach,
        run: &PackRun,
        outcomes: &mut HashMap<usize, Outcome>,
        killers: &mut HashMap<usize, Vec<String>>,
    ) -> Resolved {
        let tests = reach.by_mutant.clone().into_iter().collect();
        super::resolve(&pack.mutants, &tests, run, outcomes, killers)
    }

    fn reach(entries: &[(usize, &[&str])]) -> Reach {
        Reach {
            by_mutant: entries
                .iter()
                .map(|(id, tests)| (*id, tests.iter().map(|t| t.to_string()).collect()))
                .collect(),
            ..Reach::default()
        }
    }

    /// Options for a run in `root`, with every default.
    pub fn options(root: &std::path::Path) -> Options {
        Options {
            root: root.to_path_buf(),
            jobs: 1,
            use_cache: false,
            cache_dir: root.join(".cache"),
            tests: TestSelection::default(),
            sandbox: SandboxMode::Closure,
            sandbox_dir: None,
            budget: Budget::default(),
            timeouts: Timeouts::default(),
            build_jobs: None,
            low_priority: false,
            rerun_survivors: false,
            no_mix: false,
            cached_only: false,
            meter: Meter::default(),
        }
    }

    pub fn set(tests: &[&str]) -> BTreeSet<String> {
        tests.iter().map(|t| t.to_string()).collect()
    }

    /// A pack stopped at its time limit: the mutant whose test was running
    /// gets a solo run, a mutant whose tests had not started goes back in
    /// the packs with what it already passed, and what was decided stands.
    #[test]
    fn a_test_stored_under_both_spellings_counts_once() {
        let tests: BTreeSet<String> = ["a > b", "a b", "plain", "c > d", "c d"]
            .map(String::from)
            .into();
        assert_eq!(one_spelling(&tests), ["a > b", "c > d", "plain"]);
    }

    #[test]
    fn a_survivors_line_tells_which_tests_ran() {
        let source = "export const on = (a: number) => a > 1;\n";
        let mut mutants =
            dog_food_core::mutate::mutants(source, dog_food_core::Language::TypeScript).unwrap();
        mutants.retain(|m| m.replacement == ">=");
        let mutant = dog_food_core::Mutant {
            id: 7,
            ..mutants.remove(0)
        };
        let file = FileMutants {
            relative: PathBuf::from("src").join("on.ts"),
            source: source.into(),
            mutants: Vec::new(),
            functions: Vec::new(),
        };
        let mut reach = reach(&[(7, &["s > a", "s a", "late"])]);
        for test in ["s > a", "s a", "other"] {
            reach.home.insert(test.into(), "on.test.ts".into());
        }
        let ran = set(&["s > a", "s a", "other"]);
        assert_eq!(
            survivor_line(&file, &mutant, Some(&ran), &reach),
            "mutant 7 src/on.ts:1:36 \">\" -> \">=\" (relational): 2 tests ran and passed, in on.test.ts; of those that reach it: s > a; did not run: late"
        );
        let line = survivor_line(&file, &mutant, None, &reach);
        assert!(line.contains("no run"), "{line}");
        let many: Vec<String> = (0..60).map(|n| n.to_string()).collect();
        let shown = some_of(&many.iter().collect::<Vec<_>>());
        assert!(shown.ends_with("49 and 10 more"), "{shown}");
    }

    #[test]
    fn a_timed_out_pack_keeps_what_it_reported() {
        let reach = reach(&[
            (1, &["Passed", "Later"]),
            (2, &["Hangs"]),
            (3, &["Failed"]),
            (4, &["Whole"]),
        ]);
        let mut pack = Pack::default();
        for id in [1, 2, 3, 4] {
            place(&mut pack, id, &reach.by_mutant[&id], &reach);
        }
        let outcome = [("Passed", true), ("Failed", false), ("Whole", true)]
            .map(|(test, passed)| (test.to_string(), passed));
        let run = Some(TestResults {
            timed_out: true,
            running: set(&["Hangs"]),
            ..TestResults::of(outcome.into())
        });
        let mut outcomes = HashMap::new();
        let mut killers = HashMap::new();
        let found = resolve(&pack, &reach, &run, &mut outcomes, &mut killers);
        assert_eq!(found.undecided, [2]);
        assert_eq!(found.passed, [4]);
        assert_eq!(found.cut_short, [(1, set(&["Passed"]))]);
        assert_eq!(outcomes[&3], Outcome::Killed);
        assert!(found.fresh.is_empty());
    }

    /// With nothing said about what was running, nothing can be kept apart.
    #[test]
    fn a_timed_out_pack_that_names_no_running_test_decides_only_what_finished() {
        let reach = reach(&[(1, &["A"]), (2, &["B"])]);
        let mut pack = Pack::default();
        for id in [1, 2] {
            place(&mut pack, id, &reach.by_mutant[&id], &reach);
        }
        let mut outcomes = HashMap::new();
        let found = resolve(&pack, &reach, &None, &mut outcomes, &mut HashMap::new());
        assert_eq!(found.undecided, [1, 2]);
        assert!(found.cut_short.is_empty());
    }

    #[test]
    fn tests_failing_without_mutants_decide_nothing() {
        let failing = set(&["Broken"]);
        let results = |broken: bool, other: bool| -> SoloRun {
            let tests = [("Broken".to_string(), broken), ("Other".to_string(), other)];
            (TestRun::Failed, TestResults::of(tests.into()))
        };
        assert_eq!(
            solo_outcome(&results(false, true), &failing, None),
            Verdict::Decided(Outcome::Survived, vec![])
        );
        assert_eq!(
            solo_outcome(&results(false, false), &failing, None),
            Verdict::Decided(Outcome::Killed, vec!["Other".to_string()])
        );

        let mut reach = reach(&[(0, &["Broken"]), (1, &["Broken", "Other"])]);
        reach.failing = failing;
        reach.set_aside_failing();
        assert!(!reach.by_mutant.contains_key(&0));
        assert_eq!(reach.by_mutant[&1].len(), 1);
    }

    #[test]
    fn a_run_that_crashed_before_its_tests_reported_is_a_runtime_error() {
        let none = BTreeSet::new();
        let outcome = |run: &SoloRun| match solo_outcome(run, &none, None) {
            Verdict::Decided(outcome, _) => outcome,
            Verdict::Fresh => panic!("decided"),
        };
        let one = |test: &str, passed: bool| TestResults::of([(test.to_string(), passed)].into());
        assert_eq!(
            outcome(&(TestRun::Failed, TestResults::default())),
            Outcome::RuntimeError
        );
        // The host said it crashed, with one test reported first.
        let partial: SoloRun = (TestRun::Crashed, one("A", true));
        assert_eq!(outcome(&partial), Outcome::RuntimeError);
        // A failing test counts even in a crashed run; the kill is flagged
        // by `solo_result`, from the same status.
        let killed: SoloRun = (TestRun::Crashed, one("A", false));
        assert_eq!(outcome(&killed), Outcome::Killed);
        assert!(crashed(killed.0, &killed.1));
        // A failed run with a test missing is not a crash by itself: a worker
        // skips a killed mutant's other tests.
        let skipped: SoloRun = (TestRun::Failed, one("A", true));
        assert!(!crashed(skipped.0, &skipped.1));
        assert_eq!(outcome(&skipped), Outcome::Survived);
        let timed_out: SoloRun = (TestRun::TimedOut, TestResults::default());
        assert_eq!(outcome(&timed_out), Outcome::Timeout);
        assert!(!Outcome::RuntimeError.counts() && Outcome::NoCoverage.counts());
    }

    #[test]
    fn a_polluted_kill_or_an_inert_mutant_needs_a_fresh_process() {
        let none = BTreeSet::new();
        let planned = set(&["A", "B"]);
        // The kill check pinned the only failure on the process.
        let mut polluted =
            TestResults::of([("A".to_string(), false), ("B".to_string(), true)].into());
        polluted.polluted.insert("A".into());
        assert_eq!(
            solo_outcome(
                &(TestRun::Failed, polluted.clone()),
                &none,
                Some((&planned, 7))
            ),
            Verdict::Fresh
        );
        // Another failure that is the mutant's own still kills it.
        polluted.outcome.insert("B".into(), false);
        assert_eq!(
            solo_outcome(&(TestRun::Failed, polluted), &none, Some((&planned, 7))),
            Verdict::Decided(Outcome::Killed, vec!["B".into()])
        );
        // Every test passed, but the mutant never took effect in B.
        let mut inert = TestResults::of([("A".to_string(), true), ("B".to_string(), true)].into());
        inert.activated = Some([("A".to_string(), 7)].into());
        assert_eq!(
            solo_outcome(
                &(TestRun::Passed, inert.clone()),
                &none,
                Some((&planned, 7))
            ),
            Verdict::Fresh
        );
        // It took effect in both: a survivor. A run that cannot tell is trusted.
        inert.activated = Some([("A".to_string(), 7), ("B".to_string(), 7)].into());
        assert_eq!(
            solo_outcome(
                &(TestRun::Passed, inert.clone()),
                &none,
                Some((&planned, 7))
            ),
            Verdict::Decided(Outcome::Survived, vec![])
        );
        inert.activated = None;
        assert_eq!(
            solo_outcome(&(TestRun::Passed, inert), &none, Some((&planned, 7))),
            Verdict::Decided(Outcome::Survived, vec![])
        );
    }

    #[test]
    fn a_mutant_stopped_in_a_loop_is_a_timeout_whatever_its_test_reported() {
        let reach = reach(&[(0, &["A"]), (1, &["B"]), (2, &["C"])]);
        let (packs, _) = pack(&[0, 1, 2], &reach, 100, None);
        // A caught what stopped it and passed; C fails without its mutant too.
        let mut results = TestResults::of(
            [("A", true), ("B", false), ("C", false)]
                .map(|(t, p)| (t.to_string(), p))
                .into(),
        );
        results.endless = [("A", 0), ("B", 1), ("C", 2)]
            .map(|(t, id)| (t.to_string(), id))
            .into();
        results.polluted.insert("C".into());
        results.activated = Some(results.endless.clone());
        let solo: SoloRun = (TestRun::Failed, results.clone());
        let mut outcomes = HashMap::new();
        let mut killers = HashMap::new();
        let found = resolve(
            &packs[0],
            &reach,
            &Some(results),
            &mut outcomes,
            &mut killers,
        );
        assert_eq!(
            outcomes,
            [(0, Outcome::Timeout), (1, Outcome::Timeout)].into()
        );
        assert_eq!(found.fresh, [2]);
        let (a, c) = (set(&["A"]), set(&["C"]));
        let none = BTreeSet::new();
        assert_eq!(
            solo_outcome(&solo, &none, Some((&a, 0))),
            Verdict::Decided(Outcome::Timeout, vec![])
        );
        assert_ne!(
            solo_outcome(&solo, &none, Some((&c, 2))),
            Verdict::Decided(Outcome::Timeout, vec![])
        );
    }

    #[test]
    fn a_pack_sends_polluted_kills_and_inert_mutants_to_a_fresh_process() {
        let reach = reach(&[(0, &["A"]), (1, &["B"]), (2, &["C"]), (3, &["D"])]);
        let (packs, _) = pack(&[0, 1, 2, 3], &reach, 100, None);
        let mut results = TestResults::of(
            [("A", false), ("B", false), ("C", true), ("D", true)]
                .iter()
                .map(|(t, p)| (t.to_string(), *p))
                .collect(),
        );
        results.polluted.insert("B".into());
        results.activated = Some([("A".to_string(), 0), ("C".to_string(), 2)].into());
        let mut outcomes = HashMap::new();
        let mut killers = HashMap::new();
        let found = resolve(
            &packs[0],
            &reach,
            &Some(results),
            &mut outcomes,
            &mut killers,
        );
        assert_eq!(outcomes[&0], Outcome::Killed);
        assert!(!outcomes.contains_key(&1), "polluted: not a kill");
        assert_eq!(
            found,
            Resolved {
                passed: vec![2],
                undecided: vec![],
                fresh: vec![1, 3],
                ..Resolved::default()
            }
        );
    }

    #[test]
    fn a_solo_run_that_cannot_be_trusted_runs_once_more_in_a_fresh_process() {
        let fake = Fake {
            pack: Box::new(|_| Ok(None)),
            solo: Box::new(|mutant| {
                let mut results = passed(&["A"]);
                if mutant == 1 {
                    // Warm: A fails, but fails without the mutant too.
                    results.outcome.insert("A".into(), false);
                    results.polluted.insert("A".into());
                }
                Ok((TestRun::Failed, results))
            }),
            calls: std::sync::Mutex::new(Vec::new()),
            stateful: Vec::new(),
        };
        let reach = timed_reach(&[(1, &["A"]), (2, &["A"])]);
        let mut result = RunResult::default();
        test_mutants(
            &fake,
            &[1, 2],
            &reach,
            &options(std::path::Path::new(".")),
            &mut result,
            &mut |_, _| {},
        )
        .unwrap();
        // The fake's fresh run reports the same polluted failure, which a
        // fresh process never does: there it is the mutant's, so a kill.
        assert_eq!(result.outcomes[&2], Outcome::Survived);
        let calls = fake.calls();
        assert!(calls.contains(&"s1 mutant 1".to_string()), "{calls:?}");
        assert!(
            calls.contains(&"s1-fresh mutant 1 fresh".to_string()),
            "{calls:?}"
        );
        assert!(
            !calls.contains(&"s2-fresh mutant 2 fresh".to_string()),
            "{calls:?}"
        );
    }

    type PackScript = Box<dyn Fn(&Pack) -> Result<PackRun, String> + Send + Sync>;
    type SoloScript = Box<dyn Fn(usize) -> Result<SoloRun, String> + Send + Sync>;

    /// An engine whose packs and solo runs are scripted.
    pub struct Fake {
        pub pack: PackScript,
        pub solo: SoloScript,
        pub calls: std::sync::Mutex<Vec<String>>,
        /// The mutants in code that keeps state between runs.
        pub stateful: Vec<usize>,
    }

    impl Fake {
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl Engine for Fake {
        fn build(&self, _: Round, _: Budget) -> Result<(), BuildError> {
            Ok(())
        }
        fn locate(&self, _: &[FileMutants], _: &[String]) -> exec::Located {
            exec::Located::default()
        }
        fn reach(&self, _: Budget) -> Result<Option<Reach>, String> {
            Ok(None)
        }
        fn pack(&self, pack: &Pack, _: &Reach, _: Duration, tag: &str) -> Result<PackRun, String> {
            let tests: Vec<&str> = pack.plan.iter().map(|(t, _)| t.as_str()).collect();
            self.calls
                .lock()
                .unwrap()
                .push(format!("{tag} {}", tests.join(",")));
            (self.pack)(pack)
        }
        fn solo(
            &self,
            mutant: usize,
            _: &Reach,
            fresh: bool,
            _: Duration,
            tag: &str,
        ) -> Result<SoloRun, String> {
            self.calls.lock().unwrap().push(format!(
                "{tag} mutant {mutant}{}",
                if fresh { " fresh" } else { "" }
            ));
            (self.solo)(mutant)
        }
        fn keeps_state(&self, mutant: usize) -> bool {
            self.stateful.contains(&mutant)
        }
        fn shares_fixtures(&self, reach: &Reach) -> Option<BTreeSet<String>> {
            reach.without_slow_fixtures()
        }
        fn test_projects(&self) -> Vec<String> {
            Vec::new()
        }
    }

    pub fn passed(tests: &[&str]) -> TestResults {
        TestResults::of(tests.iter().map(|t| (t.to_string(), true)).collect())
    }

    /// A reach where test `A` is the quickest, then `B`, then `C`.
    pub fn timed_reach(entries: &[(usize, &[&str])]) -> Reach {
        let mut reach = reach(entries);
        for (i, test) in ["A", "B", "C", "D"].iter().enumerate() {
            reach
                .times
                .insert(test.to_string(), Duration::from_millis(10 * (i as u64 + 1)));
        }
        reach
    }

    #[test]
    fn a_stopped_run_is_endless_when_a_processor_was_free_for_longer_than_it_needs() {
        let timeouts = Timeouts::default();
        let s = Duration::from_secs;
        // Tests of no time: the limit is the extra 5 s.
        assert!(timeouts.is_endless(s(5), 25));
        assert!(!timeouts.is_endless(s(5), 24));
        // Tests of 60 s, with a limit of 95 s: held back for half of it, they
        // would not have ended either.
        assert!(!timeouts.is_endless(s(95), 50));
        assert!(timeouts.is_endless(s(95), 70));
        assert!(!timeouts.is_endless(Duration::ZERO, 0), "nothing is known");
        let none = Timeouts {
            factor: 1.0,
            extra: Duration::ZERO,
        };
        assert!(!none.is_endless(s(5), 99));
    }

    #[test]
    fn a_timeout_counts_once_a_second_run_timed_out_too() {
        for (free, runs) in [(100, 2), (0, 2), (10, 3)] {
            let fake = Fake {
                pack: Box::new(|_| Ok(None)),
                solo: Box::new(move |_| {
                    let results = TestResults {
                        free,
                        ..TestResults::default()
                    };
                    Ok((TestRun::TimedOut, results))
                }),
                calls: std::sync::Mutex::new(Vec::new()),
                stateful: Vec::new(),
            };
            let reach = timed_reach(&[(4, &["A"])]);
            let options = options(std::path::Path::new("."));
            let mut result = RunResult::default();
            test_mutants(&fake, &[4], &reach, &options, &mut result, &mut |_, _| {}).unwrap();
            let calls = fake.calls.lock().unwrap();
            let solos = calls.iter().filter(|c| c.starts_with("s4")).count();
            assert_eq!(solos, runs, "{calls:?}");
            assert_eq!(result.outcomes[&4], Outcome::Timeout);
            assert_eq!(result.retries, runs - 1);
        }
    }

    #[test]
    fn an_unsteady_test_is_named_once() {
        let tests = ["a > b", "a b", "alone"].map(String::from);
        let note = unsteady_note(&tests.into()).unwrap();
        assert!(note.starts_with("2 tests"), "{note}");
        assert!(note.ends_with(r#"["a > b", "alone"]"#), "{note}");
        assert_eq!(unsteady_note(&BTreeSet::new()), None);
    }

    #[test]
    fn a_mutant_stuck_in_a_pack_needs_one_more_timeout() {
        // With no processor free, or in a fresh process that may only have
        // been slow to start, the longer run still has to agree.
        for (free, runs) in [(100, 1), (0, 2), (10, 3)] {
            let fake = Fake {
                pack: Box::new(|_| Ok(None)),
                solo: Box::new(move |_| {
                    let results = TestResults {
                        free,
                        ..TestResults::default()
                    };
                    Ok((TestRun::TimedOut, results))
                }),
                calls: std::sync::Mutex::new(Vec::new()),
                stateful: Vec::new(),
            };
            let reach = timed_reach(&[(4, &["A"])]);
            let options = options(std::path::Path::new("."));
            let runner = Runner::new(&fake, &reach, &options);
            let solo = Solo {
                id: 4,
                fresh: false,
                stuck: true,
            };
            let (run, _) = runner.solo(solo);
            assert!(matches!(run, Ok(Ran::Done((TestRun::TimedOut, _)))));
            assert_eq!(runner.finish(), (runs, runs - 1));
        }
    }

    #[test]
    fn a_mutant_that_was_slow_once_is_not_a_timeout() {
        let slow = std::sync::atomic::AtomicBool::new(true);
        let fake = Fake {
            pack: Box::new(|_| Ok(None)),
            solo: Box::new(move |_| {
                let first = slow.swap(false, std::sync::atomic::Ordering::Relaxed);
                let results = TestResults {
                    free: 100,
                    ..passed(&["A"])
                };
                let status = if first {
                    TestRun::TimedOut
                } else {
                    TestRun::Passed
                };
                Ok((status, results))
            }),
            calls: std::sync::Mutex::new(Vec::new()),
            stateful: Vec::new(),
        };
        let reach = timed_reach(&[(4, &["A"])]);
        let options = options(std::path::Path::new("."));
        let mut result = RunResult::default();
        test_mutants(&fake, &[4], &reach, &options, &mut result, &mut |_, _| {}).unwrap();
        assert_eq!(result.outcomes[&4], Outcome::Survived);
        assert_eq!(result.retries, 1);
    }

    #[test]
    fn a_mutant_a_pack_could_not_decide_runs_solo_once_and_is_not_a_survivor() {
        // Round 1 (test A) passes; round 2 (B and C) times out.
        let fake = Fake {
            pack: Box::new(|pack| {
                let only_a = pack.plan.iter().all(|(t, _)| t == "A");
                Ok(only_a.then(|| passed(&["A"])))
            }),
            solo: Box::new(|_| Ok((TestRun::Passed, passed(&["A", "B", "C"])))),
            calls: std::sync::Mutex::new(Vec::new()),
            stateful: Vec::new(),
        };
        let reach = timed_reach(&[(4, &["A", "B", "C"])]);
        let options = options(std::path::Path::new("."));
        let mut result = RunResult::default();
        let mut killers = HashMap::new();
        let packed = packed(
            &fake,
            &[4],
            &reach,
            &options,
            &mut result,
            &mut killers,
            &mut |_, _| {},
        )
        .unwrap();
        // One run alone, which decides it, and no pack after the one that timed out.
        assert_eq!(fake.calls(), ["p0 A", "p0 B,C", "s4 mutant 4"]);
        assert!(packed.solo.is_empty());
        assert_eq!(packed.tried[&4], set(&["A"]));
        assert_eq!(result.outcomes[&4], Outcome::Survived);
        assert!(killers[&4].is_empty());
    }

    #[test]
    fn every_decision_is_told_as_it_falls() {
        // Mutant 1 dies in its pack; 2 and 3 run alone, after the packs.
        let fake = Fake {
            pack: Box::new(|_| Ok(Some(TestResults::of([("A".to_string(), false)].into())))),
            solo: Box::new(|_| Ok((TestRun::Passed, passed(&["A"])))),
            calls: std::sync::Mutex::new(Vec::new()),
            stateful: Vec::new(),
        };
        let mut reach = timed_reach(&[(1, &["A"])]);
        reach.outside.extend([2, 3]);
        let mut options = options(std::path::Path::new("."));
        for no_mix in [false, true] {
            options.no_mix = no_mix;
            let mut told = Vec::new();
            let mut keep = |result: &RunResult, _: &Killers| told.push(result.outcomes.len());
            let mut result = RunResult::default();
            test_mutants(&fake, &[1, 2, 3], &reach, &options, &mut result, &mut keep).unwrap();
            told.dedup();
            assert!(told.ends_with(&[1, 2, 3]), "{told:?}");
        }
    }

    #[test]
    fn a_survivor_in_code_that_keeps_state_is_confirmed_in_a_fresh_process() {
        let fake = Fake {
            pack: Box::new(|pack| {
                let tests: Vec<&str> = pack.plan.iter().map(|(t, _)| t.as_str()).collect();
                Ok(Some(passed(&tests)))
            }),
            solo: Box::new(|_| {
                let failed = HashMap::from([("A".to_string(), false)]);
                Ok((TestRun::Failed, TestResults::of(failed)))
            }),
            calls: std::sync::Mutex::new(Vec::new()),
            stateful: vec![1],
        };
        // Both pass every test in warm processes; only 1 can hide there.
        let reach = timed_reach(&[(1, &["A"]), (2, &["B"])]);
        let mut result = RunResult::default();
        let options = options(std::path::Path::new("."));
        let killers = test_mutants(
            &fake,
            &[1, 2],
            &reach,
            &options,
            &mut result,
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(result.outcomes[&1], Outcome::Killed);
        assert_eq!(killers[&1], ["A"]);
        assert_eq!(result.outcomes[&2], Outcome::Survived);
        assert_eq!(fake.calls(), ["p0 A,B", "s1-fresh mutant 1 fresh"]);
    }

    /// What `fake` ran for mutants 1 and 2, with two places. Mutant 1 cannot
    /// share a pack with 2 at first: both have only the test `A` to begin with.
    fn calls_with_two_places(fake: &Fake, entries: &[(usize, &[&str])]) -> Packed {
        let reach = timed_reach(entries);
        let mut options = options(std::path::Path::new("."));
        options.jobs = 2;
        let ids: Vec<usize> = entries.iter().map(|(id, _)| *id).collect();
        let (mut result, mut killers) = (RunResult::default(), HashMap::new());
        packed(
            fake,
            &ids,
            &reach,
            &options,
            &mut result,
            &mut killers,
            &mut |_, _| {},
        )
        .unwrap()
    }

    #[test]
    fn a_slow_pack_does_not_hold_back_the_others() {
        // Mutant 1's test ends only once mutant 2 has been through all of its.
        let (sender, last_of_2) = std::sync::mpsc::channel();
        let last_of_2 = std::sync::Mutex::new(last_of_2);
        let waited = std::time::Duration::from_secs(20);
        let fake = Fake {
            pack: Box::new(move |pack| {
                let tests: Vec<&str> = pack.plan.iter().map(|(t, _)| t.as_str()).collect();
                if pack.mutants == [1] {
                    let ended = last_of_2.lock().unwrap().recv_timeout(waited);
                    ended.expect("mutant 2 goes on meanwhile");
                } else if tests.contains(&"C") {
                    sender.send(()).unwrap();
                }
                Ok(Some(passed(&tests)))
            }),
            solo: Box::new(|_| Ok((TestRun::Passed, TestResults::default()))),
            calls: std::sync::Mutex::new(Vec::new()),
            stateful: Vec::new(),
        };
        let left = calls_with_two_places(&fake, &[(1, &["A"]), (2, &["A", "B", "C"])]);
        assert!(left.solo.is_empty());
        assert_eq!(left.tried[&2], set(&["A", "B", "C"]));
    }

    #[test]
    fn a_run_alone_starts_while_a_pack_still_runs() {
        // Mutant 1's pack cannot say; mutant 2's ends only once 1 ran alone.
        let (sender, alone) = std::sync::mpsc::channel();
        let alone = std::sync::Mutex::new(alone);
        let fake = Fake {
            pack: Box::new(move |pack| {
                if pack.mutants == [1] {
                    return Ok(None);
                }
                let waited = std::time::Duration::from_secs(20);
                let ran = alone.lock().unwrap().recv_timeout(waited);
                ran.expect("mutant 1 runs alone meanwhile");
                Ok(Some(passed(&["A"])))
            }),
            solo: Box::new(move |_| {
                sender.send(()).unwrap();
                Ok((TestRun::Passed, passed(&["A"])))
            }),
            calls: std::sync::Mutex::new(Vec::new()),
            stateful: Vec::new(),
        };
        let left = calls_with_two_places(&fake, &[(1, &["A"]), (2, &["A"])]);
        assert!(left.solo.is_empty());
        assert!(fake.calls().contains(&"s1 mutant 1".to_string()));
    }

    #[test]
    fn mutants_that_wait_for_a_place_go_in_one_pack() {
        let fake = Fake {
            pack: Box::new(|pack| {
                let tests: Vec<&str> = pack.plan.iter().map(|(t, _)| t.as_str()).collect();
                Ok(Some(passed(&tests)))
            }),
            solo: Box::new(|_| Ok((TestRun::Passed, TestResults::default()))),
            calls: std::sync::Mutex::new(Vec::new()),
            stateful: Vec::new(),
        };
        let reach = timed_reach(&[(1, &["A", "C"]), (2, &["A", "D"])]);
        let mut reach = reach;
        // Running A again costs nothing, so both start with it.
        reach.again.insert("A".into(), Duration::ZERO);
        let (mut result, mut killers) = (RunResult::default(), HashMap::new());
        let options = options(std::path::Path::new("."));
        packed(
            &fake,
            &[1, 2],
            &reach,
            &options,
            &mut result,
            &mut killers,
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(fake.calls(), ["p0 A", "p0 A", "p0 C,D"]);
    }

    /// What ran for mutants 1 to 3, which test `A` with its slow fixture
    /// reaches (3 has test `B` too), when `turns` came of their turns on `A`;
    /// alone with a mutant, every test passes.
    fn calls_with_a_slow_fixture(turns: &'static str) -> (Vec<String>, HashMap<usize, Outcome>) {
        let fake = Fake {
            pack: Box::new(move |pack| {
                let tests: Vec<&str> = pack.plan.iter().map(|(t, _)| t.as_str()).collect();
                Ok(Some(match pack.used["A"] {
                    1 => passed(&tests),
                    _ => TestResults {
                        attempts: Some(attempts::Attempts::read(turns)),
                        timed_out: true,
                        ..TestResults::default()
                    },
                }))
            }),
            solo: Box::new(|_| Ok((TestRun::Passed, passed(&["A", "B"])))),
            calls: std::sync::Mutex::new(Vec::new()),
            stateful: Vec::new(),
        };
        let mut reach = timed_reach(&[(1, &["A"]), (2, &["A"]), (3, &["A", "B"])]);
        reach.again.insert("A".into(), Duration::from_secs(1));
        reach.times.insert("A".into(), Duration::ZERO);
        let (mut result, mut killers) = (RunResult::default(), HashMap::new());
        let options = options(std::path::Path::new("."));
        packed(
            &fake,
            &[1, 2, 3],
            &reach,
            &options,
            &mut result,
            &mut killers,
            &mut |_, _| {},
        )
        .unwrap();
        (fake.calls(), result.outcomes)
    }

    #[test]
    fn mutants_take_turns_in_a_slow_fixture_and_a_pass_there_does_not_count() {
        let (calls, outcomes) = calls_with_a_slow_fixture("fail\tA\t1\nfail\tA\t2\npass\tA\t3\n");
        // 3 has A once more, in fixtures no other mutant used, and B with it.
        assert_eq!(calls, ["p0 A,A,A", "p0 A,B"]);
        assert_eq!(outcomes[&1], Outcome::Killed);
        assert_eq!(outcomes[&3], Outcome::Survived);
    }

    #[test]
    fn a_test_that_cannot_repeat_in_its_fixture_has_a_mutant_per_run() {
        let (calls, outcomes) = calls_with_a_slow_fixture("try\tA\t1\nleak\tA\nfail\tA\t1\n");
        assert_eq!(calls[0], "p0 A,A,A");
        assert!(
            calls[1..].iter().all(|c| c.matches('A').count() == 1),
            "{calls:?}"
        );
        assert_eq!(outcomes[&1], Outcome::Killed);
        assert_eq!(outcomes[&2], Outcome::Survived);
        assert_eq!(outcomes[&3], Outcome::Survived);
    }

    #[test]
    fn a_failure_in_a_spoilt_process_needs_a_new_one() {
        let (calls, _) = calls_with_a_slow_fixture("try\tA\t1\nleak\tA\nunsure\tA\t1\n");
        assert!(
            calls.contains(&"s1-fresh mutant 1 fresh".to_string()),
            "{calls:?}"
        );
    }

    #[test]
    fn a_mutant_survives_only_once_every_test_that_reaches_it_passed() {
        let fake = Fake {
            pack: Box::new(|pack| {
                Ok(Some(TestResults::of(
                    pack.plan
                        .iter()
                        .map(|(t, id)| (t.clone(), !(t == "B" && *id == 2)))
                        .collect(),
                )))
            }),
            solo: Box::new(|_| Ok((TestRun::Passed, TestResults::default()))),
            calls: std::sync::Mutex::new(Vec::new()),
            stateful: Vec::new(),
        };
        // 1 passes A then B: a survivor. 2 passes A, then B kills it.
        let reach = timed_reach(&[(1, &["A", "B"]), (2, &["A", "B"])]);
        let mut result = RunResult::default();
        let mut killers = HashMap::new();
        let packed = packed(
            &fake,
            &[1, 2],
            &reach,
            &options(std::path::Path::new(".")),
            &mut result,
            &mut killers,
            &mut |_, _| {},
        )
        .unwrap();
        assert!(packed.solo.is_empty());
        assert_eq!(result.outcomes[&1], Outcome::Survived);
        assert_eq!(result.outcomes[&2], Outcome::Killed);
        assert_eq!(killers[&2], ["B"]);
        // The first pack spreads the load (1 gets A, 2 gets B) in one pack; 2 is
        // killed there, and only 1 goes on to its other test.
        assert_eq!(fake.calls(), ["p0 A,B", "p0 B"]);
    }

    #[test]
    fn a_mutant_cut_short_keeps_the_evidence_it_has_instead_of_an_outcome() {
        let reach = reach(&[(1, &["A", "B", "C"]), (2, &["A"])]);
        let mut result = RunResult::default();
        result.outcomes.insert(2, Outcome::Killed);
        let tried = HashMap::from([(1, set(&["A", "B"]))]);
        note_partial(&[1, 2], &reach, &tried, &mut result);
        assert_eq!(result.partial.get(&1), Some(&(2, 3)));
        assert!(!result.partial.contains_key(&2));
        assert!(!result.outcomes.contains_key(&1));
    }

    #[test]
    fn a_run_that_could_not_start_leaves_its_mutant_untested_not_the_run_failed() {
        let fake = Fake {
            pack: Box::new(|_| Err("could not clear the run folder".into())),
            solo: Box::new(|mutant| match mutant {
                1 => Err("could not clear the run folder".into()),
                _ => Ok((TestRun::Passed, passed(&["A"]))),
            }),
            calls: std::sync::Mutex::new(Vec::new()),
            stateful: Vec::new(),
        };
        let reach = timed_reach(&[(1, &["A"]), (2, &["A"])]);
        let mut result = RunResult::default();
        let killers = test_mutants(
            &fake,
            &[1, 2],
            &reach,
            &options(std::path::Path::new(".")),
            &mut result,
            &mut |_, _| {},
        )
        .unwrap();
        // The pack could not run: both go solo, once each; 1's solo fails too.
        assert_eq!(result.untested.get(&1), Some(&Untested::RunError));
        assert_eq!(result.run_errors[&1], "could not clear the run folder");
        assert!(!result.outcomes.contains_key(&1));
        assert_eq!(result.outcomes[&2], Outcome::Survived);
        assert!(killers[&2].is_empty());
        assert!(!result.budget_hit(), "not the budget's doing");
        assert!(!result.partial.contains_key(&1), "no test of it ran");
        let solos = fake.calls().iter().filter(|c| c.contains("mutant")).count();
        assert_eq!(solos, 2);
    }

    #[test]
    fn a_quick_test_takes_every_mutant_unless_running_it_again_costs_more_than_a_slow_one() {
        let mut reach = reach(&[
            (0, &["Quick", "Slow"]),
            (1, &["Quick", "Slow"]),
            (2, &["Quick", "Slow"]),
        ]);
        reach.times.insert("Quick".into(), Duration::from_millis(1));
        reach
            .times
            .insert("Slow".into(), Duration::from_millis(200));
        let on_quick = |reach: &Reach| {
            let first = next_tests(&[0, 1, 2], reach, &HashMap::new(), 1, None, &HashMap::new());
            let tests = first.values();
            tests.filter(|tests| tests.contains("Quick")).count()
        };
        assert_eq!(on_quick(&reach), 2, "not told: half a second");
        reach
            .again
            .insert("Quick".into(), Duration::from_millis(10));
        assert_eq!(on_quick(&reach), 3);
        // Its fixture is built again in every run.
        reach
            .again
            .insert("Quick".into(), Duration::from_millis(400));
        assert_eq!(on_quick(&reach), 2);
    }

    #[test]
    fn a_mutant_tries_the_test_that_killed_it_before_quicker_ones() {
        let mut reach = timed_reach(&[(1, &["quick", "slow"]), (2, &["quick", "slow"])]);
        reach.times.insert("slow".into(), Duration::from_secs(9));
        reach.first.insert(2, "slow".into());
        // A test that is gone changes nothing.
        reach.first.insert(1, "removed".into());
        let next = next_tests(&[1, 2], &reach, &HashMap::new(), 1, None, &HashMap::new());
        assert_eq!(next[&1], set(&["quick"]));
        assert_eq!(next[&2], set(&["slow"]));
    }

    #[test]
    fn a_survivor_skips_only_the_tests_that_passed_and_did_not_change() {
        let file = |path: &str, text: &str| evidence::TestSource {
            path: path.into(),
            content: text.as_bytes().to_vec(),
        };
        let prints = |b: &str| {
            let files = vec![file("A.cs", "[Fact] a"), file("B.cs", b)];
            evidence::Prints::new(sandbox::Kind::CSharp, files, &[])
        };
        let all: &[&str] = &["a", "b"];
        let mut before = reach(&[(1, all), (2, all), (3, all), (4, all), (5, &["a"])]);
        for (test, path) in [("a", "A.cs"), ("b", "B.cs")] {
            before.files.insert(test.into(), vec![path.into()]);
        }
        before.outside.insert(3);
        let seen = prints("[Fact] b");
        let passed: HashMap<usize, Vec<u64>> = [1, 3, 4, 5]
            .map(|id| {
                let groups = seen.groups(&before.by_mutant[&id], &before);
                (id, groups.iter().map(|g| g.print).collect())
            })
            .into();
        let mut after = before.clone();
        let changed = prints("[Fact] b2");
        let skipped = after.leave_out_passed(&passed, &changed, |id| id == 4);
        assert_eq!(skipped, HashMap::from([(1, set(&["a"])), (5, set(&["a"]))]));
        assert_eq!(after.by_mutant[&1], set(&["b"]));
        assert!(after.by_mutant[&5].is_empty(), "no other test");
        // Never a survivor, reached outside any test, and one that depends
        // on what else ran.
        for id in [2, 3, 4] {
            assert_eq!(after.by_mutant[&id], set(all));
        }
    }

    #[test]
    fn a_test_that_queues_mocks_shares_runs_where_tests_repeat() {
        let mut reach = reach(&[(0, &["q"]), (1, &["q"]), (2, &["a"]), (3, &["a"])]);
        for test in ["q", "a"] {
            reach.home.insert(test.into(), "s.spec.ts".into());
        }
        reach.queuing.insert("q".into());
        let packs = |single: &[&str]| {
            let single = set(single);
            pack(&[0, 1, 2, 3], &reach, 100, Some(&single)).0.len()
        };
        assert_eq!(packs(&[]), 1);
        // One that cannot repeat has the file to itself, with one mutant.
        assert_eq!(packs(&["q"]), 3);
        assert_eq!(packs(&["a"]), 3, "it may get what q left behind");
        let same_mutants = pack(&[0, 1, 2, 3], &reach, 100, None).0.len();
        assert_eq!(same_mutants, 4, "no repeats, one mutant for each test");
    }

    #[test]
    fn a_mutant_tries_a_test_that_shares_its_run_before_one_that_cannot() {
        let mut both = reach(&[(0, &["q", "a"])]);
        both.times.insert("q".to_string(), Duration::from_millis(1));
        both.times
            .insert("a".to_string(), Duration::from_millis(50));
        let first = next_tests(&[0], &both, &HashMap::new(), 1, None, &HashMap::new());
        assert!(first[&0].contains("q"), "the quickest, normally");
        both.queuing.insert("q".to_string());
        let first = next_tests(&[0], &both, &HashMap::new(), 1, None, &HashMap::new());
        assert!(first[&0].contains("a"));
    }

    #[test]
    fn a_test_that_can_leave_state_behind_runs_with_no_other_mutated_test_of_its_file() {
        let mut leaky = reach(&[(0, &["q"]), (1, &["a"]), (2, &["b"]), (3, &["other"])]);
        for test in ["q", "a", "b"] {
            leaky.home.insert(test.to_string(), "s.spec.ts".to_string());
        }
        leaky
            .home
            .insert("other".to_string(), "t.spec.ts".to_string());
        leaky.queuing.insert("q".to_string());
        let (packs, _) = pack(&[0, 1, 2, 3], &leaky, 100, None);
        assert_eq!(packs.len(), 2, "{packs:?}");
        for p in &packs {
            let in_file: Vec<&String> = p
                .used
                .keys()
                .filter(|t| leaky.home[*t] == "s.spec.ts")
                .collect();
            assert!(
                in_file.len() == 1 || !in_file.iter().any(|t| *t == "q"),
                "{packs:?}"
            );
        }
        let with_other = packs.iter().find(|p| p.used.contains_key("other")).unwrap();
        assert!(
            with_other.used.len() > 1,
            "another file's test still shares a pack"
        );
    }

    #[test]
    fn a_runner_that_repeats_tests_tries_many_mutants_on_one() {
        let quick = |test: &str| (test.to_string(), Duration::from_millis(1));
        let mut reach = reach(&[
            (0, &["A"]),
            (1, &["A"]),
            (2, &["A"]),
            (3, &["B"]),
            (4, &["B"]),
        ]);
        reach.times = [quick("A"), quick("B")].into();
        let ids = [0, 1, 2, 3, 4];
        let count =
            |reach: &Reach, single: &[&str]| pack(&ids, reach, 100, Some(&set(single))).0.len();
        assert_eq!(count(&reach, &[]), 1);
        assert_eq!(count(&reach, &["A"]), 3, "A leaves state behind");
        let (packs, _) = pack(&ids, &reach, 100, Some(&set(&[])));
        assert_eq!(packs[0].plan.len(), 5);
        assert!(packs[0].repeats > Duration::ZERO, "its limit counts them");
        reach.times.insert("A".into(), Duration::from_secs(3));
        assert_eq!(count(&reach, &[]), 3, "a slow test gains nothing");
        assert_eq!(pack(&ids, &reach, 100, None).0.len(), 3);
    }

    #[test]
    fn a_pack_is_as_long_as_the_processes_its_files_spread_over_allow() {
        // 30 test files with ten tests of 100 ms, each with a mutant of its own.
        let tests: Vec<String> = (0..300).map(|n| format!("{} > {n}", n / 10)).collect();
        let names: Vec<[&str; 1]> = tests.iter().map(|t| [t.as_str()]).collect();
        let entries: Vec<(usize, &[&str])> =
            names.iter().enumerate().map(|(n, t)| (n, &t[..])).collect();
        let mut reach = reach(&entries);
        for (n, test) in tests.iter().enumerate() {
            reach.home.insert(test.clone(), format!("{}.ts", n / 10));
            reach.times.insert(test.clone(), Duration::from_millis(100));
        }
        let ids: Vec<usize> = (0..300).collect();
        let packs = |reach: &Reach, ids: &[usize], processes| {
            let room = attempts::Room {
                tests: usize::MAX,
                processes: Some(processes),
            };
            super::pack(ids, &reach.by_mutant, reach, room, Some(&set(&[]))).len()
        };
        assert_eq!(packs(&reach, &ids, 3), 1, "30 s in 3 processes");
        assert_eq!(packs(&reach, &ids, 1), 3);
        // Loading the files counts.
        for n in 0..30 {
            reach
                .startup
                .insert(format!("{n}.ts"), Duration::from_secs(1));
        }
        assert_eq!(packs(&reach, &ids, 3), 2);
        // The repeats of one file run one after the other, however many processes.
        let mut ids = Vec::new();
        for n in 0..6 {
            let test = format!("one > {n}");
            reach.home.insert(test.clone(), "one.ts".into());
            reach.times.insert(test.clone(), Duration::from_millis(900));
            for id in [300 + n, 400 + n] {
                reach.by_mutant.insert(id, [test.clone()].into());
                ids.push(id);
            }
        }
        assert_eq!(packs(&reach, &ids[..10], 8), 1, "9 s of repeats");
        assert_eq!(packs(&reach, &ids, 8), 2, "10.8 s of repeats");
    }

    #[test]
    fn each_attempt_on_a_test_decides_its_own_mutant() {
        let tests: &[&str] = &["A"];
        let reach = reach(&[(0, tests), (1, tests), (2, tests), (3, tests), (4, tests)]);
        let (packs, _) = pack(&[0, 1, 2, 3, 4], &reach, 100, Some(&set(&[])));
        let of = |ids: &[usize]| ids.iter().map(|id| ("A".to_string(), *id)).collect();
        // 2 failed although it never took effect; 3 never ended; 4 never started.
        let results = TestResults {
            attempts: Some(attempts::Attempts::read(
                "fail\tA\t0\npass\tA\t1\nfail\tA\t2\ntry\tA\t3\n",
            )),
            activated: Some(of(&[0, 1])),
            timed_out: true,
            ..TestResults::default()
        };
        let mut outcomes = HashMap::new();
        let found = resolve(
            &packs[0],
            &reach,
            &Some(results),
            &mut outcomes,
            &mut HashMap::new(),
        );
        assert_eq!(outcomes, [(0, Outcome::Killed)].into());
        assert_eq!(
            found,
            Resolved {
                passed: vec![1],
                fresh: vec![2],
                undecided: vec![3],
                cut_short: vec![(4, BTreeSet::new())],
                ..Resolved::default()
            }
        );
    }

    #[test]
    fn mutants_with_different_tests_share_a_pack() {
        let reach = reach(&[
            (0, &["A.one", "A.two"]),
            (1, &["B.one"]),
            (2, &["A.one"]),
            (3, &["C.one"]),
        ]);
        let (packs, solo) = pack(&[0, 1, 2, 3], &reach, 100, None);
        assert!(solo.is_empty());
        // 0 and 2 both need A.one, so they cannot share; 1 and 3 fit with either.
        assert_eq!(packs.len(), 2);
        assert_eq!(packs[0].mutants, [0, 1, 3]);
        assert_eq!(packs[1].mutants, [2]);
        assert!(packs[0].plan.contains(&("B.one".to_string(), 1)));
    }

    #[test]
    fn a_baseline_with_half_the_tests_failing_stops_the_run() {
        let outcome = |passed: &[bool]| -> HashMap<String, bool> {
            passed
                .iter()
                .enumerate()
                .map(|(i, p)| (format!("T{i}"), *p))
                .collect()
        };
        assert!(check_baseline(TestRun::Failed, &outcome(&[true, true, false]), None).is_ok());
        let half = check_baseline(TestRun::Failed, &outcome(&[true, false]), None).unwrap_err();
        assert!(half.contains("1 of 2 tests fail"), "{half}");
        assert!(check_baseline(TestRun::Passed, &HashMap::new(), None).is_err());
        // No test reported: the error quotes what the run's output said.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(exec::log_name(0)),
            "Building...\nsrc/a.spec.ts(4,1): error TS2532: Object is possibly 'undefined'.\n",
        )
        .unwrap();
        let said = check_baseline(TestRun::Failed, &HashMap::new(), Some(dir.path())).unwrap_err();
        assert!(said.contains("error TS2532"), "{said}");
    }

    #[test]
    fn the_first_round_gives_each_mutant_one_cheap_test_and_spreads_the_load() {
        let mut reach = reach(&[
            (0, &["Fast", "Slow"]),
            (1, &["Fast", "Slow"]),
            (2, &["Fast"]),
            (3, &["Slow", "Other"]),
        ]);
        reach.times.insert("Fast".into(), Duration::from_millis(10));
        reach.times.insert("Slow".into(), Duration::from_secs(30));
        reach
            .times
            .insert("Other".into(), Duration::from_millis(20));
        let first = next_tests(
            &[0, 1, 2, 3],
            &reach,
            &HashMap::new(),
            1,
            None,
            &HashMap::new(),
        );
        let one = |id: usize| first[&id].iter().next().unwrap().clone();
        // Mutant 2 has only Fast; 0 and 1 share Fast too (half a second per
        // mutant is far less than the slow test); 3 takes Other.
        assert!(first.values().all(|tests| tests.len() == 1));
        assert_eq!(one(2), "Fast");
        assert_eq!(one(0), "Fast");
        assert_eq!(one(3), "Other");
        // What the survivors get next: only tests they have not tried.
        let tried = first.clone();
        let rest = next_tests(&[0, 2, 3], &reach, &tried, 2, None, &HashMap::new());
        assert_eq!(rest[&0], BTreeSet::from(["Slow".to_string()]));
        assert!(!rest.contains_key(&2), "nothing left for 2");
        assert_eq!(rest[&3], BTreeSet::from(["Slow".to_string()]));
        // Two at once, cheapest first.
        let both = next_tests(&[3], &reach, &HashMap::new(), 2, None, &HashMap::new());
        assert_eq!(both[&3].len(), 2);
        assert_eq!(
            next_tests(&[3], &reach, &HashMap::new(), 1, None, &HashMap::new())[&3],
            BTreeSet::from(["Other".to_string()])
        );
    }

    /// Two files: "a.ts" with a quick and a slow test, "b.ts" with one between.
    /// Each test is there under both names, as the Node engine lists them.
    fn two_files() -> Reach {
        let mut reach = reach(&[(0, &["a > quick", "b > middle"])]);
        reach.whole_homes = true;
        for (test, home, ms) in [
            ("quick", "a", 10),
            ("slow", "a", 4000),
            ("middle", "b", 100),
        ] {
            for name in [format!("{home} > {test}"), format!("{home} {test}")] {
                reach.home.insert(name.clone(), format!("{home}.ts"));
                reach.times.insert(name, Duration::from_millis(ms));
            }
        }
        reach
    }

    #[test]
    fn a_test_costs_the_rest_of_its_file_only_where_the_file_runs_whole() {
        let reach = two_files();
        let next = |whole: Option<&BTreeSet<String>>| {
            let homes = reach.cost_of_homes(whole);
            let next = next_tests(&[0], &reach, &HashMap::new(), 1, None, &homes);
            next[&0].first().unwrap().clone()
        };
        assert_eq!(next(None), "b > middle");
        assert_eq!(next(Some(&["a.ts".to_string()].into())), "b > middle");
        assert_eq!(next(Some(&BTreeSet::new())), "a > quick");
    }

    #[test]
    fn the_limit_leaves_out_the_tests_a_run_skips() {
        let reach = two_files();
        let timeouts = Timeouts {
            factor: 1.0,
            extra: Duration::ZERO,
        };
        let tests: BTreeSet<String> = ["a > quick".to_string(), "b > middle".to_string()].into();
        let limit = |whole: Option<&str>| {
            let whole = whole.map(|file| BTreeSet::from([file.to_string()]));
            let limit = timeouts.limit_in(&reach, Some(&tests), whole.as_ref());
            limit.as_millis()
        };
        assert_eq!(limit(None), 4110);
        assert_eq!(limit(Some("none.ts")), 110);
        assert_eq!(limit(Some("a.ts")), 4110);
        assert_eq!(limit(Some("b.ts")), 110);
    }

    #[test]
    fn packs_respect_the_test_limit_and_outside_reach_runs_solo() {
        let mut reach = reach(&[(0, &["A"]), (1, &["B"]), (2, &["C"])]);
        reach.outside.insert(2);
        let (packs, solo) = pack(&[0, 1, 2], &reach, 1, None);
        assert_eq!(packs.len(), 2);
        assert_eq!(solo, [2]);
    }

    #[test]
    fn resolving_a_pack_uses_each_mutants_own_tests() {
        let reach = reach(&[(0, &["A", "B"]), (1, &["C"]), (2, &["D"])]);
        let (packs, _) = pack(&[0, 1, 2], &reach, 100, None);
        let results: HashMap<String, bool> = [("A", true), ("B", false), ("C", true)]
            .iter()
            .map(|(t, p)| (t.to_string(), *p))
            .collect();
        let mut outcomes = HashMap::new();
        let mut killers = HashMap::new();
        let found = resolve(
            &packs[0],
            &reach,
            &Some(TestResults::of(results)),
            &mut outcomes,
            &mut killers,
        );
        assert_eq!(outcomes[&0], Outcome::Killed);
        assert_eq!(killers[&0], ["B"]);
        // 1 passed its planned test: not a survivor yet, it may have more.
        assert!(!outcomes.contains_key(&1));
        assert_eq!(
            found,
            Resolved {
                passed: vec![1],
                undecided: vec![2],
                fresh: vec![],
                cut_short: vec![],
                ..Resolved::default()
            }
        );
        assert_eq!(
            resolve(&packs[0], &reach, &None, &mut outcomes, &mut killers)
                .undecided
                .len(),
            3
        );
        // A failing test decides its mutant even when the run skipped the
        // mutant's other tests; without one, a missing test leaves it open.
        let skipped = self::reach(&[(0, &["A", "B"]), (1, &["C", "D"])]);
        let (packs, _) = pack(&[0, 1], &skipped, 100, None);
        let results: HashMap<String, bool> = [("A", false), ("C", true)]
            .iter()
            .map(|(t, p)| (t.to_string(), *p))
            .collect();
        let found = resolve(
            &packs[0],
            &skipped,
            &Some(TestResults::of(results)),
            &mut outcomes,
            &mut killers,
        );
        assert_eq!(outcomes[&0], Outcome::Killed);
        assert_eq!(found.undecided, [1]);
    }

    #[test]
    fn a_run_may_take_its_startup_and_tests_times_the_factor_plus_extra() {
        let mut reach = reach(&[(0, &["A.one", "A.two"]), (1, &["B.one"])]);
        for (test, home, ms) in [
            ("A.one", "A", 100),
            ("A.two", "A", 300),
            ("B.one", "B", 1000),
        ] {
            reach.home.insert(test.into(), home.into());
            reach.times.insert(test.into(), Duration::from_millis(ms));
        }
        reach
            .startup
            .insert("A".into(), Duration::from_millis(2000));
        reach
            .startup
            .insert("B".into(), Duration::from_millis(4000));
        let timeouts = Timeouts::default();
        let one: BTreeSet<String> = ["A.one".to_string()].into();
        // (2000 + 100) × 1.5 + 5000
        assert_eq!(
            timeouts.limit(&reach, Some(&one)),
            Duration::from_millis(8150)
        );
        // Every test: (2000 + 4000 + 1400) × 1.5 + 5000
        assert_eq!(timeouts.limit(&reach, None), Duration::from_millis(16100));
    }

    #[test]
    fn a_run_may_take_the_time_of_its_fixtures_twice() {
        let s = Duration::from_secs;
        let mut reach = timed_reach(&[(1, &["A", "B", "C"])]);
        reach.times.clear();
        for (test, time) in [("A", 3), ("B", 3), ("C", 1)] {
            reach.home.insert(test.into(), "Tests".into());
            reach.again.insert(test.into(), s(time));
        }
        let limit = |tests: &[&str]| Timeouts::default().limit(&reach, Some(&set(tests)));
        assert_eq!(limit(&["A"]), s(3 * 2).mul_f64(1.5) + s(5));
        // One collection, so one fixture.
        assert_eq!(limit(&["A", "B"]), limit(&["A"]));
        assert_eq!(limit(&["A", "C"]), s(4 * 2).mul_f64(1.5) + s(5));
    }

    #[test]
    fn a_run_that_takes_whole_test_files_may_take_as_long_as_all_their_tests() {
        // A test file with one quick test and one slow one, each listed
        // under the two names the frameworks use.
        let mut reach = reach(&[(0, &["page > quick"])]);
        for (test, ms) in [
            ("page > quick", 100),
            ("page quick", 100),
            ("page > slow", 9000),
            ("page slow", 9000),
        ] {
            reach.home.insert(test.into(), "page.spec.ts".into());
            reach.times.insert(test.into(), Duration::from_millis(ms));
        }
        reach
            .home
            .insert("other > one".into(), "other.spec.ts".into());
        reach
            .times
            .insert("other > one".into(), Duration::from_millis(50_000));
        reach
            .startup
            .insert("page.spec.ts".into(), Duration::from_millis(2000));
        let timeouts = Timeouts::default();
        let quick: BTreeSet<String> = ["page > quick".to_string()].into();
        // Only the test the run is for: (2000 + 100) × 1.5 + 5000.
        assert_eq!(
            timeouts.limit(&reach, Some(&quick)),
            Duration::from_millis(8150)
        );
        // The runner takes the whole file: (2000 + 100 + 9000) × 1.5 + 5000,
        // and no other file's tests.
        reach.whole_homes = true;
        assert_eq!(
            timeouts.limit(&reach, Some(&quick)),
            Duration::from_millis(21_650)
        );
    }

    #[test]
    fn ignored_mutants_are_not_said_to_come_from_the_cache() {
        assert_eq!(to_test(5, 0, 0), "testing 5 mutants");
        assert_eq!(to_test(5, 0, 2), "testing 5 mutants; 2 are ignored");
        let some = to_test(5, 3, 2);
        assert!(some.contains("; 3 come from the cache, "), "{some}");
        assert!(some.ends_with("; 2 are ignored"), "{some}");
    }

    #[test]
    fn the_budget_shortens_limits_and_runs_out() {
        let none = Budget::minutes(None);
        assert!(!none.spent());
        assert_eq!(none.limit(Duration::from_secs(5)), Duration::from_secs(5));
        let short = Budget::minutes(Some(0.5));
        assert!(short.limit(Duration::from_secs(3600)) <= Duration::from_secs(30));
        let hour = Duration::from_secs(3600);
        assert!(Budget::minutes(Some(1e-9)).spent());
        assert!(!Budget::minutes(Some(0.0)).spent(), "0 is no limit");
        assert_eq!(Budget::minutes(Some(0.0)).limit(hour), hour);
    }

    #[test]
    fn killers_map_to_their_files_only_when_every_file_is_known() {
        let mut reach = Reach::default();
        reach.files.insert("T.a".into(), vec!["tests/A.cs".into()]);
        let killers = HashMap::from([
            (1, vec!["T.a".to_string()]),
            (2, vec!["T.a".to_string(), "T.b".to_string()]),
        ]);
        let files = killer_files(&killers, &reach);
        assert_eq!(files[&1], ["tests/A.cs"]);
        assert!(files[&2].is_empty());
    }

    #[test]
    fn a_failed_language_leaves_its_mutants_untested_and_a_run_of_only_it_fails() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("web/src")).unwrap();
        // Vitest is wanted but not installed: the TypeScript run fails.
        std::fs::write(
            root.join("web/package.json"),
            r#"{"devDependencies":{"vitest":"3"}}"#,
        )
        .unwrap();
        let source = "export function f(a: number) {
  return a > 1;
}
";
        std::fs::write(root.join("web/src/a.ts"), source).unwrap();
        let wanted = crate::mutate::Wanted {
            file: "web/src/a.ts".into(),
            path: root.join("web/src/a.ts"),
            name: "f".into(),
            start_line: 1,
            end_line: 3,
            complexity: 2,
            reason: "selected",
            lines: None,
        };
        let (mut targets, _) =
            crate::mutate::targets(vec![wanted], &dog_food_core::mutate::Settings::default())
                .unwrap();
        number(&mut targets);
        let mut result = RunResult::default();
        let pending: Vec<&Target> = targets.iter().collect();
        failed(
            sandbox::Kind::Node,
            "no runner".into(),
            &pending,
            &mut result,
        );
        assert_eq!(result.untested.len(), targets[0].mutants.len());
        assert!(result.untested.values().all(|s| *s == Untested::Failed));
        assert!(!result.budget_hit());
        assert_eq!(
            result.failed,
            ["the TypeScript/JavaScript run failed: no runner"]
        );
        assert!(result.notes[0].starts_with("the TypeScript/JavaScript run failed"));
        // With no other language to report, the run is an error.
        let err = run(&mut targets, &options(root)).err().unwrap();
        assert!(
            err.starts_with("the TypeScript/JavaScript run failed"),
            "{err}"
        );
    }

    #[test]
    fn a_mutant_only_failing_tests_reach_is_not_judged_by_them() {
        let tests = |names: &[&str]| names.iter().map(|n| n.to_string()).collect();
        let reach = Reach {
            by_mutant: HashMap::from([
                (1, tests(&["T.reads_workflow"])),
                (2, tests(&["T.reads_workflow", "T.adds"])),
                (3, tests(&["T.adds"])),
            ]),
            failing: tests(&["T.reads_workflow"]),
            ..Reach::default()
        };
        assert_eq!(only_failing_reach(&reach), HashSet::from([1]));
        let mut result = RunResult::default();
        note_failing(&reach, 1, &mut result);
        assert!(
            result.notes[0].contains("1 mutants only they reach are listed as not tested"),
            "{:?}",
            result.notes
        );
        assert!(!Untested::FailingTests.by_budget());
    }

    #[test]
    fn when_both_languages_fail_each_failure_is_told() {
        let mut result = RunResult::default();
        failed(
            sandbox::Kind::CSharp,
            "the sandbox does not build".into(),
            &[],
            &mut result,
        );
        failed(sandbox::Kind::Node, "no runner".into(), &[], &mut result);
        let err = answer(result, 0).err().unwrap();
        assert_eq!(
            err,
            "the C# run failed: the sandbox does not build\nthe TypeScript/JavaScript run failed: no runner"
        );
        // One language finished: its results are shown, the failure as a note.
        let mut result = RunResult::default();
        failed(
            sandbox::Kind::CSharp,
            "the sandbox does not build".into(),
            &[],
            &mut result,
        );
        assert!(answer(result, 1).is_ok());
    }

    #[test]
    fn files_without_a_test_runner_are_left_untested_and_the_rest_go_on() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("web/src")).unwrap();
        std::fs::create_dir_all(root.join("tools")).unwrap();
        std::fs::write(
            root.join("web/package.json"),
            r#"{"devDependencies":{"vitest":"3"}}"#,
        )
        .unwrap();
        let source = "export function f(a: number) {\n  return a > 1;\n}\n";
        std::fs::write(root.join("web/src/a.ts"), source).unwrap();
        std::fs::write(root.join("tools/b.mjs"), source).unwrap();
        let wanted = |file: &str| crate::mutate::Wanted {
            file: file.into(),
            path: root.join(file),
            name: "f".into(),
            start_line: 1,
            end_line: 3,
            complexity: 2,
            reason: "selected",
            lines: None,
        };
        let (mut targets, _) = crate::mutate::targets(
            vec![wanted("web/src/a.ts"), wanted("tools/b.mjs")],
            &dog_food_core::mutate::Settings::default(),
        )
        .unwrap();
        number(&mut targets);
        let options = options(root);
        let mut result = RunResult::default();
        let kept = with_runner(targets.iter().collect(), &options, &mut result);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].file, "web/src/a.ts");
        let orphans = targets[1].mutants.len();
        assert!(orphans > 0);
        assert_eq!(result.untested.len(), orphans);
        assert!(result.untested.values().all(|s| *s == Untested::NoRunner));
        assert!(!result.budget_hit());
        assert_eq!(
            result.notes,
            [format!("tools/b.mjs: no package.json with vitest or jest above it, so its {orphans} mutants were not tested")]
        );
    }

    #[test]
    fn a_filter_without_a_project_names_the_projects_that_ran_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut scope = Scope::fixed(sandbox::Kind::CSharp, dir.path(), 1, 1);
        scope.tests = [
            "Shop.Workflows.Tests",
            "Shop.Plans.Tests",
            "Shop.Coaches.Tests",
        ]
        .iter()
        .map(|name| projects::TestProject {
            path: PathBuf::from(format!("{name}/{name}.csproj")),
            assembly: name.to_string(),
            filter: Some(name.to_string()),
        })
        .collect();
        let mut reach = Reach::default();
        reach
            .home
            .insert("W.one".into(), "Shop.Workflows.Tests".into());
        let mut options = options(dir.path());
        options.tests.filters = vec!["Shop.Workflows.Tests".into()];
        let mut result = RunResult::default();
        note_idle_projects(&scope, &reach, &options, &mut result);
        let note = result.notes.join("\n");
        assert!(note.contains("ran no test under it and only cost a start each: Shop.Plans.Tests, Shop.Coaches.Tests"), "{note}");
        assert!(
            note.contains(r#"--test-filter "Shop.Workflows.Tests:FullyQualifiedName~.""#),
            "{note}"
        );
        // A filter for one project says nothing.
        options.tests.filters = vec!["Shop.Workflows.Tests:Category=Fast".into()];
        let mut quiet = RunResult::default();
        note_idle_projects(&scope, &reach, &options, &mut quiet);
        assert!(quiet.notes.is_empty());
    }

    #[test]
    fn a_project_whose_filter_ran_nothing_is_named_and_an_empty_baseline_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let mut scope = Scope::fixed(sandbox::Kind::CSharp, dir.path(), 1, 1);
        scope.tests = vec![projects::TestProject {
            path: PathBuf::from("Api.Tests/Api.Tests.csproj"),
            assembly: "Api.Tests".into(),
            filter: Some("FullyQualifiedName~MembersTests".into()),
        }];
        scope.left_out = vec!["Api.IntegrationTests".into()];
        let mut result = RunResult::default();
        note_empty_filters(&scope, &Reach::default(), &mut result);
        assert!(
            result.notes[0].contains(
                "ran no test under their filter: Api.Tests (FullyQualifiedName~MembersTests)"
            ),
            "{:?}",
            result.notes
        );
        let hint = with_test_hint("the tests did not run without mutants".into(), &scope);
        assert!(hint.contains("did not run: Api.IntegrationTests"), "{hint}");
        assert!(
            hint.contains("Api.Tests: FullyQualifiedName~MembersTests"),
            "{hint}"
        );
    }

    #[test]
    fn baseline_times_add_up_per_test_home_slowest_first() {
        let mut reach = Reach::default();
        for (test, home, ms) in [
            ("A.one", "Fast.Tests", 100),
            ("B.one", "Slow.Tests", 900),
            ("B.two", "Slow.Tests", 600),
        ] {
            reach.home.insert(test.into(), home.into());
            reach.times.insert(test.into(), Duration::from_millis(ms));
        }
        reach
            .startup
            .insert("Fast.Tests".into(), Duration::from_millis(400));
        assert_eq!(home_times(&reach), "Slow.Tests 1.5 s, Fast.Tests 0.5 s");
    }

    #[test]
    fn fnv_is_stable_and_separates_parts() {
        assert_eq!(fnv(&[b"abc"]), fnv(&[b"abc"]));
        assert_ne!(fnv(&[b"ab", b"c"]), fnv(&[b"a", b"bc"]));
    }

    #[test]
    fn the_cheapest_tests_are_chosen_and_the_first_of_equal_ones() {
        let names = ["a", "b", "c", "d", "e"].map(String::from);
        let costs = HashMap::from([("a", 3), ("b", 1), ("c", 2), ("d", 1), ("e", 2)]);
        let chosen = |most| {
            let all = names.iter().collect();
            let found = cheapest(all, most, |t| costs[t.as_str()]);
            found.into_iter().cloned().collect::<BTreeSet<_>>()
        };
        assert_eq!(chosen(1), set(&["b"]));
        assert_eq!(chosen(2), set(&["b", "d"]));
        assert_eq!(chosen(3), set(&["b", "c", "d"]));
        assert_eq!(chosen(9), names.clone().into());
    }
}
