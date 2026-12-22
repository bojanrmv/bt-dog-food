//! The few git commands dgf needs, run through the `git` executable, and a
//! parser for the changed line ranges in `git diff -U0` output.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;

/// One changed file: its path now, its path in the base commit (`None` when
/// the file is new) and the changed line ranges in the new version.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FileChange {
    pub path: String,
    pub old_path: Option<String>,
    pub ranges: Vec<(usize, usize)>,
}

impl FileChange {
    /// A file git does not track yet: every line is new.
    fn added(path: &str) -> Self {
        FileChange {
            path: path.to_string(),
            old_path: None,
            ranges: vec![(1, usize::MAX)],
        }
    }

    /// Whether lines `start..=end` overlap a changed range.
    pub fn touches(&self, start: usize, end: usize) -> bool {
        self.ranges
            .iter()
            .any(|&(from, to)| start <= to && from <= end)
    }
}

fn run(dir: &Path, args: &[&str]) -> Result<String, String> {
    output(dir, args).map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

fn output(dir: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "core.quotepath=off"])
        .args(args)
        .output()
        .map_err(|err| format!("could not run git: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "`git {}` failed: {}",
            args.join(" "),
            stderr.trim()
        ));
    }
    Ok(output.stdout)
}

fn first_line(text: String) -> Option<String> {
    let line = text.lines().next()?.trim();
    (!line.is_empty()).then(|| line.to_string())
}

/// The top folder of the repository that contains `dir`.
pub fn root(dir: &Path) -> Result<PathBuf, String> {
    let top = run(dir, &["rev-parse", "--show-toplevel"]).map(first_line)?;
    top.map(PathBuf::from)
        .ok_or_else(|| "not inside a git repository".to_string())
}

/// The repository behind `dir`, the same for every worktree of it: the main
/// checkout's folder (or the bare repository).
pub fn repository(dir: &Path) -> Option<PathBuf> {
    let common = run(
        dir,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .ok()
    .and_then(first_line)?;
    let common = PathBuf::from(common);
    if common.file_name().is_some_and(|name| name == ".git") {
        return common.parent().map(Path::to_path_buf);
    }
    Some(common)
}

pub fn exists(root: &Path, rev: &str) -> bool {
    run(
        root,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{rev}^{{commit}}"),
        ],
    )
    .is_ok()
}

/// `main`, or `master` when there is no `main`.
pub fn default_base(root: &Path) -> Option<String> {
    ["main", "master"]
        .into_iter()
        .find(|branch| exists(root, branch))
        .map(str::to_string)
}

/// The commit where the current branch left `base`, and a note when it is
/// not where the local `base` says.
///
/// A local `base` branch can lag behind its remote copy. When the current
/// branch left the remote copy later, that later commit is used: otherwise
/// everything merged into the remote since the local branch was updated would
/// count as this branch's changes.
pub fn merge_base(root: &Path, base: &str) -> Result<(String, Option<String>), String> {
    if !exists(root, base) {
        if base == "HEAD" {
            // No commit yet: everything is new.
            return Ok((empty_tree(root)?, None));
        }
        return Err(format!(
            "base `{base}` not found; pass another one with --base"
        ));
    }
    let local = fork_point(root, base)?;
    let Some(remote) = remote_copy(root, base) else {
        return Ok((local, None));
    };
    let Ok(later) = fork_point(root, &remote) else {
        return Ok((local, None));
    };
    if later == local || !is_ancestor(root, &local, &later) {
        return Ok((local, None));
    }
    let behind = run(root, &["rev-list", "--count", &format!("{local}..{later}")])
        .ok()
        .and_then(first_line)
        .unwrap_or_else(|| "some".into());
    let note = format!(
        "`{base}` is behind `{remote}`: this branch left `{remote}` at {}, {behind} commits after where it left `{base}` ({}); comparing with {} (update `{base}` or pass --base to choose)",
        short(root, &later),
        short(root, &local),
        short(root, &later),
    );
    Ok((later, Some(note)))
}

/// The id of a tree without files, which git knows in every repository.
fn empty_tree(root: &Path) -> Result<String, String> {
    run(root, &["hash-object", "-t", "tree", "--stdin"])
        .map(first_line)?
        .ok_or_else(|| "git has no empty tree".to_string())
}

