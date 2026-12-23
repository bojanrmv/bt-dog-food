//! Running test commands with a time limit, and reading compiler errors.

use std::collections::HashSet;
use std::collections::{BTreeSet, HashMap};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use super::names::Names;
use super::sandbox::{site_lines, FileMutants};
use super::TestRun;
use crate::discover::absolute;

/// Runs `command` with its output written to `log`; stops it (and the
/// processes it started) when it runs past `limit`.
/// Also for how much of its time a processor was free when it was stopped (see
/// [`Spare::free`]).
pub fn run(mut command: Command, limit: Duration, log: &Path) -> Result<(TestRun, u8), String> {
    let file = std::fs::File::create(log)
        .map_err(|err| format!("could not create {}: {err}", log.display()))?;
    let copy = file.try_clone().map_err(|err| err.to_string())?;
    command.stdout(file).stderr(copy);
    let child = command
        .spawn()
        .map_err(|err| format!("could not start {:?}: {err}", command.get_program()))?;
    wait(child, limit)
}

/// Runs `command` and returns its standard output, or `None` when it ran
/// past `limit` and was stopped.
pub fn output(mut command: Command, limit: Duration) -> Result<Option<(bool, String)>, String> {
    command.stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = command
        .spawn()
        .map_err(|err| format!("could not start {:?}: {err}", command.get_program()))?;
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let reader = std::thread::spawn(move || {
        let mut text = Vec::new();
        let _ = stdout.read_to_end(&mut text);
        String::from_utf8_lossy(&text).into_owned()
    });
    let (status, _) = wait(child, limit)?;
    let text = reader.join().unwrap_or_default();
    Ok((status != TestRun::TimedOut).then_some((status == TestRun::Passed, text)))
}

