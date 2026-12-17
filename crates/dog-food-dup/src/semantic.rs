//! The C# semantic engine, `dgf-dup-cs` (in `semantic/`): methods that do
//! the same thing written differently, a loop and its LINQ, `if` and `?:`.
//! It reduces each method to one canonical expression with the compiler and
//! writes dgf-dup's JSON; its classes (type 4, evidence `normalized`) join
//! the syntactic ones in one report.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use serde::{Deserialize, Serialize};

use crate::{duplicated, CloneClass, Confirmation, Copy, Report};

#[derive(Deserialize)]
struct Found {
    classes: Vec<Class>,
    /// With `--confirm`: classes an input proved wrong, left out.
    #[serde(default)]
    disproved: Vec<Disproved>,
}

#[derive(Deserialize)]
struct Disproved {
    copies: Vec<Place>,
    example: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Class {
    /// `copies` (methods that do the same thing) or `query` (queries on one table that repeat).
    #[serde(default)]
    kind: String,
    #[serde(default)]
    entity: Option<String>,
    copies: Vec<Place>,
    lines: usize,
    template: String,
    saves: i64,
    unite: String,
    #[serde(default)]
    cautions: Vec<String>,
    #[serde(default)]
    rules: Vec<String>,
    #[serde(default)]
    confirmation: Option<Confirmation>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Place {
    file: String,
    start_line: usize,
    end_line: usize,
    function: String,
    /// A query's own code; for methods, read from the file.
    #[serde(default)]
    code: Option<String>,
}

/// How to start the engine: `engine` when given (an executable, or a
/// `.dll` run with `dotnet`), else `DGF_DUP_CS`, else the one shipped beside
/// this binary (in `engine/`, as the packages ship it), else `dgf-dup-cs` on
/// PATH.
pub fn command(engine: Option<&Path>) -> Command {
    let chosen = engine
        .map(Path::to_path_buf)
        .or_else(|| std::env::var_os("DGF_DUP_CS").map(PathBuf::from))
        .or_else(|| shipped_beside(&std::env::current_exe().ok()?))
        .unwrap_or_else(|| PathBuf::from("dgf-dup-cs"));
    if chosen.extension().is_some_and(|e| e == "dll") {
        let mut command = Command::new("dotnet");
        command.arg(chosen);
        command
    } else {
        Command::new(chosen)
    }
}

/// The engine shipped beside the binary `exe`. The binary can be run
/// through a link (a .NET tool's command on macOS is one, and macOS gives
/// the link's path as the program's), so the folder it links to counts too.
fn shipped_beside(exe: &Path) -> Option<PathBuf> {
    shipped(exe.parent()?).or_else(|| shipped(std::fs::canonicalize(exe).ok()?.parent()?))
}

/// The engine shipped in `engine/` under `dir`, the folder of the binary.
fn shipped(dir: &Path) -> Option<PathBuf> {
    let dll = dir.join("engine").join("dgf-dup-cs.dll");
    dll.is_file().then_some(dll)
}

/// What the engine is asked: scan test code too; run each type-4 class's
/// methods on generated inputs (`--confirm`); and, once the syntactic scan
/// is done, what its C# copies take and give as methods (see [`finish_with`]).
#[derive(Clone, Copy, Default)]
pub struct Ask {
    pub tests: bool,
    pub confirm: bool,
    pub regions: bool,
}

/// What a C# copy takes and gives if it is extracted into a method, from
/// the compiler's data flow: its parameters (locals and parameters it reads
/// that are set before it), what it returns (those it sets that are read
/// after it), the jumps out of it, and whether it needs `this`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Signature {
    pub parameters: Vec<String>,
    pub returns: Vec<String>,
    pub exits: Vec<String>,
    pub uses_this: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Region<'a> {
    file: &'a str,
    start_line: usize,
    end_line: usize,
}

/// Runs the engine on `paths` and returns its classes, paths relative to `root`.
pub fn classes(
    engine: Command,
    paths: &[PathBuf],
    root: &Path,
    ask: Ask,
) -> Result<Vec<CloneClass>, String> {
    finish(start(engine, paths, root, ask)?)
}

/// Starts the engine on `paths`, so it runs while the syntactic scan does.
/// They go to it as the first line on its stdin: a repository's files do not
/// fit on a command line.
pub fn start(
    mut engine: Command,
    paths: &[PathBuf],
    root: &Path,
    ask: Ask,
) -> Result<Child, String> {
    engine.arg("--paths-stdin").arg("--root").arg(root);
    if ask.tests {
        engine.arg("--tests");
    }
    if ask.confirm {
        engine.arg("--confirm");
    }
    if ask.regions {
        engine.arg("--regions");
    }
    let mut child = engine
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| {
            format!(
                "could not start the C# engine {:?} ({err}); install it (see docs/duplication/csharp.md) or point --semantic-engine at it",
                engine.get_program()
            )
        })?;
    if let Some(stdin) = child.stdin.as_mut() {
        // An engine that does not read it ends, and says why on stderr.
        let _ = writeln!(stdin, "{}", path_list(paths));
    }
    if !ask.regions {
        drop(child.stdin.take());
    }
    Ok(child)
}

