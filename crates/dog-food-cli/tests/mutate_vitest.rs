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

/// "mutant outcome", for every mutant of a report.
fn verdicts(report: &serde_json::Value) -> Vec<String> {
    let functions = report["functions"].as_array().unwrap().iter();
    functions
        .flat_map(|f| f["mutants"].as_array().unwrap())
        .map(|m| format!("{} {}", m["mutant"], m["outcome"]))
        .collect()
}

/// Leaves the package only: for tests that bring their own code.
fn remove_sample_code(root: &Path) {
    for file in [
        "src/calc.ts",
        "src/table.ts",
        "tests/calc.test.ts",
        "tests/table.test.ts",
    ] {
        std::fs::remove_file(root.join(file)).unwrap();
    }
}

/// Tests of the same name in two files each decide their own mutants, and
/// share runs.
#[test]
fn tests_of_the_same_name_are_told_apart() {
    if !has_tools() {
        eprintln!("skipped: needs git, node and npm (or DGF_SKIP_E2E is set)");
        return;
    }
    let root = &repository_of(SAMPLE, "vitest-names");
    install(root);
    remove_sample_code(root);
    let twins = [("left", "a - b", 2), ("right", "a / b", 3)];
    for (name, code, result) in twins {
        let code = format!(
            "export const {name} = (a: number, b: number): number => {code};\n\
            export const more{name} = (a: number): number => a + 1;\n"
        );
        let text = format!(
            "import {{ expect, it }} from \"vitest\";\n\
            import {{ {name}, more{name} }} from \"../src/{name}\";\n\
            it(\"works\", () => expect({name}({}, {})).toBe({result}));\n\
            it(\"runs\", () => expect(more{name}(1)).toBeTypeOf(\"number\"));\n",
            result * 2,
            2,
        );
        std::fs::write(root.join(format!("src/{name}.ts")), code).unwrap();
        std::fs::write(root.join(format!("tests/{name}.test.ts")), text).unwrap();
    }
    let args = ["--min-complexity", "1", "--no-cache"];
    let (_, many) = run(root, &args);
    let (_, one) = run(root, &[&args[..], &["--no-mix"]].concat());
    assert_eq!(verdicts(&many), verdicts(&one));
    assert_eq!(outcome(&many, "left", 1, "- -> +"), "killed", "{many}");
    assert_eq!(outcome(&many, "right", 1, "/ -> *"), "killed", "{many}");
    assert_eq!(
        outcome(&many, "moreleft", 2, "+ -> -"),
        "survived",
        "{many}"
    );
    let runs = |report: &serde_json::Value| report["timings"]["testRuns"].as_u64().unwrap();
    assert!(runs(&many) < runs(&one), "{many}");
}