/// Waits for `child`, at most `limit` (see [`past_limit`] for when a run
/// gets more).
fn wait(mut child: Child, limit: Duration) -> Result<(TestRun, u8), String> {
    let started = Instant::now();
    let mut spare = Spare::start();
    let job = cpu::Job::of(&child);
    loop {
        if let Some(status) = child.try_wait().map_err(|err| err.to_string())? {
            let status = if status.success() {
                TestRun::Passed
            } else {
                TestRun::Failed
            };
            return Ok((status, 0));
        }
        if past_limit(
            started.elapsed(),
            job.as_ref().and_then(cpu::Job::used),
            spare.so_far(),
            limit,
        ) {
            let free = spare.free();
            kill_tree(&mut child, job.as_ref());
            return Ok((TestRun::TimedOut, free));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Whether a run `elapsed` into its `limit`, having used `used` processor
/// time (when known), is over it. One that kept a processor busy all along
/// (an endless loop) is stopped at the limit. One that used less than the
/// limit of processor time either was held back by a busy machine or waits
/// for something that never comes (a lock, a task nobody completes), and the
/// machine tells the two apart: with `spare`, the processor time it left
/// unused meanwhile, at the limit or more, nothing kept the run from the
/// processor, and it is stopped as well. A run a busy machine held back gets
/// up to ten times the limit.
pub fn past_limit(
    elapsed: Duration,
    used: Option<Duration>,
    spare: Option<Duration>,
    limit: Duration,
) -> bool {
    let waits = spare.is_some_and(|spare| spare >= limit);
    let held_back = used.is_some_and(|used| used < limit) && !waits;
    elapsed > limit && !(held_back && elapsed < limit * 10)
}

/// The processor time the machine leaves unused from `start` on, on all
/// its processors together, where that is known.
#[derive(Debug, Clone)]
pub struct Spare {
    before: Option<Duration>,
    free: Free,
}

impl Spare {
    pub fn start() -> Spare {
        let before = super::log::idle_time();
        Spare {
            before,
            free: Free::new(Instant::now(), before.unwrap_or_default()),
        }
    }

    /// Asked again and again while a run goes on: what `free` knows comes
    /// from these moments.
    pub fn so_far(&mut self) -> Option<Duration> {
        let idle = super::log::idle_time()?;
        self.free.note(Instant::now(), idle);
        Some(idle.saturating_sub(self.before?))
    }

    /// For how much of the time since `start` a processor was free, in
    /// percent: the rest of the time the machine may have held a run back.
    /// None of it where the machine's idle time is unknown.
    pub fn free(&self) -> u8 {
        self.before.map_or(0, |_| self.free.percent())
    }
}

/// For how long at least one processor was free. The machine's idle time
/// alone does not say: several processors idle for a while add up to as much
/// as one idle all along.
#[derive(Debug, Clone)]
struct Free {
    started: Instant,
    last: Instant,
    idle: Duration,
    time: Duration,
}

impl Free {
    /// The machine counts its idle time in steps of up to 16 ms.
    const STEP: Duration = Duration::from_millis(250);

    fn new(now: Instant, idle: Duration) -> Free {
        Free {
            started: now,
            last: now,
            idle,
            time: Duration::ZERO,
        }
    }

    /// Takes in the machine's idle time as it is `now`.
    fn note(&mut self, now: Instant, idle: Duration) {
        let passed = now.duration_since(self.last);
        if passed < Free::STEP {
            return;
        }
        self.time += idle.saturating_sub(self.idle).min(passed);
        (self.last, self.idle) = (now, idle);
    }

    /// Of the time noted.
    fn percent(&self) -> u8 {
        let noted = self.last.duration_since(self.started).as_secs_f64();
        (self.time.as_secs_f64() * 100.0 / noted.max(0.001)) as u8
    }
}

/// Test runners start processes of their own; stop all of them. On Windows
/// the `job` holds them all, whoever started them, and ends them in one
/// call; without one only `child` itself is stopped.
pub fn kill_tree(child: &mut Child, job: Option<&cpu::Job>) {
    let started = Instant::now();
    if let Some(job) = job {
        job.terminate();
    }
    let terminated = started.elapsed();
    let _ = child.kill();
    let _ = child.wait();
    let total = started.elapsed();
    if total >= Duration::from_secs(1) {
        debug!(
            "stop",
            "pid {}: stopping took {:.2} s (job {:.2} s, waiting for its end {:.2} s)",
            child.id(),
            total.as_secs_f64(),
            terminated.as_secs_f64(),
            (total - terminated).as_secs_f64()
        );
    }
}

/// Stops one process. What it started stays in its runner's job and ends
/// with the runner.
#[cfg(windows)]
pub fn kill_pid(pid: u32) {
    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> isize;
        fn TerminateProcess(process: isize, code: u32) -> i32;
        fn CloseHandle(handle: isize) -> i32;
    }
    const PROCESS_TERMINATE: u32 = 0x0001;
    // SAFETY: the handle is used only when Windows gave one, and closed once.
    unsafe {
        let process = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if process != 0 {
            TerminateProcess(process, 1);
            CloseHandle(process);
        }
    }
}

/// Stops one process.
#[cfg(not(windows))]
pub fn kill_pid(pid: u32) {
    let _ = Command::new("kill").args(["-9", &pid.to_string()]).output();
}

/// Processor time of a process and everything it starts: on Windows a job
/// object, which the processes a child starts join as well. Elsewhere there
/// is none, and only the wall clock counts.
pub mod cpu {
    use std::process::Child;
    use std::time::Duration;

    #[cfg(windows)]
    pub struct Job(isize);

    #[cfg(windows)]
    mod ffi {
        #[repr(C)]
        #[derive(Default)]
        pub struct Accounting {
            pub total_user: i64,
            pub total_kernel: i64,
            pub period_user: i64,
            pub period_kernel: i64,
            pub page_faults: u32,
            pub processes: u32,
            pub active: u32,
            pub terminated: u32,
        }

        #[link(name = "kernel32")]
        extern "system" {
            pub fn CreateJobObjectW(attributes: *const u8, name: *const u16) -> isize;
            pub fn AssignProcessToJobObject(job: isize, process: isize) -> i32;
            pub fn QueryInformationJobObject(
                job: isize,
                class: i32,
                info: *mut Accounting,
                length: u32,
                returned: *mut u32,
            ) -> i32;
            pub fn TerminateJobObject(job: isize, code: u32) -> i32;
            pub fn CloseHandle(handle: isize) -> i32;
        }

        /// JobObjectBasicAccountingInformation.
        pub const ACCOUNTING: i32 = 1;
    }

    #[cfg(windows)]
    impl Job {
        /// A job holding `child`, or `None` when Windows refuses one.
        pub fn of(child: &Child) -> Option<Job> {
            use std::os::windows::io::AsRawHandle;
            // SAFETY: null attributes and name ask for an unnamed job; the
            // process handle stays valid while `child` lives.
            unsafe {
                let job = ffi::CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if job == 0 {
                    return None;
                }
                if ffi::AssignProcessToJobObject(job, child.as_raw_handle() as isize) == 0 {
                    ffi::CloseHandle(job);
                    return None;
                }
                Some(Job(job))
            }
        }

        /// Processor time used so far, user and kernel, by every process
        /// that has been in the job.
        pub fn used(&self) -> Option<Duration> {
            let mut info = ffi::Accounting::default();
            // SAFETY: `info` is the structure this information class fills,
            // with its exact size.
            let ok = unsafe {
                ffi::QueryInformationJobObject(
                    self.0,
                    ffi::ACCOUNTING,
                    &mut info,
                    std::mem::size_of::<ffi::Accounting>() as u32,
                    std::ptr::null_mut(),
                )
            };
            let ticks = info.total_user.saturating_add(info.total_kernel);
            (ok != 0).then(|| Duration::from_nanos(ticks.max(0) as u64 * 100))
        }

        pub fn terminate(&self) {
            // SAFETY: the job handle is open until drop.
            unsafe {
                ffi::TerminateJobObject(self.0, 1);
            }
        }
    }

    #[cfg(windows)]
    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: the handle came from CreateJobObjectW and is closed once.
            unsafe {
                ffi::CloseHandle(self.0);
            }
        }
    }

    #[cfg(not(windows))]
    pub struct Job;

    #[cfg(not(windows))]
    impl Job {
        pub fn of(_child: &Child) -> Option<Job> {
            None
        }

        pub fn used(&self) -> Option<Duration> {
            None
        }

        pub fn terminate(&self) {}
    }
}

/// The folder for this sandbox's run output. A sandbox belongs to one dgf
/// process at a time (it is locked), so its runs never mix with another's.
pub fn runs_folder(sandbox: &Path) -> PathBuf {
    let name = sandbox
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    sandbox.with_file_name(format!("{name}.runs"))
}

/// An empty folder for one run's output files.
pub fn fresh_folder(sandbox: &Path, tag: &str) -> Result<PathBuf, String> {
    let folder = runs_folder(sandbox).join(tag);
    if folder.exists() {
        clear_folder(&folder)
            .map_err(|err| format!("could not clear {}: {err}", folder.display()))?;
    }
    std::fs::create_dir_all(&folder).map_err(|err| err.to_string())?;
    Ok(folder)
}

