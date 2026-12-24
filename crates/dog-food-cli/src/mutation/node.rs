//! The TypeScript/JavaScript engine: Vitest, Jest, or Angular's unit-test
//! builder (`ng test`, Vitest inside), run through Node with their JSON
//! reporters. There is no build step; the test runners compile TypeScript as
//! they load it. The mutant switches find the running test
//! through the test framework's `expect` state.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use serde::Deserialize;

use super::attempts::Attempts;
use super::exec::{self, error_location, fresh_folder, lines_of, write_plan, Located};
use super::names::Names;
use super::sandbox::FileMutants;
use super::together::{self, Load, Loads};
use super::types::{self, TypeCheck};
use super::warm::{self, Started, Warm, WarmRun};
use super::{
    check_baseline, failing_tests, Budget, BuildError, Engine, Pack, PackRun, Reach, Round,
    SoloRun, TestResults, TestRun,
};
use crate::discover::absolute;

/// Longest the type check or the baseline test run may take.
const HOUR: Duration = Duration::from_secs(3600);

/// The nearest folder above `file` (inside `root`) whose package.json uses
/// Vitest or Jest.
pub fn package_of(file: &Path, root: &Path) -> Option<PathBuf> {
    file.ancestors()
        .skip(1)
        .take_while(|dir| dir.starts_with(root))
        .find(|dir| runner_of(dir).is_some())
        .map(Path::to_path_buf)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Runner {
    Vitest,
    Jest,
    /// `ng test` of one Angular project (`@angular/build:unit-test`).
    Angular,
}

pub struct NodeTests {
    /// The package folder whose test runner is used, inside the sandbox.
    package: PathBuf,
    runner: Runner,
    /// The runner's script, found in node_modules above the package.
    script: PathBuf,
    /// Angular only: the projects that hold a mutated file; each runs its
    /// own `ng test` with its own test files.
    angular: Vec<AngularProject>,
    sandbox: PathBuf,
    /// The mutated files: compiler errors elsewhere are not the mutants' doing.
    mutated: HashSet<PathBuf>,
    /// Vitest and Angular: the test runners kept alive between runs, per
    /// Angular project (by name), or under "" for the package. The first does
    /// the baseline; the others are spares for a large run.
    warm: HashMap<String, Vec<Mutex<Slot>>>,
    jobs: usize,
    /// When the whole run has to stop.
    budget: Budget,
    /// Vitest: the test files that import a mutated file, when the run
    /// without mutants took only those. They are every test from then on.
    narrowed: OnceLock<Narrowed>,
    /// Vitest: the runner kept alive tries many mutants per test in one run.
    repeats: AtomicBool,
    /// Whether a test passes when only its file runs, where that was tried.
    alone: Mutex<HashMap<String, bool>>,
    /// Whether one run can load a test file several times, each in a process
    /// of its own.
    copies: AtomicBool,
    /// Whether test files share the modules they load.
    shares: AtomicBool,
    /// The test files (as in `Reach::home`) that run whole: a test in them needs
    /// another one, so the ones a run is not for cannot be left out.
    whole: Mutex<BTreeSet<String>>,
    /// The names that several test files have a test of, from the first run.
    names: OnceLock<Names>,
    /// The test file that takes least: all that another runner has to run first.
    quickest: OnceLock<String>,
    /// Angular: what the builds of the tests left (see [`NodeTests::build_tests`]).
    built: Mutex<TestBuilds>,
}

/// What a run says it needs dgf's own Vitest runner for.
const OWN_RUNNER: [&str; 4] = ["DGF_ATTEMPTS", "DGF_ALONE", "DGF_ONLY", "DGF_FAILING"];
/// The least processor time after which a blocked test process counts as stuck.
const BLOCKED: Duration = Duration::from_secs(5);
/// Set for loads that may share a process where test files do.
const LOADS_SHARE: &str = "DGF_LOADS_SHARE";

/// The test files a run narrowed to the mutated files takes.
#[derive(Debug, PartialEq, Eq)]
struct Narrowed {
    files: Vec<String>,
    /// How many there were, and how many the package has.
    chosen: usize,
    all: usize,
}

/// What the builds of the tests left behind.
#[derive(Default)]
struct TestBuilds {
    /// How many ran.
    count: usize,
    /// The run without mutants that the last one ended with, and what the
    /// mutated files held then.
    kept: Option<(u64, Baseline)>,
}

/// A run of every test with no mutant on.
struct Baseline {
    status: TestRun,
    report: Report,
    folder: PathBuf,
    /// Where the run noted which test reached which mutant.
    reached: PathBuf,
    wall: Duration,
}

/// How starting a test runner to keep alive went.
enum WarmStart {
    /// It runs, and did its first run.
    Ran(TestRun),
    /// Its build of the tests failed, as any runner's would: the errors are
    /// in the run's log.
    BuildFailed,
    Refused,
}

/// A test runner kept alive between runs, as far as it got.
enum Slot {
    /// Not started; the first run, which runs every test, starts it.
    NotStarted,
    /// Not started, or its runner ended; a run that finds the others busy starts it.
    Spare(Tries),
    Running(Warm),
    /// It could not serve: each run starts a test runner of its own.
    Cold,
}

/// What came of starting a spare so far.
#[derive(Debug, Default, Clone, Copy)]
struct Tries {
    failed: u8,
    /// There was too little memory, and the log says so.
    short: bool,
}

/// How often a spare may fail to start.
const SPARE_TRIES: u8 = 3;
/// How many mutants are worth another test runner: it takes as long to start
/// as about ten test runs, and a run needs one for every few mutants.
const MUTANTS_PER_RUNNER: usize = 100;
/// The most runners next to the first, however many jobs there are: each holds
/// a build in memory, and test runs of one test file gain little from more.
const MOST_SPARES: usize = 2;
/// What must be free to start another runner.
const FREE_FOR_A_RUNNER: u64 = 3 * 1024 * 1024 * 1024;
/// How long a spare may take to build and to run one test file.
const SPARE_START: Duration = Duration::from_secs(600);

/// How a slot served a run.
enum Served {
    /// The run is done: how it went, or `None` when it has to start a runner
    /// of its own.
    Done(Option<TestRun>),
    /// This slot cannot serve it.
    Next,
}

/// The most a warm run's limit allows per test file for loading it: the
/// first run's own startup can include a build no later run does.
const WARM_MOST_STARTUP: Duration = Duration::from_secs(3);

impl NodeTests {
    /// Uses the nearest package.json above the mutated files that depends on
    /// Vitest or Jest.
    pub fn prepare(
        sandbox: &Path,
        files: &[FileMutants],
        jobs: usize,
        budget: Budget,
    ) -> Result<NodeTests, String> {
        let first = files.first().ok_or("no TypeScript or JavaScript mutants")?;
        let start = sandbox.join(&first.relative);
        let (package, runner) = start
            .ancestors()
            .skip(1)
            .take_while(|dir| dir.starts_with(sandbox))
            .find_map(|dir| runner_of(dir).map(|r| (dir.to_path_buf(), r)))
            .ok_or("no package.json with vitest or jest above the mutated files")?;
        let angular = angular_projects(&package, sandbox, files);
        let runner = if angular.is_empty() {
            runner
        } else {
            Runner::Angular
        };
        let script = script_for(&package, runner)
            .ok_or("the test runner is not installed (run npm install in the repository)")?;
        let mutants = files.iter().map(|f| f.mutants.len()).sum();
        let warm = warm_slots(runner, &angular, spares_for(mutants, jobs));
        Ok(NodeTests {
            package,
            runner,
            script,
            angular,
            warm,
            jobs,
            budget,
            narrowed: OnceLock::new(),
            repeats: AtomicBool::new(false),
            alone: Mutex::default(),
            copies: AtomicBool::new(false),
            shares: AtomicBool::new(false),
            whole: Mutex::default(),
            names: OnceLock::new(),
            quickest: OnceLock::new(),
            built: Mutex::default(),
            sandbox: sandbox.to_path_buf(),
            mutated: files
                .iter()
                .map(|f| absolute(&sandbox.join(&f.relative)))
                .collect(),
        })
    }

    fn command(
        &self,
        report: &Path,
        files: &[String],
        project: Option<&AngularProject>,
    ) -> Command {
        let mut command = Command::new("node");
        command.current_dir(&self.package).arg(&self.script);
        let report = report.to_string_lossy().into_owned();
        match self.runner {
            Runner::Vitest => command.args([
                "run",
                "--reporter=json",
                &format!("--outputFile={report}"),
                "--coverage.enabled=false",
            ]),
            Runner::Jest => command.args([
                "--json",
                &format!("--outputFile={report}"),
                "--coverage=false",
                "--ci",
            ]),
            Runner::Angular => {
                let project = project.expect("an Angular project");
                command.args([
                    "test",
                    &project.name,
                    "--watch=false",
                    "--no-progress",
                    "--reporters=json",
                    &format!("--output-file={report}"),
                ]);
                command.args(
                    files
                        .iter()
                        .map(|f| format!("--include={}", project.include(f))),
                );
                return command;
            }
        };
        command.args(files);
        command
    }

    /// Runs the given test files (all when empty) and reads every test's
    /// result. In an Angular workspace each project runs its own test files,
    /// one project after the other, within `limit` together.
    /// A run whose packages went missing (another install in the repository
    /// that node_modules links to deletes them first) is tried again after a
    /// wait, twice; then the run fails, instead of every mutant in it
    /// counting as a crash.
    /// The command that starts a test runner to keep alive, with `server` as
    /// its reporter.
    fn warm_command(&self, server: &Path, project: Option<&AngularProject>) -> Command {
        let mut command = Command::new("node");
        command.current_dir(&self.package).arg(&self.script);
        let server = server.to_string_lossy().replace('\\', "/");
        match project {
            Some(project) => command.args([
                "test",
                &project.name,
                "--watch=true",
                "--no-progress",
                &format!("--reporters={server}"),
            ]),
            None => command
                .args([
                    "--watch",
                    &format!("--reporter={server}"),
                    "--coverage.enabled=false",
                ])
                .env("DGF_MUTATED", self.mutated_files()),
        };
        command.envs(warm::runner_file(&self.package).map(|f| ("DGF_RUNNER", f)));
        command
    }

    /// The mutated files, as the server reads them: a JSON list.
    fn mutated_files(&self) -> String {
        let files: BTreeSet<String> = self
            .mutated
            .iter()
            .map(|f| f.to_string_lossy().replace('\\', "/"))
            .collect();
        serde_json::json!(files).to_string()
    }

    /// Does a run in a test runner kept alive for `project`, waiting for a free
    /// one; `None` when there is none and the run has to start one of its own.
    fn warm_run(
        &self,
        project: Option<&AngularProject>,
        run: &WarmRun,
        limit: Duration,
    ) -> Option<TestRun> {
        let name = project.map_or("", |p| p.name.as_str());
        let slots = self.warm.get(name)?;
        loop {
            let mut busy = false;
            for (index, slot) in slots.iter().enumerate() {
                let Ok(mut slot) = slot.try_lock() else {
                    busy = true;
                    continue;
                };
                if let Served::Done(ran) = self.serve(&mut slot, index, project, run, limit) {
                    return ran;
                }
            }
            if !busy {
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Does the run in `slot` if it can.
    fn serve(
        &self,
        slot: &mut Slot,
        index: usize,
        project: Option<&AngularProject>,
        run: &WarmRun,
        limit: Duration,
    ) -> Served {
        let name = project.map_or("", |p| p.name.as_str());
        match slot {
            Slot::Cold => Served::Next,
            Slot::NotStarted if !run.files.is_empty() => Served::Done(None),
            Slot::NotStarted => Served::Done(self.serve_first(slot, index, project, run, limit)),
            Slot::Spare(tries) => {
                let tries = *tries;
                self.serve_on_spare(slot, index, project, run, (limit, tries))
            }
            Slot::Running(_) => Served::Done(run_warm(slot, name, run, limit)),
        }
    }

    /// Starts the first runner, whose first run is `run`: how the run went,
    /// or `None` when it has to start a runner of its own. After a build
    /// that failed the slot stays as it is, and the next build starts a
    /// runner again.
    fn serve_first(
        &self,
        slot: &mut Slot,
        index: usize,
        project: Option<&AngularProject>,
        run: &WarmRun,
        limit: Duration,
    ) -> Option<TestRun> {
        match self.start_warm(slot, (index, None), project, run, limit) {
            WarmStart::Ran(status) => Some(status),
            WarmStart::BuildFailed => Some(TestRun::Failed),
            WarmStart::Refused => {
                *slot = Slot::Cold;
                None
            }
        }
    }

    /// Starts a spare and does the run in it, if it starts.
    fn serve_on_spare(
        &self,
        slot: &mut Slot,
        index: usize,
        project: Option<&AngularProject>,
        run: &WarmRun,
        (limit, tries): (Duration, Tries),
    ) -> Served {
        if !self.start_spare(slot, index, project, tries) {
            return Served::Next;
        }
        let name = project.map_or("", |p| p.name.as_str());
        Served::Done(run_warm(slot, name, run, limit))
    }

    /// Starts a spare, when the memory for it is free; whether it runs. A run
    /// that cannot get one goes on with the runners there are, and a later one
    /// tries again.
    fn start_spare(
        &self,
        slot: &mut Slot,
        index: usize,
        project: Option<&AngularProject>,
        tries: Tries,
    ) -> bool {
        let name = project.map_or("", |p| p.name.as_str());
        if super::log::free_memory().is_some_and(|free| free < FREE_FOR_A_RUNNER) {
            if !tries.short {
                debug!(
                    "warm",
                    "{name}: not enough free memory for another runner yet"
                );
            }
            *slot = Slot::Spare(Tries {
                short: true,
                ..tries
            });
            return false;
        }
        // It runs one test file first: the run without mutants has been.
        let file = self.quickest.get().map_or("-", String::as_str);
        let folder = exec::runs_folder(&self.sandbox).join(format!("spare{index}"));
        let (report, log) = (folder.join("report.json"), folder.join("output.log"));
        let first = WarmRun {
            free: &Cell::default(),
            files: &[],
            env: &[],
            own: false,
            alone: false,
            report: &report,
            log: &log,
            folder: &folder,
        };
        let started = std::fs::create_dir_all(&folder).is_ok()
            && matches!(
                self.start_warm(slot, (index, Some(file)), project, &first, SPARE_START),
                WarmStart::Ran(_)
            );
        if !started {
            *slot = after_failed_start(tries);
        }
        started
    }

    /// Starts the test runner to keep alive, number `index`, which does its first
    /// run: of one test file, when it has one, whatever `run` says.
    fn start_warm(
        &self,
        slot: &mut Slot,
        (index, file): (usize, Option<&str>),
        project: Option<&AngularProject>,
        run: &WarmRun,
        limit: Duration,
    ) -> WarmStart {
        let name = project.map_or("", |p| p.name.as_str());
        let started = Instant::now();
        let tag = name.replace(|c: char| !c.is_alphanumeric(), "-");
        let folder = exec::runs_folder(&self.sandbox).join(format!("warm{tag}-{index}"));
        let server = match warm::server_file(&folder) {
            Ok(server) => server,
            Err(err) => {
                debug!("warm", "{name}: {err}");
                return WarmStart::Refused;
            }
        };
        let mut command = self.warm_command(&server, project);
        command.envs(file.map(|file| ("DGF_SPARE", file)));
        match Warm::start(command, &folder, self.jobs, run, limit) {
            Started::Ready(warm, status) => {
                debug!(
                    "warm",
                    "{name}: runner {} built and did its first run in {:.1} s; it stays alive for the mutants",
                    index + 1,
                    started.elapsed().as_secs_f64()
                );
                if index == 0 {
                    self.repeats.store(warm.can.repeat, Ordering::Relaxed);
                    self.copies.store(warm.can.copy, Ordering::Relaxed);
                    self.shares.store(warm.can.shares, Ordering::Relaxed);
                }
                *slot = Slot::Running(warm);
                WarmStart::Ran(status)
            }
            Started::BuildFailed(output) => {
                debug!(
                    "warm",
                    "{name}: the build of the tests failed after {:.1} s",
                    started.elapsed().as_secs_f64()
                );
                // The run's log is where its errors are looked for.
                match std::fs::copy(&output, run.log) {
                    Ok(_) => WarmStart::BuildFailed,
                    Err(_) => WarmStart::Refused,
                }
            }
            Started::Refused(reason) => {
                debug!(
                    "warm",
                    "{name}: runner {} not kept alive after {:.1} s: {reason}",
                    index + 1,
                    started.elapsed().as_secs_f64()
                );
                WarmStart::Refused
            }
        }
    }

    /// Whether every project's first test runner stayed alive through its first run.
    fn all_warm(&self) -> bool {
        !self.warm.is_empty()
            && self.warm.values().all(|slots| {
                slots
                    .first()
                    .is_some_and(|slot| slot.lock().is_ok_and(|s| matches!(*s, Slot::Running(_))))
            })
    }

    fn run(
        &self,
        files: &[String],
        env: &[(&str, String)],
        limit: Duration,
        folder: &Path,
    ) -> Result<(TestRun, Report), String> {
        for _ in 0..2 {
            let ran = self.run_once(files, env, limit, folder)?;
            if !ran.1.outcome.is_empty() || !packages_missing(folder) {
                return Ok(ran);
            }
            super::progress("the test runner could not load its packages (Cannot find module ... node_modules): waiting 20 s for the install that removed them, then running again");
            std::thread::sleep(PACKAGES_WAIT);
        }
        let ran = self.run_once(files, env, limit, folder)?;
        if ran.1.outcome.is_empty() && packages_missing(folder) {
            return Err(format!(
                "the test runner could not load its packages from {} three times (\"Cannot find module\"): is an install (npm ci, npm install) running in the repository? Run again when it is done",
                self.package.join("node_modules").display()
            ));
        }
        Ok(ran)
    }

    fn run_once(
        &self,
        files: &[String],
        env: &[(&str, String)],
        limit: Duration,
        folder: &Path,
    ) -> Result<(TestRun, Report), String> {
        let started = Instant::now();
        let mut status = TestRun::Passed;
        let mut reports = Vec::new();
        let mut most_free = 0;
        let env = &self.with_names(env)[..];
        let has = |names: &[&str]| env.iter().any(|(name, _)| names.contains(name));
        let files = match self.narrowed.get() {
            Some(every) if files.is_empty() => &every.files,
            _ => files,
        };
        for (n, (project, files)) in self.runs(files).into_iter().enumerate() {
            let report = folder.join(format!("report-{n}.json"));
            let log = folder.join(exec::log_name(n));
            // A run that is stopped before it writes its report must not be
            // read as the run that used this folder before it.
            let _ = std::fs::remove_file(&report);
            let left = limit.saturating_sub(started.elapsed());
            let free = Cell::new(0);
            let warm = self.warm_run(
                project,
                &WarmRun {
                    free: &free,
                    files: &files,
                    env,
                    own: has(&OWN_RUNNER),
                    alone: has(&["DGF_ALONE"]) && !has(&[LOADS_SHARE]),
                    report: &report,
                    log: &log,
                    folder,
                },
                left,
            );
            let ran = match warm {
                Some(ran) => ran,
                None => {
                    let mut command = self.command(&report, &files, project);
                    command.envs(env.iter().map(|(k, v)| (*k, v.as_str())));
                    let left = limit.saturating_sub(started.elapsed());
                    let (ran, share) = exec::run(command, left, &log)?;
                    free.set(share);
                    ran
                }
            };
            status = worse(status, ran);
            reports.extend(JsonReport::read(&report));
            most_free = free.get().max(most_free);
            if status == TestRun::TimedOut {
                break;
            }
        }
        let report = Report {
            free: most_free,
            ..self.merged(reports)
        };
        Ok((status, report))
    }

    /// `env` with the names that several test files have, once they are known.
    fn with_names<'e>(&self, env: &[(&'e str, String)]) -> Vec<(&'e str, String)> {
        let mut env = env.to_vec();
        if self.names.get().is_some_and(|names| !names.is_empty()) {
            let file = self.names_file().to_string_lossy().into_owned();
            env.push(("DGF_SHARED", file));
        }
        env
    }

    /// What the `reports` of one run say together.
    fn merged(&self, reports: Vec<JsonReport>) -> Report {
        let none = Names::default();
        let names = self.names_in(&reports).unwrap_or(&none);
        let mut merged = Report::default();
        for report in reports {
            merged.merge(Report::of(report, &self.package, self.runner, names));
        }
        merged
    }

    fn names_file(&self) -> PathBuf {
        exec::runs_folder(&self.sandbox).join("shared-names.json")
    }

    /// The names that several test files have a test of. The first run with
    /// tests tells: that is the one without mutants, which runs all of them.
    fn names_in(&self, reports: &[JsonReport]) -> Option<&Names> {
        let mut files = reports.iter().flat_map(|report| &report.files);
        if files.all(|file| file.tests.is_empty()) {
            return self.names.get();
        }
        Some(self.names.get_or_init(|| {
            let files = reports.iter().flat_map(|report| &report.files);
            let homes: Vec<(String, &JsonFile)> =
                files.map(|f| (f.home(&self.package), f)).collect();
            let tests = homes.iter().flat_map(|(home, file)| {
                let names = file.tests.iter().flat_map(names_of);
                names.map(|name| (name, home.as_str()))
            });
            let names = Names::of(tests);
            match names.is_empty() || names.write(&self.names_file(), &self.package).is_ok() {
                true => names,
                false => Names::default(),
            }
        }))
    }

    /// The runs a set of test files needs: one, or with Angular one per
    /// project, each with the files it holds (every project when `files` is
    /// empty, which runs all their tests).
    fn runs(&self, files: &[String]) -> Vec<(Option<&AngularProject>, Vec<String>)> {
        if self.angular.is_empty() {
            return vec![(None, files.to_vec())];
        }
        self.angular
            .iter()
            .filter_map(|project| {
                let own: Vec<String> = files
                    .iter()
                    .filter(|f| self.owner(f).is_some_and(|o| o.name == project.name))
                    .cloned()
                    .collect();
                (files.is_empty() || !own.is_empty()).then_some((Some(project), own))
            })
            .collect()
    }

    /// Runs every test with no mutant on, noting which test reaches which mutant.
    fn baseline(&self, budget: Budget) -> Result<Baseline, String> {
        let folder = fresh_folder(&self.sandbox, "baseline")?;
        let reached = folder.join("reach");
        std::fs::create_dir_all(&reached).map_err(|err| err.to_string())?;
        let started = Instant::now();
        let env = [("DGF_REACH", reached.to_string_lossy().into_owned())];
        let (status, report) = self.run(&[], &env, budget.limit(HOUR), &folder)?;
        Ok(Baseline {
            status,
            report,
            folder,
            reached,
            wall: started.elapsed(),
        })
    }

    /// Angular builds the tests before it runs them, and its compiler refuses
    /// what tsc lets through in a mutated file, whose type checks are off: a
    /// template that no longer fits a type a mutant changed, an argument it
    /// reads as written, syntax the bundler does not take. So the run without
    /// mutants is the last step of an Angular build. When the build in it
    /// fails, its errors go the way of any compiler's, and the mutants behind
    /// them come out instead of the whole run ending. A run that got past the
    /// build is kept for [`Engine::reach`], while the mutated files stay as
    /// they are.
    fn build_tests(&self, budget: Budget) -> Result<(), BuildError> {
        if self.angular.is_empty() {
            return Ok(());
        }
        let stamp = self.stamp();
        let mut built = self.built.lock().unwrap_or_else(PoisonError::into_inner);
        if built.kept.as_ref().is_some_and(|(of, _)| *of == stamp) {
            return Ok(());
        }
        built.kept = None;
        built.count += 1;
        // A runner kept alive holds a build of what the files were.
        self.restart_runners();
        super::progress(&match built.count {
            1 => "building the tests and running them once to see which test reaches which mutant"
                .to_string(),
            n => format!("building the tests again with the mutants now in (build {n})"),
        });
        let Ok(ran) = self.baseline(budget) else {
            // `reach` runs into the same, and says so.
            return Ok(());
        };
        let errors = build_errors(&ran.folder);
        if errors.is_empty() {
            built.kept = Some((stamp, ran));
            return Ok(());
        }
        self.restart_runners();
        Err(BuildError::Errors(errors))
    }

    /// The run without mutants the last build ended with, when the mutated
    /// files are still what it ran.
    fn built_baseline(&self) -> Option<Baseline> {
        let mut built = self.built.lock().unwrap_or_else(PoisonError::into_inner);
        let (of, ran) = built.kept.take()?;
        (of == self.stamp()).then_some(ran)
    }

    /// What the mutated files hold now, as one number.
    fn stamp(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut files: Vec<&PathBuf> = self.mutated.iter().collect();
        files.sort();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for file in files {
            file.hash(&mut hasher);
            std::fs::read(file).ok().hash(&mut hasher);
        }
        hasher.finish()
    }

    /// Stops the test runners kept alive: the next run starts them again.
    fn restart_runners(&self) {
        for slots in self.warm.values() {
            for (index, slot) in slots.iter().enumerate() {
                let mut slot = slot.lock().unwrap_or_else(PoisonError::into_inner);
                *slot = if index == 0 {
                    Slot::NotStarted
                } else {
                    Slot::Spare(Tries::default())
                };
            }
        }
    }

    /// What a run that repeated tests shows. When no mutant took effect in it,
    /// dgf's runner does not work here: nothing of the run counts, and later runs
    /// carry one mutant per test.
    fn attempts_of(
        &self,
        attempted: &str,
        took_effect: &str,
        timed_out: bool,
        reach: &Reach,
    ) -> PackRun {
        let exec::Noted { activated, endless } = exec::Noted::read(took_effect);
        let works = !activated.is_empty();
        if !works && timed_out {
            return None;
        }
        if !works {
            debug!(
                "warm",
                "repeating tests does not work here: one mutant per test from here on"
            );
            self.repeats.store(false, Ordering::Relaxed);
        }
        let attempts = match works {
            true => Attempts::read(attempted),
            false => Attempts::default(),
        };
        self.run_whole(attempts.whole.iter().filter_map(|t| reach.home.get(t)));
        Some(TestResults {
            attempts: Some(attempts),
            activated: Some(activated),
            endless,
            timed_out,
            ..TestResults::default()
        })
    }

    /// Settles what failed in tests that cannot repeat: such a test has to pass
    /// twice when only its file runs, with no mutant on. That is tried once.
    fn settle_alone(
        &self,
        attempts: &mut Attempts,
        reach: &Reach,
        limit: Duration,
        folder: &Path,
    ) -> Result<(), String> {
        let mut known = self.alone.lock().unwrap_or_else(PoisonError::into_inner);
        let tests = attempts.alone.iter().map(|(test, _)| test.clone());
        let open: BTreeSet<String> = tests.filter(|t| !known.contains_key(t)).collect();
        if !open.is_empty() {
            let files = files_holding(&open, &reach.home, self.runner);
            let mut sound = open.clone();
            for _ in 0..2 {
                let (_, clean) = self.run(&files, &[], self.budget.limit(limit), folder)?;
                sound.retain(|test| clean.outcome.get(test) == Some(&true));
            }
            debug!(
                "warm",
                "{open:?} cannot repeat; by themselves these pass: {sound:?}"
            );
            known.extend(open.into_iter().map(|t| (t.clone(), sound.contains(&t))));
        }
        attempts.settle_alone(|test| known.get(test) == Some(&true));
        Ok(())
    }

    /// Which tests were found to need other test files.
    fn fails_alone(&self) -> Option<String> {
        let known = self.alone.lock().unwrap_or_else(PoisonError::into_inner);
        let fail: BTreeSet<&String> = known.iter().filter(|t| !t.1).map(|t| t.0).collect();
        (!fail.is_empty()).then(|| {
            format!(
                "{} tests fail without any mutant when only their file runs, so they kill no mutant: {fail:?}",
                fail.len()
            )
        })
    }

    /// Has these test files run whole from here on.
    fn run_whole<'f>(&self, files: impl Iterator<Item = &'f String>) {
        let mut whole = self.whole.lock().unwrap_or_else(PoisonError::into_inner);
        for file in files {
            if whole.insert(file.clone()) {
                debug!(
                    "warm",
                    "{file}: a test needs another one of the file, so it runs whole"
                );
            }
        }
    }

    /// The files that run whole, as dgf's Vitest runner reads them.
    fn whole_list(&self) -> String {
        let whole = self.whole.lock().unwrap_or_else(PoisonError::into_inner);
        whole.iter().map(|file| format!("{file}\n")).collect()
    }

    /// What the run without mutants, which took `wall`, says about reach.
    fn reach_of(
        &self,
        report: Report,
        flaky: BTreeSet<String>,
        wall: Duration,
        reached: &Path,
    ) -> Reach {
        self.remember_narrowed(&report);
        if let Some(file) = quickest_file(&report) {
            let _ = self.quickest.set(file.replace('\\', "/"));
        }
        // Each name is stored twice (Vitest's and Jest's spelling).
        let tests: Duration = report.times.values().sum::<Duration>() / 2;
        let mut per_file = wall.saturating_sub(tests);
        if self.all_warm() {
            per_file = per_file.min(WARM_MOST_STARTUP);
        }
        let startup = report
            .home
            .values()
            .map(|file| {
                let load = report.loads.get(file).copied();
                (file.clone(), load.unwrap_or(per_file))
            })
            .collect();
        let package = self
            .package
            .strip_prefix(&self.sandbox)
            .unwrap_or(Path::new(""));
        // A repeat costs little more than the test: its file is loaded once.
        let again = match self.repeats_tests() {
            true => report
                .times
                .iter()
                .map(|(t, time)| (t.clone(), *time * 2))
                .collect(),
            false => HashMap::new(),
        };
        let mut reach = Reach {
            failing: failing_tests(&report.outcome),
            flaky,
            queuing: report.queuing.iter().cloned().collect(),
            files: report
                .home
                .iter()
                .map(|(test, file)| {
                    (
                        test.clone(),
                        vec![package.join(file).to_string_lossy().replace('\\', "/")],
                    )
                })
                .collect(),
            home: report.home,
            times: report.times,
            startup,
            duration: wall,
            whole_homes: true,
            again,
            hits: exec::Hits::read(reached),
            ..Reach::default()
        };
        let none = Names::default();
        let names = self.names.get().unwrap_or(&none);
        reach.hits.split(names);
        for line in lines_of(reached, "reach-") {
            add_reach(&mut reach, &line, &self.package, names);
        }
        reach
    }

    /// When the run without mutants took only the test files that import a
    /// mutated file, no later run takes more.
    fn remember_narrowed(&self, report: &Report) {
        let Some((chosen, all)) = report.narrowed else {
            return;
        };
        let files: BTreeSet<String> = report.home.values().cloned().collect();
        debug!(
            "reach",
            "{chosen} of {all} test files import a mutated file: only they run"
        );
        let _ = self.narrowed.set(Narrowed {
            files: files.iter().map(|f| pattern(f, self.runner)).collect(),
            chosen,
            all,
        });
    }

    /// Runs the test files of the tests that failed with no mutant once more,
    /// still recording reach: tests that pass now count as passing (a test
    /// that fails only now and then would otherwise take every mutant only it
    /// reaches with it). Returns those tests.
    fn run_failing_again(
        &self,
        report: &mut Report,
        env: &[(&str, String)],
        budget: Budget,
        folder: &Path,
    ) -> BTreeSet<String> {
        let failing = failing_tests(&report.outcome);
        if failing.is_empty() {
            return BTreeSet::new();
        }
        let again = folder.join("again");
        let files = self.files_for(
            &failing,
            &Reach {
                home: report.home.clone(),
                ..Reach::default()
            },
        );
        let ran = std::fs::create_dir_all(&again)
            .map_err(|err| err.to_string())
            .and_then(|()| self.run(&files, env, budget.limit(HOUR), &again));
        let (status, second) = match ran {
            Ok(ran) => ran,
            Err(err) => {
                debug!("reach", "the failing tests could not run again: {err}");
                return BTreeSet::new();
            }
        };
        let flaky: BTreeSet<String> = failing
            .into_iter()
            .filter(|test| second.outcome.get(test) == Some(&true))
            .collect();
        debug!(
            "reach",
            "{} test names failed with no mutant; run again ({} test files, {status:?}), {} of them passed",
            failing_tests(&report.outcome).len(),
            files.len(),
            flaky.len()
        );
        for test in &flaky {
            report.outcome.insert(test.clone(), true);
        }
        flaky
    }

    /// The chosen Angular project a file (relative to the package) is in.
    fn owner(&self, file: &str) -> Option<&AngularProject> {
        let file = file.replace('\\', "/");
        self.angular
            .iter()
            .filter(|p| p.root.is_empty() || file.starts_with(&format!("{}/", p.root)))
            .max_by_key(|p| p.root.len())
    }

    /// Type-checks one Angular project's tests (its tsconfig.spec.json): the
    /// errors in mutated files.
    fn type_check(
        &self,
        project: &AngularProject,
        budget: Budget,
    ) -> Result<Vec<String>, BuildError> {
        let config = self.package.join(&project.root).join("tsconfig.spec.json");
        let tsc = script_at(&self.package, "node_modules/typescript/bin/tsc");
        let (true, Some(tsc)) = (config.exists(), tsc) else {
            return Ok(Vec::new());
        };
        let mut command = Command::new("node");
        command
            .current_dir(&self.package)
            .arg(tsc)
            .args(["--noEmit", "--pretty", "false", "-p"])
            .arg(&config);
        let Some((_, text)) = exec::output(command, budget.limit(HOUR))
            .map_err(|err| BuildError::Errors(vec![format!("could not run tsc: {err}")]))?
        else {
            return Err(BuildError::OutOfTime);
        };
        let errors: Vec<String> = text
            .lines()
            .filter(|line| {
                error_location(line).is_some_and(|(path, _)| {
                    self.mutated.contains(&absolute(&self.package.join(path)))
                })
            })
            .map(str::to_string)
            .collect();
        Ok(errors)
    }

    /// The test files a mutant's solo run needs: those of the tests that
    /// reach it, and those that load it outside a test. Empty, which runs
    /// every test, when it is reached outside a test in files not known.
    fn solo_files(&self, mutant: usize, reach: &Reach) -> Vec<String> {
        let loaded = reach.outside_files.get(&mutant);
        if reach.outside.contains(&mutant) && loaded.is_none() {
            return Vec::new();
        }
        let mut files: BTreeSet<String> = reach
            .by_mutant
            .get(&mutant)
            .map(|tests| self.files_for(tests, reach).into_iter().collect())
            .unwrap_or_default();
        files.extend(
            loaded
                .into_iter()
                .flatten()
                .map(|f| pattern(f, self.runner)),
        );
        files.into_iter().collect()
    }

    /// Test files (relative to the package) holding `tests`.
    fn files_for(&self, tests: &BTreeSet<String>, reach: &Reach) -> Vec<String> {
        files_holding(tests, &reach.home, self.runner)
    }
}

