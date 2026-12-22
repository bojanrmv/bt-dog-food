//! A Vitest kept alive between test runs, also the one inside `ng test`. A new
//! `ng test` builds the whole application first, which on a real front end
//! costs tens of seconds per run while the tests take two. The mutants are
//! compiled in behind switches, so nothing needs building again.
//!
//! Every run gets new test processes, so a run sees only its own mutants: they
//! read them from the control file (`DGF_CONTROL`), which is the environment
//! of the current run. The test processes note their ids, so a run that hangs
//! stops without the build being lost.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use super::exec::{self, cpu};
use super::TestRun;

const SERVER: &str = include_str!("../../assets/dgf-vitest-server.mjs");
const RUNNER: &str = include_str!("../../assets/dgf-vitest-runner.mjs");

/// How a line from the server starts.
const MARK: &str = "\u{1}dgf\t";
/// What Angular's builder prints when the build fails: in watch mode it then
/// waits for a change instead of ending.
pub const BUILD_FAILED: &str = "bundle generation failed";
/// The errors follow that line: the output has to stay quiet this long
/// before it is read, and is waited for no longer than `SETTLING_MOST`.
const SETTLED: Duration = Duration::from_millis(300);
const SETTLING_MOST: Duration = Duration::from_secs(5);
/// How long a stopped run's test processes get to be noticed as gone.
const STOPPING: Duration = Duration::from_secs(15);
/// No processor time for this long before the runner started: it is waiting
/// for something that will not come (it failed in a way that keeps it alive).
const IDLE_START: Duration = Duration::from_secs(120);

/// What a test runner can do with dgf's own runner in it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Can {
    /// Repeat a test, with another mutant on each time.
    pub repeat: bool,
    /// Load a test file several times in one run, each in a process of its own.
    pub copy: bool,
    /// Test files share processes, and the modules loaded in them, unless a
    /// run asks for one each.
    pub shares: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Line {
    /// The test runner started; what it can do with dgf's runner.
    Init(Can),
    /// A run ended; whether anything in it failed.
    Done(bool),
    /// It cannot serve, with the reason.
    Refused(String),
    BuildFailed,
}

/// What `line` of the server's output says, if anything.
fn parse(line: &str) -> Option<Line> {
    if let Some(rest) = line.strip_prefix(MARK) {
        let (word, text) = rest.split_once('\t').unwrap_or((rest, ""));
        return match word {
            "init" => {
                let mut flags = text.trim_end().split('\t').map(|flag| flag == "1");
                let mut next = || flags.next().unwrap_or_default();
                Some(Line::Init(Can {
                    repeat: next(),
                    copy: next(),
                    shares: next(),
                }))
            }
            "done" => Some(Line::Done(text.trim() == "1")),
            "refused" => Some(Line::Refused(text.trim().to_string())),
            _ => None,
        };
    }
    line.contains(BUILD_FAILED).then_some(Line::BuildFailed)
}

/// One run's settings, as the switch reads them, and where it writes its
/// process ids.
fn control_text(env: &[(&str, String)], pids: &Path) -> String {
    let mut all: BTreeMap<&str, String> = env.iter().map(|(k, v)| (*k, v.clone())).collect();
    all.insert("DGF_PIDS", pids.to_string_lossy().into_owned());
    serde_json::to_string(&all).unwrap_or_default()
}

/// The process ids a run's switches noted.
fn noted_pids(text: &str, server: u32) -> Vec<u32> {
    let mut pids: Vec<u32> = text
        .split_whitespace()
        .filter_map(|p| p.parse().ok())
        .filter(|p| *p != server)
        .collect();
    pids.sort_unstable();
    pids.dedup();
    pids
}

/// One run for the server to do.
pub struct WarmRun<'a> {
    /// Test files relative to the runner's root; none means all of them.
    pub files: &'a [String],
    pub env: &'a [(&'a str, String)],
    /// Whether it runs with dgf's own runner.
    pub own: bool,
    /// Whether each load of a test file gets a process of its own.
    pub alone: bool,
    pub report: &'a Path,
    pub log: &'a Path,
    /// Its output folder.
    pub folder: &'a Path,
    /// Set when the run is stopped at its limit: for how much of its time a
    /// processor was free (see [`exec::Spare::free`]).
    pub free: &'a Cell<u8>,
}