/// Removes `folder`. On Windows a folder something else has open (an
/// indexer, a scanner, a test host still closing) is denied for a moment:
/// such a removal is tried again a few times over about a second.
fn clear_folder(folder: &Path) -> std::io::Result<()> {
    let mut wait = Duration::from_millis(50);
    for _ in 0..5 {
        match std::fs::remove_dir_all(folder) {
            Err(err) if held(&err) => std::thread::sleep(wait),
            other => return other,
        }
        wait *= 2;
    }
    std::fs::remove_dir_all(folder)
}

/// Access denied, or a sharing violation (Windows error 32).
fn held(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::PermissionDenied || err.raw_os_error() == Some(32)
}

/// The name of a run's output log in its folder (`index` tells apart the
/// commands of one run).
pub fn log_name(index: usize) -> String {
    format!("output-{index}.log")
}

/// Why a run that did not report its tests ended, from the logs in
/// `folder`: the lines that name an error, or else the last lines.
pub fn crash_reason(folder: &Path) -> Option<String> {
    let mut logs: Vec<PathBuf> = std::fs::read_dir(folder)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "log"))
        .collect();
    logs.sort();
    let lines: Vec<String> = logs
        .iter()
        .flat_map(|p| {
            std::fs::read_to_string(p)
                .unwrap_or_default()
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .collect();
    let telling = |l: &&String| {
        let l = l.to_lowercase();
        l.contains("error") || l.contains("no tests found") || l.contains("exception")
    };
    let errors: Vec<&String> = lines.iter().filter(telling).take(3).collect();
    let picked = if errors.is_empty() {
        lines.iter().rev().take(3).rev().collect()
    } else {
        errors
    };
    let text = picked
        .iter()
        .map(|l| l.as_str())
        .collect::<Vec<_>>()
        .join(" | ");
    (!text.is_empty()).then(|| clip(&text, 400))
}

/// `text` cut to at most `max` characters.
fn clip(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((at, _)) => format!("{}...", &text[..at]),
        None => text.to_string(),
    }
}

/// The lines of each file in `folder` whose name starts with `prefix`.
pub fn files_of(folder: &Path, prefix: &str) -> Vec<Vec<String>> {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| e.path().is_file() && e.file_name().to_string_lossy().starts_with(prefix))
        .map(|e| {
            std::fs::read_to_string(e.path())
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect()
        })
        .collect()
}

/// Every line of every file in `folder` whose name starts with `prefix`.
pub fn lines_of(folder: &Path, prefix: &str) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| e.path().is_file() && e.file_name().to_string_lossy().starts_with(prefix))
        .flat_map(|e| {
            std::fs::read_to_string(e.path())
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Writes a plan: one "test<TAB>mutant:limit" line per test, with how often
/// the test may reach the mutant.
pub fn write_plan(path: &Path, plan: &[(String, usize)], hits: &Hits) -> Result<(), String> {
    let text: String = plan
        .iter()
        .map(|(test, id)| format!("{test}\t{id}:{}\n", hits.limit(test, *id)))
        .collect();
    std::fs::write(path, text).map_err(|err| format!("{}: {err}", path.display()))
}

/// How often tests reach mutants in the run without mutants, where that is
/// often: what the switches wrote at 8192 hits and at every doubling after.
#[derive(Debug, Default, Clone)]
pub struct Hits(HashMap<(String, usize), u64>);

/// A test that reaches its mutant this many times as often as without mutants
/// is in an endless loop. (Twice that at most: the counts are the last doubling.)
const ENDLESS_FACTOR: u64 = 100;

/// Fewer hits than this are never an endless loop: they take milliseconds.
const ENDLESS_LEAST: u64 = 1_000_000;

impl Hits {
    /// Reads the "test<TAB>mutant<TAB>hits" lines in the reach `folder`.
    pub fn read(folder: &Path) -> Hits {
        let mut hits = Hits::default();
        for line in lines_of(folder, "hits-") {
            let mut parts = line.rsplitn(3, '\t');
            let count: Option<u64> = parts.next().and_then(|n| n.trim().parse().ok());
            let id = parts.next().and_then(|n| n.parse().ok());
            if let (Some(count), Some(id), Some(test)) = (count, id, parts.next()) {
                let most = hits.0.entry((test.to_string(), id)).or_default();
                *most = count.max(*most);
            }
        }
        hits
    }

    /// Has the tests that share a name each count what was noted under it.
    pub fn split(&mut self, names: &Names) {
        let shared: Vec<((String, usize), u64)> = self
            .0
            .iter()
            .flat_map(|((name, id), hits)| {
                let tests = names.tests_called(name);
                tests.map(|test| ((test.clone(), *id), *hits))
            })
            .collect();
        for (key, hits) in shared {
            let most = self.0.entry(key).or_default();
            *most = hits.max(*most);
        }
    }

    /// How often `test` may reach mutant `id` before it counts as endless.
    /// Hits seen outside any test may be this one's: some adapters say late
    /// that a test started.
    fn limit(&self, test: &str, id: usize) -> u64 {
        let of = |test: &str| self.0.get(&(test.to_string(), id)).copied().unwrap_or(0);
        (of(test).max(of("")) * 2 * ENDLESS_FACTOR)
            .max(ENDLESS_LEAST)
            .min(i32::MAX as u64)
    }
}

/// What the switches said about planned mutants, as (test, mutant) pairs.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Noted {
    /// The mutant took effect in the test.
    pub activated: BTreeSet<(String, usize)>,
    /// The test reached it more often than its limit, and was stopped.
    pub endless: BTreeSet<(String, usize)>,
}

impl Noted {
    /// Reads "test<TAB>mutant" lines, with "<TAB>endless" after a stopped one.
    pub fn read(text: &str) -> Noted {
        let mut noted = Noted::default();
        for line in text.lines() {
            let line = line.trim_end();
            let (pair, into) = match line.strip_suffix("\tendless") {
                Some(pair) => (pair, &mut noted.endless),
                None => (line, &mut noted.activated),
            };
            if let Some((test, id)) = pair.rsplit_once('\t') {
                into.extend(id.parse().ok().map(|id| (test.to_string(), id)));
            }
        }
        noted
    }
}

/// What compiler errors say about the mutants.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Located {
    /// Mutants whose expression spans a line with an error: they break the build.
    pub broken: HashSet<usize>,
    /// Mutants of a function with an error on a line without mutants (such as
    /// "use of unassigned variable", which points at the use): one of them is
    /// to blame, but not necessarily all.
    pub suspects: HashSet<usize>,
}