/// The paths as one line of JSON, absolute: the engine may run elsewhere.
fn path_list(paths: &[PathBuf]) -> String {
    let full: Vec<String> = paths
        .iter()
        .map(|p| std::path::absolute(p).unwrap_or_else(|_| p.clone()))
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    serde_json::json!(full).to_string()
}

/// The report's note when the engine ran by default and could not: what is
/// missing from the report, and why.
pub fn skipped_note(err: &str) -> String {
    let reason = err.lines().next().unwrap_or(err);
    format!(
        "the C# engine did not run, so this report has no C# rewrites (type 4) or repeated queries: {reason} (--no-semantic leaves it out and hides this note)"
    )
}

/// The report's note when C# projects under `paths` have no
/// `obj/project.assets.json`: the engine then compiles them without their
/// packages, and leaves out the methods that do not bind.
pub fn restore_note(
    paths: &[PathBuf],
    tests: bool,
    left_out: Option<&crate::LeftOut>,
) -> Option<String> {
    let projects: Vec<PathBuf> = paths
        .iter()
        .flat_map(|path| crate::walk(path, left_out))
        .filter(|p| p.extension().is_some_and(|e| e == "csproj"))
        .filter(|p| tests || !crate::is_test_code(p))
        .collect();
    let unrestored: Vec<String> = projects
        .iter()
        .filter(|p| !p.with_file_name("obj/project.assets.json").is_file())
        .filter_map(|p| Some(p.file_stem()?.to_string_lossy().into_owned()))
        .collect();
    let (first, rest) = unrestored.split_at_checked(3).unwrap_or((&unrestored, &[]));
    let more = match rest.len() {
        0 => String::new(),
        n => format!(", {n} more"),
    };
    (!unrestored.is_empty()).then(|| {
        format!(
            "{} of {} C# projects are not restored ({}{more}), so the C# engine may leave out methods that use their packages: run `dotnet restore`",
            unrestored.len(),
            projects.len(),
            first.join(", ")
        )
    })
}

/// Waits for an engine started with [`start`] and reads its classes.
pub fn finish(engine: Child) -> Result<Vec<CloneClass>, String> {
    Ok(read(wait(engine)?)?.0)
}

/// Like [`finish`], for an engine started with `regions`: sends it the
/// first copy of each syntactic C# class in `report`, and sets each class's
/// signature from the answer.
pub fn finish_with(mut engine: Child, report: &mut Report) -> Result<Vec<CloneClass>, String> {
    let asked: Vec<usize> = (0..report.classes.len())
        .filter(|&n| {
            let c = &report.classes[n];
            c.clone_type <= 3 && c.kind == "copies" && c.copies[0].file.ends_with(".cs")
        })
        .collect();
    let regions: Vec<Region> = asked
        .iter()
        .map(|&n| {
            let copy = &report.classes[n].copies[0];
            Region {
                file: &copy.file,
                start_line: copy.start_line,
                end_line: copy.end_line,
            }
        })
        .collect();
    let text = serde_json::to_string(&regions).expect("regions serialize");
    // Written from its own thread: the engine may be writing its report meanwhile.
    let writer = engine.stdin.take().map(|mut stdin| {
        std::thread::spawn(move || {
            let _ = stdin.write_all(text.as_bytes());
        })
    });
    let output = wait(engine)?;
    if let Some(writer) = writer {
        let _ = writer.join();
    }
    let (classes, signatures) = read(output)?;
    for (n, signature) in asked.into_iter().zip(signatures) {
        report.classes[n].signature = signature;
    }
    Ok(classes)
}

fn wait(engine: Child) -> Result<std::process::Output, String> {
    let output = engine
        .wait_with_output()
        .map_err(|err| format!("the C# engine: {err}"))?;
    if !output.status.success() {
        let said = String::from_utf8_lossy(&output.stderr);
        // An engine from before that option takes it for a folder.
        if said.contains("--paths-stdin") {
            return Err("the C# engine is older than this dgf: update it with `dotnet tool update -g dgf-dup-cs`".into());
        }
        return Err(format!("the C# engine failed: {}", said.trim()));
    }
    Ok(output)
}

/// The report, and the answer about regions when one follows it.
type Read = (Vec<CloneClass>, Vec<Option<Signature>>);

