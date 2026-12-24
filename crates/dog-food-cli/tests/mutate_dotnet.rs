//! End to end: `dgf mutate --run` on the small xUnit solution in
//! `tests/e2e/dotnet`. Needs git and a .NET 10 SDK; skipped without them, or
//! with DGF_SKIP_E2E=1. The sample's tests leave the boundaries untested, and
//! its Shop.Acceptance.Tests project is the only one that tests the discount
//! boundary, so whether it ran shows in the results.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::{dgf, mutant, outcome, report, repository_of, run};
use serde_json::Value;

const SAMPLE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/e2e/dotnet");
/// An MSTest project on Microsoft.Testing.Platform (the MSTest runner).
const PLATFORM_SAMPLE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/e2e/dotnet-mtp");
/// An xUnit v3 project on Microsoft.Testing.Platform: many tests in one request.
const XUNIT3_SAMPLE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/e2e/dotnet-xunit3");
const EXCLUDE_ACCEPTANCE: &str = "**/*.Acceptance.Tests.csproj";

fn has_tools() -> bool {
    let sdks = Command::new("dotnet").arg("--list-sdks").output();
    let dotnet10 = sdks.is_ok_and(|o| {
        String::from_utf8_lossy(&o.stdout)
            .lines()
            .any(|l| l.split('.').next().and_then(|m| m.parse::<u32>().ok()) >= Some(10))
    });
    let git = Command::new("git").arg("--version").output().is_ok();
    dotnet10 && git && std::env::var_os("DGF_SKIP_E2E").is_none()
}

/// The sample in a git repository with no history and no cache. It lives in
/// the same folder every time, so its sandbox (and the build output in it)
/// is reused and later test runs build incrementally.
fn repository() -> PathBuf {
    repository_of(SAMPLE, "dotnet-sample")
}

/// `dgf mutate --format json` without --run: the chosen functions.
fn listing(repo: &Path, args: &[&str]) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_dgf"))
        .args(["mutate", "--format", "json"])
        .args(args)
        .current_dir(repo)
        .output()
        .unwrap();
    report(&output)
}

/// The guard of a value cached once per process: a warm process, where an
/// earlier run filled the value, hides these mutants.
fn guard_mutants_are_killed(report: &Value) {
    for change in [
        "doubled < 0 -> false",
        "doubled < 0 -> !(doubled < 0)",
        "< -> >",
    ] {
        let found = outcome(report, "Calc.Doubled", 43, change);
        assert_eq!(found, "killed", "{change}: {report}");
    }
}

/// Every mutant's outcome.
fn verdicts(report: &Value) -> Vec<(&Value, &Value)> {
    let functions = report["functions"].as_array().unwrap().iter();
    functions
        .flat_map(|f| f["mutants"].as_array().unwrap())
        .map(|m| (&m["mutant"], &m["outcome"]))
        .collect()
}

fn sandbox(report: &Value) -> PathBuf {
    PathBuf::from(report["sandboxes"][0].as_str().unwrap())
}

/// Every mutant of the C# mutator fixtures, switched in at once, compiles,
/// with the values of probed mutants worked out next to their originals:
/// a switch in a wrong place would otherwise cost a rebuild per run.
/// `Modern.cs` needs C# 15, so a .NET 11 SDK.
#[test]
fn every_csharp_fixture_mutant_compiles() {
    if !has_tools() {
        eprintln!("skipped: needs git and a .NET 10 SDK (or DGF_SKIP_E2E is set)");
        return;
    }
    compile_switched("Mutators.cs", "net10.0");
    if has_sdk(11) {
        compile_switched("Modern.cs", "net11.0");
    } else {
        eprintln!("Modern.cs skipped: needs a .NET 11 SDK");
    }
}

fn has_sdk(major: u32) -> bool {
    Command::new("dotnet")
        .arg("--list-sdks")
        .output()
        .is_ok_and(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .any(|l| l.split('.').next().and_then(|m| m.parse::<u32>().ok()) >= Some(major))
        })
}