/// Test files holding `tests`, by the `home` of each, as `runner` takes them.
fn files_holding(
    tests: &BTreeSet<String>,
    home: &HashMap<String, String>,
    runner: Runner,
) -> Vec<String> {
    let files: BTreeSet<&String> = tests.iter().filter_map(|t| home.get(t)).collect();
    files.into_iter().map(|f| pattern(f, runner)).collect()
}

/// The tests that pass without mutants and failed here.
fn newly_failing(report: &Report, reach: &Reach) -> BTreeSet<String> {
    &failing_tests(&report.outcome) - &reach.failing
}

/// What a mutant reached while modules load comes to, after its `first` run.
/// Every test of a file runs with it, so a failure there is not its doing by
/// itself: nobody having noticed, every test runs (`widen`), and a kill among
/// all of them has to hold in the files that failed, which can fail by their
/// order in one process. Then the failures are settled as for any mutant: a test
/// that fails with no mutant too (it depends on the clock, say) killed nothing.
///
/// `run` runs test files (every one when there are none), with the mutant on
/// or without any. A run that was cut off decides nothing: the whole then
/// counts as cut off.
fn settle_outside(
    widen: bool,
    reach: &Reach,
    runner: Runner,
    first: (TestRun, Report),
    mut run: impl FnMut(&[String], bool) -> Result<(TestRun, Report), String>,
) -> Result<(TestRun, Report), String> {
    let (status, report) = match first.0 {
        TestRun::TimedOut => return Ok(first),
        _ if widen => with_every_test(reach, runner, &mut run)?,
        _ => first,
    };
    settle_failures(1, reach, runner, (status, report), run)
}