fn fork_point(root: &Path, base: &str) -> Result<String, String> {
    run(root, &["merge-base", base, "HEAD"])
        .map(first_line)?
        .ok_or_else(|| format!("no common commit between `{base}` and HEAD"))
}

/// The remote branch a local branch tracks, else `origin/<branch>`; `None`
/// for a remote branch, a tag or a commit.
fn remote_copy(root: &Path, base: &str) -> Option<String> {
    if !exists(root, &format!("refs/heads/{base}")) {
        return None;
    }
    run(
        root,
        &[
            "rev-parse",
            "--abbrev-ref",
            "--symbolic-full-name",
            &format!("{base}@{{upstream}}"),
        ],
    )
    .ok()
    .and_then(first_line)
    .or_else(|| {
        let origin = format!("origin/{base}");
        exists(root, &format!("refs/remotes/{origin}")).then_some(origin)
    })
}

fn is_ancestor(root: &Path, ancestor: &str, of: &str) -> bool {
    run(root, &["merge-base", "--is-ancestor", ancestor, of]).is_ok()
}

/// How many commits `base` has that HEAD does not.
pub fn behind(root: &Path, base: &str) -> Option<usize> {
    run(root, &["rev-list", "--count", &format!("HEAD..{base}")])
        .ok()
        .and_then(first_line)?
        .parse()
        .ok()
}

/// Short commit id and branch name of HEAD, when there are any.
pub fn head(root: &Path) -> (Option<String>, Option<String>) {
    let commit = run(root, &["rev-parse", "--short", "HEAD"])
        .ok()
        .and_then(first_line);
    let branch = run(root, &["branch", "--show-current"])
        .ok()
        .and_then(first_line);
    (commit, branch)
}

pub fn short(root: &Path, commit: &str) -> String {
    run(root, &["rev-parse", "--short", commit])
        .ok()
        .and_then(first_line)
        .unwrap_or_else(|| commit.chars().take(7).collect())
}

/// A file's content at `commit`, or `None` if it did not exist there.
pub fn show(root: &Path, commit: &str, path: &str) -> Option<String> {
    source(root, &format!("{commit}:{path}"))
}

/// Files that differ between `commit` and the working tree (committed and
/// uncommitted edits) plus untracked files, or with `staged` only what is
/// staged for the next commit. Deleted files are left out.
/// `mainlines`: see [`own_changes`].
pub fn changed_files(
    root: &Path,
    commit: &str,
    mainlines: &[String],
    staged: bool,
) -> Result<Vec<FileChange>, String> {
    Ok(own_changes(root, commit, mainlines, staged)?.0)
}

/// The changes since `commit` (see `changed_files`) without the files that
/// only came in when the branch merged its base again after `commit`, and
/// those files' paths. `mainlines` are the branches the work merges into
/// (the base that was asked for, the one dgf.toml names); `main` or `master`
/// counts as one too.
pub fn own_changes(
    root: &Path,
    commit: &str,
    mainlines: &[String],
    staged: bool,
) -> Result<(Vec<FileChange>, Vec<String>), String> {
    let files = all_changes(root, commit, staged)?;
    let merged = merged_in(root, commit, mainlines, &files);
    let (dropped, own): (Vec<FileChange>, Vec<FileChange>) =
        files.into_iter().partition(|f| merged.contains(&f.path));
    Ok((own, dropped.into_iter().map(|f| f.path).collect()))
}

/// Files of `files` that only merges of the base changed between `base` and
/// HEAD: on the first-parent chain from HEAD back to `base`, such a merge
/// (see [`base_merges`]) changed them and nothing else of the branch did, and
/// the working tree leaves them as in HEAD.
fn merged_in(
    root: &Path,
    base: &str,
    mainlines: &[String],
    files: &[FileChange],
) -> HashSet<String> {
    let merges = base_merges(root, base, mainlines);
    if merges.is_empty() {
        return HashSet::new();
    }
    let dirty: HashSet<String> = run(root, &["diff", "--name-only", "HEAD"])
        .map(|text| text.lines().map(str::to_string).collect())
        .unwrap_or_default();
    let mut trees: HashMap<String, HashMap<String, String>> = HashMap::new();
    let mut blob = |rev: &str, path: &str| -> Option<String> {
        trees
            .entry(rev.to_string())
            .or_insert_with(|| tree(root, rev))
            .get(path)
            .cloned()
    };
    files
        .iter()
        .filter(|f| !dirty.contains(&f.path))
        .filter(|f| {
            let mut current = "HEAD".to_string();
            let mut merged = false;
            for merge in &merges {
                if blob(&current, &f.path) != blob(merge, &f.path) {
                    return false;
                }
                let first = format!("{merge}^1");
                merged |= blob(merge, &f.path) != blob(&first, &f.path);
                current = first;
            }
            merged && blob(&current, &f.path) == blob(base, &f.path)
        })
        .map(|f| f.path.clone())
        .collect()
}