enum Waited {
    Line(Line),
    /// Over its limit; for how much of the time a processor was free.
    OverTime(u8),
    Gone,
}

/// A test runner that stays alive between runs.
pub struct Warm {
    child: Child,
    job: Option<cpu::Job>,
    input: Option<ChildStdin>,
    lines: Receiver<Line>,
    control: PathBuf,
    pub can: Can,
    /// It could not be stopped from the outside and has to go.
    pub stuck: bool,
}

/// How a start ended.
pub enum Started {
    Ready(Warm, TestRun),
    /// The runner's build of the tests failed; its output, with the errors,
    /// is in this file. A runner started the other way would fail too.
    BuildFailed(PathBuf),
    /// Not this way, with the reason: run the tests the cold way.
    Refused(String),
}

/// Writes the reporter dgf hands to the runner; the path it is at.
pub fn server_file(folder: &Path) -> Result<PathBuf, String> {
    std::fs::create_dir_all(folder).map_err(|err| err.to_string())?;
    let file = folder.join("dgf-vitest-server.mjs");
    std::fs::write(&file, SERVER).map_err(|err| format!("{}: {err}", file.display()))?;
    Ok(file)
}

/// Writes dgf's own test runner into the `package`, where it finds the
/// package's Vitest; the path it is at.
pub fn runner_file(package: &Path) -> Option<PathBuf> {
    let file = package.join("dgf-vitest-runner.mjs");
    std::fs::write(&file, RUNNER).ok()?;
    Some(file)
}

impl Warm {
    /// Starts `command`, whose reporter is the server, and waits for its
    /// first run, which runs every test.
    pub fn start(
        mut command: Command,
        folder: &Path,
        jobs: usize,
        first: &WarmRun,
        limit: Duration,
    ) -> Started {
        let control = folder.join("control.json");
        let pids = first.folder.join("pids.txt");
        if let Err(err) = std::fs::create_dir_all(folder)
            .and_then(|()| std::fs::write(&control, control_text(first.env, &pids)))
        {
            return Started::Refused(format!("{}: {err}", control.display()));
        }
        command
            .env("DGF_CONTROL", &control)
            .env("DGF_JOBS", jobs.to_string())
            .env("DGF_FIRST_REPORT", first.report)
            .env("DGF_FIRST_LOG", first.log)
            .env("NO_COLOR", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(err) => return Started::Refused(format!("could not start the runner: {err}")),
        };
        let job = cpu::Job::of(&child);
        let log = folder.join("server.log");
        let lines = read_output(&mut child, &log);
        let input = child.stdin.take();
        let warm = Warm {
            child,
            job,
            input,
            lines,
            control,
            can: Can::default(),
            stuck: false,
        };
        warm.first_run(limit, &log)
    }

    /// Waits for the first run, which runs every test.
    fn first_run(mut self, limit: Duration, log: &Path) -> Started {
        loop {
            match self.wait(limit, true) {
                Waited::Line(Line::Init(can)) => self.can = can,
                Waited::Line(Line::Done(failed)) => {
                    let status = if failed {
                        TestRun::Failed
                    } else {
                        TestRun::Passed
                    };
                    return Started::Ready(self, status);
                }
                Waited::Line(Line::BuildFailed) => {
                    settle(log);
                    return Started::BuildFailed(log.to_path_buf());
                }
                other => {
                    let reason = why_refused(other);
                    return Started::Refused(format!("{reason} (its output: {})", log.display()));
                }
            }
        }
    }

    /// Does one run. An error means the server is gone and nothing was run.
    pub fn run(&mut self, run: &WarmRun, limit: Duration) -> Result<TestRun, String> {
        let pids = run.folder.join("pids.txt");
        std::fs::write(&self.control, control_text(run.env, &pids))
            .map_err(|err| format!("{}: {err}", self.control.display()))?;
        let request = serde_json::json!({
            "files": run.files,
            "report": run.report,
            "log": run.log,
            "own": run.own,
            "alone": run.alone,
        });
        let input = self.input.as_mut().ok_or("its input is closed")?;
        writeln!(input, "{request}")
            .and_then(|()| input.flush())
            .map_err(|err| format!("could not send it a run: {err}"))?;
        loop {
            match self.wait(limit, false) {
                Waited::Line(Line::Done(false)) => return Ok(TestRun::Passed),
                Waited::Line(Line::Done(true)) => return Ok(TestRun::Failed),
                Waited::Line(Line::Refused(reason)) => return Err(reason),
                Waited::Line(_) => {}
                Waited::OverTime(free) => {
                    run.free.set(free);
                    self.stop_run(&pids);
                    return Ok(TestRun::TimedOut);
                }
                Waited::Gone => return Err("it ended during a run".into()),
            }
        }
    }