/// A run leaves out the tests it is not for, and a test that needs one of
/// those gets it: the verdicts are those of a run per mutant.
#[test]
fn a_run_skips_the_tests_it_is_not_for() {
    if !has_tools() {
        eprintln!("skipped: needs git, node and npm (or DGF_SKIP_E2E is set)");
        return;
    }
    let root = &repository_of(SAMPLE, "vitest-planned");
    install(root);
    remove_sample_code(root);
    let log = root.join("node_modules/slow.txt");
    let code = "let base = 0;\n\
        export const start = (value: number): void => { base = value + 1; };\n\
        export const next = (step: number): number => base * step + 2;\n\
        export const area = (a: number, b: number): number => a * b + a - b / 2;\n";
    let ordered = "import { expect, it } from \"vitest\";\n\
        import { next, start } from \"../src/steps\";\n\
        it(\"starts\", () => { start(2); });\n\
        it(\"goes on\", () => expect(next(5)).toBe(17));\n";
    let slow = format!(
        "import {{ appendFileSync }} from \"node:fs\";\n\
        import {{ expect, it }} from \"vitest\";\n\
        import {{ area }} from \"../src/steps\";\n\
        it(\"is slow\", async () => {{\n  \
          appendFileSync({log:?}, \"x\");\n  \
          await new Promise((done) => setTimeout(done, 1000));\n\
        }});\n\
        it(\"has an area\", () => expect(area(3, 4)).toBeGreaterThan(9));\n"
    );
    std::fs::write(root.join("src/steps.ts"), code).unwrap();
    std::fs::write(root.join("tests/steps.test.ts"), ordered).unwrap();
    std::fs::write(root.join("tests/area.test.ts"), slow).unwrap();
    let slow_runs = |args: &[&str]| {
        let _ = std::fs::remove_file(&log);
        let args = [&["--min-complexity", "1", "--no-cache"], args].concat();
        let (_, report) = run(root, &args);
        (report, std::fs::read(&log).unwrap_or_default().len())
    };
    let (many, slow) = slow_runs(&[]);
    let (one, _) = slow_runs(&["--no-mix"]);
    assert_eq!(verdicts(&many), verdicts(&one));
    // Fails with no mutant on too when "starts" is left out.
    assert_eq!(outcome(&many, "next", 3, "* -> /"), "killed", "{many}");
    // Its own test checks nothing: the other test of the file notices it.
    assert_eq!(outcome(&many, "start", 2, "+ -> -"), "killed", "{many}");
    assert_eq!(outcome(&many, "area", 4, "/ -> *"), "killed", "{many}");
    assert!(many["tally"]["survived"].as_u64().unwrap() > 0, "{many}");
    assert_eq!(slow, 1, "the slow test runs without mutants only: {many}");

    // Enough mutants for more runners: those do not run every test first.
    let mut code = String::new();
    let mut text = String::from("import { expect, it } from \"vitest\";\n");
    for n in 0..50 {
        code += &format!("export const f{n} = (a: number, b: number): number => a * b + {n};\n");
        text += &format!("import {{ f{n} }} from \"../src/many\";\n");
        text += &format!("it(\"f{n}\", () => expect(f{n}(3, 5)).toBe({}));\n", 15 + n);
    }
    std::fs::write(root.join("src/many.ts"), code).unwrap();
    std::fs::write(root.join("tests/many.test.ts"), text).unwrap();
    let (more, slow) = slow_runs(&[]);
    for file in ["src/many.ts", "tests/many.test.ts"] {
        std::fs::remove_file(root.join(file)).unwrap();
    }
    assert!(more["tally"]["killed"].as_u64().unwrap() > 90, "{more}");
    assert_eq!(slow, 1, "{more}");
}

#[test]
fn a_mocks_queued_value_does_not_reach_another_mutant() {
    if !has_tools() {
        eprintln!("skipped: needs git, node and npm (or DGF_SKIP_E2E is set)");
        return;
    }
    let root = &repository_of(SAMPLE, "vitest-queue");
    install(root);
    // A mutant that asks less often leaves a queued answer to the next attempt.
    let code = "export const ask = (get: () => number, n: number): number =>\n  \
        n > 2 ? get() + get() * n : 0;\n\
        export const once = (get: () => number, n: number): number => get() - n;\n\
        export const label = (get: () => number, n: number): string =>\n  \
        n >= 1 ? \"some\" : `${get()}`;\n";
    let text = "import { expect, it, vi } from \"vitest\";\n\
        import { ask, label, once } from \"../src/queue\";\n\
        const get = vi.fn(() => 1);\n\
        it(\"asks twice\", () => {\n  \
        get.mockReturnValueOnce(5).mockReturnValueOnce(7);\n  \
        expect(ask(get, 3)).toBe(26);\n});\n\
        it(\"asks once\", () => expect(once(get, 4)).toBe(-3));\n\
        it(\"does not ask\", () => expect(label(get, 1)).toBeTypeOf(\"string\"));\n\
        it(\"queues in vain\", () => {\n  \
        get.mockReturnValueOnce(2);\n  \
        expect(label(get, 0)).toBe(\"2\");\n});\n";
    std::fs::write(root.join("src/queue.ts"), code).unwrap();
    std::fs::write(root.join("tests/queue.test.ts"), text).unwrap();
    let args = ["src/queue.ts", "--min-complexity", "1", "--no-cache"];
    let (_, many) = run(root, &args);
    let (_, one) = run(root, &[&args[..], &["--no-mix"]].concat());
    assert_eq!(verdicts(&many), verdicts(&one));
    assert!(many["tally"]["killed"].as_u64().unwrap() > 6, "{many}");
    assert!(many["tally"]["survived"].as_u64().unwrap() > 0, "{many}");
    let runs = |report: &serde_json::Value| report["timings"]["testRuns"].as_u64().unwrap();
    assert!(runs(&many) * 3 < runs(&one), "{many}");
}

