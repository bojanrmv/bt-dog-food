//! `dgf dup` follows the `exclude` list of dgf.toml.

use std::path::Path;
use std::process::Command;

const METHOD: &str = "
    public static int Work(int[] xs, int limit) {
        int total = 0;
        int seen = 0;
        foreach (var x in xs) {
            if (x > limit) { total += x * 2; seen++; } else { total -= x; }
        }
        System.Console.WriteLine(total);
        System.Console.WriteLine(seen);
        if (total > 100) { total = 100; }
        return total + seen;
    }
";

/// The same method in two files of `src` and two of `samples`, which dgf.toml excludes.
fn repository() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for file in ["src/A.cs", "src/B.cs", "samples/C.cs", "samples/D.cs"] {
        let path = dir.path().join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let class = path.file_stem().unwrap().to_string_lossy().into_owned();
        std::fs::write(path, format!("public static class {class} {{{METHOD}}}\n")).unwrap();
    }
    std::fs::write(
        dir.path().join("dgf.toml"),
        "[analyze]\nexclude = [\"samples/\"]\n",
    )
    .unwrap();
    dir
}

/// The exit code and the files with a copy.
fn run(dir: &Path, args: &[&str]) -> (Option<i32>, Vec<String>) {
    let output = Command::new(env!("CARGO_BIN_EXE_dgf"))
        .args(["dup", "--no-semantic", "--format", "json"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or_default();
    let files = report["fileLines"].as_object();
    (
        output.status.code(),
        files.map_or(Vec::new(), |f| f.keys().cloned().collect()),
    )
}

#[test]
fn excluded_folders_are_scanned_only_when_named() {
    let dir = repository();
    let found = |args| run(dir.path(), args).1;
    assert_eq!(found(&[]), ["src/A.cs", "src/B.cs"]);
    assert_eq!(found(&["samples"]), ["samples/C.cs", "samples/D.cs"]);
}

#[test]
fn a_dgf_toml_that_cannot_be_read_is_an_error() {
    let dir = repository();
    std::fs::write(dir.path().join("dgf.toml"), "[analyze\n").unwrap();
    assert_eq!(run(dir.path(), &[]).0, Some(2));
}

/// What the merge base had in an excluded folder is left out there too: the
/// scan of the base runs on a copy of it in another folder.
#[test]
fn a_branch_check_leaves_excluded_folders_out() {
    let dir = repository();
    let git = |args: &[&str]| {
        let done = Command::new("git")
            .args(["-c", "user.email=t@dgf", "-c", "user.name=t"])
            .args(args)
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(done.status.success(), "{done:?}");
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["add", "-A"]);
    git(&["commit", "-qm", "base"]);
    let copy = |from: &str, to: &str| {
        std::fs::copy(dir.path().join(from), dir.path().join(to)).unwrap();
    };
    let check = || run(dir.path(), &["--changes", "--fail-on-copies"]);
    copy("samples/C.cs", "samples/E.cs");
    assert_eq!(check(), (Some(0), vec![]));
    copy("src/A.cs", "src/F.cs");
    assert_eq!(
        check(),
        (
            Some(1),
            ["src/A.cs", "src/B.cs", "src/F.cs"]
                .map(String::from)
                .to_vec()
        )
    );
}
