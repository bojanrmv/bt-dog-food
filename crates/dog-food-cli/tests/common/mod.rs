//! What the end-to-end tests of `dgf mutate --run` share: a sample project in
//! a git repository of its own, a run in it, and its verdicts.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

/// `sample` in a git repository `name` with no history and no cache. It lives
/// in the same folder every time, so its sandbox, and what a build or an
/// install left in it, is reused.
pub fn repository_of(sample: &str, name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    for state in [".git", ".dgf"] {
        if dir.join(state).exists() {
            std::fs::remove_dir_all(dir.join(state)).unwrap();
        }
    }
    std::fs::create_dir_all(&dir).unwrap();
    copy(Path::new(sample), &dir);
    let git = |args: &[&str]| {
        let status = Command::new("git")
            .args([
                "-c",
                "user.email=e2e@dgf",
                "-c",
                "user.name=e2e",
                "-c",
                "core.autocrlf=false",
            ])
            .args(args)
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(status.status.success(), "{status:?}");
    };
    git(&["init", "-q"]);
    git(&["add", "-A"]);
    git(&["commit", "-qm", "sample"]);
    dir
}

/// Copies the files whose content differs, so the others keep their time.
fn copy(from: &Path, to: &Path) {
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            std::fs::create_dir_all(&target).unwrap();
            copy(&entry.path(), &target);
        } else if std::fs::read(&target).ok() != std::fs::read(entry.path()).ok() {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// `dgf mutate src --run` in `repo`.
pub fn dgf(repo: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_dgf"));
    command
        .args(["mutate", "src", "--run", "--format", "json"])
        .args(args)
        .current_dir(repo);
    command
}

pub fn report(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "{err}\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

/// The exit code and the report of a run.
pub fn run(repo: &Path, args: &[&str]) -> (i32, Value) {
    let output = dgf(repo, args).output().unwrap();
    (output.status.code().unwrap_or(-1), report(&output))
}

/// The outcome of the mutant of `function` at `line` written `change`: the
/// original (`>`), or the original and its replacement (`> -> >=`).
pub fn outcome<'a>(report: &'a Value, function: &str, line: u64, change: &str) -> &'a str {
    mutant(report, function, line, change)["outcome"]
        .as_str()
        .unwrap_or("none")
}

pub fn mutant<'a>(report: &'a Value, function: &str, line: u64, change: &str) -> &'a Value {
    let (original, replacement) = change.split_once(" -> ").unwrap_or((change, ""));
    let functions = report["functions"].as_array().unwrap();
    let found = functions
        .iter()
        .filter(|f| f["name"] == function)
        .flat_map(|f| f["mutants"].as_array().unwrap())
        .find(|m| {
            m["mutant"]["line"] == line
                && m["mutant"]["original"] == original
                && (replacement.is_empty() || m["mutant"]["replacement"] == replacement)
        });
    found.unwrap_or_else(|| panic!("no mutant {change} at {function}:{line} in {report}"))
}