/// A mutant leaves something behind that makes a later test fail: that is not
/// the doing of the mutant that is on in the later one.
#[test]
fn what_a_mutant_leaves_behind_kills_no_other() {
    if !has_tools() {
        eprintln!("skipped: needs git, node and npm (or DGF_SKIP_E2E is set)");
        return;
    }
    let root = &repository_of(SAMPLE, "vitest-left-behind");
    install(root);
    remove_sample_code(root);
    let code = "const kept = globalThis as { open?: number };\n\
        export const open = (n: number): number => (kept.open ??= n * 2);\n\
        export const area = (a: number, b: number): number => a * b + 4;\n";
    let text = "import { expect, it } from \"vitest\";\n\
        import { area, open } from \"../src/weak\";\n\
        it(\"opens\", () => expect(open(3)).toBe(6));\n\
        it(\"has an area\", () => {\n  \
        expect(area(3, 5)).toBeTypeOf(\"number\");\n  \
        expect((globalThis as { open?: number }).open ?? 6).toBe(6);\n});\n";
    std::fs::write(root.join("src/weak.ts"), code).unwrap();
    std::fs::write(root.join("tests/weak.test.ts"), text).unwrap();
    let args = ["src/weak.ts", "--min-complexity", "1", "--no-cache"];
    let (_, many) = run(root, &args);
    let (_, one) = run(root, &[&args[..], &["--no-mix"]].concat());
    assert_eq!(verdicts(&many), verdicts(&one));
    assert_eq!(outcome(&many, "area", 3, "* -> /"), "survived", "{many}");
    assert_eq!(outcome(&many, "open", 2, "* -> /"), "killed", "{many}");
}

/// A test that fails as the first of its process, whatever is on, kills no mutant
/// it cannot see, and still kills the others.
#[test]
fn a_test_that_fails_only_at_first_kills_nothing_by_that() {
    let Some(report) = report_of_unsteady("vitest-first", "!seen.warm") else {
        return;
    };
    assert_eq!(outcome(&report, "twice", 2, "* -> /"), "killed", "{report}");
}

/// A test that passes only where another test file ran before in its process kills
/// nothing when it runs without that one, and a note says so.
#[test]
fn a_test_that_needs_another_file_kills_nothing_without_it() {
    let Some(report) = report_of_unsteady("vitest-lone", "true") else {
        return;
    };
    let notes = report["notes"].to_string();
    assert!(notes.contains("when only their file runs"), "{report}");
}

/// The report on two functions, after a run without mutants in which their test
/// passed. It fails later where `cold` holds, `seen.warm` being whether it ran
/// before in the process. It cannot see the mutants of `area`: they survive.
fn report_of_unsteady(name: &str, cold: &str) -> Option<serde_json::Value> {
    if !has_tools() {
        eprintln!("skipped: needs git, node and npm (or DGF_SKIP_E2E is set)");
        return None;
    }
    let root = &repository_of(SAMPLE, name);
    install(root);
    remove_sample_code(root);
    let code = "export const area = (a: number, b: number): number => a * b + 4;\n\
        export const twice = (n: number): number => n * 2;\n";
    // The run without mutants comes first, and passes.
    let text = "import { existsSync, writeFileSync } from \"node:fs\";\n\
        const ranBefore = existsSync(\"ran-before\");\n\
        import { expect, it } from \"vitest\";\n\
        import { area, twice } from \"../src/weak\";\n\
        const seen = globalThis as { warm?: boolean };\n\
        it(\"needs a warm process\", () => {\n  \
        const cold = ranBefore && COLD;\n  \
        seen.warm = true;\n  \
        writeFileSync(\"ran-before\", \"\");\n  \
        expect(area(3, 5)).toBeTypeOf(\"number\");\n  \
        expect(twice(cold ? 0 : 3)).toBe(6);\n});\n";
    std::fs::write(root.join("src/weak.ts"), code).unwrap();
    let text = text.replace("COLD", cold);
    std::fs::write(root.join("tests/weak.test.ts"), text).unwrap();
    let (_, report) = run(root, &["src", "--min-complexity", "1", "--no-cache"]);
    for change in ["* -> /", "+ -> -"] {
        let found = outcome(&report, "area", 1, change);
        assert_eq!(found, "survived", "{report}");
    }
    Some(report)
}