/// What a mutant that tests reach comes to, after its `first` run. A test can fail
/// now and then by itself, more so as the first of its process. So a failure is the
/// mutant's when, `rounds` times, the test passes without it in a new process and
/// then fails with it in another one. A run with the mutant that was cut off says
/// nothing against that; one without it leaves the whole undecided.
fn settle_failures(
    rounds: usize,
    reach: &Reach,
    runner: Runner,
    first: (TestRun, Report),
    mut run: impl FnMut(&[String], bool) -> Result<(TestRun, Report), String>,
) -> Result<(TestRun, Report), String> {
    let (status, report) = first;
    let failed = newly_failing(&report, reach);
    if status == TestRun::TimedOut {
        return Ok((status, report));
    }
    let mut noticed = failed.clone();
    for _ in 0..rounds {
        if noticed.is_empty() {
            break;
        }
        let files = files_holding(&noticed, &report.home, runner);
        let Some(anyway) = fail_anyway(&noticed, &files, &mut run)? else {
            return Ok((TestRun::TimedOut, report));
        };
        noticed = &noticed - &anyway;
        if !noticed.is_empty() {
            let (_, again) = run(&files, true)?;
            noticed.retain(|test| again.outcome.get(test) != Some(&true));
        }
    }
    let by_itself = &failed - &noticed;
    Ok(without_what_fails_anyway(status, report, &by_itself))
}

/// Every test with the mutant on, then the files that failed on their own.
fn with_every_test(
    reach: &Reach,
    runner: Runner,
    run: &mut impl FnMut(&[String], bool) -> Result<(TestRun, Report), String>,
) -> Result<(TestRun, Report), String> {
    let (status, mut report) = run(&[], true)?;
    let failed = newly_failing(&report, reach);
    if status == TestRun::TimedOut || failed.is_empty() {
        return Ok((status, report));
    }
    let (status, again) = run(&files_holding(&failed, &report.home, runner), true)?;
    report.merge(again);
    Ok((status, report))
}

/// Which of the `failed` tests fail with no mutant too; `None` when a run was
/// cut off, which tells nothing. On a busy machine a test can fail once
/// without any mutant: what would dismiss every failure has to happen twice.
fn fail_anyway(
    failed: &BTreeSet<String>,
    files: &[String],
    run: &mut impl FnMut(&[String], bool) -> Result<(TestRun, Report), String>,
) -> Result<Option<BTreeSet<String>>, String> {
    let mut anyway = failed.clone();
    for _ in 0..2 {
        let (status, clean) = run(files, false)?;
        if status == TestRun::TimedOut {
            return Ok(None);
        }
        anyway = &anyway & &failing_tests(&clean.outcome);
        if anyway != *failed {
            break;
        }
    }
    Ok(Some(anyway))
}

/// The Angular projects holding `files`, each once.
fn angular_projects(package: &Path, sandbox: &Path, files: &[FileMutants]) -> Vec<AngularProject> {
    let mut angular: Vec<AngularProject> = Vec::new();
    for project in files
        .iter()
        .filter_map(|file| angular_project(package, &sandbox.join(&file.relative)))
    {
        if !angular.iter().any(|p| p.name == project.name) {
            angular.push(project);
        }
    }
    angular
}

/// How many spare runners a run of `mutants` is worth, at `jobs` at a time.
fn spares_for(mutants: usize, jobs: usize) -> usize {
    (mutants / MUTANTS_PER_RUNNER)
        .min(jobs.saturating_sub(1))
        .min(MOST_SPARES)
}

/// What a spare that did not start is from then on.
fn after_failed_start(tries: Tries) -> Slot {
    let failed = tries.failed + 1;
    match failed < SPARE_TRIES {
        true => Slot::Spare(Tries { failed, ..tries }),
        false => Slot::Cold,
    }
}

/// The test file that takes least, loading it included.
fn quickest_file(report: &Report) -> Option<&String> {
    let mut times: BTreeMap<&String, Duration> = BTreeMap::new();
    for (test, home) in &report.home {
        let load = report.loads.get(home).copied().unwrap_or_default();
        let time = report.times.get(test).copied().unwrap_or_default();
        *times.entry(home).or_insert(load) += time;
    }
    let least = times.into_iter().min_by_key(|(_, time)| *time);
    least.map(|(home, _)| home)
}

/// Places for the test runners to keep alive; Jest has none.
fn warm_slots(
    runner: Runner,
    angular: &[AngularProject],
    spares: usize,
) -> HashMap<String, Vec<Mutex<Slot>>> {
    let slots = || {
        std::iter::once(Slot::NotStarted)
            .chain((0..spares).map(|_| Slot::Spare(Tries::default())))
            .map(Mutex::new)
            .collect::<Vec<_>>()
    };
    match runner {
        Runner::Jest => HashMap::new(),
        Runner::Vitest => HashMap::from([(String::new(), slots())]),
        Runner::Angular => angular.iter().map(|p| (p.name.clone(), slots())).collect(),
    }
}

/// Does a run in the runner in `slot`; `None` when it has gone, and the run
/// has to start one of its own.
fn run_warm(slot: &mut Slot, name: &str, run: &WarmRun, limit: Duration) -> Option<TestRun> {
    let Slot::Running(warm) = slot else {
        return None;
    };
    let started = Instant::now();
    let ran = warm.run(run, limit);
    debug!(
        "warm",
        "{name}: {} test files in {:.1} s: {ran:?}",
        run.files.len(),
        started.elapsed().as_secs_f64()
    );
    let stuck = warm.stuck;
    match ran {
        Ok(status) => {
            if stuck {
                *slot = Slot::Spare(Tries::default());
            }
            Some(status)
        }
        Err(reason) => {
            debug!("warm", "{name}: no longer kept alive: {reason}");
            // A new one takes no longer to start than a run that starts its own.
            *slot = Slot::Spare(Tries::default());
            None
        }
    }
}

/// An error when no test ran because a test file failed to load.
fn nothing_ran(report: &Report, folder: &Path) -> Result<(), String> {
    match &report.first_failure {
        Some(failure) if report.outcome.is_empty() => Err(format!(
            "no test ran without mutants; the first test file that failed: {failure} (all results: {})",
            folder.join("report.json").display()
        )),
        _ => Ok(()),
    }
}