fn compile_switched(fixture: &str, framework: &str) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../dog-food-core/tests/mutants/csharp")
        .join(fixture);
    let source = std::fs::read_to_string(&path).unwrap();
    let settings = dog_food_core::mutate::Settings {
        level: dog_food_core::mutate::Level::Advanced,
        ..Default::default()
    };
    let found =
        dog_food_core::mutate::mutate(&source, dog_food_core::Language::CSharp, &settings).unwrap();
    let active: Vec<&dog_food_core::Mutant> = found
        .mutants
        .iter()
        .filter(|m| m.ignored.is_none())
        .collect();
    assert!(active.len() > 40, "{fixture}: {} mutants", active.len());
    assert!(active.iter().any(|m| m.probe), "{fixture}: nothing probed");
    let switched = dog_food_core::mutate::schemata_probed(
        &source,
        &active,
        &|id| format!("Dgf.Is({id})"),
        "Dgf",
    );
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("fixture-compile")
        .join(framework);
    std::fs::create_dir_all(&dir).unwrap();
    let write = |name: &str, text: &str| {
        let path = dir.join(name);
        if std::fs::read_to_string(&path).ok().as_deref() != Some(text) {
            std::fs::write(path, text).unwrap();
        }
    };
    write(
        "Fixture.csproj",
        &format!("<Project Sdk=\"Microsoft.NET.Sdk\">\n  <PropertyGroup>\n    <TargetFramework>{framework}</TargetFramework>\n    <Nullable>enable</Nullable>\n    <TreatWarningsAsErrors>false</TreatWarningsAsErrors>\n    <NoWarn>$(NoWarn);CS0162;CS0219;CS1998;CS8600;CS8602;CS8603;CS8604;CS8618;CS8625</NoWarn>\n  </PropertyGroup>\n</Project>\n"),
    );
    write(
        "Dgf.cs",
        "public static class Dgf {\n    public static bool Is(int id) => System.Environment.GetEnvironmentVariable(\"DGF\") == id.ToString();\n    public static bool Probing => false;\n    public static bool Check(bool o, int a, bool x) => o;\n    public static bool Check(bool o, int a, bool x, int b, bool y) => o;\n    public static bool Check(bool o, int a, bool x, int b, bool y, int c, bool z) => o;\n    public static bool Check(bool o, int a, bool x, int b, bool y, int c, bool z, int d, bool w) => o;\n    public static T Filled<T>(T left, int id) => left;\n    public static bool Enter(int a, int b) => true;\n    public static bool Exit(int a, bool value) => value;\n    public static int Among(int a, int b) => a;\n    public sealed class Held<T> { public readonly T Value; public Held(T value) { Value = value; } }\n}\n",
    );
    write(fixture, &switched);
    let output = Command::new("dotnet")
        .args(["build", "-nologo", "-v", "q", "-p:RunAnalyzers=false"])
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{fixture} with every mutant switched in does not compile:\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A Microsoft.Testing.Platform test application runs in the platform's
/// server mode, kept running, one test at a time with its mutant: the same
/// verdicts as any test run, a hang stopped, and a static initializer's
/// mutants run with a new test application each.
#[test]
fn mutation_runs_on_a_testing_platform_app() {
    if !has_tools() {
        eprintln!("skipped: needs git and a .NET 10 SDK (or DGF_SKIP_E2E is set)");
        return;
    }
    let root = &repository_of(PLATFORM_SAMPLE, "dotnet-mtp-sample");
    let (code, report) = run(root, &["--no-cache"]);
    assert_eq!(code, 0, "{report}");
    assert_eq!(outcome(&report, "Calc.Add", 9, "+ -> -"), "killed");
    assert_eq!(outcome(&report, "Calc.IsAdult", 11, ">= -> >"), "killed");
    // A table of constants, picked where the test reads it.
    assert_eq!(
        outcome(&report, "(outside functions)", 56, "+ -> -"),
        "killed"
    );
    // The loop never ends with `distance += step`.
    assert_eq!(outcome(&report, "Calc.Count", 18, "-= -> +="), "timeout");
    // Zero gets through to a kill of the test host: the worker says it
    // crashed (it does not pool itself as warm), and a new one serves the
    // next run.
    assert_eq!(
        outcome(&report, "Calc.Guarded", 28, "< -> <="),
        "runtime-error",
        "{report}"
    );
    // A value cached once per process in ordinary code: the mutant that
    // fills it with the wrong value is killed, and the mutant whose test
    // then reads the polluted cache in the same warm process is not (the
    // kill check sends it to a fresh process, where it survives). Which
    // of the two tests runs first in the pack differs between runs; the
    // outcomes must not.
    assert_eq!(outcome(&report, "Calc.Doubled", 45, "* -> /"), "killed");
    guard_mutants_are_killed(&report);
    assert_eq!(
        outcome(&report, "Calc.Scaled", 53, ">= -> >"),
        "survived",
        "{report}"
    );
    // Built once, before the first test: the test reads the second step.
    let build = report["functions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["name"] == "Calc.Build")
        .unwrap();
    let outcomes: Vec<&str> = build["mutants"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["outcome"].as_str().unwrap())
        .collect();
    assert_eq!(outcomes, ["survived", "killed"], "{build}");
}

/// xUnit v3 says which test runs, so sets of tests go in one request: the
/// same verdicts as one request per test, a hang and a dead test application
/// included, whichever thread or nested class a test uses.
#[test]
fn mutation_runs_in_sets_on_xunit_v3() {
    if !has_tools() {
        eprintln!("skipped: needs git and a .NET 10 SDK (or DGF_SKIP_E2E is set)");
        return;
    }
    let root = &repository_of(XUNIT3_SAMPLE, "dotnet-xunit3-sample");
    let (code, report) = run(root, &["--no-cache"]);
    assert_eq!(code, 0, "{report}");
    assert_eq!(outcome(&report, "Calc.Add", 9, "+ -> -"), "killed");
    assert_eq!(outcome(&report, "Calc.IsAdult", 11, ">= -> >"), "killed");
    assert_eq!(outcome(&report, "Calc.Count", 18, "-= -> +="), "timeout");
    assert_eq!(
        outcome(&report, "Calc.Guarded", 28, "< -> <="),
        "runtime-error",
        "{report}"
    );
    assert_eq!(outcome(&report, "Calc.Doubled", 45, "* -> /"), "killed");
    guard_mutants_are_killed(&report);
    assert_eq!(
        outcome(&report, "Calc.Scaled", 53, ">= -> >"),
        "survived",
        "{report}"
    );
    // A table of constants, picked where the test reads it.
    assert_eq!(
        outcome(&report, "(outside functions)", 66, "+ -> -"),
        "killed"
    );
    // Reached on another thread, from a nested class, and only in a class fixture.
    assert_eq!(
        outcome(&report, "Calc.Later", 64, "- -> +"),
        "killed",
        "{report}"
    );
    assert_eq!(
        outcome(&report, "Calc.Half", 62, "/ -> *"),
        "killed",
        "{report}"
    );
    assert_eq!(
        outcome(&report, "Calc.Fixed", 59, "+ -> -"),
        "killed",
        "{report}"
    );
    // Filters have the syntax of `dotnet test --filter`, here too.
    let filter = "Category!=Quick&FullyQualifiedName!~Nested";
    let (_, filtered) = run(root, &["--no-cache", "--test-filter", filter]);
    let filtered = |function, line, change| outcome(&filtered, function, line, change);
    assert_eq!(filtered("Calc.Add", 9, "+ -> -"), "no-coverage");
    assert_eq!(filtered("Calc.Half", 62, "/ -> *"), "no-coverage");
    assert_eq!(filtered("Calc.IsAdult", 11, ">= -> >"), "killed");
    let build = report["functions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["name"] == "Calc.Build")
        .unwrap();
    let outcomes: Vec<&str> = build["mutants"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["outcome"].as_str().unwrap())
        .collect();
    assert_eq!(outcomes, ["survived", "killed"], "{build}");
}

/// Mutants of a static constructor are on together in one process, with the
/// verdicts of a process for each: the test that notices one may be in any class.
#[test]
fn mutants_of_code_that_runs_once_are_tried_together() {
    if !has_tools() {
        eprintln!("skipped: needs git and a .NET 10 SDK (or DGF_SKIP_E2E is set)");
        return;
    }
    let root = &repository_of(SAMPLE, "dotnet-together");
    let mut fields = String::from("Width");
    let mut values = String::from("        Width = start - 5;\n");
    for n in 0..24 {
        fields += &format!(", R{n}");
        values += &format!("        R{n} = start + {};\n", n + 1);
    }
    let code = format!(
        "namespace Shop;\n\npublic static class Rates\n{{\n    \
        public static readonly int {fields};\n\n    static Rates()\n    {{\n        \
        var start = System.Environment.ProcessorCount * 0;\n{values}    }}\n}}\n"
    );
    let tests = "namespace Shop.Tests;\n\n\
        public class RatesTests\n{\n    \
        [Fact]\n    public void There_is_a_low_rate() => Assert.InRange(Rates.R0, -9, 9);\n\n    \
        [Fact]\n    public void It_takes_long() => System.Threading.Thread.Sleep(3100);\n}\n\n\
        public class WidthTests\n{\n    \
        [Fact]\n    public void It_is_below_zero() => Assert.True(Rates.Width < 0);\n}\n";
    // Only this code, and the tests of one project.
    for folder in ["src/Shop", "tests/Shop.Tests"] {
        for file in std::fs::read_dir(root.join(folder)).unwrap().flatten() {
            if file.path().extension().is_some_and(|e| e == "cs") {
                std::fs::remove_file(file.path()).unwrap();
            }
        }
    }
    std::fs::write(root.join("src/Shop/Rates.cs"), code).unwrap();
    std::fs::write(root.join("tests/Shop.Tests/RatesTests.cs"), tests).unwrap();
    let args = [
        "--min-complexity",
        "1",
        "--no-cache",
        "--jobs",
        "2",
        "--exclude-test-project",
        EXCLUDE_ACCEPTANCE,
        "--exclude-test-project",
        "**/*.NUnit.Tests.csproj",
    ];
    let (_, many) = run(root, &args);
    let (_, one) = run(root, &[&args[..], &["--no-mix"]].concat());
    let outcomes = |report: &Value| -> Vec<String> {
        let all = verdicts(report).into_iter();
        all.map(|(mutant, outcome)| format!("{mutant} {outcome}"))
            .collect()
    };
    assert_eq!(outcomes(&many), outcomes(&one));
    assert_eq!(outcome(&many, "Rates.Rates", 10, "- -> +"), "killed");
    assert!(many["tally"]["survived"].as_u64().unwrap() > 22, "{many}");
    let runs = |report: &Value| report["timings"]["testRuns"].as_u64().unwrap();
    assert!(runs(&many) < runs(&one), "{many}");
}

#[test]
fn mutation_runs_on_a_dotnet_solution() {
    if !has_tools() {
        eprintln!("skipped: needs git and a .NET 10 SDK (or DGF_SKIP_E2E is set)");
        return;
    }
    let root = &repository();

    // Leaving the acceptance tests out: the discount boundary survives.
    let (code, first) = run(root, &["--exclude-test-project", EXCLUDE_ACCEPTANCE]);
    assert_eq!(code, 0, "{first}");
    let projects = first["testProjects"].to_string();
    assert!(
        projects.contains("Shop.Tests") && !projects.contains("Acceptance"),
        "{projects}"
    );
    // No test left has a total of exactly 100: in the run without mutants
    // the mutated comparison never gave another value, so the mutant survives
    // without a run of its own.
    let boundary = mutant(&first, "Pricing.Discount", 10, "> -> >=");
    assert_eq!(boundary["outcome"], "survived");
    assert_eq!(boundary["unchanged"], true, "{boundary}");
    assert_eq!(
        outcome(&first, "Pricing.IsActive", 35, "<= -> <"),
        "survived"
    );
    assert_eq!(
        outcome(&first, "Pricing.Shipping", 21, "weight <= 0 -> false"),
        "killed"
    );
    assert_eq!(outcome(&first, "Unused.Twice", 5, "*"), "no-coverage");
    // False in its only test, but the mutant also leaves out the `Add`.
    assert_eq!(
        outcome(&first, "Seen.Note", 12, "!seen.Add(x) -> false"),
        "killed"
    );
    // The choice is `member` in every test: nothing to run.
    let choice = mutant(&first, "Seen.Fee", 21, "member && !abroad -> true");
    assert_eq!(choice["outcome"], "survived");
    assert_eq!(choice["unchanged"], true, "{choice}");
    assert_eq!(
        mutant(&first, "Seen.Fee", 21, "&& -> ||")["unchanged"],
        true
    );
    assert_eq!(
        outcome(&first, "Seen.First", 19, "xs[0] > 3 -> true"),
        "killed"
    );
    // Its test fails with its class fixture used before, mutant or not: only
    // the kill check with a new fixture can tell that the mutant did it.
    assert_eq!(outcome(&first, "Stock.Sell", 8, "+= -> -="), "killed");
    assert_eq!(outcome(&first, "Stock.Sell", 8, "* -> /"), "killed");
    // Both take their turn on one test, while its fixture is open.
    assert_eq!(outcome(&first, "Stock.Boxes", 10, "+ -> -"), "killed");
    assert_eq!(outcome(&first, "Stock.Boxes", 10, "/ -> *"), "killed");
    // The gate never opens and the test waits without using the processor:
    // stopped at its time limit, and the mutants packed with it keep their
    // verdicts (the others asserted here ran in the same packs).
    assert_eq!(
        outcome(&first, "Gate.Passes", 9, "!closed -> closed"),
        "timeout"
    );
    assert_eq!(
        outcome(&first, "Gate.Passes", 11, "true -> false"),
        "killed"
    );
    // Built in a static field initializer, inside whichever test touches the
    // class first: every test runs with it, so the one that checks the values kills it.
    assert_eq!(outcome(&first, "Codes.Build", 17, "* -> /"), "killed");
    // A table of constants: only the test that reads it can tell, by the
    // letter it reads.
    let letter = |change| outcome(&first, "(outside functions)", 11, change);
    assert_eq!(letter("\"A\" -> \"\""), "killed");
    assert_eq!(letter("\"B\" -> \"\""), "survived");
    // Built once like an EF Core model, inside OnModelCreating behind a
    // `??=` cache: the test that checks the value runs with it.
    assert_eq!(
        outcome(&first, "Catalog.OnModelCreating", 22, "* -> /"),
        "killed"
    );
    // Called by the member that fills the static, in whichever test asks first.
    assert_eq!(
        outcome(
            &first,
            "Catalog.Build",
            16,
            "OnModelCreating(catalog); -> ;"
        ),
        "killed"
    );
    // Filled by a lazy cache on first use: the same, through GetOrAdd.
    assert_eq!(
        outcome(&first, "Codes.Square/lambda@23:60", 23, "* -> /"),
        "killed"
    );
    // NUnit's adapter reports a test's start at another moment than the test
    // runs; the switch asks NUnit itself, so the boundary test reaches the
    // mutant under its own name, not outside any test.
    let grade = mutant(&first, "Grades.Of", 7, ">= -> >");
    assert_eq!(grade["outcome"], "killed", "{grade}");
    let id = grade["mutant"]["id"].as_u64().unwrap();
    let mut runs = sandbox(&first).into_os_string();
    runs.push(".runs");
    let reach: Vec<String> = std::fs::read_dir(Path::new(&runs).join("baseline").join("reach"))
        .unwrap()
        .flatten()
        .flat_map(|f| {
            std::fs::read_to_string(f.path())
                .unwrap()
                .lines()
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .collect();
    assert!(
        reach.iter().any(|l| l.ends_with(&format!("\t{id}"))
            && l.contains("GradesTests.Scores_get_their_grade(50")),
        "{reach:?}"
    );
    // The source generator behind [GeneratedRegex] still ran: nothing in
    // Pricing failed to build. A mutant that would leave an `out var` of a
    // condition unassigned is never made. The only mutant that does not compile
    // is one only the compiler can tell (Money has no `-`): found and left out,
    // while the rest of the run goes on, even with a project no test uses
    // (Other) built on its own.
    let compile_errors = |function: &str| {
        first["functions"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["name"] == function)
            .map(|f| f["tally"]["compileError"].as_u64().unwrap())
            .sum::<u64>()
    };
    assert_eq!(compile_errors("Pricing.IsOrderCode"), 0, "{first}");
    assert_eq!(compile_errors("PayloadValueParser.TryParse"), 0, "{first}");
    assert!(compile_errors("Money.Total") > 0, "{first}");
    assert_eq!(
        first["tally"]["compileError"].as_u64().unwrap(),
        compile_errors("Money.Total"),
        "{first}"
    );
    // The guard clause's comment turns its statement mutant off, with its reason.
    let guard = mutant(
        &first,
        "Pricing.Shipping",
        23,
        "throw new ArgumentOutOfRangeException(nameof(weight)); -> ;",
    );
    assert_eq!(guard["outcome"], "ignored", "{guard}");
    assert!(
        guard["mutant"]["ignored"]
            .as_str()
            .is_some_and(|why| why.starts_with("a guard clause")),
        "{guard}"
    );
    assert_eq!(first["tally"]["ignored"], 1, "{first}");
    let shipping_function = first["functions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["name"] == "Pricing.Shipping")
        .unwrap();
    assert_eq!(shipping_function["suppressions"][0]["line"], 23);
    assert_eq!(shipping_function["suppressions"][0]["mutants"], 1);

    // The sandbox holds the tested projects and the build files they need, nothing else.
    let copy = sandbox(&first);
    for wanted in [
        "src/Shop/Pricing.cs",
        "tests/Shop.Tests/PricingTests.cs",
        "build/Shared.props",
        "Directory.Build.props",
        "global.json",
    ] {
        assert!(
            copy.join(wanted).exists(),
            "{wanted} missing from {}",
            copy.display()
        );
    }
    for unwanted in ["docs", "tests/Shop.Acceptance.Tests", ".git"] {
        assert!(
            !copy.join(unwanted).exists(),
            "{unwanted} copied to {}",
            copy.display()
        );
    }

    // Nothing changed: everything comes from the cache.
    let (_, again) = run(root, &["--exclude-test-project", EXCLUDE_ACCEPTANCE]);
    // Ignored mutants are never tested, so never cached.
    let total = again["functions"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|f| f["mutants"].as_array().unwrap())
        .filter(|m| m["outcome"] != "ignored")
        .count();
    assert_eq!(again["cached"], total, "{again}");

    // Below the break threshold the run fails, and says so.
    let (code, _) = run(
        root,
        &[
            "--exclude-test-project",
            EXCLUDE_ACCEPTANCE,
            "--fail-under",
            "99",
        ],
    );
    assert_eq!(code, 1);

    // Survivors are tested again on request; kills stay cached.
    let (_, rerun) = run(
        root,
        &[
            "--exclude-test-project",
            EXCLUDE_ACCEPTANCE,
            "--rerun-survivors",
        ],
    );
    let undetected = again["functions"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|f| f["mutants"].as_array().unwrap())
        .filter(|m| m["outcome"] == "survived" || m["outcome"] == "no-coverage")
        .count();
    assert!(undetected > 0);
    assert_eq!(rerun["cached"], total - undetected, "{rerun}");
    assert_eq!(
        outcome(&rerun, "Pricing.Discount", 10, "> -> >="),
        "survived"
    );

    // A shipping test changed: kills by pricing tests still hold, survivors are tested again.
    let shipping = root.join("tests/Shop.Tests/ShippingTests.cs");
    let text = std::fs::read_to_string(&shipping).unwrap();
    std::fs::write(&shipping, text + "\n// changed\n").unwrap();
    let output = dgf(root, &["--exclude-test-project", EXCLUDE_ACCEPTANCE])
        .output()
        .unwrap();
    let changed = common::report(&output);
    assert_eq!(
        mutant(
            &changed,
            "Pricing.Discount",
            10,
            "member && total > 100 -> false"
        )["cached"],
        true,
        "{changed}"
    );
    assert_eq!(
        mutant(&changed, "Pricing.IsActive", 35, "<= -> <")["cached"],
        false,
        "{changed}"
    );
    assert_eq!(
        outcome(&changed, "Pricing.IsActive", 35, "<= -> <"),
        "survived"
    );
    // They skip the tests they passed that did not change, and end the same.
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(said.contains("skip the tests they passed"), "{said}");
    assert_eq!(verdicts(&changed), verdicts(&rerun));

    // A branch that only changes a test brings back the functions it reaches.
    let listed = listing(root, &["--changes", "--base", "HEAD"]);
    let reasons: Vec<(String, String)> = listed["targets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            (
                t["name"].as_str().unwrap().to_string(),
                t["reason"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert!(
        reasons.contains(&("Pricing.Shipping".into(), "tests".into())),
        "{reasons:?}"
    );

    // --scope lines keeps only the mutants on changed lines.
    let pricing = root.join("src/Shop/Pricing.cs");
    let text = std::fs::read_to_string(&pricing).unwrap();
    let edited = text.replacen(
        "return discount > 12 ? 12 : discount;",
        "return discount > 12 ? 12 : discount; // capped",
        1,
    );
    assert_ne!(edited, text);
    std::fs::write(&pricing, edited).unwrap();
    let lines = listing(root, &["--changes", "--base", "HEAD", "--scope", "lines"]);
    let discount = lines["targets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "Pricing.Discount")
        .unwrap();
    let mutant_lines: Vec<u64> = discount["mutants"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["line"].as_u64().unwrap())
        .collect();
    assert!(
        !mutant_lines.is_empty() && mutant_lines.iter().all(|l| *l == 13),
        "{mutant_lines:?}"
    );

    // One mutant per test run, at low priority, with fewer build nodes: the
    // same verdicts as packed runs.
    let (_, alone) = run(
        root,
        &[
            "--no-cache",
            "--exclude-test-project",
            EXCLUDE_ACCEPTANCE,
            "--no-mix",
            "--low-priority",
            "--build-jobs",
            "2",
        ],
    );
    assert_eq!(outcome(&alone, "Grades.Of", 7, ">= -> >"), "killed");
    assert_eq!(
        outcome(&alone, "Pricing.Discount", 10, "> -> >="),
        "survived"
    );
    assert_eq!(
        outcome(&alone, "Pricing.Shipping", 21, "weight <= 0 -> false"),
        "killed"
    );
    // One run per mutant, a crashed one included, plus a second, longer run
    // for each that timed out (a busy machine or an endless loop).
    let tally = |name: &str| tallied(&alone, name);
    // A survivor whose value no test changed needs no run.
    let unchanged = alone["functions"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|f| f["mutants"].as_array().unwrap())
        .filter(|m| m["unchanged"] == true)
        .count() as u64;
    assert!(unchanged > 0, "{alone}");
    let tested =
        tally("killed") + tally("survived") + tally("timeout") + tally("runtimeError") - unchanged;
    let retries = alone["timings"]["retries"].as_u64().unwrap();
    // A test can pass without its mutant taking effect, in a worker that filled
    // a cached value earlier: that mutant runs once more in a fresh process.
    let runs = alone["timings"]["testRuns"].as_u64().unwrap();
    assert!(
        (tested + retries..=tested + retries + 1).contains(&runs),
        "{alone}"
    );

    // Two runs at once: a test filter, and the acceptance tests included.
    let filtered = dgf(
        root,
        &[
            "--no-cache",
            "--exclude-test-project",
            EXCLUDE_ACCEPTANCE,
            "--test-filter",
            "FullyQualifiedName~ShippingTests",
        ],
    )
    .spawn_output();
    let everything = dgf(root, &["--no-cache"]).spawn_output();
    let (filtered, everything) = (report(&filtered.wait()), report(&everything.wait()));
    assert_eq!(
        outcome(&filtered, "Pricing.Discount", 10, "> -> >="),
        "no-coverage"
    );
    assert_eq!(
        outcome(&filtered, "Pricing.Shipping", 21, "weight <= 0 -> false"),
        "killed"
    );
    assert_eq!(
        outcome(&everything, "Pricing.Discount", 10, "> -> >="),
        "killed"
    );
    assert_ne!(sandbox(&filtered), sandbox(&everything));

    // No time left: exit code 4, nothing tested, nothing lost.
    let (code, late) = run(root, &["--no-cache", "--max-minutes", "0.0001"]);
    assert_eq!(code, 4, "{late}");
    assert_eq!(late["budgetHit"], true);
    assert_eq!(tallied(&late, "untested"), total as u64, "{late}");
}

/// How many mutants have the outcome, those outside functions included.
fn tallied(report: &Value, name: &str) -> u64 {
    [&report["tally"], &report["outsideFunctions"]["tally"]]
        .iter()
        .map(|tally| tally[name].as_u64().unwrap())
        .sum()
}

/// A command started now, waited for later.
trait SpawnOutput {
    fn spawn_output(&mut self) -> Running;
}

struct Running(std::process::Child);

impl Running {
    fn wait(self) -> Output {
        self.0.wait_with_output().unwrap()
    }
}

impl SpawnOutput for Command {
    fn spawn_output(&mut self) -> Running {
        Running(
            self.stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap(),
        )
    }
}