    /// The next line, or why there will not be one in time. Before the first
    /// run a runner that uses no processor is waiting for nothing.
    fn wait(&mut self, limit: Duration, starting: bool) -> Waited {
        let mut watch = Watch::new(self.used().unwrap_or_default(), limit, starting);
        loop {
            match self.lines.recv_timeout(Duration::from_millis(20)) {
                Ok(line) => return Waited::Line(line),
                Err(RecvTimeoutError::Disconnected) => return Waited::Gone,
                Err(RecvTimeoutError::Timeout) => {}
            }
            if watch.over(self.used()) {
                return Waited::OverTime(watch.spare.free());
            }
        }
    }

    fn used(&self) -> Option<Duration> {
        self.job.as_ref().and_then(cpu::Job::used)
    }

    /// Stops the test processes of a run past its limit; the runner notices
    /// and carries on. When that does not end the run, the server is stuck.
    fn stop_run(&mut self, pids: &Path) {
        let text = std::fs::read_to_string(pids).unwrap_or_default();
        let found = noted_pids(&text, self.child.id());
        debug!(
            "warm",
            "a run is over its limit: stopping test processes {found:?}"
        );
        for pid in &found {
            exec::kill_pid(*pid);
        }
        let until = Instant::now() + STOPPING;
        while !found.is_empty() && Instant::now() < until {
            match self.lines.recv_timeout(Duration::from_millis(50)) {
                Ok(Line::Done(_)) => return,
                Ok(_) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        debug!("warm", "the stopped run did not end: stopping the runner");
        self.stuck = true;
    }
}

/// Whether a wait has gone on too long.
struct Watch {
    started: Instant,
    spare: exec::Spare,
    used_before: Duration,
    limit: Duration,
    starting: bool,
    last_used: Duration,
    last_change: Instant,
}

impl Watch {
    fn new(used_before: Duration, limit: Duration, starting: bool) -> Watch {
        Watch {
            started: Instant::now(),
            spare: exec::Spare::start(),
            used_before,
            limit,
            starting,
            last_used: used_before,
            last_change: Instant::now(),
        }
    }

    /// Past the limit; or, before the first run, waiting for nothing.
    fn over(&mut self, used: Option<Duration>) -> bool {
        let spent = used.map(|u| u.saturating_sub(self.used_before));
        exec::past_limit(
            self.started.elapsed(),
            spent,
            self.spare.so_far(),
            self.limit,
        ) || (self.starting && self.idle(used))
    }

    /// No processor time for `IDLE_START`, when the processor time is known.
    fn idle(&mut self, used: Option<Duration>) -> bool {
        let Some(now) = used else {
            return false;
        };
        if now > self.last_used + Duration::from_millis(100) {
            self.last_used = now;
            self.last_change = Instant::now();
        }
        self.last_change.elapsed() > IDLE_START
    }
}

impl Drop for Warm {
    fn drop(&mut self) {
        // Its stdin closing ends it; the rest is for one that is stuck.
        self.input = None;
        if !self.stuck {
            let until = Instant::now() + Duration::from_secs(2);
            while Instant::now() < until {
                if matches!(self.child.try_wait(), Ok(Some(_))) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        exec::kill_tree(&mut self.child, self.job.as_ref());
    }
}

/// Waits until the runner has printed what it has to say, to `log`.
fn settle(log: &Path) {
    let size = || std::fs::metadata(log).map_or(0, |m| m.len());
    let until = Instant::now() + SETTLING_MOST;
    let (mut last, mut quiet) = (size(), Instant::now());
    while Instant::now() < until && quiet.elapsed() < SETTLED {
        std::thread::sleep(Duration::from_millis(25));
        let now = size();
        if now != last {
            (last, quiet) = (now, Instant::now());
        }
    }
}

/// Why a first run did not come.
fn why_refused(waited: Waited) -> String {
    match waited {
        Waited::Line(Line::Refused(reason)) => reason,
        Waited::OverTime(_) => "no first run in time".into(),
        _ => "it ended before its first run".into(),
    }
}

/// Copies what `child` prints to `log`; what the server says comes out here.
fn read_output(child: &mut Child, log: &Path) -> Receiver<Line> {
    let (sender, lines) = channel();
    let output = std::fs::File::create(log).ok();
    let streams = [
        child
            .stdout
            .take()
            .map(|s| Box::new(s) as Box<dyn Read + Send>),
        child
            .stderr
            .take()
            .map(|s| Box::new(s) as Box<dyn Read + Send>),
    ];
    for stream in streams.into_iter().flatten() {
        let sender = sender.clone();
        let output = output.as_ref().and_then(|f| f.try_clone().ok());
        std::thread::spawn(move || read_lines(stream, output, sender));
    }
    lines
}

/// Copies a stream of the server to `output`, and sends on what it says.
fn read_lines(
    stream: Box<dyn Read + Send>,
    mut output: Option<std::fs::File>,
    sender: Sender<Line>,
) {
    let mut reader = BufReader::new(stream);
    let mut bytes = Vec::new();
    loop {
        bytes.clear();
        match reader.read_until(b'\n', &mut bytes) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        if let Some(file) = output.as_mut() {
            let _ = file.write_all(&bytes);
        }
        let line = String::from_utf8_lossy(&bytes);
        if let Some(said) = parse(line.trim_end()) {
            if sender.send(said).is_err() {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_servers_lines_are_told_from_the_runners_output() {
        let init = |repeat, copy, shares| {
            Some(Line::Init(Can {
                repeat,
                copy,
                shares,
            }))
        };
        assert_eq!(parse("\u{1}dgf\tinit"), init(false, false, false));
        assert_eq!(parse("\u{1}dgf\tinit\t1\t0\t0"), init(true, false, false));
        assert_eq!(parse("\u{1}dgf\tinit\t1\t1\t0"), init(true, true, false));
        assert_eq!(parse("\u{1}dgf\tinit\t1\t1\t1\r"), init(true, true, true));
        assert_eq!(parse("\u{1}dgf\tdone\t1"), Some(Line::Done(true)));
        assert_eq!(parse("\u{1}dgf\tdone\t0"), Some(Line::Done(false)));
        assert_eq!(
            parse("\u{1}dgf\trefused\tVitest 2 cannot"),
            Some(Line::Refused("Vitest 2 cannot".into()))
        );
        assert_eq!(
            parse("Application bundle generation failed. [8.4 seconds]"),
            Some(Line::BuildFailed)
        );
        assert_eq!(
            parse("dgf\tdone\t1"),
            None,
            "a test printing it has no mark"
        );
        assert_eq!(parse("Application bundle generation complete."), None);
    }

    #[test]
    fn only_the_test_processes_are_stopped_never_the_server() {
        assert_eq!(noted_pids("12 7\n12\nx 99", 99), vec![7, 12]);
        assert!(noted_pids("", 99).is_empty());
    }

    #[test]
    fn the_control_file_is_the_runs_environment() {
        let text = control_text(
            &[("DGF_PLAN", "C:\\a b\\plan.txt".into())],
            Path::new("p.txt"),
        );
        let parsed: BTreeMap<String, String> = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed["DGF_PLAN"], "C:\\a b\\plan.txt");
        assert_eq!(parsed["DGF_PIDS"], "p.txt");
    }

    /// The reporter with a stand-in for Vitest, whose modules import what
    /// `MODULES` says; it prints the test files the first run takes.
    const CHOOSES: &str = r#"
import { mkdirSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import Server from './dgf-vitest-server.mjs';
const root = process.cwd().split('\\').join('/');
mkdirSync(join(root, 'src'), { recursive: true });
const modules = {
  'on.ts': {}, 'index.ts': { deps: ['/src/on.ts'] }, 'setup.ts': {}, 'uses.ts': { deps: ['/src/on.ts'] },
  'loop.ts': { deps: ['/src/loop.ts', '/src/barrel.test.ts'] },
  'direct.test.ts': { deps: ['vitest', '/src/on.ts'] },
  'barrel.test.ts': { deps: [`/@fs/${root.startsWith('/') ? root.slice(1) : root}/src/index.ts?v=1`, '/src/loop.ts'] },
  'dynamic.test.ts': { dynamicDeps: ['/src/on.ts'], code: '__vite_ssr_dynamic_import__("/src/on.ts")' },
  'computed.test.ts': { code: '__vite_ssr_dynamic_import__("./" + name)' },
  'actual.test.ts': { code: 'vi.importActual("./on")' },
  'package.test.ts': { deps: ['/node_modules/on.ts'], code: 'vi.importActual("other")' },
  'broken.test.ts': undefined,
  'other.test.ts': { deps: ['/src/setup.ts'] },
};
for (const name of Object.keys(modules)) writeFileSync(join(root, 'src', name), '');
const path = (name) => `${root}/src/${name}`;
async function first(mutated, setup, specifications = { filterTestsBySource: (specs) => specs }) {
  const project = {
    config: { root, setupFiles: setup, globalSetup: [] },
    vite: {
      transformRequest: async (file) => ({ code: '', ...(modules[file.split('/').at(-1)] ?? null.broken) }),
      pluginContainer: { resolveId: async (name) => (name === './on' ? { id: path('on.ts') } : null) },
    },
  };
  const specs = Object.keys(modules).filter((n) => n.includes('.test.')).map((n) => ({ project, moduleId: path(n) }));
  process.env.DGF_MUTATED = JSON.stringify(mutated.map(path));
  const server = new Server();
  await server.onInit({ config: {}, specifications, globTestSpecifications: async () => specs, runTestSpecifications() {} });
  const chosen = (await specifications.filterTestsBySource?.(specs)) ?? specs;
  const names = chosen.map((s) => s.moduleId.split('/').at(-1).replace('.test.ts', ''));
  console.log('chosen', server.narrowed ? server.narrowed.join('/') : 'all', names.length < specs.length ? names.join(' ') : '');
}
await first(['on.ts'], []);
await first(['on.ts'], [path('setup.ts')]);
await first(['on.ts'], [path('uses.ts')]);
await first(['on.ts'], [], {});
await first([], []);
delete modules['broken.test.ts'];
delete modules['computed.test.ts'];
await first(['nobody.ts'], []);
"#;

    #[test]
    fn the_first_run_takes_the_test_files_that_may_import_a_mutated_file() {
        let dir = tempfile::tempdir().unwrap();
        server_file(dir.path()).unwrap();
        std::fs::write(dir.path().join("chooses.mjs"), CHOOSES).unwrap();
        let Ok(output) = Command::new("node")
            .arg("chooses.mjs")
            .current_dir(crate::discover::real(dir.path()).unwrap())
            .output()
        else {
            return;
        };
        let text = String::from_utf8_lossy(&output.stdout);
        let chosen: Vec<&str> = text
            .lines()
            .filter_map(|l| l.strip_prefix("chosen "))
            .map(str::trim)
            .collect();
        let some = "6/8 direct barrel dynamic computed actual broken";
        assert_eq!(
            chosen,
            [
                some, some,  // a setup file that imports nothing of it
                "8/8", // a setup file that does: every test
                "all", // a Vitest that does not let dgf choose
                "all", // nothing to go by
                "all", // no test file imports it
            ],
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// A stand-in for the runner, in Node: the protocol without Vitest.
    const FAKE: &str = r#"
const fs = require('fs');
const say = (s) => process.stdout.write('\n\u0001dgf\t' + s + '\n');
if (process.env.FAKE === 'build') { console.log('Application bundle generation failed. [1 seconds]'); setTimeout(() => console.log('X [ERROR] said a little later'), 150); setInterval(() => {}, 1000); return; }
if (process.env.FAKE === 'exit') { process.exit(3); }
say('init');
say('done\t0');
let hung;
require('readline').createInterface({ input: process.stdin }).on('line', (line) => {
  const { files } = JSON.parse(line);
  const control = JSON.parse(fs.readFileSync(process.env.DGF_CONTROL, 'utf8'));
  if (files[0] === 'die') process.exit(4);
  if (files[0] === 'stuck') return;
  if (files[0] === 'hang') {
    hung = require('child_process').spawn(process.execPath, ['-e', 'while (true) {}']);
    fs.writeFileSync(control.DGF_PIDS, hung.pid + '\n');
    hung.on('exit', () => say('done\t1'));
    return;
  }
  say('done\t' + (control.WANTED === 'fail' ? 1 : 0));
});
"#;

    struct Fake {
        folder: tempfile::TempDir,
        script: PathBuf,
    }

    /// `None` where Node is not installed.
    fn fake() -> Option<Fake> {
        let found = Command::new("node").arg("--version").output();
        if !found.is_ok_and(|o| o.status.success()) {
            return None;
        }
        let folder = tempfile::tempdir().unwrap();
        let script = folder.path().join("fake.cjs");
        std::fs::write(&script, FAKE).unwrap();
        Some(Fake { folder, script })
    }

    impl Fake {
        fn start(&self, kind: &str) -> Started {
            let mut command = Command::new("node");
            command.arg(&self.script).env("FAKE", kind);
            let report = self.folder.path().join("report.json");
            let log = self.folder.path().join("log.txt");
            let first = WarmRun {
                free: &Cell::default(),
                files: &[],
                env: &[],
                own: false,
                alone: false,
                report: &report,
                log: &log,
                folder: self.folder.path(),
            };
            Warm::start(
                command,
                self.folder.path(),
                2,
                &first,
                Duration::from_secs(30),
            )
        }

        fn run(
            &self,
            warm: &mut Warm,
            file: &str,
            wanted: &str,
            limit: Duration,
        ) -> Result<TestRun, String> {
            let report = self.folder.path().join("report.json");
            let log = self.folder.path().join("log.txt");
            let files = [file.to_string()];
            warm.run(
                &WarmRun {
                    free: &Cell::default(),
                    files: &files,
                    env: &[("WANTED", wanted.to_string())],
                    own: false,
                    alone: false,
                    report: &report,
                    log: &log,
                    folder: self.folder.path(),
                },
                limit,
            )
        }

        fn ready(&self) -> Warm {
            match self.start("ok") {
                Started::Ready(warm, status) => {
                    assert_eq!(status, TestRun::Passed);
                    warm
                }
                Started::Refused(reason) => panic!("{reason}"),
                Started::BuildFailed(log) => panic!("the build failed: {}", log.display()),
            }
        }
    }

    const LONG: Duration = Duration::from_secs(30);

    #[test]
    fn each_run_reads_its_own_settings_and_says_how_it_went() {
        let Some(fake) = fake() else { return };
        let mut warm = fake.ready();
        assert_eq!(fake.run(&mut warm, "a", "pass", LONG), Ok(TestRun::Passed));
        assert_eq!(fake.run(&mut warm, "a", "fail", LONG), Ok(TestRun::Failed));
        assert_eq!(fake.run(&mut warm, "a", "pass", LONG), Ok(TestRun::Passed));
    }

    #[test]
    fn a_hanging_run_loses_its_test_process_and_the_server_goes_on() {
        let Some(fake) = fake() else { return };
        let mut warm = fake.ready();
        let limit = Duration::from_millis(500);
        assert_eq!(
            fake.run(&mut warm, "hang", "pass", limit),
            Ok(TestRun::TimedOut)
        );
        assert!(!warm.stuck);
        assert_eq!(fake.run(&mut warm, "a", "pass", LONG), Ok(TestRun::Passed));
    }

    #[test]
    fn a_run_nothing_can_stop_marks_the_server_as_stuck() {
        let Some(fake) = fake() else { return };
        let mut warm = fake.ready();
        let limit = Duration::from_millis(100);
        assert_eq!(
            fake.run(&mut warm, "stuck", "pass", limit),
            Ok(TestRun::TimedOut)
        );
        assert!(warm.stuck);
    }

    #[test]
    fn a_server_that_dies_in_a_run_is_an_error_not_a_verdict() {
        let Some(fake) = fake() else { return };
        let mut warm = fake.ready();
        assert!(fake.run(&mut warm, "die", "pass", LONG).is_err());
    }

    #[test]
    fn an_early_end_is_refused_instead_of_waiting() {
        let Some(fake) = fake() else { return };
        let started = Instant::now();
        assert!(matches!(fake.start("exit"), Started::Refused(_)));
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn a_failed_build_is_told_with_the_errors_printed_after_it() {
        let Some(fake) = fake() else { return };
        let started = Instant::now();
        let Started::BuildFailed(log) = fake.start("build") else {
            panic!("the build failed");
        };
        assert!(started.elapsed() < Duration::from_secs(20));
        let said = std::fs::read_to_string(log).unwrap();
        assert!(said.contains(BUILD_FAILED), "{said}");
        assert!(said.contains("[ERROR] said a little later"), "{said}");
    }
}