/// `report` with the tests that fail `anyway`, with no mutant, counted as
/// passed: they say nothing about the mutant.
fn without_what_fails_anyway(
    status: TestRun,
    mut report: Report,
    anyway: &BTreeSet<String>,
) -> (TestRun, Report) {
    for test in anyway {
        report.outcome.insert(test.clone(), true);
    }
    let failed = report.outcome.values().any(|passed| !passed);
    let status = if status == TestRun::Failed && !failed {
        TestRun::Passed
    } else {
        status
    };
    (status, report)
}

/// Whether a mutant reached while modules load, which the test files that
/// loaded it did not notice, has to run with every test. Where test files share
/// a process, a module loads once, under the first test file that needs it, so
/// the files that loaded it are not all the files that use it.
fn needs_every_test(mutant: usize, files: &[String], report: &Report, reach: &Reach) -> bool {
    let noticed = report
        .outcome
        .iter()
        .any(|(test, passed)| !*passed && !reach.failing.contains(test));
    reach.outside.contains(&mutant) && !files.is_empty() && !noticed
}

/// Whether tests the mutant's own run was for did not report. The runner runs
/// every test of the files it is given, so a test file that loads the mutant
/// and reports nothing did not load, and a failed run without one of the tests
/// that reach the mutant lost its process. (A run that passed only names a
/// test differently, from a value the mutant changed.)
fn lost_tests(mutant: usize, reach: &Reach, status: TestRun, report: &Report) -> bool {
    let slashes = |file: &String| file.replace('\\', "/");
    let reported: HashSet<String> = report.home.values().map(slashes).collect();
    let with_tests: HashSet<String> = reach.home.values().map(slashes).collect();
    let loaded = reach.outside_files.get(&mutant).into_iter().flatten();
    let mut tests = reach.by_mutant.get(&mutant).into_iter().flatten();
    loaded
        .map(slashes)
        .any(|file| with_tests.contains(&file) && !reported.contains(&file))
        || (status == TestRun::Failed && tests.any(|t| !report.outcome.contains_key(t)))
}

/// A test's name as the frameworks spell it: "describe > test" (Vitest) and
/// "describe test" (Jest).
fn names_of(test: &JsonTest) -> [String; 2] {
    let mut parts = test.ancestors.clone();
    parts.push(test.title.clone());
    [parts.join(" > "), parts.join(" ")]
}

/// The words that set only a mock's next value.
const QUEUES: [&str; 2] = ["ValueOnce(", "ImplementationOnce("];

/// The words that start a test, or code that runs for every test.
const TEST_STARTS: [&str; 2] = ["it(", "test("];
const SHARED_STARTS: [&str; 2] = ["beforeEach(", "beforeAll("];

/// Which tests of a test file queue a mock's next value: `None` when the file
/// queues none; inside it, `None` when any test may, because a hook, a helper
/// above the tests or a generated title does it.
fn queuing_titles(text: &str) -> Option<Option<HashSet<&str>>> {
    let queues_in = |part: &str| QUEUES.iter().any(|q| part.contains(q));
    if !queues_in(text) {
        return None;
    }
    let starts = block_starts(text);
    let first = starts.first().map_or(text.len(), |(at, _)| *at);
    if queues_in(&text[..first]) {
        return Some(None);
    }
    let mut titles = HashSet::new();
    for (index, (at, shared)) in starts.iter().enumerate() {
        let end = starts.get(index + 1).map_or(text.len(), |(next, _)| *next);
        let block = &text[*at..end];
        if !queues_in(block) {
            continue;
        }
        match (shared, title_of(block)) {
            (false, Some(title)) => titles.insert(title),
            _ => return Some(None),
        };
    }
    Some(Some(titles))
}

/// Where each test or hook starts, and whether it is a hook.
fn block_starts(text: &str) -> Vec<(usize, bool)> {
    let mut starts: Vec<(usize, bool)> = Vec::new();
    for (words, shared) in [(TEST_STARTS, false), (SHARED_STARTS, true)] {
        for word in words {
            starts.extend(
                text.match_indices(word)
                    .filter(|(at, _)| starts_word(text, *at))
                    .map(|(at, _)| (at, shared)),
            );
        }
    }
    starts.sort_unstable();
    starts
}

fn starts_word(text: &str, at: usize) -> bool {
    text[..at]
        .chars()
        .next_back()
        .is_none_or(|c| !c.is_alphanumeric() && c != '_' && c != '.')
}

/// The title of a test that starts `block`, when it is one plain string.
fn title_of(block: &str) -> Option<&str> {
    let after = block[block.find('(')? + 1..].trim_start();
    let quote = after.chars().next().filter(|c| "'\"`".contains(*c))?;
    let rest = &after[1..];
    let title = &rest[..rest.find(quote)?];
    (!title.contains('\\') && !title.contains("${")).then_some(title)
}

/// What a pack's run shows. A test that failed although its mutant never took
/// effect in it failed by what an earlier test left behind (a mock's queued
/// value, say), and a pass there says nothing: the shared logic gives both
/// mutants a run alone.
fn pack_results(
    outcome: HashMap<String, bool>,
    plan: &[(String, usize)],
    took_effect: &str,
) -> TestResults {
    let exec::Noted { activated, endless } = exec::Noted::read(took_effect);
    let polluted = plan
        .iter()
        .filter(|pair| outcome.get(&pair.0) == Some(&false) && !activated.contains(*pair))
        .map(|(test, _)| test.clone())
        .collect();
    TestResults {
        polluted,
        activated: Some(activated),
        endless,
        ..TestResults::of(outcome)
    }
}

impl NodeTests {
    /// What came of `loads`, and those of them that never started.
    fn load_once(
        &self,
        loads: &[Load],
        reach: &Reach,
        kind: together::Kind,
        limit: Duration,
        tag: &str,
    ) -> Result<(Loads, Vec<Load>), String> {
        let folder = fresh_folder(&self.sandbox, tag)?;
        let path = |name: &str| folder.join(name).to_string_lossy().into_owned();
        // Each load takes a line of the plan, by making its folder in `taken`.
        let lines: String = loads
            .iter()
            .map(|(file, ids)| {
                let ids: Vec<String> = ids.iter().map(usize::to_string).collect();
                format!("{file}\t{}\n", ids.join(","))
            })
            .collect();
        let ids = loads.iter().filter_map(|(_, ids)| ids.first());
        let tests: HashMap<usize, &BTreeSet<String>> = ids
            .filter_map(|id| Some((*id, together::needed(*id, reach)?)))
            .collect();
        std::fs::create_dir_all(path("taken"))
            .and_then(|()| std::fs::write(path("alone.txt"), lines))
            .and_then(|()| std::fs::write(path("tests.json"), serde_json::json!(tests).to_string()))
            .and_then(|()| {
                let failing = serde_json::json!(reach.failing).to_string();
                std::fs::write(path("failing.json"), failing)
            })
            .map_err(|err| err.to_string())?;
        let mut env = vec![
            ("DGF_ALONE", path("alone.txt")),
            ("DGF_ALONE_TAKEN", path("taken")),
            ("DGF_ALONE_SAID", path("said.txt")),
            ("DGF_ALONE_TESTS", path("tests.json")),
            ("DGF_FAILING", path("failing.json")),
            ("DGF_WHOLE", self.whole_list()),
            blocked(reach.times.keys(), reach),
        ];
        if let together::Kind::Reach(_) = kind {
            let reached = folder.join("reach");
            std::fs::create_dir_all(&reached).map_err(|err| err.to_string())?;
            env.push(("DGF_REACH", path("reach")));
        }
        if let Some(tests) = kind.tests() {
            std::fs::write(path("only.json"), serde_json::json!(tests).to_string())
                .map_err(|err| err.to_string())?;
            env.push((LOADS_SHARE, "1".to_string()));
            env.push(("DGF_ONLY", path("only.json")));
        }
        let copies: Vec<String> = loads.iter().map(|(file, _)| file.clone()).collect();
        self.run(&copies, &env, limit, &folder)?;
        let said = std::fs::read_to_string(path("said.txt")).unwrap_or_default();
        let lost = not_taken(loads, Path::new(&path("taken")));
        Ok((Loads::read(&said), lost))
    }
}

impl Engine for NodeTests {
    fn repeats_tests(&self) -> bool {
        self.repeats.load(Ordering::Relaxed)
    }

    fn whole_files(&self) -> Option<BTreeSet<String>> {
        let whole = self.whole.lock().unwrap_or_else(PoisonError::into_inner);
        self.repeats_tests().then(|| whole.clone())
    }

    fn confirms_survivors(&self) -> bool {
        true
    }

    /// A runner kept alive does one run at a time: another one would only wait
    /// for it, and could have held the mutants that come back meanwhile.
    fn places(&self, jobs: usize) -> usize {
        let runners = self.warm.values().map(Vec::len).max();
        runners
            .filter(|_| self.all_warm())
            .map_or(jobs, |n| n.min(jobs))
    }

    fn confirms_together(&self) -> bool {
        self.repeats_tests() && self.copies.load(Ordering::Relaxed)
    }

    fn loads_apart(&self) -> bool {
        self.confirms_together() && !self.shares.load(Ordering::Relaxed)
    }

    fn loads_share(&self) -> bool {
        self.shares.load(Ordering::Relaxed)
    }

    fn crowd(
        &self,
        mutants: &[usize],
        tests: Option<&BTreeSet<String>>,
        reach: &Reach,
        limit: Duration,
        tag: &str,
        stops: bool,
    ) -> Result<Option<SoloRun>, String> {
        if !self.repeats_tests() {
            return Ok(None);
        }
        let folder = fresh_folder(&self.sandbox, tag)?;
        let path = |name: &str| folder.join(name).to_string_lossy().into_owned();
        let on: Vec<String> = mutants.iter().map(usize::to_string).collect();
        let mut env = vec![
            ("DGF_MUTANT", on.join(",")),
            ("DGF_ACTIVATED", path("activated.txt")),
            blocked(reach.times.keys(), reach),
        ];
        if let Some(tests) = tests {
            std::fs::write(path("only.json"), serde_json::json!(tests).to_string())
                .map_err(|err| err.to_string())?;
            env.push(("DGF_ONLY", path("only.json")));
            env.push(("DGF_WHOLE", self.whole_list()));
        }
        if stops {
            std::fs::write(
                path("failing.json"),
                serde_json::json!(reach.failing).to_string(),
            )
            .map_err(|err| err.to_string())?;
            env.push(("DGF_FAILING", path("failing.json")));
        }
        let files = tests.map_or(Vec::new(), |tests| self.files_for(tests, reach));
        let (status, report) = self.run(&files, &env, limit, &folder)?;
        let took_effect = std::fs::read_to_string(path("activated.txt")).unwrap_or_default();
        let results = TestResults {
            activated: Some(exec::Noted::read(&took_effect).activated),
            ..TestResults::of(report.outcome)
        };
        Ok(Some((status, results)))
    }

    fn load_alone(
        &self,
        loads: &[Load],
        reach: &Reach,
        _jobs: usize,
        kind: together::Kind,
        limit: Duration,
        tag: &str,
    ) -> Result<Loads, String> {
        let (mut said, lost) = self.load_once(loads, reach, kind, limit, tag)?;
        // Their process ended before their turn, or never started.
        if !lost.is_empty() {
            debug!("together", "{tag}: {} loads never started", lost.len());
            let again = self.load_once(&lost, reach, kind, limit, &format!("{tag}-again"));
            said.extend(again.map(|(said, _)| said).unwrap_or_default());
        }
        Ok(said)
    }

    fn files_noticing(&self, mutant: usize, reach: &Reach) -> Vec<String> {
        self.solo_files(mutant, reach)
    }

    /// Vitest and Jest strip types without checking them, but Angular's
    /// builder type-checks, and a mutant can break narrowing (`typeof a ===
    /// "number" && ...` turned into `||`): tsc finds those first.
    fn build(&self, _: Round, budget: Budget) -> Result<(), BuildError> {
        let mut errors = Vec::new();
        for project in &self.angular {
            errors.extend(self.type_check(project, budget)?);
        }
        if errors.is_empty() {
            self.build_tests(budget)
        } else {
            Err(BuildError::Errors(errors))
        }
    }

    fn type_check(&self, files: &[FileMutants]) -> Result<Option<TypeCheck>, String> {
        types::start(&self.sandbox, &self.package, files)
    }

    /// An error outside every function, on a line without mutants, is in a
    /// template or a declaration that any mutant of the class can break.
    fn locate(&self, files: &[FileMutants], errors: &[String]) -> Located {
        exec::locate_far(&self.sandbox, &self.package, files, errors)
    }

    fn reach(&self, budget: Budget) -> Result<Option<Reach>, String> {
        let ran = match self.built_baseline() {
            Some(ran) => ran,
            None => self.baseline(budget)?,
        };
        let Baseline {
            status,
            mut report,
            folder,
            reached,
            wall,
        } = ran;
        if status == TestRun::TimedOut && budget.spent() {
            return Ok(None);
        }
        nothing_ran(&report, &folder)?;
        let again = Instant::now();
        let env = [("DGF_REACH", reached.to_string_lossy().into_owned())];
        let flaky = self.run_failing_again(&mut report, &env, budget, &folder);
        check_baseline(status, &report.outcome, Some(&folder))?;
        Ok(Some(self.reach_of(
            report,
            flaky,
            wall + again.elapsed(),
            &reached,
        )))
    }

    fn runs_tests_to_build(&self) -> bool {
        !self.angular.is_empty()
    }

