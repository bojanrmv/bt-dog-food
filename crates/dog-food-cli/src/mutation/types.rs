//! Finds the TypeScript mutants the compiler rejects. Vitest and Jest strip
//! types without checking them, so such a mutant runs, and lives wherever the
//! code puts up with it. A Node script (`dgf-types.mjs`) checks every mutant's
//! own copy of its file in memory with the project's TypeScript, while the
//! tests run without mutants.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use super::sandbox::{added_lines, FileMutants};
use super::{exec, Budget, Outcome, RunResult};

const SCRIPT: &str = include_str!("../../assets/dgf-types.mjs");

/// A type check under way.
pub struct TypeCheck {
    child: Child,
    job: Option<exec::cpu::Job>,
    /// What it prints.
    output: PathBuf,
    started: Instant,
    /// The files it checks, relative to the repository, by their path in the sandbox.
    files: HashMap<String, String>,
}

/// What a type check found.
#[derive(Debug, Default, PartialEq, Eq)]
struct Checked {
    /// Mutants the compiler rejects, and its first error.
    rejected: BTreeMap<usize, String>,
    /// Files it could not check (by their path in the sandbox), by the reason.
    unchecked: BTreeMap<String, Vec<String>>,
    /// Why it stopped, when it did not get to the end.
    failed: Option<String>,
}

fn slashes(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// Starts the check of the TypeScript files among `files`, whose tests run
/// in `package`; `None` when there is nothing to check.
pub fn start(
    sandbox: &Path,
    package: &Path,
    files: &[FileMutants],
) -> Result<Option<TypeCheck>, String> {
    // JavaScript has no types to check, and gets no `@ts-nocheck` line.
    let typed: Vec<&FileMutants> = files
        .iter()
        .filter(|f| !f.mutants.is_empty() && added_lines(&f.relative) > 0)
        .collect();
    if typed.is_empty() {
        return Ok(None);
    }
    let folder = exec::fresh_folder(sandbox, "types")?;
    let write = |name: &str, text: &str| {
        let path = folder.join(name);
        std::fs::write(&path, text)
            .map(|()| path.clone())
            .map_err(|err| format!("{}: {err}", path.display()))
    };
    let script = write("dgf-types.mjs", SCRIPT)?;
    let request = write("request.json", &request(sandbox, package, &typed))?;
    let output = write("output.txt", "")?;
    let out = std::fs::File::create(&output).map_err(|err| err.to_string())?;
    let child = Command::new("node")
        .arg(script)
        .arg(request)
        .current_dir(&folder)
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| format!("could not start node: {err}"))?;
    Ok(Some(TypeCheck {
        job: exec::cpu::Job::of(&child),
        child,
        output,
        started: Instant::now(),
        files: typed
            .iter()
            .map(|f| (slashes(&sandbox.join(&f.relative)), slashes(&f.relative)))
            .collect(),
    }))
}

fn request(sandbox: &Path, package: &Path, files: &[&FileMutants]) -> String {
    let files: Vec<serde_json::Value> = files
        .iter()
        .map(|file| {
            let mutants: Vec<serde_json::Value> = file
                .mutants
                .iter()
                .map(|m| {
                    serde_json::json!({
                        "id": m.id, "start": m.start_byte, "end": m.end_byte, "text": m.replacement,
                    })
                })
                .collect();
            serde_json::json!({
                "path": slashes(&sandbox.join(&file.relative)),
                "source": file.source,
                "mutants": mutants,
            })
        })
        .collect();
    serde_json::json!({ "package": package, "root": sandbox, "files": files }).to_string()
}

impl TypeCheck {
    /// Waits for the end of the check, as long as the budget lasts, and marks
    /// the mutants the compiler rejects.
    pub fn finish(mut self, budget: Budget, result: &mut RunResult) {
        let ended = self.wait(budget);
        let text = std::fs::read_to_string(&self.output).unwrap_or_default();
        let mut checked = parse(&text);
        if !ended {
            checked.failed = Some("the time ran out".into());
        }
        debug!(
            "types",
            "{:.1} s: {} mutants do not type-check{}",
            self.started.elapsed().as_secs_f64(),
            checked.rejected.len(),
            checked
                .failed
                .as_ref()
                .map_or(String::new(), |why| format!("; stopped: {why}"))
        );
        if !checked.rejected.is_empty() {
            super::progress(&format!(
                "{} mutants do not type-check; going on without them",
                checked.rejected.len()
            ));
        }
        for (id, error) in &checked.rejected {
            debug!("types", "mutant {id}: {error}");
            result.outcomes.insert(*id, Outcome::CompileError);
        }
        result.notes.extend(self.note(&checked));
    }