impl Located {
    pub fn is_empty(&self) -> bool {
        self.broken.is_empty() && self.suspects.is_empty()
    }
}

/// Reads `path(line,col): error ...` lines, as dotnet and tsc print them.
/// Relative paths are taken from `base`. An error that names its mutant (the
/// compile checks in memory do, when it is inside the mutant's own code)
/// blames that one alone.
pub fn locate(sandbox: &Path, base: &Path, files: &[FileMutants], errors: &[String]) -> Located {
    locate_as(sandbox, base, files, errors, Outside::Suspects)
}

/// [`locate`] where an error outside every function, on a line without
/// mutants, can come from any mutant of the file: an Angular template is
/// checked against the types of the whole class. It then names nobody, and
/// the search for an error that names no mutant finds its cause.
pub fn locate_far(
    sandbox: &Path,
    base: &Path,
    files: &[FileMutants],
    errors: &[String],
) -> Located {
    locate_as(sandbox, base, files, errors, Outside::Nobody)
}

/// Whom an error outside every function, on a line without mutants, blames.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Outside {
    /// The mutants outside functions.
    Suspects,
    Nobody,
}

fn locate_as(
    sandbox: &Path,
    base: &Path,
    files: &[FileMutants],
    errors: &[String],
    outside: Outside,
) -> Located {
    let ids: HashSet<usize> = files
        .iter()
        .flat_map(|f| f.mutants.iter().map(|m| m.id))
        .collect();
    let named = |e: &String| named_mutant(e).filter(|id| ids.contains(id));
    let mut located = Located {
        broken: errors.iter().filter_map(named).collect(),
        ..Located::default()
    };
    let locations: Vec<(PathBuf, usize, bool)> = errors
        .iter()
        .filter(|e| named(e).is_none())
        .filter_map(|e| {
            let (path, line) = error_location(e)?;
            Some((error_file(base, &path, e), line, is_flow_error(e)))
        })
        .collect();
    for file in files {
        let path = absolute(&sandbox.join(&file.relative));
        let added = super::sandbox::added_lines(&file.relative);
        let named = |p: &PathBuf| *p == path || is_only_file_named(p, &file.relative, files);
        for (_, line, flow) in locations.iter().filter(|(p, _, _)| named(p)) {
            let Some(line) = line.checked_sub(added).filter(|l| *l > 0) else {
                continue;
            };
            if *flow {
                function_suspects(file, line, &mut located);
            } else {
                locate_line(file, line, outside, &mut located);
            }
        }
    }
    located.suspects.retain(|id| !located.broken.contains(id));
    located
}

/// The mutant an error line ends with, as ` [dgf mutant 12]`.
fn named_mutant(error: &str) -> Option<usize> {
    error
        .trim_end()
        .strip_suffix(']')?
        .rsplit_once(" [dgf mutant ")?
        .1
        .parse()
        .ok()
}

/// The file an error names. MSBuild gives a path relative to the project
/// (named at the end of the line in `[...]`) when full paths are turned off.
fn error_file(base: &Path, path: &Path, error: &str) -> PathBuf {
    if path.is_absolute() {
        return absolute(path);
    }
    let project = error
        .rfind('[')
        .and_then(|open| error[open + 1..].split(']').next())
        .map(str::trim)
        .filter(|p| p.ends_with("proj"))
        .map(PathBuf::from);
    match project.as_ref().and_then(|p| p.parent()) {
        Some(folder) if folder.is_absolute() => absolute(&folder.join(path)),
        _ => absolute(&base.join(path)),
    }
}

/// An error that names only a file name, found under no project, still
/// belongs to the one mutated file of that name.
fn is_only_file_named(error_path: &Path, relative: &Path, files: &[FileMutants]) -> bool {
    let Some(name) = relative.file_name() else {
        return false;
    };
    let bare = error_path.file_name().is_some_and(|n| n == name) && !error_path.exists();
    bare && files
        .iter()
        .filter(|f| f.relative.file_name() == Some(name))
        .count()
        == 1
}

/// Errors the compiler reports where a variable is used or a function ends,
/// not where the mutant that caused them is: any mutant of the function may
/// be to blame. Definite assignment (CS0165, CS0170, CS0171, CS0177, CS0188,
/// CS0269), a missing return (CS0161) and falling through a case (CS0163);
/// TypeScript's "used before being assigned" (TS2454).
const FLOW_ERRORS: &[&str] = &[
    "CS0161", "CS0163", "CS0165", "CS0170", "CS0171", "CS0177", "CS0188", "CS0269", "TS2454",
];

fn is_flow_error(error: &str) -> bool {
    FLOW_ERRORS
        .iter()
        .any(|code| error.contains(&format!("error {code}")))
}