    fn pack(
        &self,
        pack: &Pack,
        reach: &Reach,
        limit: Duration,
        tag: &str,
    ) -> Result<PackRun, String> {
        let folder = fresh_folder(&self.sandbox, tag)?;
        let repeats = self.repeats_tests();
        let plan = folder.join("plan.txt");
        write_plan(&plan, &pack.plan, &reach.hits)?;
        let activated = folder.join("activated.txt");
        let tests: BTreeSet<String> = pack.plan.iter().map(|(t, _)| t.clone()).collect();
        let files = self.files_for(&tests, reach);
        let attempted = folder.join("attempted.txt");
        let path = |file: &Path| file.to_string_lossy().into_owned();
        let mut env = vec![("DGF_ACTIVATED", path(&activated))];
        if repeats {
            env.push(("DGF_ATTEMPTS", path(&plan)));
            env.push(("DGF_ATTEMPTED", path(&attempted)));
            env.push(blocked(tests.iter(), reach));
            env.push(("DGF_WHOLE", self.whole_list()));
            env.push((
                "DGF_GUARDED",
                reach
                    .queuing_homes()
                    .into_iter()
                    .map(|home| format!("{home}\n"))
                    .collect(),
            ));
        } else {
            env.push(("DGF_PLAN", path(&plan)));
        }
        let (status, report) = self.run(&files, &env, limit, &folder)?;
        let took_effect = std::fs::read_to_string(&activated).unwrap_or_default();
        if repeats {
            let attempted = std::fs::read_to_string(&attempted).unwrap_or_default();
            // One of its processes was, or the whole run.
            let stuck = attempted.lines().any(|line| line.starts_with("stuck\t"));
            if stuck {
                debug!(
                    "warm",
                    "{tag}: a test process blocked by an endless loop ended"
                );
            }
            let timed_out = stuck || status == TestRun::TimedOut;
            let mut ran = self.attempts_of(&attempted, &took_effect, timed_out, reach);
            if let Some(attempts) = ran.as_mut().and_then(|ran| ran.attempts.as_mut()) {
                self.settle_alone(attempts, reach, limit, &folder)?;
            }
            return Ok(ran);
        }
        Ok((status != TestRun::TimedOut)
            .then(|| pack_results(report.outcome, &pack.plan, &took_effect)))
    }

    fn solo(
        &self,
        mutant: usize,
        reach: &Reach,
        fresh: bool,
        limit: Duration,
        tag: &str,
    ) -> Result<SoloRun, String> {
        let files = self.solo_files(mutant, reach);
        let folder = fresh_folder(&self.sandbox, tag)?;
        let env = [("DGF_MUTANT", mutant.to_string())];
        let first = self.run(&files, &env, limit, &folder)?;
        let more = |files: &[String], mutated: bool| {
            let env = if mutated { &env[..] } else { &[] };
            self.run(files, env, self.budget.limit(limit), &folder)
        };
        let (mut status, report) = if reach.outside.contains(&mutant) {
            let widen = needs_every_test(mutant, &files, &first.1, reach);
            settle_outside(widen, reach, self.runner, first, more)?
        } else {
            // One that needs a new process has a test that is not steady.
            let rounds = if fresh { 2 } else { 1 };
            settle_failures(rounds, reach, self.runner, first, more)?
        };
        if status != TestRun::TimedOut && lost_tests(mutant, reach, status, &report) {
            status = TestRun::Crashed;
        }
        let results = TestResults {
            // How long modules take to load is known less well than how long
            // tests take: a mutant on meanwhile gets the longer run as well.
            free: match reach.outside.contains(&mutant) {
                true => 0,
                false => report.free,
            },
            ..TestResults::of(report.outcome)
        };
        Ok((status, results))
    }

    fn test_projects(&self) -> Vec<String> {
        let runners: Vec<String> = match self.runner {
            Runner::Angular => self
                .angular
                .iter()
                .map(|p| format!("ng test {}", p.name))
                .collect(),
            Runner::Jest => vec!["jest".into()],
            Runner::Vitest => vec!["vitest".into()],
        };
        runners
            .into_iter()
            .map(|runner| format!("{} ({runner})", self.package.display()))
            .collect()
    }

    fn notes(&self) -> Vec<String> {
        let narrowed = self.narrowed.get().filter(|n| n.chosen < n.all);
        narrowed
            .map(|n| {
                format!(
                    "{} of {} test files ran: the ones that import a mutated file",
                    n.chosen, n.all
                )
            })
            .into_iter()
            .chain(self.fails_alone())
            .collect()
    }

    fn crash_reason(&self, tag: &str) -> Option<String> {
        exec::crash_reason(&exec::runs_folder(&self.sandbox).join(tag))
    }
}

/// The `loads` nothing took: each that starts makes a folder in `taken`, named after
/// its place in the list.
fn not_taken(loads: &[Load], taken: &Path) -> Vec<Load> {
    let open = |(n, _): &(usize, &Load)| !taken.join(n.to_string()).exists();
    let lost = loads.iter().enumerate().filter(open);
    lost.map(|(_, load)| load.clone()).collect()
}

/// How much processor time a test process may use while it is blocked: twice what
/// the slowest of `tests` and the slowest load of a test file take, and `BLOCKED`.
fn blocked<'t>(tests: impl Iterator<Item = &'t String>, reach: &Reach) -> (&'static str, String) {
    let test = tests.filter_map(|test| reach.times.get(test)).max();
    let load = reach.startup.values().max();
    let slowest: Duration = test.into_iter().chain(load).sum();
    let most = BLOCKED + slowest * 2;
    ("DGF_BLOCKED", most.as_millis().to_string())
}

/// The errors of the builds that failed in the runs whose logs are in
/// `folder`, as compilers print them: `path(line,column): error message`,
/// the path as the builder gives it (from the package's folder). A build
/// that failed without an error this can read is told in a line that names
/// no place, so it still counts as a build that failed.
fn build_errors(folder: &Path) -> Vec<String> {
    let mut errors = Vec::new();
    for lines in exec::files_of(folder, "output-") {
        let text = without_colors(&lines.join("\n"));
        if !text.contains(warm::BUILD_FAILED) {
            continue;
        }
        let found = bundler_errors(&text);
        if found.is_empty() {
            let said: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
            let shown = said.iter().take(3).copied().collect::<Vec<_>>().join(" | ");
            errors.push(format!("the build of the tests failed: {shown}"));
        }
        errors.extend(found);
    }
    errors
}

/// The `[ERROR]` blocks of Angular's builder: the message, which can go on
/// for more lines, then the place as `path:line:column:`, the first such
/// line before the next error or warning.
///
/// ```text
/// X [ERROR] TS2322: Type 'A' is not assignable to type 'B'.
///   Type 'string' is not assignable to type 'B'. [plugin angular-compiler]
///
///     projects/site/src/app/plan.ts:134:102:
/// ```
fn bundler_errors(text: &str) -> Vec<String> {
    let lines: Vec<&str> = text.lines().collect();
    let mut errors = Vec::new();
    for (at, line) in lines.iter().enumerate() {
        let Some((_, message)) = line.split_once("[ERROR] ") else {
            continue;
        };
        let message = message.split(" [plugin ").next().unwrap_or(message).trim();
        let place = lines[at + 1..]
            .iter()
            .take_while(|l| !l.contains("[ERROR] ") && !l.contains("[WARNING] "))
            .find_map(|l| place_of(l.trim()));
        errors.push(match place {
            Some((path, line, column)) => format!("{path}({line},{column}): error {message}"),
            None => message.to_string(),
        });
    }
    errors
}

/// `projects/site/src/app/plan.ts:134:102:` gives the path, line and column.
fn place_of(line: &str) -> Option<(&str, usize, usize)> {
    let (rest, column) = line.strip_suffix(':')?.rsplit_once(':')?;
    let (path, line) = rest.rsplit_once(':')?;
    Some((path, line.parse().ok()?, column.parse().ok()?))
}

/// `text` without the escape sequences that color a terminal's output.
fn without_colors(text: &str) -> String {
    let mut parts = text.split("\u{1b}[");
    let mut out = parts.next().unwrap_or_default().to_string();
    for part in parts {
        // A sequence ends with its first letter.
        let end = part.find(|c: char| c.is_ascii_alphabetic());
        out.push_str(&part[end.map_or(part.len(), |at| at + 1)..]);
    }
    out
}

/// How long a run waits for packages an install removed.
const PACKAGES_WAIT: Duration = Duration::from_secs(20);

/// Whether a run's output in `folder` says a package could not be loaded
/// from node_modules: the machine, not the mutant.
fn packages_missing(folder: &Path) -> bool {
    exec::crash_reason(folder)
        .is_some_and(|said| said.contains("Cannot find module") && said.contains("node_modules"))
}

/// The worse of two runs' ends: a timeout, then a failure.
fn worse(a: TestRun, b: TestRun) -> TestRun {
    let rank = |r: TestRun| match r {
        TestRun::Passed => 0,
        TestRun::Failed => 1,
        TestRun::Crashed => 2,
        TestRun::TimedOut => 3,
    };
    if rank(b) > rank(a) {
        b
    } else {
        a
    }
}

/// Whether `test` ran in another file than `file`: its name is left over from there.
fn is_left_over(test: &str, file: &str, reach: &Reach, names: &Names) -> bool {
    match reach.home.get(&names.known_as(test, file)) {
        Some(home) => !file.is_empty() && home.replace('\\', "/") != file,
        None => names.tests_called(test).next().is_some(),
    }
}

/// One reach record, `test<TAB>id<TAB>spec file`. A mutant reached with no
/// test running, or under the name of a test that lives in another file
/// (a name left over from that file, while this one loads its modules),
/// was reached outside any test: by loading `spec file`.
/// Where tests of several files have that name, `names` tells which one it is.
fn add_reach(reach: &mut Reach, line: &str, package: &Path, names: &Names) {
    let (rest, file) = match line.trim_end().rsplit_once('\t') {
        Some((rest, file)) if rest.contains('\t') => (rest, file),
        _ => (line.trim_end(), ""),
    };
    let Some((test, id)) = rest.rsplit_once('\t') else {
        return;
    };
    let Ok(id) = id.trim().parse::<usize>() else {
        return;
    };
    let file = Path::new(file)
        .strip_prefix(package)
        .map_or(file.to_string(), |p| p.to_string_lossy().into_owned())
        .replace('\\', "/");
    let left_over = is_left_over(test, &file, reach, names);
    let test = names.known_as(test, &file);
    if test.is_empty() || left_over {
        reach.outside.insert(id);
        if !file.is_empty() {
            reach.outside_files.entry(id).or_default().insert(file);
        }
    } else {
        reach.by_mutant.entry(id).or_default().insert(test);
    }
}

/// A test file as a command-line filter: Vitest matches parts of paths, Jest
/// takes a regular expression.
fn pattern(file: &str, runner: Runner) -> String {
    let file = file.replace('\\', "/");
    match runner {
        Runner::Vitest | Runner::Angular => file,
        Runner::Jest => file
            .chars()
            .flat_map(|c| {
                if ".+*?^$()[]{}|".contains(c) {
                    vec!['\\', c]
                } else {
                    vec![c]
                }
            })
            .collect(),
    }
}

#[derive(Deserialize)]
struct PackageJson {
    #[serde(default, rename = "dependencies")]
    deps: HashMap<String, serde_json::Value>,
    #[serde(default, rename = "devDependencies")]
    dev: HashMap<String, serde_json::Value>,
}

fn runner_of(dir: &Path) -> Option<Runner> {
    let text = std::fs::read_to_string(dir.join("package.json")).ok()?;
    let package: PackageJson = serde_json::from_str(&text).ok()?;
    let has = |name: &str| package.deps.contains_key(name) || package.dev.contains_key(name);
    if has("vitest") {
        Some(Runner::Vitest)
    } else {
        has("jest").then_some(Runner::Jest)
    }
}

/// An Angular project from angular.json; paths are relative to the package.
#[derive(Debug, PartialEq, Eq)]
struct AngularProject {
    name: String,
    root: String,
    /// Where `ng test` resolves `--include` (`<root>/src` when not set).
    source_root: String,
}

impl AngularProject {
    /// A test file (relative to the package) as `--include` takes it:
    /// relative to the source root, with `..` for files beside it (a
    /// library's secondary entry points sit next to its `src`).
    fn include(&self, file: &str) -> String {
        let file: Vec<&str> = file.split('/').filter(|p| !p.is_empty()).collect();
        let base: Vec<&str> = self
            .source_root
            .split('/')
            .filter(|p| !p.is_empty())
            .collect();
        let shared = file.iter().zip(&base).take_while(|(a, b)| a == b).count();
        let up = std::iter::repeat_n("..", base.len() - shared);
        up.chain(file[shared..].iter().copied())
            .collect::<Vec<_>>()
            .join("/")
    }
}

/// The Angular project holding `file` whose `test` target is Angular's
/// unit-test builder, from the package's angular.json.
fn angular_project(package: &Path, file: &Path) -> Option<AngularProject> {
    let text = std::fs::read_to_string(package.join("angular.json")).ok()?;
    let workspace: serde_json::Value = serde_json::from_str(&text).ok()?;
    let relative = file
        .strip_prefix(package)
        .ok()?
        .to_string_lossy()
        .replace('\\', "/");
    workspace["projects"]
        .as_object()?
        .iter()
        .filter(|(_, p)| p["architect"]["test"]["builder"] == "@angular/build:unit-test")
        .map(|(name, p)| {
            let root = p["root"].as_str().unwrap_or("").trim_end_matches('/');
            let source_root = match p["sourceRoot"].as_str() {
                Some(dir) => dir.trim_end_matches('/').to_string(),
                None if root.is_empty() => "src".to_string(),
                None => format!("{root}/src"),
            };
            AngularProject {
                name: name.clone(),
                root: root.to_string(),
                source_root,
            }
        })
        .filter(|p| p.root.is_empty() || relative.starts_with(&format!("{}/", p.root)))
        .max_by_key(|p| p.root.len())
}

/// The runner's entry script in node_modules, looking upwards from the package.
fn script_for(package: &Path, runner: Runner) -> Option<PathBuf> {
    let relative = match runner {
        Runner::Vitest => "node_modules/vitest/vitest.mjs",
        Runner::Jest => "node_modules/jest/bin/jest.js",
        Runner::Angular => "node_modules/@angular/cli/bin/ng.js",
    };
    script_at(package, relative)
}

/// `relative` in the nearest folder above `package` that has it.
fn script_at(package: &Path, relative: &str) -> Option<PathBuf> {
    package
        .ancestors()
        .map(|dir| dir.join(relative))
        .find(|path| path.exists())
}