/// A loop that a mutant outside it makes endless blocks its test process: that
/// one ends by itself, and the mutants of the other tests are none the worse.
#[test]
fn an_endless_loop_costs_only_its_own_process() {
    if !has_tools() {
        eprintln!("skipped: needs git, node and npm (or DGF_SKIP_E2E is set)");
        return;
    }
    let root = &repository_of(SAMPLE, "vitest-endless");
    install(root);
    remove_sample_code(root);
    let code = "export const walk = (n: number): number => {\n  \
        const step = n * 0 + 1;\n  \
        let at = 0;\n  \
        while (at < 10) at += step;\n  \
        return at;\n};\n\
        export const area = (a: number, b: number): number => a * b + 4;\n";
    let walk = "import { expect, it } from \"vitest\";\n\
        import { walk } from \"../src/weak\";\n\
        it(\"walks\", () => expect(walk(3)).toBe(10));\n";
    let area = "import { expect, it } from \"vitest\";\n\
        import { area } from \"../src/weak\";\n\
        it(\"has an area\", () => expect(area(3, 5)).toBe(19));\n";
    std::fs::write(root.join("src/weak.ts"), code).unwrap();
    std::fs::write(root.join("tests/walk.test.ts"), walk).unwrap();
    std::fs::write(root.join("tests/area.test.ts"), area).unwrap();
    let args = ["src/weak.ts", "--min-complexity", "1", "--no-cache"];
    // The run itself may take far longer than a blocked process may.
    let (_, report) = run(root, &[&args[..], &["--timeout-ms", "20000"]].concat());
    let mut log = std::ffi::OsString::from(report["sandboxes"][0].as_str().unwrap());
    log.push(".runs");
    let log = std::fs::read_to_string(Path::new(&log).join("dgf-mutate.log")).unwrap();
    assert!(
        log.contains("p0: a test process blocked by an endless loop ended"),
        "{log}"
    );
    assert_eq!(outcome(&report, "walk", 2, "+ -> -"), "timeout", "{report}");
    assert_eq!(outcome(&report, "area", 7, "* -> /"), "killed", "{report}");
    let (_, one) = run(root, &[&args[..], &["--no-mix"]].concat());
    assert_eq!(verdicts(&report), verdicts(&one));
}

/// A module that a test imports as it runs loads once for its process, in the
/// first test that needs it. The tests after that one notice its mutants too.
#[test]
fn a_module_that_a_test_imports_is_not_only_for_that_test() {
    if !has_tools() {
        eprintln!("skipped: needs git, node and npm (or DGF_SKIP_E2E is set)");
        return;
    }
    let root = &repository_of(SAMPLE, "vitest-lazy");
    install(root);
    remove_sample_code(root);
    // Called as the other module loads.
    let shout = "export const shout = (text: string): string => text + \"!\";\n";
    let words = "import { shout } from \"./shout\";\n\
        const WORDS: Record<string, string> = { open: \"Open now\" };\n\
        const LOUD = shout(\"open\");\n\
        export const word = (key: string): string => WORDS[key] ?? LOUD;\n";
    std::fs::write(root.join("src/shout.ts"), shout).unwrap();
    std::fs::write(root.join("src/words.ts"), words).unwrap();
    let import = "import { expect, it } from \"vitest\";\n";
    let test = |key: &str, says: &str| {
        format!(
            "it(\"{key}\", async () => {{\n  \
            const {{ word }} = await import(\"../src/words\");\n  \
            expect(word(\"{key}\")).toBe(\"{says}\");\n}});\n"
        )
    };
    let (open, shut) = (test("open", "Open now"), test("shut", "open!"));
    let args = [
        "src/words.ts",
        "src/shout.ts",
        "--min-complexity",
        "1",
        "--no-cache",
    ];
    let compare = || {
        let (_, report) = run(root, &args);
        let killed = |v: &&String| v.ends_with("\"killed\"");
        assert_eq!(
            verdicts(&report).iter().filter(killed).count(),
            5,
            "{report}"
        );
    };
    let write = |file: &str, text: String| std::fs::write(root.join(file), text).unwrap();
    write("tests/words.test.ts", format!("{import}{open}{shut}"));
    compare();

    // The same where test files share processes, which larger ones start: those
    // load the module, and only the two small ones notice something.
    write("tests/words.test.ts", format!("{import}{open}"));
    write("tests/shut.test.ts", format!("{import}{shut}"));
    for n in 0..8 {
        let test = "async () => expect(await import(\"../src/words\")).toBeDefined()";
        let text = format!(
            "{import}it(\"loads {n}\", {test});\n// {}\n",
            "-".repeat(4000)
        );
        write(&format!("tests/loads{n}.test.ts"), text);
    }
    let config = "export default { test: { isolate: false } };\n";
    write("vitest.config.mjs", config.to_string());
    compare();
}