fn read(output: std::process::Output) -> Result<Read, String> {
    let mut documents =
        serde_json::Deserializer::from_slice(&output.stdout).into_iter::<serde_json::Value>();
    let report = documents
        .next()
        .ok_or("the C# engine wrote no report")?
        .map_err(|err| format!("the C# engine's report: {err}"))?;
    let found: Found =
        serde_json::from_value(report).map_err(|err| format!("the C# engine's report: {err}"))?;
    let signatures = match documents.next() {
        Some(answer) => {
            serde_json::from_value(answer.map_err(|err| format!("the C# engine's regions: {err}"))?)
                .map_err(|err| format!("the C# engine's regions: {err}"))?
        }
        None => Vec::new(),
    };
    for wrong in &found.disproved {
        let functions: Vec<&str> = wrong.copies.iter().map(|c| c.function.as_str()).collect();
        dog_food_core::progress::note(&format!(
            "dgf-dup: left out, running them disproved it: {} ({})",
            functions.join(" vs "),
            wrong.example
        ));
    }
    Ok((found.classes.into_iter().map(class).collect(), signatures))
}

fn class(c: Class) -> CloneClass {
    let query = c.kind == "query";
    CloneClass {
        id: String::new(),
        kind: if query { "query" } else { "copies" },
        clone_type: if query { 0 } else { 4 },
        evidence: if query { "query" } else { "normalized" },
        entity: c.entity,
        similarity: None,
        copies: c
            .copies
            .into_iter()
            .map(|p| Copy {
                file: p.file,
                start_line: p.start_line,
                end_line: p.end_line,
                function: Some(p.function),
                changed: false,
                code: p.code.unwrap_or_default(),
                parts: Vec::new(),
            })
            .collect(),
        lines: c.lines,
        tokens: 0,
        statements: 0,
        template: c.template,
        holes: Vec::new(),
        saves: c.saves,
        unite: c.unite,
        cautions: c.cautions,
        differences: Vec::new(),
        rules: c.rules,
        confirmation: c.confirmation,
        risk: None,
        signature: None,
    }
}

/// Adds the engine's classes to `report`, but not one a syntactic class
/// already covers: that one says it with more detail.
pub fn merge(report: &mut Report, classes: Vec<CloneClass>, root: &Path) {
    let syntactic = report.classes.len();
    for mut class in classes {
        let known = &report.classes[..syntactic];
        if class.kind != "query" && known.iter().any(|k| says_the_same(k, &class)) {
            continue;
        }
        for copy in &mut class.copies {
            fill(copy, &mut report.file_lines, root);
        }
        report.classes.push(class);
    }
    report.classes.sort_by_key(|c| std::cmp::Reverse(c.saves));
    report.index(root);
    report.duplicated_lines = duplicated(&report.classes);
}

/// Whether `known` already reports every method of `class`: then uniting
/// its copies unites them too. A group with more methods says more than
/// `known` does, so it stays, and so does one `known` covers only a small
/// part of: that the whole methods are equal is news.
fn says_the_same(known: &CloneClass, class: &CloneClass) -> bool {
    class.copies.iter().all(|method| {
        known.copies.iter().any(|copy| {
            let shared = copy.end_line.min(method.end_line) + 1;
            let shared = shared.saturating_sub(copy.start_line.max(method.start_line));
            let lines = method.end_line + 1 - method.start_line;
            copy.file == method.file && copy.function == method.function && shared * 2 >= lines
        })
    })
}