/// The JSON report both Vitest and Jest write (`--reporter=json`, `--json`).
#[derive(Default)]
struct Report {
    /// Test name → passed. Each test is stored under the names the
    /// frameworks use for the running test: "describe > test" (Vitest) and
    /// "describe test" (Jest).
    outcome: HashMap<String, bool>,
    /// Test name → its file, relative to the package.
    home: HashMap<String, String>,
    /// Test name → how long it ran.
    times: HashMap<String, Duration>,
    /// Test file → what it took before its first test, where the runner tells.
    loads: HashMap<String, Duration>,
    /// The first test file that failed with no test reported, and why.
    first_failure: Option<String>,
    /// Tests that queue a mock's next value: one that fails can leave the value
    /// for the next test that calls the mock.
    queuing: HashSet<String>,
    /// The run took only the test files that import a mutated file: how many,
    /// of how many.
    narrowed: Option<(usize, usize)>,
    /// How free the machine was when it timed out (see [`TestResults::free`]).
    free: u8,
}

#[derive(Deserialize)]
struct JsonReport {
    #[serde(default, rename = "testResults")]
    files: Vec<JsonFile>,
    /// Written by dgf's own reporter.
    #[serde(default)]
    narrowed: Option<(usize, usize)>,
}

#[derive(Deserialize)]
struct JsonFile {
    name: String,
    #[serde(default, rename = "assertionResults")]
    tests: Vec<JsonTest>,
    /// Why the file failed before its tests ran (an import, a setup file).
    #[serde(default)]
    message: String,
    /// Milliseconds before its first test. Written by dgf's own reporter.
    #[serde(default)]
    load: Option<f64>,
}

#[derive(Deserialize)]
struct JsonTest {
    #[serde(default, rename = "ancestorTitles")]
    ancestors: Vec<String>,
    title: String,
    status: String,
    /// Milliseconds.
    #[serde(default)]
    duration: Option<f64>,
}

impl JsonTest {
    /// Vitest calls a test `pending` that was queued or started and never
    /// ended, because its process went away: it says nothing. Jest calls a
    /// skipped test that.
    fn finished(&self, runner: Runner) -> bool {
        runner == Runner::Jest || self.status != "pending"
    }
}

impl JsonFile {
    /// Its path in the package.
    fn home(&self, package: &Path) -> String {
        Path::new(&self.name)
            .strip_prefix(package)
            .map_or(self.name.clone(), |p| p.to_string_lossy().into_owned())
    }
}

impl JsonReport {
    fn read(path: &Path) -> Option<JsonReport> {
        let text = std::fs::read_to_string(path).ok()?;
        serde_json::from_str(&text).ok()
    }
}

impl Report {
    /// Another run's results added to these.
    fn merge(&mut self, other: Report) {
        self.outcome.extend(other.outcome);
        self.home.extend(other.home);
        self.times.extend(other.times);
        self.loads.extend(other.loads);
        self.queuing.extend(other.queuing);
        self.narrowed = self.narrowed.or(other.narrowed);
        self.free = self.free.max(other.free);
        if self.first_failure.is_none() {
            self.first_failure = other.first_failure;
        }
    }

    fn of(parsed: JsonReport, package: &Path, runner: Runner, names: &Names) -> Report {
        let mut report = Report {
            narrowed: parsed.narrowed,
            ..Report::default()
        };
        for file in parsed.files {
            let home = file.home(package);
            if file.tests.is_empty() && !file.message.trim().is_empty() {
                report.first_failure.get_or_insert_with(|| {
                    let first = file.message.lines().next().unwrap_or_default().trim();
                    format!("{home}: {first}")
                });
            }
            let load = file.load.filter(|ms| *ms > 0.0);
            let load = load.map(|ms| Duration::from_secs_f64(ms / 1000.0));
            report.loads.extend(load.map(|load| (home.clone(), load)));
            report.note_queuing(&file, &home, names);
            for test in file.tests.iter().filter(|t| t.finished(runner)) {
                report.add(test, &home, names);
            }
        }
        report
    }

    /// Notes the tests of `file` that queue a mock's next value.
    fn note_queuing(&mut self, file: &JsonFile, home: &str, names: &Names) {
        let Ok(text) = std::fs::read_to_string(&file.name) else {
            return;
        };
        let Some(queued) = queuing_titles(&text) else {
            return;
        };
        for test in &file.tests {
            if queued
                .as_ref()
                .is_none_or(|titles| titles.contains(test.title.as_str()))
            {
                let own = names_of(test).map(|name| names.known_as(&name, home));
                self.queuing.extend(own);
            }
        }
    }