/// A mutant that ends the test runner takes the turn of the test files after it:
/// they get another one together, in a new one that stays, not a run for each of their mutants.
#[test]
fn a_runner_that_ends_costs_the_other_mutants_no_run_of_their_own() {
    if !has_tools() {
        eprintln!("skipped: needs git, node and npm (or DGF_SKIP_E2E is set)");
        return;
    }
    let root = &repository_of(SAMPLE, "vitest-ends");
    install(root);
    remove_sample_code(root);
    let write = |file: &str, text: &str| std::fs::write(root.join(file), text).unwrap();
    let ends = "const parts = [\"a\", \"b\"];\n\
        if (parts.length > 5) process.kill(process.ppid, \"SIGKILL\");\n\
        export const size = parts.length;\n";
    write("src/ends.ts", ends);
    let import = "import { expect, it } from \"vitest\";\n";
    let test = "import { size } from \"../src/ends\";\n\
        it(\"has a size\", () => expect(size).toBe(2));\n";
    write("tests/ends.test.ts", &format!("{import}{test}"));
    for n in 0..6 {
        let values = (1..5).map(|i| format!("{} * {i}", n + 2));
        let values: Vec<String> = values.collect();
        let code = format!("export const list{n} = [{}];\n", values.join(", "));
        write(&format!("src/list{n}.ts"), &code);
        let all: Vec<String> = (1..5).map(|i| ((n + 2) * i).to_string()).collect();
        let test = format!(
            "{import}import {{ list{n} }} from \"../src/list{n}\";\n\
            it(\"lists {n}\", () => expect(list{n}).toEqual([{}]));\n",
            all.join(", ")
        );
        write(&format!("tests/list{n}.test.ts"), &test);
    }
    write(
        "vitest.config.mjs",
        "export default { test: { isolate: false } };\n",
    );
    let (_, report) = run(root, &["src", "--min-complexity", "1", "--no-cache"]);
    let count = |verdict: &str| {
        let found = verdicts(&report);
        found.iter().filter(|v| v.ends_with(verdict)).count()
    };
    let counts = ["killed", "survived", "runtime-error"].map(|v| count(&format!("\"{v}\"")));
    assert_eq!(counts, [25, 10, 2], "{report}");
    // One for each mutant, and those of the search: 48.
    let runs = report["timings"]["testRuns"].as_u64().unwrap();
    assert!(runs < 35, "{runs} test runs: {report}");
}

/// A test that fails with no mutant to blame, after it passed in the run without
/// mutants, does not give each mutant of module code a run of its own.
#[test]
fn an_unsteady_test_costs_the_mutants_of_module_code_no_run_each() {
    if !has_tools() {
        eprintln!("skipped: needs git, node and npm (or DGF_SKIP_E2E is set)");
        return;
    }
    let root = &repository_of(SAMPLE, "vitest-unsteady");
    install(root);
    remove_sample_code(root);
    let write = |file: &str, text: &str| std::fs::write(root.join(file), text).unwrap();
    let import = "import { expect, it } from \"vitest\";\n";
    let values: Vec<String> = (1..21).map(|n| format!("{n} * 3")).collect();
    let code = format!("export const list = [{}];\n", values.join(", "));
    write("src/list.ts", &code);
    let list = "import { list } from \"../src/list\";\n\
        it(\"lists\", () => expect(list[0]).toBe(3));\n";
    write("tests/list.test.ts", &format!("{import}{list}"));
    // The run without mutants comes first, and passes.
    let unsteady = "import { existsSync, writeFileSync } from \"node:fs\";\n\
        import { list } from \"../src/list\";\n\
        const ranBefore = existsSync(\"ran-before\");\n\
        writeFileSync(\"ran-before\", \"\");\n\
        it(\"is not steady\", () => expect(ranBefore && list.length > 0).toBe(false));\n";
    write("tests/unsteady.test.ts", &format!("{import}{unsteady}"));
    write(
        "vitest.config.mjs",
        "export default { test: { isolate: false } };\n",
    );
    let (_, report) = run(root, &["src", "--min-complexity", "1", "--no-cache"]);
    let count = |verdict: &str| {
        let found = verdicts(&report);
        found.iter().filter(|v| v.contains(verdict)).count()
    };
    assert_eq!(count("\"survived\""), 19, "{report}");
    assert!(
        report["notes"].to_string().contains("is not steady"),
        "{report}"
    );
    let runs = report["timings"]["testRuns"].as_u64().unwrap();
    assert!(runs < 20, "{runs} test runs: {report}");
}