/// A copy's code (a query brings its own: only its lines, not the
/// method's) and its file's line count.
fn fill(copy: &mut Copy, file_lines: &mut std::collections::BTreeMap<String, usize>, root: &Path) {
    let text = std::fs::read_to_string(root.join(&copy.file)).ok();
    if copy.code.is_empty() {
        if let Some(text) = &text {
            copy.code = crate::find::excerpt(text, copy.start_line, copy.end_line);
        }
    }
    file_lines
        .entry(copy.file.clone())
        .or_insert_with(|| text.map_or(copy.end_line, |t| t.lines().count()));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A class with a copy per (function, first line, last line) in one file.
    fn group(copies: &[(&str, usize, usize)]) -> CloneClass {
        class(Class {
            kind: "copies".to_string(),
            entity: None,
            copies: copies
                .iter()
                .map(|&(function, start_line, end_line)| Place {
                    file: "A.cs".to_string(),
                    start_line,
                    end_line,
                    function: function.to_string(),
                    code: None,
                })
                .collect(),
            lines: 10,
            template: String::new(),
            saves: 10,
            unite: String::new(),
            cautions: Vec::new(),
            rules: Vec::new(),
            confirmation: None,
        })
    }

    #[test]
    fn a_rewrite_is_left_out_when_a_copy_already_covers_its_methods() {
        let rewrite = group(&[("A", 1, 10), ("B", 21, 30)]);
        let same = group(&[("A", 1, 10), ("B", 21, 30)]);
        let more = group(&[("A", 1, 10), ("B", 21, 30), ("C", 41, 50)]);
        assert!(says_the_same(&same, &rewrite));
        assert!(says_the_same(&more, &rewrite));
    }

    #[test]
    fn a_rewrite_stays_when_it_says_more_than_the_copy() {
        let rewrite = group(&[("A", 1, 10), ("B", 21, 30), ("C", 41, 50)]);
        let fewer = group(&[("A", 1, 10), ("B", 21, 30)]);
        assert!(!says_the_same(&fewer, &rewrite));
        // Only a small part of each method is a copy.
        let rewrite = group(&[("A", 1, 10), ("B", 21, 30)]);
        let small = group(&[("A", 1, 3), ("B", 21, 23)]);
        assert!(!says_the_same(&small, &rewrite));
        // The copy is in other methods.
        let other = group(&[("X", 1, 10), ("Y", 21, 30)]);
        assert!(!says_the_same(&other, &rewrite));
    }

    #[test]
    fn merging_leaves_out_covered_rewrites_but_never_a_repeated_query() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("A.cs"), "class A { }\n").unwrap();
        let mut report = crate::scan(&[], dir.path(), false, crate::Settings::default());
        report.classes = vec![group(&[("A", 1, 10), ("B", 21, 30), ("C", 41, 50)])];
        let covered = group(&[("A", 1, 10), ("B", 21, 30)]);
        let new = group(&[("D", 61, 70), ("E", 81, 90)]);
        let mut query = group(&[("A", 1, 10), ("B", 21, 30)]);
        query.kind = "query";
        merge(&mut report, vec![covered, new, query], dir.path());
        let functions = |c: &CloneClass| c.copies[0].function.clone().unwrap();
        assert_eq!(report.classes.len(), 3, "{:#?}", report.classes);
        assert!(report.classes.iter().any(|c| functions(c) == "D"));
        assert!(report.classes.iter().any(|c| c.kind == "query"));
    }

    #[test]
    fn projects_without_restored_packages_are_named() {
        let dir = tempfile::tempdir().unwrap();
        let project = |name: &str, restored: bool| {
            let folder = dir.path().join(name);
            std::fs::create_dir_all(folder.join("obj")).unwrap();
            std::fs::write(folder.join(format!("{name}.csproj")), "").unwrap();
            if restored {
                std::fs::write(folder.join("obj/project.assets.json"), "{}").unwrap();
            }
        };
        project("Shop", true);
        let paths = [dir.path().to_path_buf()];
        assert_eq!(restore_note(&paths, false, None), None);

        project("Orders", false);
        let note = restore_note(&paths, false, None).unwrap();
        assert!(note.starts_with("1 of 2 C# projects"), "{note}");
        assert!(note.contains("(Orders)"), "{note}");

        for name in ["A", "B", "C"] {
            project(name, false);
        }
        let note = restore_note(&paths, false, None).unwrap();
        assert!(note.starts_with("4 of 5 C# projects"), "{note}");
        assert!(note.contains("1 more"), "{note}");
    }

    #[test]
    fn a_skipped_engine_note_says_what_is_missing_and_why_in_one_line() {
        let note = skipped_note("the C# engine failed: boom\n   at a stack frame");
        assert!(note.contains("no C# rewrites"), "{note}");
        assert!(note.contains("boom"), "{note}");
        assert!(!note.contains("stack frame"), "{note}");
    }

    #[test]
    fn the_engine_shipped_beside_the_binary_is_found() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(shipped(dir.path()), None);
        std::fs::create_dir(dir.path().join("engine")).unwrap();
        let dll = dir.path().join("engine").join("dgf-dup-cs.dll");
        std::fs::write(&dll, "").unwrap();
        assert_eq!(shipped(dir.path()), Some(dll));
    }

    #[cfg(unix)]
    #[test]
    fn the_engine_is_found_beside_a_binary_run_through_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let package = dir.path().join("package");
        std::fs::create_dir_all(package.join("engine")).unwrap();
        std::fs::write(package.join("engine").join("dgf-dup-cs.dll"), "").unwrap();
        std::fs::write(package.join("dgf"), "").unwrap();
        let tools = dir.path().join("tools");
        std::fs::create_dir(&tools).unwrap();
        std::os::unix::fs::symlink(package.join("dgf"), tools.join("dgf")).unwrap();
        let found = shipped_beside(&tools.join("dgf")).unwrap();
        assert!(found.ends_with("package/engine/dgf-dup-cs.dll"));
    }
}