    fn add(&mut self, test: &JsonTest, home: &str, names: &Names) {
        let passed = test.status != "failed";
        let time = Duration::from_secs_f64(test.duration.unwrap_or(0.0).max(0.0) / 1000.0);
        for name in names_of(test) {
            let name = names.known_as(&name, home);
            let entry = self.outcome.entry(name.clone()).or_insert(true);
            *entry = *entry && passed;
            *self.times.entry(name.clone()).or_default() += time;
            self.home.insert(name, home.to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Report {
        fn read(path: &Path, package: &Path, runner: Runner) -> Report {
            JsonReport::read(path).map_or_else(Report::default, |parsed| {
                Report::of(parsed, package, runner, &Names::default())
            })
        }
    }

    #[test]
    fn loads_that_nothing_took_are_the_ones_that_never_started() {
        let taken = tempfile::tempdir().unwrap();
        let loads: Vec<Load> = (0..3)
            .map(|id| ("a.test.ts".to_string(), vec![id]))
            .collect();
        std::fs::create_dir(taken.path().join("1")).unwrap();
        assert_eq!(
            not_taken(&loads, taken.path()),
            [loads[0].clone(), loads[2].clone()]
        );
        let nothing = taken.path().join("no such folder");
        assert_eq!(not_taken(&loads, &nothing), loads);
    }

    /// A report of tests that all live in `a.test.ts`.
    fn report_of(rows: &[(&str, bool)]) -> Report {
        Report {
            outcome: rows.iter().map(|(t, p)| (t.to_string(), *p)).collect(),
            home: rows
                .iter()
                .map(|(t, _)| (t.to_string(), "a.test.ts".to_string()))
                .collect(),
            ..Report::default()
        }
    }

    /// Settles a first run that ended as `first`; the runs without the mutant
    /// end as `clean`, in order, and one with it as the first. Gives the result and
    /// how many ran without it.
    fn settled(
        first: (TestRun, &[(&str, bool)]),
        clean: &[(TestRun, &[(&str, bool)])],
    ) -> (TestRun, Report, usize) {
        let mut runs = 0;
        let (status, report) = settle_outside(
            false,
            &Reach::default(),
            Runner::Vitest,
            (first.0, report_of(first.1)),
            |files, mutated| {
                assert_eq!(files, ["a.test.ts"]);
                if mutated {
                    return Ok((first.0, report_of(first.1)));
                }
                let (status, rows) = clean[runs];
                runs += 1;
                Ok((status, report_of(rows)))
            },
        )
        .unwrap();
        (status, report, runs)
    }

    /// Settles a first run in which `test` failed. `later` says for each run after
    /// it whether the mutant is on in it and whether `test` passes.
    fn settled_inside(rounds: usize, later: &[(bool, bool)]) -> TestRun {
        let mut later = later.iter();
        let first = (TestRun::Failed, report_of(&[("test", false)]));
        let next = |files: &[String], mutated: bool| {
            let (on, passes) = *later.next().expect("one run too many");
            assert_eq!((files, mutated), (&["a.test.ts".to_string()][..], on));
            let status = match passes {
                true => TestRun::Passed,
                false => TestRun::Failed,
            };
            Ok((status, report_of(&[("test", passes)])))
        };
        let reach = Reach::default();
        let (status, report) =
            settle_failures(rounds, &reach, Runner::Vitest, first, next).unwrap();
        assert!(later.next().is_none(), "a run is missing");
        assert_eq!(report.outcome["test"], status == TestRun::Passed);
        status
    }

    #[test]
    fn a_kill_holds_when_the_test_fails_with_the_mutant_and_only_then() {
        let (without, with) = ((false, true), (true, false));
        assert_eq!(settled_inside(1, &[without, with]), TestRun::Failed);
        let twice = [without, with, without, with];
        assert_eq!(settled_inside(2, &twice), TestRun::Failed);
        let fails_without = (false, false);
        let anyway = [fails_without, fails_without];
        assert_eq!(settled_inside(2, &anyway), TestRun::Passed);
        let passes_with = (true, true);
        assert_eq!(settled_inside(2, &[without, passes_with]), TestRun::Passed);
        let later = [without, with, without, passes_with];
        assert_eq!(settled_inside(2, &later), TestRun::Passed);
    }

    #[test]
    fn a_kill_holds_when_the_second_run_with_the_mutant_reports_nothing() {
        let settle = |clean: TestRun, mutated: TestRun| {
            let first = (TestRun::Failed, report_of(&[("test", false)]));
            let reach = Reach::default();
            let (status, _) = settle_failures(1, &reach, Runner::Vitest, first, |_, on| {
                Ok(match on {
                    true => (mutated, Report::default()),
                    false => (clean, report_of(&[("test", true)])),
                })
            })
            .unwrap();
            status
        };
        assert_eq!(settle(TestRun::Passed, TestRun::TimedOut), TestRun::Failed);
        assert_eq!(settle(TestRun::Passed, TestRun::Crashed), TestRun::Failed);
        assert_eq!(
            settle(TestRun::TimedOut, TestRun::Failed),
            TestRun::TimedOut
        );
    }

    #[test]
    fn a_test_that_also_fails_with_no_mutant_killed_nothing() {
        let clock_fails = (TestRun::Failed, &[("clock", false), ("real", true)][..]);
        let (status, kept, runs) = settled(
            (TestRun::Failed, &[("clock", false), ("real", true)]),
            &[clock_fails, clock_fails],
        );
        assert_eq!(
            (status, runs),
            (TestRun::Passed, 2),
            "the only failure is not the mutant's"
        );
        assert!(kept.outcome["clock"]);
        let (status, kept, runs) = settled(
            (TestRun::Failed, &[("clock", false), ("real", false)]),
            &[clock_fails],
        );
        assert_eq!((status, runs), (TestRun::Failed, 1), "this one is");
        assert!(!kept.outcome["real"]);
        let (status, _, runs) = settled((TestRun::TimedOut, &[]), &[]);
        assert_eq!((status, runs), (TestRun::TimedOut, 0));
    }

    #[test]
    fn one_failure_without_the_mutant_does_not_dismiss_a_kill() {
        let (status, kept, _) = settled(
            (TestRun::Failed, &[("real", false)]),
            &[
                (TestRun::Failed, &[("real", false)]),
                (TestRun::Passed, &[("real", true)]),
            ],
        );
        assert_eq!(status, TestRun::Failed);
        assert!(!kept.outcome["real"]);
    }

    #[test]
    fn a_run_without_the_mutant_that_was_cut_off_decides_nothing() {
        let cut: (TestRun, &[(&str, bool)]) = (TestRun::TimedOut, &[("real", false)]);
        let (status, _, _) = settled((TestRun::Failed, &[("real", false)]), &[cut]);
        assert_eq!(status, TestRun::TimedOut);
        let (status, _, _) = settled(
            (TestRun::Failed, &[("real", false)]),
            &[(TestRun::Failed, &[("real", false)]), cut],
        );
        assert_eq!(status, TestRun::TimedOut);
    }

    #[test]
    fn every_test_is_not_run_after_a_run_that_was_cut_off() {
        let first = (TestRun::TimedOut, report_of(&[("real", true)]));
        let (status, _) = settle_outside(
            true,
            &Reach::default(),
            Runner::Vitest,
            first,
            |_, _| -> Result<(TestRun, Report), String> { panic!("nothing more to run") },
        )
        .unwrap();
        assert_eq!(status, TestRun::TimedOut);
    }

    #[test]
    fn after_a_narrowed_first_run_every_test_means_those_files() {
        let dir = tempfile::tempdir().unwrap();
        // A stand-in for the runner: it reports the test files it was given.
        let script = dir.path().join("vitest.mjs");
        std::fs::write(
            &script,
            r#"
import { writeFileSync } from 'node:fs';
const out = process.argv.find((a) => a.startsWith('--outputFile=')).slice('--outputFile='.length);
const files = process.argv.slice(2).filter((a) => a.endsWith('.test.ts'));
writeFileSync(out, JSON.stringify({ testResults: files.map((name) => ({ name, assertionResults: [{ title: name, status: 'passed' }] })) }));
"#,
        )
        .unwrap();
        let tests = NodeTests {
            warm: HashMap::new(),
            jobs: 1,
            budget: Budget::default(),
            narrowed: OnceLock::new(),
            repeats: AtomicBool::new(false),
            alone: Mutex::default(),
            copies: AtomicBool::new(false),
            shares: AtomicBool::new(false),
            whole: Mutex::default(),
            names: OnceLock::new(),
            quickest: OnceLock::new(),
            built: Mutex::default(),
            package: dir.path().to_path_buf(),
            runner: Runner::Vitest,
            script,
            angular: Vec::new(),
            sandbox: dir.path().to_path_buf(),
            mutated: HashSet::new(),
        };
        let ran = |files: &[String]| {
            let minute = Duration::from_secs(60);
            let (_, report) = tests.run_once(files, &[], minute, dir.path()).unwrap();
            let files: BTreeSet<String> = report.home.into_values().collect();
            files.into_iter().collect::<Vec<_>>()
        };
        tests.remember_narrowed(&Report::default());
        assert!(
            ran(&[]).is_empty(),
            "no file is named: the runner takes all"
        );
        assert!(tests.notes().is_empty());
        let path = dir.path().join("first.json");
        std::fs::write(
            &path,
            r#"{"testResults": [{"name": "a.test.ts", "assertionResults": [{"title": "a", "status": "passed"}]}], "narrowed": [1, 9]}"#,
        )
        .unwrap();
        tests.remember_narrowed(&Report::read(&path, dir.path(), Runner::Vitest));
        assert_eq!(ran(&[]), ["a.test.ts"]);
        assert_eq!(ran(&["b.test.ts".to_string()]), ["b.test.ts"]);
        assert_eq!(
            tests.notes(),
            ["1 of 9 test files ran: the ones that import a mutated file"]
        );
    }

    #[test]
    fn a_run_that_was_cut_off_is_not_read_as_the_one_before_it() {
        let dir = tempfile::tempdir().unwrap();
        // A stand-in for the runner: with a mutant it reports a failure, without one it hangs.
        let script = dir.path().join("jest.js");
        std::fs::write(
            &script,
            r#"
if (!process.env.DGF_MUTANT) { setInterval(() => {}, 1000); return; }
const out = process.argv.find((a) => a.startsWith('--outputFile=')).slice('--outputFile='.length);
const tests = [{ ancestorTitles: [], title: 'real', status: 'failed' }];
require('fs').writeFileSync(out, JSON.stringify({ testResults: [{ name: 'a.test.js', assertionResults: tests }] }));
process.exit(1);
"#,
        )
        .unwrap();
        let tests = NodeTests {
            warm: HashMap::new(),
            jobs: 1,
            budget: Budget::default(),
            narrowed: OnceLock::new(),
            repeats: AtomicBool::new(false),
            alone: Mutex::default(),
            copies: AtomicBool::new(false),
            shares: AtomicBool::new(false),
            whole: Mutex::default(),
            names: OnceLock::new(),
            quickest: OnceLock::new(),
            built: Mutex::default(),
            package: dir.path().to_path_buf(),
            runner: Runner::Jest,
            script,
            angular: Vec::new(),
            sandbox: dir.path().to_path_buf(),
            mutated: HashSet::new(),
        };
        let env = [("DGF_MUTANT", "1".to_string())];
        let minute = Duration::from_secs(60);
        let (status, report) = tests.run_once(&[], &env, minute, dir.path()).unwrap();
        assert_eq!(status, TestRun::Failed);
        assert!(!report.outcome["real"]);
        let second = Duration::from_secs(1);
        let (status, report) = tests.run_once(&[], &[], second, dir.path()).unwrap();
        assert_eq!(status, TestRun::TimedOut);
        assert!(report.outcome.is_empty());
    }

    #[test]
    fn a_test_file_that_did_not_load_is_missed() {
        let mut reach = Reach {
            home: HashMap::from([
                ("a".to_string(), "src\\a.test.ts".to_string()),
                ("b".to_string(), "src/b.test.ts".to_string()),
            ]),
            ..Reach::default()
        };
        let files = ["src/a.test.ts", "src/b.test.ts", "src/empty.test.ts"];
        reach
            .outside_files
            .insert(1, files.map(String::from).into());
        let report = |files: &[(&str, &str)]| Report {
            outcome: files.iter().map(|(t, _)| (t.to_string(), true)).collect(),
            home: files
                .iter()
                .map(|(t, f)| (t.to_string(), f.to_string()))
                .collect(),
            ..Report::default()
        };
        let both = report(&[("a", "src/a.test.ts"), ("b", "src/b.test.ts")]);
        let one = report(&[("b", "src/b.test.ts")]);
        assert!(
            !lost_tests(1, &reach, TestRun::Passed, &both),
            "the third has no tests without the mutant either"
        );
        assert!(lost_tests(1, &reach, TestRun::Failed, &one));
        assert!(lost_tests(1, &reach, TestRun::Passed, &one));
        assert!(!lost_tests(2, &reach, TestRun::Failed, &one));
        // A test that reaches the mutant while it runs.
        reach.by_mutant.insert(2, BTreeSet::from(["a".to_string()]));
        assert!(lost_tests(2, &reach, TestRun::Failed, &one));
        assert!(!lost_tests(2, &reach, TestRun::Failed, &both));
        assert!(
            !lost_tests(2, &reach, TestRun::Passed, &one),
            "its name changed"
        );
    }

    #[test]
    fn a_test_that_never_ended_is_not_a_pass() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.json");
        std::fs::write(
            &path,
            r#"{"testResults": [{"name": "a.test.ts", "assertionResults": [{"title": "cut", "status": "pending"}, {"title": "left out", "status": "skipped"}]}]}"#,
        )
        .unwrap();
        let read = Report::read(&path, dir.path(), Runner::Vitest);
        assert_eq!(read.outcome, HashMap::from([("left out".into(), true)]));
        // Jest's word for a skipped test.
        let read = Report::read(&path, dir.path(), Runner::Jest);
        assert!(read.outcome["cut"]);
    }

    #[test]
    fn a_kill_among_every_test_has_to_hold_in_its_own_file() {
        let results = [
            report_of(&[("order", false), ("other", true)]),
            report_of(&[("order", true)]),
        ];
        let mut results = results.into_iter();
        let (status, report) = settle_outside(
            true,
            &Reach::default(),
            Runner::Vitest,
            (TestRun::Passed, Report::default()),
            |_, mutated| {
                assert!(mutated, "nothing is left to check without the mutant");
                let report = results.next().unwrap();
                let failed = report.outcome.values().any(|passed| !passed);
                let status = if failed {
                    TestRun::Failed
                } else {
                    TestRun::Passed
                };
                Ok((status, report))
            },
        )
        .unwrap();
        assert_eq!(status, TestRun::Passed);
        assert_eq!(report.outcome.len(), 2, "what the other files said stays");
        assert!(report.outcome["order"]);
    }

    #[test]
    fn a_large_run_is_worth_more_test_runners_a_small_one_is_not() {
        assert_eq!(spares_for(55, 3), 0, "a branch's mutants");
        assert_eq!(spares_for(150, 3), 1);
        assert_eq!(spares_for(326, 3), 2);
        assert_eq!(spares_for(326, 2), 1, "no more than the jobs");
        assert_eq!(spares_for(326, 1), 0);
        assert_eq!(spares_for(5000, 16), 2, "each holds a build in memory");
    }

    #[test]
    fn a_spare_that_does_not_start_is_tried_again_a_few_times() {
        let mut slot = Slot::Spare(Tries::default());
        let mut failed = 0;
        while let Slot::Spare(tries) = slot {
            slot = after_failed_start(tries);
            failed += 1;
        }
        assert!(matches!(slot, Slot::Cold));
        assert_eq!(failed, SPARE_TRIES);
    }

    #[test]
    fn a_spare_runs_the_test_file_that_takes_least_first() {
        let mut report = Report::default();
        assert_eq!(quickest_file(&report), None);
        for (test, home, ms) in [("a", "a.ts", 5), ("b", "b.ts", 20), ("c", "c.ts", 9)] {
            report.home.insert(test.into(), home.into());
            let time = Duration::from_millis(ms);
            report.times.insert(test.into(), time);
        }
        let load = Duration::from_millis(30);
        report.loads.insert("a.ts".into(), load);
        assert_eq!(quickest_file(&report).unwrap(), "c.ts");
    }

    #[test]
    fn tests_that_queue_a_mocks_next_value_are_found() {
        assert_eq!(
            queuing_titles("it('a', () => { m.mockReturnValue(1); });"),
            None
        );
        let some = "describe('s', () => {\n  it('a', () => { m.mockRejectedValueOnce(1); });\n  it('b', () => { m(); });\n  test(\"c\", () => { m.mockImplementationOnce(f); });\n});";
        assert_eq!(queuing_titles(some), Some(Some(HashSet::from(["a", "c"]))));
        let hook = "beforeEach(() => { m.mockResolvedValueOnce(1); });\nit('a', () => {});";
        assert_eq!(
            queuing_titles(hook),
            Some(None),
            "a hook queues for every test"
        );
        let later_hook = "it('a', () => {});\nbeforeEach(() => { m.mockResolvedValueOnce(1); });";
        assert_eq!(queuing_titles(later_hook), Some(None));
        let helper = "function go() { m.mockReturnValueOnce(1); }\nit('a', () => { go(); });";
        assert_eq!(
            queuing_titles(helper),
            Some(None),
            "a helper above the tests may be anyone's"
        );
        let made = "it(`${x} works`, () => { m.mockReturnValueOnce(1); });";
        assert_eq!(
            queuing_titles(made),
            Some(None),
            "a generated title cannot be matched"
        );
        let word = "commit('a'); audit('b');\nit('a', () => { m.mockReturnValueOnce(1); });";
        assert_eq!(queuing_titles(word), Some(Some(HashSet::from(["a"]))));
    }

    #[test]
    fn a_report_names_the_tests_that_queue_values() {
        let dir = tempfile::tempdir().unwrap();
        let spec = dir.path().join("q.spec.ts");
        std::fs::write(
            &spec,
            "it('a', () => { m.mockReturnValueOnce(1); });\nit('b', () => {});\n",
        )
        .unwrap();
        let name = spec.to_string_lossy().replace('\\', "/");
        let tests = r#"[{"ancestorTitles": ["s"], "title": "a", "status": "passed"}, {"ancestorTitles": ["s"], "title": "b", "status": "passed"}]"#;
        let report = dir.path().join("report.json");
        std::fs::write(
            &report,
            format!(r#"{{"testResults": [{{"name": "{name}", "assertionResults": {tests}}}]}}"#),
        )
        .unwrap();
        let read = Report::read(&report, dir.path(), Runner::Vitest);
        assert_eq!(
            read.queuing,
            HashSet::from(["s > a".to_string(), "s a".to_string()])
        );
    }

    #[test]
    fn a_mutant_of_a_loading_module_nobody_noticed_runs_with_every_test() {
        let reach = Reach {
            outside: HashSet::from([1]),
            failing: BTreeSet::from(["broken".to_string()]),
            ..Reach::default()
        };
        let report = |test: &str, passed: bool| Report {
            outcome: HashMap::from([(test.to_string(), passed)]),
            ..Report::default()
        };
        let files = ["a.spec.ts".to_string()];
        assert!(needs_every_test(1, &files, &report("t", true), &reach));
        assert!(
            needs_every_test(1, &files, &report("broken", false), &reach),
            "a test that fails anyway noticed nothing"
        );
        assert!(
            !needs_every_test(1, &files, &report("t", false), &reach),
            "killed"
        );
        assert!(
            !needs_every_test(2, &files, &report("t", true), &reach),
            "reached by tests"
        );
        assert!(
            !needs_every_test(1, &[], &report("t", true), &reach),
            "it just ran with every test"
        );
    }

    #[test]
    fn a_pack_failure_whose_mutant_never_took_effect_is_not_its_kill() {
        let outcome = HashMap::from([
            ("a".to_string(), false),
            ("b".to_string(), false),
            ("c".to_string(), true),
        ]);
        let plan = vec![
            ("a".to_string(), 1),
            ("b".to_string(), 2),
            ("c".to_string(), 3),
        ];
        let results = pack_results(outcome, &plan, "a\t1\n");
        assert_eq!(
            results.polluted,
            BTreeSet::from(["b".to_string()]),
            "b failed with its mutant off: what an earlier test left behind"
        );
        assert_eq!(
            results.activated,
            Some(BTreeSet::from([("a".to_string(), 1)]))
        );
    }

    #[test]
    fn a_test_file_that_fails_to_load_is_named_with_its_error() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("src").join("case.spec.ts");
        let json = serde_json::json!({ "testResults": [{
            "name": file.to_string_lossy(),
            "assertionResults": [],
            "message": "Cannot find module 'C:/x/src/tests/setup.ts'\n    at resolve",
        }]});
        let path = dir.path().join("report.json");
        std::fs::write(&path, json.to_string()).unwrap();
        let report = Report::read(&path, dir.path(), Runner::Vitest);
        assert!(report.outcome.is_empty());
        let failure = report.first_failure.unwrap();
        assert!(
            failure.ends_with("case.spec.ts: Cannot find module 'C:/x/src/tests/setup.ts'"),
            "{failure}"
        );
    }

    #[test]
    fn reports_store_both_test_name_styles() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("src").join("math.spec.ts");
        let json = serde_json::json!({ "testResults": [{
            "name": file.to_string_lossy(),
            "assertionResults": [
                { "ancestorTitles": ["math"], "title": "adds", "status": "passed" },
                { "ancestorTitles": ["math"], "title": "divides", "status": "failed" }
            ]
        }]});
        let path = dir.path().join("report.json");
        std::fs::write(&path, json.to_string()).unwrap();
        let report = Report::read(&path, dir.path(), Runner::Vitest);
        assert!(report.outcome["math > adds"]);
        assert!(!report.outcome["math divides"]);
        assert_eq!(
            report.home["math > adds"].replace('\\', "/"),
            "src/math.spec.ts"
        );
    }

    #[test]
    fn finds_the_angular_project_of_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = serde_json::json!({ "projects": {
            "web": { "root": "projects/web", "architect": { "test": { "builder": "@angular/build:unit-test" } } },
            "site": { "root": "projects/site", "architect": { "test": { "builder": "@angular/build:karma" } } }
        }});
        std::fs::write(dir.path().join("angular.json"), workspace.to_string()).unwrap();
        let file = |p: &str| dir.path().join(p);
        let web = angular_project(dir.path(), &file("projects/web/src/a.ts")).unwrap();
        assert_eq!(
            (
                web.name.as_str(),
                web.root.as_str(),
                web.source_root.as_str()
            ),
            ("web", "projects/web", "projects/web/src")
        );
        assert_eq!(
            angular_project(dir.path(), &file("projects/site/src/a.ts")),
            None
        );
    }