    /// Whether the check came to its end before the budget did.
    fn wait(&mut self, budget: Budget) -> bool {
        loop {
            match self.child.try_wait() {
                Ok(None) if budget.spent() => return false,
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                Ok(Some(_)) | Err(_) => return true,
            }
        }
    }

    /// What was not checked, and what that means for the reader.
    fn note(&self, checked: &Checked) -> Option<String> {
        let mut parts: Vec<String> = checked
            .unchecked
            .iter()
            .map(|(reason, files)| {
                let names: Vec<&str> = files
                    .iter()
                    .take(5)
                    .map(|f| self.files.get(f).unwrap_or(f).as_str())
                    .collect();
                let more = files.len() - names.len();
                let tail = if more > 0 {
                    format!(" and {more} more")
                } else {
                    String::new()
                };
                format!("{}{tail} ({reason})", names.join(", "))
            })
            .collect();
        if let Some(why) = &checked.failed {
            parts.push(format!("the check did not finish ({why})"));
        }
        (!parts.is_empty()).then(|| not_checked(&parts.join("; ")))
    }
}

impl Drop for TypeCheck {
    fn drop(&mut self) {
        exec::kill_tree(&mut self.child, self.job.as_ref());
    }
}

/// The note for mutants whose types were not checked.
pub fn not_checked(what: &str) -> String {
    format!("TypeScript mutants were not all type-checked: {what}; a survivor there may be a change the compiler rejects, so check that before writing a test for it")
}

fn parse(text: &str) -> Checked {
    let mut checked = Checked::default();
    for line in text.lines() {
        checked.read(line);
    }
    if checked.failed.is_none() && !text.lines().any(|line| line == "done") {
        checked.failed = Some("node ended early".into());
    }
    checked
}

impl Checked {
    /// Takes in one line of the script's output.
    fn read(&mut self, line: &str) {
        let parts: Vec<&str> = line.splitn(3, '\t').collect();
        match parts[..] {
            ["rejected", id, error] => {
                let id = id.parse().ok();
                self.rejected.extend(id.map(|id| (id, error.to_string())));
            }
            ["unchecked", path, reason] => {
                let files = self.unchecked.entry(reason.to_string()).or_default();
                files.push(path.to_string());
            }
            ["failed", why] => self.failed = Some(why.to_string()),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_checks_lines_are_read() {
        let text = "rejected\t4\tTS2741: Property 'a' is missing\nunchecked\tC:/x/a.ts\tno tsconfig.json covers it\ndone\n";
        let checked = parse(text);
        assert_eq!(checked.rejected[&4], "TS2741: Property 'a' is missing");
        assert_eq!(
            checked.unchecked["no tsconfig.json covers it"],
            ["C:/x/a.ts"]
        );
        assert_eq!(checked.failed, None);
        // What it said before it ended still counts.
        let cut = parse("rejected\t4\tTS2741: x\n");
        assert_eq!(cut.rejected.len(), 1);
        assert_eq!(cut.failed.as_deref(), Some("node ended early"));
        let failed = parse("failed\tTypeScript is not installed\n");
        assert_eq!(
            failed.failed.as_deref(),
            Some("TypeScript is not installed")
        );
    }

    /// A stand-in for the compiler, with the part of its API the script uses:
    /// `{}` is an error, and so is each `bad` in the text.
    const FAKE: &str = r#"
const fs = require('fs');
const sys = { fileExists: fs.existsSync, readFile: (p) => fs.existsSync(p) ? fs.readFileSync(p, 'utf8') : undefined };
exports.sys = sys;
exports.version = '0.0.0';
exports.getParsedCommandLineOfConfigFile = (config, _, host) => {
  const own = JSON.parse(host.readFile(config));
  return { options: {}, fileNames: own.files.map((f) => f.includes(':') || f.startsWith('/') ? f : require('path').join(require('path').dirname(config), f)) };
};
exports.createCompilerHost = () => { const host = { getSourceFile: (path) => host.readFile(path) }; return host; };
exports.createProgram = ({ host }) => ({
  getSourceFile: (path) => host.getSourceFile(path),
  getSyntacticDiagnostics: () => [],
  getSemanticDiagnostics: (text) => [
    ...(text.includes('{}') ? [{ code: 2741, category: 1, messageText: 'Property is\n missing' }] : []),
    ...[...text.matchAll(/bad/g)].map(() => ({ code: 1, category: 1, messageText: 'bad' })),
    ...(text.includes('hint') ? [{ code: 2, category: 2, messageText: 'only a hint' }] : []),
  ],
});
exports.flattenDiagnosticMessageText = (text) => text;
"#;

    /// A file: its path, its source, and what its mutants replace with what.
    type File<'a> = (&'a str, &'a str, &'a [(&'a str, &'a str)]);

    /// Runs the check on `files`; `None` without Node.
    fn check(dir: &Path, files: &[File]) -> Option<(RunResult, Vec<usize>)> {
        if !Command::new("node")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            return None;
        }
        let sandbox = dir.join("sandbox");
        let mut id = 0;
        let files: Vec<FileMutants> = files
            .iter()
            .map(|(path, source, changes)| {
                let any = "const a = b > 1;";
                let language = dog_food_core::Language::TypeScript;
                let like = dog_food_core::mutate::mutants(any, language)
                    .unwrap()
                    .remove(0);
                let mutants = changes
                    .iter()
                    .map(|(from, to)| {
                        id += 1;
                        let start_byte = source.find(from).unwrap();
                        dog_food_core::Mutant {
                            id,
                            start_byte,
                            end_byte: start_byte + from.len(),
                            replacement: to.to_string(),
                            ..like.clone()
                        }
                    })
                    .collect();
                FileMutants {
                    relative: PathBuf::from(path),
                    source: source.to_string(),
                    mutants,
                    functions: Vec::new(),
                }
            })
            .collect();
        let mut result = RunResult::default();
        if let Some(started) = start(&sandbox, &sandbox, &files).unwrap() {
            started.finish(Budget::default(), &mut result);
        }
        let mut rejected: Vec<usize> = result.outcomes.keys().copied().collect();
        rejected.sort_unstable();
        Some((result, rejected))
    }