/// The mutant on `line` breaks the build; several there are suspects (one
/// `Count` -> `Sum` does not make the `==` next to it wrong); with none,
/// every mutant of the whole function around the line is a suspect: a mutant
/// can change a type (`a ?? b` to a nullable `a` in an anonymous object) and
/// the error shows where a lambda further down uses it.
fn locate_line(file: &FileMutants, line: usize, outside: Outside, located: &mut Located) {
    let on_line: Vec<usize> = file
        .mutants
        .iter()
        .filter(|m| site_lines(&file.source, m).contains(&line))
        .map(|m| m.id)
        .collect();
    match on_line.as_slice() {
        [] => {}
        [one] => {
            located.broken.insert(*one);
            return;
        }
        several => {
            located.suspects.extend(several);
            return;
        }
    }
    match containing(file, line).last() {
        Some(&(start, end)) => suspects_in(file, start, end, located),
        None if outside == Outside::Suspects => outside_suspects(file, located),
        None => {}
    }
}

/// Every mutant outside the chosen functions.
fn outside_suspects(file: &FileMutants, located: &mut Located) {
    located.suspects.extend(
        file.mutants
            .iter()
            .filter(|m| containing(file, m.line).is_empty())
            .map(|m| m.id),
    );
}

/// Every mutant of the innermost chosen function around `line` that has any.
fn function_suspects(file: &FileMutants, line: usize, located: &mut Located) {
    let before = located.suspects.len();
    for (start, end) in around(file, line) {
        suspects_in(file, start, end, located);
        if located.suspects.len() > before {
            return;
        }
    }
}

/// The chosen functions around `line`, innermost first. A line in none of them
/// is a signature (a missing return is reported on the method's name, above its
/// body): it belongs to the first function below it.
fn around(file: &FileMutants, line: usize) -> Vec<(usize, usize)> {
    let mut functions = containing(file, line);
    if functions.is_empty() {
        functions.extend(
            file.functions
                .iter()
                .copied()
                .filter(|(start, _)| *start > line)
                .min_by_key(|(start, _)| *start),
        );
    }
    functions
}

/// The chosen functions that hold `line`, innermost first.
fn containing(file: &FileMutants, line: usize) -> Vec<(usize, usize)> {
    let mut functions: Vec<(usize, usize)> = file
        .functions
        .iter()
        .copied()
        .filter(|(start, end)| (*start..=*end).contains(&line))
        .collect();
    functions.sort_by_key(|(start, end)| end - start);
    functions
}

fn suspects_in(file: &FileMutants, start: usize, end: usize, located: &mut Located) {
    located.suspects.extend(
        file.mutants
            .iter()
            .filter(|m| (start..=end).contains(&m.line))
            .map(|m| m.id),
    );
}