    #[test]
    fn a_run_that_cannot_load_its_packages_is_the_machine_not_the_mutant() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(exec::log_name(0)),
            "node:internal/modules/cjs/loader:1386\nError: Cannot find module 'C:\\\\sandbox\\\\web\\\\node_modules\\\\@angular\\\\cli\\\\bin\\\\ng.js'\n",
        )
        .unwrap();
        assert!(packages_missing(dir.path()));
        // A crash of the code under test is a crash.
        let other = tempfile::tempdir().unwrap();
        std::fs::write(
            other.path().join(exec::log_name(0)),
            "TypeError: Cannot read properties of undefined (reading 'send')\n",
        )
        .unwrap();
        assert!(!packages_missing(other.path()));
    }

    #[test]
    fn a_blocked_process_gets_more_time_where_tests_or_loads_are_slow() {
        let mut reach = Reach::default();
        for (test, ms) in [("a", 1000), ("b", 200), ("c", 9000)] {
            reach.times.insert(test.into(), Duration::from_millis(ms));
        }
        let tests = ["a", "b", "new"].map(String::from);
        assert_eq!(blocked(tests.iter(), &reach).1, "7000");
        let load = Duration::from_millis(1500);
        reach.startup.insert("a.test.ts".into(), load);
        assert_eq!(blocked(tests.iter(), &reach).1, "10000");
        assert_eq!(blocked([].iter(), &Reach::default()).1, "5000");
    }

    #[test]
    fn tests_of_the_same_name_reach_their_mutants_each() {
        let package = Path::new("/sandbox/web");
        let files = ["src/a.spec.ts", "src/b.spec.ts"];
        let names = Names::of(files.iter().map(|file| ("draws".to_string(), *file)));
        let mut reach = Reach::default();
        for file in files {
            reach
                .home
                .insert(names.known_as("draws", file), file.to_string());
        }
        for (id, file) in ["src/a.spec.ts", "src/b.spec.ts", "src/c.spec.ts"]
            .iter()
            .enumerate()
        {
            let line = format!("draws\t{id}\t/sandbox/web/{file}");
            add_reach(&mut reach, &line, package, &names);
        }
        let of = |file: &str| BTreeSet::from([format!("{file} > draws")]);
        assert_eq!(reach.by_mutant[&0], of("src/a.spec.ts"));
        assert_eq!(reach.by_mutant[&1], of("src/b.spec.ts"));
        // This file has no such test: the name was left over.
        assert_eq!(reach.outside, HashSet::from([2]));
    }

    #[test]
    fn a_mutant_loaded_under_another_files_test_name_is_reached_outside_tests() {
        let package = Path::new("/sandbox/web");
        let none = &Names::default();
        let mut reach = Reach::default();
        reach
            .home
            .insert("Auth > fails".into(), "src/auth.spec.ts".into());
        reach
            .home
            .insert("Routes > draws".into(), "src/routes.spec.ts".into());
        // During a test of its own file: that test reaches it.
        add_reach(
            &mut reach,
            "Auth > fails\t1\t/sandbox/web/src/auth.spec.ts",
            package,
            none,
        );
        // The routes spec loads the module while the last test name of the
        // auth spec is still set: not that test, the loading of the file.
        add_reach(
            &mut reach,
            "Auth > fails\t2\t/sandbox/web/src/routes.spec.ts",
            package,
            none,
        );
        // No test running at all.
        add_reach(
            &mut reach,
            "\t3\t/sandbox/web/src/routes.spec.ts",
            package,
            none,
        );
        // A record without a file (an older helper).
        add_reach(&mut reach, "Routes > draws\t4", package, none);
        assert_eq!(
            reach.by_mutant[&1],
            BTreeSet::from(["Auth > fails".to_string()])
        );
        assert!(!reach.by_mutant.contains_key(&2));
        assert_eq!(reach.outside, HashSet::from([2, 3]));
        assert_eq!(
            reach.outside_files[&2],
            BTreeSet::from(["src/routes.spec.ts".to_string()])
        );
        assert_eq!(
            reach.by_mutant[&4],
            BTreeSet::from(["Routes > draws".to_string()])
        );
        let tests = NodeTests {
            warm: HashMap::new(),
            jobs: 1,
            budget: Budget::default(),
            narrowed: OnceLock::new(),
            repeats: AtomicBool::new(false),
            alone: Mutex::default(),
            copies: AtomicBool::new(false),
            shares: AtomicBool::new(false),
            whole: Mutex::default(),
            names: OnceLock::new(),
            quickest: OnceLock::new(),
            built: Mutex::default(),
            package: package.to_path_buf(),
            runner: Runner::Vitest,
            script: PathBuf::from("vitest.mjs"),
            angular: Vec::new(),
            sandbox: PathBuf::from("/sandbox"),
            mutated: HashSet::new(),
        };
        // Its solo run needs only the file that loads it.
        assert_eq!(tests.solo_files(2, &reach), ["src/routes.spec.ts"]);
        reach.outside.insert(9);
        assert!(
            tests.solo_files(9, &reach).is_empty(),
            "files not known: every test"
        );
    }

    #[test]
    fn each_angular_project_runs_its_own_test_files() {
        let project = |name: &str, root: &str| AngularProject {
            name: name.into(),
            root: root.into(),
            source_root: format!("{root}/src"),
        };
        let tests = NodeTests {
            warm: HashMap::new(),
            jobs: 1,
            budget: Budget::default(),
            narrowed: OnceLock::new(),
            repeats: AtomicBool::new(false),
            alone: Mutex::default(),
            copies: AtomicBool::new(false),
            shares: AtomicBool::new(false),
            whole: Mutex::default(),
            names: OnceLock::new(),
            quickest: OnceLock::new(),
            built: Mutex::default(),
            package: PathBuf::from("web"),
            runner: Runner::Angular,
            script: PathBuf::from("ng.js"),
            angular: vec![
                project("core", "projects/core"),
                project("admin", "projects/admin"),
            ],
            sandbox: PathBuf::from("sandbox"),
            mutated: HashSet::new(),
        };
        let names = |runs: Vec<(Option<&AngularProject>, Vec<String>)>| {
            runs.into_iter()
                .map(|(p, files)| (p.map(|p| p.name.clone()).unwrap_or_default(), files))
                .collect::<Vec<_>>()
        };
        // All tests: every project, each with all of its own.
        assert_eq!(
            names(tests.runs(&[])),
            [("core".to_string(), vec![]), ("admin".to_string(), vec![])]
        );
        // Some test files: only the projects that hold them, with their files.
        let files = vec![
            "projects/admin/src/a.spec.ts".to_string(),
            "projects/core/auth/src/b.spec.ts".to_string(),
        ];
        assert_eq!(
            names(tests.runs(&files)),
            [
                ("core".to_string(), vec![files[1].clone()]),
                ("admin".to_string(), vec![files[0].clone()])
            ]
        );
        assert_eq!(worse(TestRun::Failed, TestRun::TimedOut), TestRun::TimedOut);
        assert_eq!(worse(TestRun::Failed, TestRun::Passed), TestRun::Failed);
    }

    #[test]
    fn angular_includes_are_relative_to_the_source_root() {
        let core = AngularProject {
            name: "core".into(),
            root: "projects/core".into(),
            source_root: "projects/core/src".into(),
        };
        assert_eq!(
            core.include("projects/core/src/lib/a.spec.ts"),
            "lib/a.spec.ts"
        );
        // A secondary entry point beside the source root.
        assert_eq!(
            core.include("projects/core/auth/src/lib/b.spec.ts"),
            "../auth/src/lib/b.spec.ts"
        );
    }

    #[test]
    fn the_errors_of_a_failed_angular_build_are_read_as_a_compilers() {
        let dir = tempfile::tempdir().unwrap();
        let log = |n: usize, text: &str| {
            std::fs::write(dir.path().join(exec::log_name(n)), text).unwrap();
        };
        // A project that built: what its tests print is not the build's.
        log(
            0,
            "stdout | a.spec.ts\nX [ERROR] printed by a test\n\n    src/a.ts:1:1:\n",
        );
        // Colored, as a runner started for one run prints it.
        log(1, "Application bundle generation failed. [10.027 seconds]\n\n\u{1b}[1m\u{1b}[31mX \u{1b}[41;31m[\u{1b}[41;97mERROR\u{1b}[41;31m]\u{1b}[0m \u{1b}[1mCannot use \"&&\" with \"??\" without parentheses\u{1b}[0m\n\n    projects/site/src/app/plan.ts:134:102:\n\u{1b}[37m      134 \u{2502} ...on ?? next \u{1b}[32m&&\u{1b}[37m null) : (...\n\n  Expressions of the form \"x ?? y && z\" are not allowed in JavaScript.\n\nX [ERROR] TS2322: Type 'A' is not assignable to type 'B'.\n  Type 'string' is not assignable to type 'B'. [plugin angular-compiler]\n\n    projects/site/src/app/card.ts:359:4:\n      359 \u{2502}     <b [title]=\"title()\">\n\nX [ERROR] NG2012: Component imports must be standalone. [plugin angular-compiler]\n\n  It has no place of its own.\n");
        let errors = build_errors(dir.path());
        assert_eq!(
            errors,
            [
                "projects/site/src/app/plan.ts(134,102): error Cannot use \"&&\" with \"??\" without parentheses",
                "projects/site/src/app/card.ts(359,4): error TS2322: Type 'A' is not assignable to type 'B'.",
                "NG2012: Component imports must be standalone.",
            ]
        );
        assert_eq!(
            exec::error_location(&errors[1]),
            Some((PathBuf::from("projects/site/src/app/card.ts"), 359))
        );
        assert_eq!(exec::error_location(&errors[2]), None, "it names no place");

        // A build that failed in words this does not read still failed.
        let odd = tempfile::tempdir().unwrap();
        std::fs::write(
            odd.path().join(exec::log_name(0)),
            "Application bundle generation failed. [1 seconds]\n\nsomething new\n",
        )
        .unwrap();
        let errors = build_errors(odd.path());
        assert_eq!(errors.len(), 1);
        assert!(
            errors[0].starts_with("the build of the tests failed: Application bundle"),
            "{errors:?}"
        );
        assert!(errors[0].ends_with("something new"), "{errors:?}");
    }

    /// A stand-in for `ng test`, in Node: its build fails on a line that
    /// holds `BAD`, as Angular's does; otherwise one test passes. It notes
    /// every start in `builds.txt`.
    const FAKE_NG: &str = r#"
const fs = require('fs');
const path = require('path');
const here = process.cwd();
fs.appendFileSync(path.join(here, 'builds.txt'), 'x');
const lines = fs.readFileSync(path.join(here, 'projects/site/src/a.ts'), 'utf8').split('\n');
const bad = lines.findIndex((line) => line.includes('BAD'));
if (bad >= 0) {
  console.log('Application bundle generation failed. [0.1 seconds]\n');
  console.log('\u001b[31mX [ERROR]\u001b[0m NG1010: Argument needs to be an object literal that is statically analyzable. [plugin angular-compiler]\n');
  console.log('    projects/site/src/a.ts:' + (bad + 1) + ':5:');
  process.exit(1);
}
const report = process.argv.find((a) => a.startsWith('--output-file=')).slice('--output-file='.length);
fs.writeFileSync(report, JSON.stringify({ testResults: [{
  name: path.join(here, 'projects/site/src/a.spec.ts'),
  assertionResults: [{ ancestorTitles: ['a'], title: 'works', status: 'passed', duration: 1 }],
}] }));
"#;

    #[test]
    fn a_mutant_angulars_build_refuses_is_found_and_the_run_that_passes_is_kept() {
        let node = Command::new("node").arg("--version").output();
        if !node.is_ok_and(|o| o.status.success()) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let sandbox = dir.path().join("sandbox");
        let package = sandbox.join("web");
        let relative = PathBuf::from("web/projects/site/src/a.ts");
        let file = sandbox.join(&relative);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let script = dir.path().join("fake-ng.cjs");
        std::fs::write(&script, FAKE_NG).unwrap();
        let source = "export const a = 'x';\nexport const b = 'y';\n";
        let mutants =
            dog_food_core::mutate::mutants(source, dog_food_core::Language::TypeScript).unwrap();
        let second = mutants.iter().find(|m| m.line == 2).unwrap().id;
        let files = [FileMutants {
            relative,
            source: source.into(),
            mutants,
            functions: Vec::new(),
        }];
        let tests = NodeTests {
            warm: HashMap::new(),
            jobs: 1,
            budget: Budget::default(),
            narrowed: OnceLock::new(),
            repeats: AtomicBool::new(false),
            alone: Mutex::default(),
            copies: AtomicBool::new(false),
            shares: AtomicBool::new(false),
            whole: Mutex::default(),
            names: OnceLock::new(),
            quickest: OnceLock::new(),
            built: Mutex::default(),
            package: package.clone(),
            runner: Runner::Angular,
            script,
            angular: vec![AngularProject {
                name: "site".into(),
                root: "projects/site".into(),
                source_root: "projects/site/src".into(),
            }],
            sandbox: sandbox.clone(),
            mutated: HashSet::from([absolute(&file)]),
        };
        let builds = || {
            std::fs::read_to_string(package.join("builds.txt"))
                .unwrap_or_default()
                .len()
        };
        let budget = Budget::minutes(None);

        // The sandbox's file has one line more on top: the mutant of line 2
        // is on its line 3.
        std::fs::write(
            &file,
            "// @ts-nocheck\nexport const a = 'x';\nexport const b = BAD;\n",
        )
        .unwrap();
        let Err(BuildError::Errors(errors)) = tests.build(Round::All, budget) else {
            panic!("the build fails");
        };
        assert_eq!(
            errors,
            ["projects/site/src/a.ts(3,5): error NG1010: Argument needs to be an object literal that is statically analyzable."]
        );
        let located = tests.locate(&files, &errors);
        assert_eq!(located.broken, HashSet::from([second]));
        assert!(located.suspects.is_empty());

        // Without it the build passes, and ends with the run of every test.
        std::fs::write(
            &file,
            "// @ts-nocheck\nexport const a = 'x';\nexport const b = 'y';\n",
        )
        .unwrap();
        assert!(tests.build(Round::All, budget).is_ok());
        assert_eq!(builds(), 2);
        // The same files again: nothing to build or run.
        assert!(tests.build(Round::Mutated, budget).is_ok());
        assert_eq!(builds(), 2);
        let reach = tests.reach(budget).unwrap().expect("the tests ran");
        assert_eq!(builds(), 2, "the build's run is the one that is read");
        assert!(reach.times.contains_key("a > works"), "{:?}", reach.times);
        assert!(reach.failing.is_empty());

        // A run for other files is not kept: the tests run again.
        assert!(tests.build(Round::All, budget).is_ok());
        std::fs::write(&file, "// @ts-nocheck\nexport const a = 'z';\n").unwrap();
        assert!(tests.reach(budget).unwrap().is_some());
        assert_eq!(builds(), 4);
    }

    #[test]
    fn jest_patterns_escape_regex_characters() {
        assert_eq!(pattern("src\\a.spec.ts", Runner::Jest), "src/a\\.spec\\.ts");
        assert_eq!(pattern("src\\a.spec.ts", Runner::Vitest), "src/a.spec.ts");
    }

    #[test]
    fn finds_the_runner_from_package_json() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("package.json"),
            r#"{"devDependencies":{"vitest":"^2"}}"#,
        )
        .unwrap();
        assert_eq!(runner_of(dir.path()), Some(Runner::Vitest));
        std::fs::write(
            dir.path().join("package.json"),
            r#"{"dependencies":{"jest":"29"}}"#,
        )
        .unwrap();
        assert_eq!(runner_of(dir.path()), Some(Runner::Jest));
    }
}