/// Many survivors at once, with some among them that a test does notice in a
/// new process: the verdicts are those of a run per mutant.
#[test]
fn survivors_are_confirmed_all_at_once() {
    if !has_tools() {
        eprintln!("skipped: needs git, node and npm (or DGF_SKIP_E2E is set)");
        return;
    }
    let root = &repository_of(SAMPLE, "vitest-at-once");
    install(root);
    remove_sample_code(root);
    // What an attempt without a mutant leaves in `top` hides a smaller peak.
    let mut code = String::from(
        "export const sizes = [2 * 3, 10 - 4, 8 / 2, 7 + 1, 9 - 1, 5 * 2, 3 * 3, 6 - 1];\n\
        export const wide = 12 * 2;\n\
        export const high = 30 / 2;\n\
        export const depth = 9 * 2;\n\
        export const title = \"small\";\n\
        let top = 0;\n\
        export const peak = (n: number): number => {\n  \
        top = Math.max(top, n * 2 - 1);\n  \
        return top;\n};\n",
    );
    let mut text = String::from(
        "import { expect, it } from \"vitest\";\n\
        import * as all from \"../src/weak\";\n\
        it(\"has a peak\", () => expect(all.peak(4)).toBe(7));\n\
        it(\"has a size\", () => expect(all.sizes[0]).toBe(6));\n",
    );
    for n in 0..12 {
        code += &format!("export const f{n} = (a: number, b: number): number => a * b + {n};\n");
        text += &format!("it(\"f{n}\", () => expect(all.f{n}(3, 5)).toBeTypeOf(\"number\"));\n");
    }
    std::fs::write(root.join("src/weak.ts"), code).unwrap();
    std::fs::write(root.join("tests/weak.test.ts"), text).unwrap();
    // Only this file notices a wrong width, whichever file loads the module.
    let other = "import { expect, it } from \"vitest\";\n\
        import { wide } from \"../src/weak\";\n\
        it(\"is wide\", () => expect(wide).toBe(24));\n";
    std::fs::write(root.join("tests/wide.test.ts"), other).unwrap();
    // This one sees the first depth its process had: what a load leaves behind
    // hides the next mutant, or fails without one.
    let first = "import { expect, it } from \"vitest\";\n\
        import { depth } from \"../src/weak\";\n\
        const kept = globalThis as { depth?: number };\n\
        it(\"is deep\", () => expect((kept.depth ??= depth)).toBe(18));\n";
    std::fs::write(root.join("tests/deep.test.ts"), first).unwrap();
    let args = ["src/weak.ts", "--min-complexity", "1", "--no-cache"];
    let runs = |report: &serde_json::Value| report["timings"]["testRuns"].as_u64().unwrap();
    let (_, one) = run(root, &[&args[..], &["--no-mix"]].concat());
    let compare = |many: &serde_json::Value| {
        assert_eq!(verdicts(many), verdicts(&one));
        assert!(
            runs(many) * 3 < runs(&one) * 2,
            "{} and {} runs",
            runs(many),
            runs(&one)
        );
    };
    compare(&run(root, &args).1);
    assert!(one["tally"]["survived"].as_u64().unwrap() > 20, "{one}");
    assert!(one["tally"]["killed"].as_u64().unwrap() > 2, "{one}");

    // The same where test files share a process, and loads of them as well.
    let config = root.join("vitest.config.mjs");
    std::fs::write(&config, "export default { test: { isolate: false } };\n").unwrap();
    compare(&run(root, &args).1);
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