/// `D:\x\Pricing.cs(22,13): error CS0165: ...` gives the file and line 22.
pub fn error_location(line: &str) -> Option<(PathBuf, usize)> {
    let head = &line[..line.find("): error ")?];
    let open = head.rfind('(')?;
    let number = head[open + 1..].split(',').next()?.trim().parse().ok()?;
    // MSBuild keeps the separators project files were written with: `\` on Linux too.
    let path = head[..open].trim();
    let path = if cfg!(windows) {
        path.to_string()
    } else {
        path.replace('\\', "/")
    };
    Some((PathBuf::from(path), number))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_test_may_reach_a_mutant_a_hundred_times_as_often_as_without_it() {
        let dir = tempfile::tempdir().unwrap();
        let lines = "often|1|8192~often|1|16384~|2|65536~"
            .replace('|', "\t")
            .replace('~', "\n");
        std::fs::write(dir.path().join("hits-a.txt"), lines).unwrap();
        std::fs::write(dir.path().join("reach-a.txt"), "often|1").unwrap();
        let hits = Hits::read(dir.path());
        assert_eq!(hits.limit("often", 1), 16384 * 200);
        assert_eq!(hits.limit("often", 2), 65536 * 200, "seen outside any test");
        assert_eq!(
            hits.limit("other", 1),
            1_000_000,
            "too few hits to be noted"
        );
        let all_day = Hits([(("often".to_string(), 1), 1 << 30)].into());
        assert_eq!(all_day.limit("often", 1), i32::MAX as u64, "never stopped");
    }

    #[test]
    fn a_stopped_mutant_is_told_from_one_that_took_effect() {
        let noted = Noted::read(
            &"A|7~A|7|endless~B (x|y)|8~"
                .replace('|', "\t")
                .replace('~', "\n"),
        );
        assert_eq!(noted.endless, [("A".to_string(), 7)].into());
        assert_eq!(
            noted.activated,
            [("A".to_string(), 7), ("B (x\ty)".to_string(), 8)].into()
        );
    }

    #[test]
    fn errors_with_paths_relative_to_the_project_find_their_mutants() {
        let dir = tempfile::tempdir().unwrap();
        let sandbox = absolute(dir.path());
        let source = "class P {\n  bool F(bool a, bool b) {\n    return a && b;\n  }\n}\n";
        let mutants =
            dog_food_core::mutate::mutants(source, dog_food_core::Language::CSharp).unwrap();
        let files = vec![FileMutants {
            relative: PathBuf::from("src/Shop/Features/Parser.cs"),
            source: source.into(),
            mutants,
            functions: vec![(2, 4)],
        }];
        let project = sandbox.join("src/Shop/Shop.csproj");
        let added = super::super::sandbox::added_lines(&files[0].relative);
        let line = 4 + added;
        let relative = format!(
            "Features\\Parser.cs({line},12): error CS0165: Use of unassigned local variable 'n' [{}]",
            project.display()
        );
        let bare =
            format!("Parser.cs({line},12): error CS0165: Use of unassigned local variable 'n'");
        for error in [relative, bare] {
            let located = locate(&sandbox, &sandbox, &files, std::slice::from_ref(&error));
            assert!(!located.is_empty(), "{error}");
        }
        assert_eq!(
            error_file(
                &sandbox,
                Path::new("Features/Parser.cs"),
                &format!("x [{}]", project.display())
            ),
            absolute(&sandbox.join("src/Shop/Features/Parser.cs"))
        );
    }

    #[test]
    fn an_endless_loop_is_stopped_at_the_limit() {
        let busy = if cfg!(windows) {
            let mut command = Command::new("powershell");
            command.args(["-NoProfile", "-Command", "while ($true) { }"]);
            command
        } else {
            let mut command = Command::new("sh");
            command.args(["-c", "while :; do :; done"]);
            command
        };
        let dir = tempfile::tempdir().unwrap();
        let started = Instant::now();
        let (status, _) = run(busy, Duration::from_secs(3), &dir.path().join("out.log")).unwrap();
        assert_eq!(status, TestRun::TimedOut);
        // Processor time catches up with the wall clock while it loops; a
        // little slack for a busy machine.
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "{:?}",
            started.elapsed()
        );
    }

    /// `cmd` starts a PowerShell that holds a file open: stopping `cmd`
    /// alone would leave the file held.
    #[cfg(windows)]
    #[test]
    fn stopping_a_process_stops_what_it_started() {
        let dir = tempfile::tempdir().unwrap();
        let held = dir.path().join("held.txt");
        let mut command = Command::new("cmd");
        command
            .args(["/C", "powershell", "-NoProfile", "-Command"])
            .arg("$f=[IO.File]::Open($env:DGF_HELD,4,3,0);while(1){sleep(1)}")
            .env("DGF_HELD", &held)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = command.spawn().unwrap();
        let job = cpu::Job::of(&child).expect("Windows gave no job");
        let is_held = || held.exists() && std::fs::File::open(&held).is_err();
        let comes = |wanted: bool, seconds: u64| {
            let until = Instant::now() + Duration::from_secs(seconds);
            while is_held() != wanted && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(50));
            }
            is_held() == wanted
        };
        let was_held = comes(true, 60);
        kill_tree(&mut child, Some(&job));
        let released = comes(false, 10);
        // Whatever the outcome, nothing this test started stays behind.
        job.terminate();
        assert!(was_held, "the file was never held");
        assert!(released, "what it started still runs");
    }

    #[cfg(windows)]
    #[test]
    fn one_process_is_stopped_by_its_id() {
        let mut command = Command::new("powershell");
        command.args(["-NoProfile", "-Command", "while(1){sleep(1)}"]);
        let mut child = command.spawn().unwrap();
        kill_pid(child.id());
        assert!(!child.wait().unwrap().success());
    }

    #[test]
    fn a_run_past_its_limit_gets_more_time_only_when_the_machine_held_it_back() {
        let s = Duration::from_secs;
        let limit = s(4);
        // It kept a processor busy all along: an endless loop.
        assert!(past_limit(s(5), Some(s(5)), Some(s(0)), limit));
        // It hardly ran and the machine had nothing to give: held back.
        assert!(!past_limit(s(5), Some(s(1)), Some(s(1)), limit));
        assert!(past_limit(s(41), Some(s(1)), Some(s(1)), limit));
        // It hardly ran while processors stood idle: it waits for something
        // that never comes.
        assert!(past_limit(s(5), Some(s(1)), Some(s(4)), limit));
        // Where the machine's idle time is unknown, as before.
        assert!(!past_limit(s(5), Some(s(1)), None, limit));
        assert!(past_limit(s(5), None, None, limit));
        assert!(!past_limit(s(3), Some(s(3)), Some(s(9)), limit));
    }

    /// For how much of the time a processor was free, given how many were
    /// idle in each second.
    fn free_for(idle: &[f64]) -> u8 {
        let start = Instant::now();
        let mut free = Free::new(start, Duration::ZERO);
        let mut total = 0.0;
        for (second, processors) in idle.iter().enumerate() {
            total += processors;
            free.note(
                start + Duration::from_secs(second as u64 + 1),
                Duration::from_secs_f64(total),
            );
        }
        free.percent()
    }

    #[test]
    fn a_processor_is_free_for_no_longer_than_the_time_that_passed() {
        assert_eq!(free_for(&[2.5, 3.0, 1.0, 2.0]), 100);
        assert_eq!(free_for(&[3.0, 3.0, 0.0, 3.0]), 75);
        assert_eq!(free_for(&[0.0, 0.0, 0.0, 0.0]), 0);
        // Three idle for half of the time are idle for longer than the run
        // took, and it had to wait for a processor the other half.
        assert_eq!(free_for(&[3.0, 3.0, 0.0, 0.0]), 50);
        assert_eq!(free_for(&[]), 0, "nothing is known yet");
    }

    #[test]
    fn the_machines_idle_time_only_grows() {
        let mut spare = Spare::start();
        std::thread::sleep(Duration::from_millis(50));
        if cfg!(any(windows, target_os = "linux")) {
            assert!(spare.so_far().is_some());
        }
    }

    #[test]
    fn a_crash_reason_is_the_error_lines_or_else_the_last_lines() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(crash_reason(dir.path()), None);
        let log = dir.path().join(log_name(0));
        std::fs::write(
            &log,
            "building

Error: No tests found matching the following patterns
  x.spec.ts
done
",
        )
        .unwrap();
        assert_eq!(
            crash_reason(dir.path()).as_deref(),
            Some("Error: No tests found matching the following patterns")
        );
        std::fs::write(
            &log,
            "one
two
three
four
",
        )
        .unwrap();
        assert_eq!(
            crash_reason(dir.path()).as_deref(),
            Some("two | three | four")
        );
    }

    #[test]
    fn an_error_that_names_its_mutant_blames_that_one_alone() {
        let source = "class C {\n  bool F(int a, int b) {\n    return a > 1 && b < 2;\n  }\n}\n";
        let mutants =
            dog_food_core::mutate::mutants(source, dog_food_core::Language::CSharp).unwrap();
        let on_line: Vec<usize> = mutants
            .iter()
            .filter(|m| m.line == 3)
            .map(|m| m.id)
            .collect();
        assert!(on_line.len() > 1);
        let file = FileMutants {
            relative: PathBuf::from("C.cs"),
            source: source.into(),
            mutants,
            functions: vec![(2, 4)],
        };
        let dir = tempfile::tempdir().unwrap();
        let locate = |error: String| {
            locate(
                dir.path(),
                dir.path(),
                std::slice::from_ref(&file),
                &[error],
            )
        };
        // Without a name, every mutant on the line is a suspect.
        let unnamed = locate("C.cs(3,40): error CS0019: no".to_string());
        assert!(unnamed.broken.is_empty() && unnamed.suspects.len() == on_line.len());
        let named = locate(format!(
            "C.cs(3,40): error CS0019: no [dgf mutant {}]",
            on_line[1]
        ));
        assert_eq!(named.broken, HashSet::from([on_line[1]]));
        assert!(named.suspects.is_empty());
        // A name that is not a mutant in the build is read as a place.
        let unknown = locate("C.cs(3,40): error CS0019: no [dgf mutant 99999]".to_string());
        assert_eq!(unknown, unnamed);
    }

    #[test]
    fn an_error_in_a_lambda_can_be_caused_by_a_mutant_outside_it() {
        let source = "class C {\n  int F(int? a) {\n    var o = new { T = a ?? 1 };\n    return Run(() =>\n      Use(o.T));\n  }\n}\n";
        let mutants =
            dog_food_core::mutate::mutants(source, dog_food_core::Language::CSharp).unwrap();
        assert!(mutants.iter().any(|m| m.line == 3));
        let outside = mutants.iter().filter(|m| m.line == 3).count();
        let file = FileMutants {
            relative: PathBuf::from("C.cs"),
            source: source.into(),
            mutants,
            functions: vec![(2, 6), (4, 5)],
        };
        let dir = tempfile::tempdir().unwrap();
        let located = locate(
            dir.path(),
            dir.path(),
            std::slice::from_ref(&file),
            &["C.cs(5,11): error CS1503: Argument 1: cannot convert".to_string()],
        );
        let on_three = file
            .mutants
            .iter()
            .filter(|m| located.suspects.contains(&m.id) && m.line == 3);
        assert_eq!(on_three.count(), outside, "{located:?}");
    }

    #[test]
    fn an_error_on_a_signature_blames_the_function_below_it_and_no_other() {
        let source = "class C {\n  int F(\n    bool a)\n  {\n    if (a) return 1;\n  }\n  bool G(int b)\n  {\n    return b > 1;\n  }\n}\n";
        let mutants =
            dog_food_core::mutate::mutants(source, dog_food_core::Language::CSharp).unwrap();
        let in_f: HashSet<usize> = mutants
            .iter()
            .filter(|m| m.line < 7)
            .map(|m| m.id)
            .collect();
        assert!(!in_f.is_empty() && in_f.len() < mutants.len());
        let file = FileMutants {
            relative: PathBuf::from("C.cs"),
            source: source.into(),
            mutants,
            functions: vec![(4, 6), (8, 10)],
        };
        let dir = tempfile::tempdir().unwrap();
        let located = locate(
            dir.path(),
            dir.path(),
            std::slice::from_ref(&file),
            &[
                "C.cs(2,7): error CS0161: 'C.F(bool)': not all code paths return a value"
                    .to_string(),
            ],
        );
        assert_eq!(located.suspects, in_f);
    }

    #[test]
    fn an_error_outside_functions_suspects_the_mutants_outside_them() {
        let source = "class C {\n  public string N { get; set; } = \"x\" + \"y\";\n  public int M = U;\n  bool F(int a) {\n    return a > 1;\n  }\n}\n";
        let mutants =
            dog_food_core::mutate::mutants(source, dog_food_core::Language::CSharp).unwrap();
        let outside: HashSet<usize> = mutants
            .iter()
            .filter(|m| m.line < 4)
            .map(|m| m.id)
            .collect();
        assert!(!outside.is_empty());
        let file = FileMutants {
            relative: PathBuf::from("C.cs"),
            source: source.into(),
            mutants,
            functions: vec![(4, 6)],
        };
        let dir = tempfile::tempdir().unwrap();
        let located = locate(
            dir.path(),
            dir.path(),
            std::slice::from_ref(&file),
            &["C.cs(3,18): error CS0103: The name 'U' does not exist".to_string()],
        );
        assert_eq!(located.suspects, outside, "not the function below it");
    }

    #[test]
    fn an_error_in_a_template_names_nobody_where_any_mutant_of_the_file_can_cause_it() {
        let source = "@Component({\n  template: `<b [title]=\"title()\"></b>`,\n})\nexport class Card {\n  kind = 'a';\n  title() {\n    const kind = this.kind;\n    return kind + '!';\n  }\n}\n";
        let mutants =
            dog_food_core::mutate::mutants(source, dog_food_core::Language::TypeScript).unwrap();
        let on = |lines: std::ops::RangeInclusive<usize>| -> HashSet<usize> {
            let found = mutants.iter().filter(|m| lines.contains(&m.line));
            found.map(|m| m.id).collect()
        };
        // The field's string; the function's block and its string.
        let (field, body) = (on(5..=5), on(6..=9));
        assert_eq!((field.len(), body.len()), (1, 2), "{mutants:?}");
        let file = FileMutants {
            relative: PathBuf::from("card.ts"),
            source: source.into(),
            mutants,
            functions: vec![(6, 9)],
        };
        let dir = tempfile::tempdir().unwrap();
        let files = std::slice::from_ref(&file);
        // The sandbox's file has one line more on top: line 3 is the template.
        let template = ["card.ts(3,14): error TS2322: Type 'string | undefined' is not assignable to type 'string'.".to_string()];
        assert!(locate_far(dir.path(), dir.path(), files, &template).is_empty());
        assert_eq!(
            locate(dir.path(), dir.path(), files, &template).suspects,
            field,
            "read the other way, it suspects the mutants outside functions"
        );
        // An error on a mutant's own line still names it.
        let own = ["card.ts(6,10): error NG1010: not statically analyzable".to_string()];
        assert_eq!(
            locate_far(dir.path(), dir.path(), files, &own).broken,
            field
        );
        // And one in a function, on a line without mutants, suspects that function's.
        let inside = ["card.ts(8,5): error TS2322: no".to_string()];
        assert_eq!(
            locate_far(dir.path(), dir.path(), files, &inside).suspects,
            body
        );
    }

    #[test]
    fn an_error_in_a_function_with_no_mutants_blames_no_other_function() {
        let source = "class C {\n  bool F(int a) {\n    return a > 1;\n  }\n  int G() {\n    int x;\n    return x;\n  }\n}\n";
        let mutants: Vec<_> =
            dog_food_core::mutate::mutants(source, dog_food_core::Language::CSharp)
                .unwrap()
                .into_iter()
                .filter(|m| m.line < 5)
                .collect();
        assert!(!mutants.is_empty());
        let file = FileMutants {
            relative: PathBuf::from("C.cs"),
            source: source.into(),
            mutants,
            functions: vec![(2, 4), (5, 8)],
        };
        let dir = tempfile::tempdir().unwrap();
        let located = locate(
            dir.path(),
            dir.path(),
            std::slice::from_ref(&file),
            &["C.cs(7,12): error CS0165: Use of unassigned local variable 'x'".to_string()],
        );
        assert!(
            located.is_empty(),
            "the search takes them all out instead: {located:?}"
        );
    }

    #[test]
    fn errors_on_a_mutant_blame_it_and_others_make_suspects() {
        let source = "class C {\n  int F(bool a, bool b) {\n    int x;\n    var y = !b;\n    if (a && y) x = 1;\n    return x > 0 ? 1 : 0;\n  }\n}\n";
        let mutants =
            dog_food_core::mutate::mutants(source, dog_food_core::Language::CSharp).unwrap();
        let file = FileMutants {
            relative: PathBuf::from("C.cs"),
            source: source.into(),
            mutants,
            functions: vec![(2, 7)],
        };
        let dir = tempfile::tempdir().unwrap();
        let error =
            |line: usize| format!("C.cs({line},5): error CS0019: Operator '>' cannot be applied");
        let unassigned = |line: usize| {
            format!("C.cs({line},5): error CS0165: Use of unassigned local variable 'x'")
        };
        let on_mutant = locate(
            dir.path(),
            dir.path(),
            std::slice::from_ref(&file),
            &[error(4)],
        );
        assert!(on_mutant.broken.len() == 1 && on_mutant.suspects.is_empty());
        // Several mutants on the line: any of them may be the one.
        let shared = locate(
            dir.path(),
            dir.path(),
            std::slice::from_ref(&file),
            &[error(5)],
        );
        let on_five = file.mutants.iter().filter(|m| m.line == 5).count();
        assert!(shared.broken.is_empty() && shared.suspects.len() == on_five && on_five > 1);
        let elsewhere = locate(
            dir.path(),
            dir.path(),
            std::slice::from_ref(&file),
            &[error(3)],
        );
        assert!(elsewhere.broken.is_empty());
        assert_eq!(elsewhere.suspects.len(), file.mutants.len());
        // "Use of unassigned local variable" points at a use: the mutant on
        // that line is not to blame more than any other of the function.
        let flow = locate(
            dir.path(),
            dir.path(),
            std::slice::from_ref(&file),
            &[unassigned(4)],
        );
        assert!(flow.broken.is_empty() && flow.suspects.len() == file.mutants.len());
        assert!(locate(dir.path(), dir.path(), &[file], &["Build failed.".into()]).is_empty());
    }

    #[test]
    fn output_is_read_and_slow_commands_are_stopped() {
        let (shell, flag) = if cfg!(windows) {
            ("cmd", "/C")
        } else {
            ("sh", "-c")
        };
        let mut echo = Command::new(shell);
        echo.args([flag, "echo hello"]);
        let (passed, text) = output(echo, Duration::from_secs(30)).unwrap().unwrap();
        assert!(passed && text.contains("hello"));
        let mut slow = Command::new(shell);
        slow.args([
            flag,
            if cfg!(windows) {
                "ping -n 30 127.0.0.1"
            } else {
                "sleep 30"
            },
        ]);
        assert_eq!(output(slow, Duration::from_millis(300)).unwrap(), None);
    }
}