    fn package(dir: &Path, files: &[(&str, &str)]) {
        for (path, text) in files {
            let path = dir.join("sandbox").join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
    }

    #[test]
    fn only_errors_a_mutant_brings_in_reject_it() {
        let dir = tempfile::tempdir().unwrap();
        package(
            dir.path(),
            &[
                ("package.json", "{}"),
                ("node_modules/typescript/index.js", FAKE),
                ("tsconfig.json", r#"{"files": []}"#),
                ("tsconfig.app.json", r#"{"files": ["src/a.ts"]}"#),
                ("src/a.ts", "what the sandbox has"),
            ],
        );
        let a = "const é = { a: 1 }; // bad\n";
        let Some((result, rejected)) = check(
            dir.path(),
            &[(
                "src/a.ts",
                a,
                &[
                    ("{ a: 1 }", "{}"),
                    ("1", "2"),
                    ("1", "bad"),
                    ("1", "hint"),
                    ("bad", "{}"),
                ],
            )],
        ) else {
            return;
        };
        assert_eq!(
            rejected,
            [1, 3],
            "the last one has no more errors than the code without it"
        );
        assert_eq!(result.outcomes[&1], Outcome::CompileError);
        assert!(result.notes.is_empty(), "{:?}", result.notes);
    }

    #[test]
    fn what_could_not_be_checked_is_said() {
        let dir = tempfile::tempdir().unwrap();
        package(
            dir.path(),
            &[
                ("package.json", "{}"),
                ("node_modules/typescript/index.js", FAKE),
                ("src/a.ts", ""),
            ],
        );
        let file = [("src/a.ts", "const a = 1;", &[("1", "{}")][..])];
        let Some((result, rejected)) = check(dir.path(), &file) else {
            return;
        };
        assert!(rejected.is_empty());
        assert!(
            result.notes[0].contains("src/a.ts (no tsconfig.json covers it)"),
            "{:?}",
            result.notes
        );
        // JavaScript has nothing to check, and nothing is said about it.
        let file = [("src/a.js", "const a = 1;", &[("1", "{}")][..])];
        let (result, _) = check(dir.path(), &file).unwrap();
        assert!(result.notes.is_empty());
        std::fs::write(
            dir.path().join("sandbox/node_modules/typescript/index.js"),
            "throw new Error('x')",
        )
        .unwrap();
        let file = [("src/a.ts", "const a = 1;", &[("1", "{}")][..])];
        let (result, _) = check(dir.path(), &file).unwrap();
        assert!(
            result.notes[0].contains("not installed"),
            "{:?}",
            result.notes
        );
    }
}