/// The merges on the first-parent chain from HEAD back to `base` that brought
/// the base branch's work into this one: a parent they merged in is a commit
/// of a mainline, as "Merge branch 'main' into feature" has. Any other merge
/// is the branch's own work: a feature branch merged into an integration
/// branch, a pull request merged into the branch that is being compared with
/// an older commit of itself.
fn base_merges(root: &Path, base: &str, mainlines: &[String]) -> Vec<String> {
    let merges: Vec<Vec<String>> = run(
        root,
        &[
            "rev-list",
            "--first-parent",
            "--merges",
            "--parents",
            &format!("{base}..HEAD"),
        ],
    )
    .map(|text| {
        let ids = |line: &str| line.split_whitespace().map(str::to_string).collect();
        text.lines().map(ids).collect()
    })
    .unwrap_or_default();
    if merges.is_empty() {
        return Vec::new();
    }
    let mainline = mainline_commits(root, base, mainlines);
    merges
        .into_iter()
        .filter(|ids| ids.iter().skip(2).any(|merged| mainline.contains(merged)))
        .filter_map(|ids| ids.into_iter().next())
        .collect()
}

/// The commits since `base` on the first-parent chain of each mainline:
/// `mainlines`, `main` or `master`, and their remote copies. A branch is
/// merged into its mainline as a second parent, so its commits are not on
/// that chain.
fn mainline_commits(root: &Path, base: &str, mainlines: &[String]) -> HashSet<String> {
    let mut branches: Vec<String> = mainlines.to_vec();
    branches.extend(default_base(root));
    let remotes: Vec<String> = branches
        .iter()
        .filter_map(|branch| remote_copy(root, branch))
        .collect();
    branches.extend(remotes);
    let not_base = format!("^{base}");
    branches
        .iter()
        .filter(|branch| exists(root, branch))
        .flat_map(|branch| {
            run(root, &["rev-list", "--first-parent", branch, &not_base])
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Path → blob id of every file in `rev`.
fn tree(root: &Path, rev: &str) -> HashMap<String, String> {
    run(root, &["ls-tree", "-r", "--full-tree", rev])
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let (meta, path) = line.split_once('\t')?;
            let id = meta.split_whitespace().nth(2)?;
            Some((path.to_string(), id.to_string()))
        })
        .collect()
}

fn all_changes(root: &Path, commit: &str, staged: bool) -> Result<Vec<FileChange>, String> {
    let mut args = vec!["diff", "-U0", "--no-color", "--no-ext-diff", "-M"];
    if staged {
        args.push("--cached");
    }
    args.extend([commit, "--"]);
    let mut files = parse_diff(&run(root, &args)?);
    if !staged {
        let untracked = run(root, &["ls-files", "--others", "--exclude-standard"])?;
        files.extend(
            untracked
                .lines()
                .filter(|line| !line.is_empty())
                .map(FileChange::added),
        );
    }
    Ok(files)
}

/// A file's content as staged for the next commit.
pub fn staged(root: &Path, path: &str) -> Option<String> {
    source(root, &format!(":{path}"))
}

/// The text of a source file git holds, decoded as one on disk is.
fn source(root: &Path, object: &str) -> Option<String> {
    output(root, &["show", object])
        .ok()
        .map(dog_food_core::decode)
}

/// Where git keeps `name` (e.g. `hooks/pre-commit`), honoring core.hooksPath.
pub fn git_path(root: &Path, name: &str) -> Result<PathBuf, String> {
    let path = run(root, &["rev-parse", "--git-path", name]).map(first_line)?;
    let path = PathBuf::from(path.ok_or_else(|| format!("git has no path for {name}"))?);
    Ok(if path.is_absolute() {
        path
    } else {
        root.join(path)
    })
}

/// Reads file paths and changed line ranges from `git diff -U0` output.
pub fn parse_diff(text: &str) -> Vec<FileChange> {
    let mut files: Vec<FileChange> = Vec::new();
    for line in text.lines() {
        if line.starts_with("diff --git ") {
            files.push(FileChange::default());
        } else if let Some(file) = files.last_mut() {
            read_line(file, line);
        }
    }
    // Deleted files and pure renames have no new path or no changed lines.
    files.retain(|file| !file.path.is_empty() && !file.ranges.is_empty());
    files
}

fn read_line(file: &mut FileChange, line: &str) {
    // Once the hunks start, a line like "--- a/x" is file content, not a header.
    if !file.ranges.is_empty() || line.starts_with("@@ ") {
        file.ranges
            .extend(line.strip_prefix("@@ ").and_then(hunk_range));
    } else if let Some(path) = line.strip_prefix("--- a/") {
        file.old_path = Some(path.to_string());
    } else if let Some(path) = line.strip_prefix("+++ b/") {
        file.path = path.to_string();
    } else if let Some(paths) = line.strip_prefix("Binary files ") {
        read_binary(file, paths);
    }
}

/// `a/x and b/x differ`: git takes UTF-16 for binary and tells no lines, so
/// every line counts as changed.
fn read_binary(file: &mut FileChange, paths: &str) {
    let Some((old, new)) = paths.split_once(" and b/") else {
        return;
    };
    file.old_path = old.strip_prefix("a/").map(str::to_string);
    file.path = new.trim_end_matches(" differ").to_string();
    file.ranges = vec![(1, usize::MAX)];
}

/// The new-side lines of a hunk header such as `-12,3 +15,4 @@`. A pure
/// deletion (`+15,0`) touches the lines on either side of the gap.
fn hunk_range(header: &str) -> Option<(usize, usize)> {
    let new_side = header.split_whitespace().nth(1)?.strip_prefix('+')?;
    let (start, count) = match new_side.split_once(',') {
        Some((start, count)) => (start.parse::<usize>().ok()?, count.parse::<usize>().ok()?),
        None => (new_side.parse::<usize>().ok()?, 1),
    };
    Some(match count {
        0 => (start.max(1), start + 1),
        _ => (start, start + count - 1),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIFF: &str = "\
diff --git a/src/Cart.cs b/src/Cart.cs
index 1111111..2222222 100644
--- a/src/Cart.cs
+++ b/src/Cart.cs
@@ -10,0 +11,3 @@ public class Cart
+    if (x) {
+    }
+    return 1;
@@ -40 +43 @@ public class Cart
--- a/not/a/header
diff --git a/src/New.ts b/src/New.ts
new file mode 100644
--- /dev/null
+++ b/src/New.ts
@@ -0,0 +1,5 @@
+export function f() {}
diff --git a/src/Gone.rs b/src/Gone.rs
deleted file mode 100644
--- a/src/Gone.rs
+++ /dev/null
@@ -1,2 +0,0 @@
-fn gone() {}
diff --git a/old/Name.cs b/new/Name.cs
similarity index 90%
rename from old/Name.cs
rename to new/Name.cs
--- a/old/Name.cs
+++ b/new/Name.cs
@@ -3,2 +3,0 @@
";

    #[test]
    fn parses_paths_and_new_side_ranges() {
        let files = parse_diff(DIFF);
        assert_eq!(files.len(), 3, "{files:?}");
        assert_eq!(files[0].path, "src/Cart.cs");
        assert_eq!(files[0].old_path.as_deref(), Some("src/Cart.cs"));
        assert_eq!(files[0].ranges, [(11, 13), (43, 43)]);
    }

    #[test]
    fn new_files_have_no_old_path() {
        let files = parse_diff(DIFF);
        assert_eq!(files[1].path, "src/New.ts");
        assert_eq!(files[1].old_path, None);
        assert_eq!(files[1].ranges, [(1, 5)]);
    }

    #[test]
    fn deleted_files_are_skipped_and_renames_keep_the_old_path() {
        let files = parse_diff(DIFF);
        assert!(files.iter().all(|f| f.path != "src/Gone.rs"));
        assert_eq!(files[2].path, "new/Name.cs");
        assert_eq!(files[2].old_path.as_deref(), Some("old/Name.cs"));
        // A pure deletion after line 3 touches lines 3 and 4.
        assert_eq!(files[2].ranges, [(3, 4)]);
    }

    #[test]
    fn a_file_git_takes_for_binary_changed_as_a_whole() {
        let files = parse_diff(
            "diff --git a/A.cs b/A.cs\nindex 1..2 100644\nBinary files a/A.cs and b/A.cs differ\n\
             diff --git a/B.cs b/B.cs\nnew file mode 100644\nBinary files /dev/null and b/B.cs differ\n\
             diff --git a/C.cs b/C.cs\ndeleted file mode 100644\nBinary files a/C.cs and /dev/null differ\n",
        );
        let found: Vec<_> = files
            .iter()
            .map(|f| (f.path.as_str(), f.old_path.as_deref()))
            .collect();
        assert_eq!(found, [("A.cs", Some("A.cs")), ("B.cs", None)]);
        assert!(files[0].touches(500, 900));
    }

    #[test]
    fn touches_checks_overlap() {
        let file = FileChange {
            path: "a".into(),
            old_path: None,
            ranges: vec![(10, 12)],
        };
        assert!(file.touches(1, 10));
        assert!(file.touches(12, 30));
        assert!(!file.touches(13, 30));
        assert!(FileChange::added("b").touches(500, 900));
    }

    #[test]
    fn files_that_only_a_merge_brought_in_are_left_out() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let git = |args: &[&str]| {
            run(
                root,
                &[&["-c", "user.name=t", "-c", "user.email=t@t"], args].concat(),
            )
            .unwrap()
        };
        let commit = |name: &str, text: &str| {
            std::fs::write(root.join(name), text).unwrap();
            git(&["add", name]);
            git(&["commit", "-q", "-m", name]);
        };
        git(&["init", "-q", "-b", "main"]);
        commit("shared.cs", "1");
        let base = run(root, &["rev-parse", "HEAD"])
            .map(first_line)
            .unwrap()
            .unwrap();
        git(&["checkout", "-q", "-b", "feature"]);
        commit("own.cs", "mine");
        git(&["checkout", "-q", "main"]);
        commit("theirs.cs", "other slug");
        commit("shared.cs", "2");
        git(&["checkout", "-q", "feature"]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "merge",
            "-q",
            "--no-edit",
            "main",
        ]);
        commit("shared.cs", "2 and mine");
        commit("after.cs", "mine too");

        let (own, dropped) = own_changes(root, &base, &[], false).unwrap();
        let mut kept: Vec<&str> = own.iter().map(|f| f.path.as_str()).collect();
        kept.sort();
        assert_eq!(kept, ["after.cs", "own.cs", "shared.cs"]);
        assert_eq!(dropped, ["theirs.cs"]);
        // A working-tree edit makes the file the branch's own.
        std::fs::write(root.join("theirs.cs"), "edited here").unwrap();
        assert!(own_changes(root, &base, &[], false).unwrap().1.is_empty());
    }

    /// A repository with `main` and a way to commit and merge in it.
    struct Repo(tempfile::TempDir);

    impl Repo {
        fn new() -> Repo {
            let repo = Repo(tempfile::tempdir().unwrap());
            repo.git(&["init", "-q", "-b", "main"]);
            repo.commit("first.cs");
            repo
        }

        fn git(&self, args: &[&str]) -> String {
            let who = ["-c", "user.name=t", "-c", "user.email=t@t"];
            run(self.0.path(), &[&who, args].concat()).unwrap()
        }

        fn commit(&self, name: &str) {
            std::fs::write(self.0.path().join(name), name).unwrap();
            self.git(&["add", name]);
            self.git(&["commit", "-q", "-m", name]);
        }

        /// A branch from `from` with one commit, merged into `into` the way
        /// a pull request is.
        fn merge_feature(&self, name: &str, from: &str, into: &str) {
            self.git(&["checkout", "-q", "-b", name, from]);
            self.commit(&format!("{name}.cs"));
            self.git(&["checkout", "-q", into]);
            self.git(&["merge", "-q", "--no-ff", "--no-edit", name]);
        }

        fn head(&self) -> String {
            self.git(&["rev-parse", "HEAD"]).trim().to_string()
        }

        /// What `own_changes` keeps and leaves out since `base`, sorted.
        fn changes(&self, base: &str, mainlines: &[&str]) -> (Vec<String>, Vec<String>) {
            let mainlines: Vec<String> = mainlines.iter().map(|m| m.to_string()).collect();
            let (own, mut dropped) = own_changes(self.0.path(), base, &mainlines, false).unwrap();
            let mut kept: Vec<String> = own.into_iter().map(|f| f.path).collect();
            kept.sort();
            dropped.sort();
            (kept, dropped)
        }
    }

    #[test]
    fn before_the_first_commit_everything_staged_is_new() {
        let dir = tempfile::tempdir().unwrap();
        run(dir.path(), &["init", "-q"]).unwrap();
        std::fs::write(dir.path().join("A.cs"), "class A { }\n").unwrap();
        run(dir.path(), &["add", "A.cs"]).unwrap();
        let (base, note) = merge_base(dir.path(), "HEAD").unwrap();
        assert_eq!(note, None);
        let (files, _) = own_changes(dir.path(), &base, &["HEAD".into()], true).unwrap();
        let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["A.cs"]);
    }

    #[test]
    fn work_merged_into_an_integration_branch_is_the_branchs_own() {
        let repo = Repo::new();
        repo.git(&["checkout", "-q", "-b", "development"]);
        repo.commit("dev.cs");
        let base = repo.head();
        // An integration branch whose every change arrives by a merge.
        repo.git(&["checkout", "-q", "-b", "integration"]);
        repo.merge_feature("one", "integration", "integration");
        repo.merge_feature("two", "integration", "integration");
        assert_eq!(
            repo.changes(&base, &["development"]),
            (vec!["one.cs".to_string(), "two.cs".to_string()], vec![]),
            "nothing of it came from development"
        );
        // Development moves on and is merged in: that is not its work.
        repo.git(&["checkout", "-q", "development"]);
        repo.commit("later.cs");
        repo.git(&["checkout", "-q", "integration"]);
        repo.git(&["merge", "-q", "--no-ff", "--no-edit", "development"]);
        assert_eq!(
            repo.changes(&base, &["development"]),
            (
                vec!["one.cs".to_string(), "two.cs".to_string()],
                vec!["later.cs".to_string()]
            )
        );
        // Without its name, a branch that is not main or master is not
        // known to be what the work merges into: its files are kept.
        assert!(repo.changes(&base, &[]).1.is_empty());
    }

    #[test]
    fn pull_requests_merged_since_an_older_commit_of_the_same_branch_are_kept() {
        let repo = Repo::new();
        repo.git(&["checkout", "-q", "-b", "development"]);
        let base = repo.head();
        repo.merge_feature("card-a", "development", "development");
        repo.merge_feature("card-b", "development", "development");
        // A branch cut from development, compared with where the cards began.
        repo.git(&["checkout", "-q", "-b", "clean"]);
        repo.commit("fix.cs");
        assert_eq!(
            repo.changes(&base, &["development"]),
            (
                vec![
                    "card-a.cs".to_string(),
                    "card-b.cs".to_string(),
                    "fix.cs".to_string()
                ],
                vec![]
            )
        );
    }

    #[test]
    fn a_local_base_behind_its_remote_copy_uses_the_later_fork_point() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let git = |args: &[&str]| {
            run(
                root,
                &[&["-c", "user.name=t", "-c", "user.email=t@t"], args].concat(),
            )
            .unwrap()
        };
        let commit = |name: &str| {
            std::fs::write(root.join(name), name).unwrap();
            git(&["add", name]);
            git(&["commit", "-q", "-m", name]);
        };
        git(&["init", "-q", "-b", "main"]);
        commit("a");
        let old = run(root, &["rev-parse", "HEAD"])
            .map(first_line)
            .unwrap()
            .unwrap();
        commit("b");
        // origin/main has b; local main is reset to a, behind it.
        git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        let later = run(root, &["rev-parse", "HEAD"])
            .map(first_line)
            .unwrap()
            .unwrap();
        git(&["checkout", "-q", "-b", "feature"]);
        commit("c");
        git(&["branch", "-f", "main", &old]);

        let (point, note) = merge_base(root, "main").unwrap();
        assert_eq!(point, later);
        assert!(note.unwrap().contains("`main` is behind `origin/main`"));
        // The remote copy itself, or a base that is up to date, needs no note.
        assert_eq!(
            merge_base(root, "origin/main").unwrap(),
            (later.clone(), None)
        );
        git(&["branch", "-f", "main", &later]);
        assert_eq!(merge_base(root, "main").unwrap(), (later, None));
    }
}
