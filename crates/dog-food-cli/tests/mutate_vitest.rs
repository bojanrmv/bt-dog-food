//! End to end: `dgf mutate --run` on the small Vitest package in
//! `tests/e2e/vitest`, with the real Vitest and TypeScript its lock file
//! names. Needs git, node and npm; skipped without them, or with
//! DGF_SKIP_E2E=1. In CI missing tools fail the test, so it cannot stop
//! running unnoticed.

mod common;

use std::path::Path;
use std::process::Command;

use common::{mutant, outcome, repository_of, run};

const SAMPLE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/e2e/vitest");
const NPM: &str = if cfg!(windows) { "npm.cmd" } else { "npm" };

fn has_tools() -> bool {
    if std::env::var_os("DGF_SKIP_E2E").is_some() {
        return false;
    }
    let missing: Vec<&str> = ["git", "node", NPM]
        .into_iter()
        .filter(|tool| Command::new(tool).arg("--version").output().is_err())
        .collect();
    assert!(
        missing.is_empty() || std::env::var_os("CI").is_none(),
        "not found in CI: {missing:?}"
    );
    missing.is_empty()
}

/// Installs exactly what the lock file names.
fn install(package: &Path) {
    let output = Command::new(NPM)
        .args(["ci", "--ignore-scripts", "--no-audit", "--no-fund"])
        .arg("--prefer-offline")
        .current_dir(package)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "npm ci failed:\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn mutation_runs_on_a_vitest_package() {
    if !has_tools() {
        eprintln!("skipped: needs git, node and npm (or DGF_SKIP_E2E is set)");
        return;
    }
    let root = &repository_of(SAMPLE, "vitest-sample");
    install(root);
    let (code, report) = run(root, &["--no-cache"]);
    assert_eq!(code, 0, "{report}");

    assert_eq!(outcome(&report, "add", 6, "+ -> -"), "killed", "{report}");
    assert_eq!(outcome(&report, "isAdult", 11, ">= -> <"), "killed");
    // No test tries exactly 18.
    assert_eq!(outcome(&report, "isAdult", 11, ">= -> >"), "survived");
    assert_eq!(outcome(&report, "half", 16, "/ -> *"), "no-coverage");
    // Vitest would run it and its test would fail: only the compiler tells.
    let page = mutant(&report, "firstPage", 21, "{ start: 0 } -> {}");
    assert_eq!(page["outcome"], "compile-error", "{page}");

    // An endless loop is stopped, and the runner goes on with the rest.
    assert_eq!(outcome(&report, "count", 28, "-= -> +="), "timeout");
    assert_eq!(outcome(&report, "count", 29, "+= -> -="), "killed");

    // This test fails when it runs again in the same load, whatever mutant is
    // on: only its first failure in a load counts.
    assert_eq!(outcome(&report, "notify", 37, "* -> /"), "killed");
    assert_eq!(outcome(&report, "notify", 36, "> -> <="), "killed");
    assert_eq!(outcome(&report, "notify", 36, "> -> >="), "survived");

    // Many mutants of one test go in one run.
    let (_, alone) = run(root, &["--no-cache", "--no-mix"]);
    assert_eq!(report["tally"], alone["tally"], "{report}");
    let runs = |report: &serde_json::Value| report["timings"]["testRuns"].as_u64().unwrap();
    assert!(runs(&report) < runs(&alone), "{report}");

    // Reached while the module loads, outside any test: a run of its own
    // has the mutant on from the start, and the test that reads the value
    // kills it. Nothing reads the second value.
    assert_eq!(outcome(&report, "build", 3, "* -> /"), "killed", "{report}");
    assert_eq!(
        outcome(&report, "build", 4, "- -> +"),
        "survived",
        "{report}"
    );

    // The test of lib/greeting.ts imports no mutated file.
    let notes = report["notes"].to_string();
    assert!(notes.contains("2 of 3 test files"), "{report}");

    // A new test file: a survivor runs with its tests only, and can die of them.
    let added = root.join("tests/adult.test.ts");
    let text = "import { expect, it } from \"vitest\";\n\
        import { isAdult } from \"../src/calc\";\n\
        it(\"takes eighteen as adult\", () => expect(isAdult(18)).toBe(true));\n";
    std::fs::write(&added, text).unwrap();
    let (_, tested) = run(root, &[]);
    let again = run(root, &["--no-cache"]).1;
    std::fs::remove_file(&added).unwrap();
    assert_eq!(outcome(&tested, "isAdult", 11, ">= -> >"), "killed");
    assert_eq!(outcome(&tested, "notify", 36, "> -> >="), "survived");
    assert_eq!(tested["tally"], again["tally"], "{tested}");
    assert!(tested["cached"].as_u64().unwrap() > 0, "{tested}");
    assert!(runs(&tested) < runs(&again), "{tested}");

    // Survivors are confirmed side by side: far fewer runs than survivors.
    let (source, test) = (root.join("src/weak.ts"), root.join("tests/weak.test.ts"));
    let code = "export const quote = (amount: number, items: number): number =>\n  \
        (amount * 3) / 100 + items * 2 - amount / 200 + 4 - items / 7;\n";
    let text = "import { expect, it } from \"vitest\";\n\
        import { quote } from \"../src/weak\";\n\
        it(\"is a number\", () => expect(quote(100, 1)).toBeTypeOf(\"number\"));\n";
    std::fs::write(&source, code).unwrap();
    std::fs::write(&test, text).unwrap();
    let (_, weak) = run(root, &["--min-complexity", "1"]);
    std::fs::remove_file(&source).unwrap();
    std::fs::remove_file(&test).unwrap();
    let functions = weak["functions"].as_array().unwrap().iter();
    let outcomes: Vec<&str> = functions
        .filter(|f| f["file"] == "src/weak.ts")
        .flat_map(|f| f["mutants"].as_array().unwrap())
        .filter_map(|m| m["outcome"].as_str())
        .collect();
    let survived = outcomes.iter().filter(|o| **o == "survived").count();
    assert!(survived >= 7, "{weak}");
    assert!(!outcomes.contains(&"killed"), "the test checks nothing");
    assert!(runs(&weak) < survived as u64, "{weak}");

    // Values worked out while the module loads go in runs of many as well,
    // with the verdicts of a run each: one that throws while it loads and one
    // that names a test included.
    let code = "export const sizes = [2 * 3, 10 - 4];\n\
        export const title = \"small\" ;\n\
        const free = 9 - 2;\n\
        if (free > 8) throw new Error(\"too many\");\n\
        export const left = free + 1;\n";
    let text = "import { expect, it } from \"vitest\";\n\
        import { left, sizes, title } from \"../src/weak\";\n\
        it(`is ${title}`, () => expect(sizes[0]).toBe(6));\n\
        it(\"leaves some\", () => expect(left).toBeGreaterThan(0));\n";
    std::fs::write(&source, code).unwrap();
    std::fs::write(&test, text).unwrap();
    let args = ["src/weak.ts", "--min-complexity", "1", "--no-cache"];
    let (_, many) = run(root, &args);
    let (_, one) = run(root, &[&args[..], &["--no-mix"]].concat());
    std::fs::remove_file(&source).unwrap();
    std::fs::remove_file(&test).unwrap();
    let verdicts = |report: &serde_json::Value| -> Vec<String> {
        let functions = report["functions"].as_array().unwrap().iter();
        functions
            .flat_map(|f| f["mutants"].as_array().unwrap())
            .map(|m| format!("{} {}", m["mutant"], m["outcome"]))
            .collect()
    };
    assert_eq!(verdicts(&many), verdicts(&one));
    assert!(verdicts(&many).len() > 8, "{many}");
    assert!(runs(&many) < runs(&one), "{many}");

    // Test files that share a process give the same verdicts, in few runs too.
    let config = root.join("vitest.config.mjs");
    std::fs::write(&config, "export default { test: { isolate: false } };\n").unwrap();
    let (_, shared) = run(root, &["--no-cache"]);
    std::fs::remove_file(&config).unwrap();
    assert_eq!(report["tally"], shared["tally"], "{shared}");
    assert!(runs(&shared) < runs(&alone), "{shared}");
}
