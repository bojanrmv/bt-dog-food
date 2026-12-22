//! Times `dgf mutate --run` on small samples, for one or more dgf binaries:
//!
//! ```text
//! cargo bench -p dog-food-cli --bench mutate -- [--dgf old.exe]... [--runs N] [sample]...
//! ```
//!
//! The binary of this checkout always runs, last. The binaries take turns, so
//! a machine that gets busier slows all of them, and each has a repository and
//! a sandbox of its own. The first round fills the sandboxes and is not
//! counted. A sample with an `edited` test file is run with the cache of its
//! run before, after a change to that file; the others run without a cache.
//! Compare the times only where the verdicts are the same: a
//! difference is listed. Needs git, a .NET 10 SDK, node and npm.

#[path = "../tests/common/mod.rs"]
#[allow(dead_code)]
mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

const ROOT: &str = env!("CARGO_MANIFEST_DIR");
const NPM: &str = if cfg!(windows) { "npm.cmd" } else { "npm" };

/// A file to mutate, and what its runs spend their time on.
struct Sample {
    name: &'static str,
    repository: &'static str,
    file: &'static str,
    /// The test file that changes before each run, which uses the cache.
    edited: Option<&'static str>,
    about: &'static str,
}

const SAMPLES: [Sample; 12] = [
    Sample {
        name: "hot",
        repository: "dotnet",
        file: "src/Work/Hot.cs",
        edited: None,
        about: "C#, switches hit in loops",
    },
    Sample {
        name: "fixture",
        repository: "dotnet",
        file: "src/Work/Rates.cs",
        edited: None,
        about: "C#, a class fixture that takes 0.4 s",
    },
    Sample {
        name: "static",
        repository: "dotnet",
        file: "src/Work/Table.cs",
        edited: None,
        about: "C#, tables built once per process",
    },
    Sample {
        name: "choice",
        repository: "dotnet",
        file: "src/Work/Fee.cs",
        edited: None,
        about: "C#, a quick test and slow ones reach the same code",
    },
    Sample {
        name: "endless",
        repository: "dotnet",
        file: "src/Work/Endless.cs",
        edited: None,
        about: "C#, a loop that never ends",
    },
    Sample {
        name: "stall",
        repository: "dotnet",
        file: "src/Work/Stall.cs",
        edited: None,
        about: "C#, one test that waits forever next to slow ones",
    },
    Sample {
        name: "vitest",
        repository: "vitest",
        file: "src/price.ts",
        edited: None,
        about: "TypeScript, many mutants on one test",
    },
    Sample {
        name: "endless-vitest",
        repository: "vitest",
        file: "src/endless.ts",
        edited: None,
        about: "TypeScript, a loop that never ends",
    },
    Sample {
        name: "survivors-vitest",
        repository: "vitest",
        file: "src/order.ts",
        edited: None,
        about: "TypeScript, mutants that all survive",
    },
    Sample {
        name: "modules-vitest",
        repository: "vitest",
        file: "src/limits.ts",
        edited: None,
        about: "TypeScript, values worked out while the module loads",
    },
    Sample {
        name: "edited",
        repository: "dotnet",
        file: "src/Work/Quote.cs",
        edited: Some("tests/Work.Tests/QuoteTests.cs"),
        about: "C#, again after a change to one of two test files",
    },
    Sample {
        name: "edited-vitest",
        repository: "vitest",
        file: "src/order.ts",
        edited: Some("tests/order.test.ts"),
        about: "TypeScript, again after a change to one of two test files",
    },
];

/// One run: milliseconds per phase, test runs, and every mutant's outcome.
struct Run {
    build: u64,
    baseline: u64,
    mutants: u64,
    test_runs: u64,
    verdicts: BTreeMap<String, String>,
}

struct Args {
    binaries: Vec<PathBuf>,
    runs: usize,
    samples: Vec<&'static Sample>,
}

fn args() -> Args {
    let mut binaries = Vec::new();
    let mut runs = 3;
    let mut names = Vec::new();
    let mut given = std::env::args().skip(1);
    while let Some(arg) = given.next() {
        match arg.as_str() {
            // cargo adds it to what a bench is given.
            "--bench" => {}
            "--dgf" => binaries.push(PathBuf::from(given.next().expect("--dgf <binary>"))),
            "--runs" => {
                let count = given.next().and_then(|n| n.parse().ok());
                runs = count.expect("--runs <number>");
            }
            _ => names.push(arg),
        }
    }
    let unknown = names.iter().find(|n| SAMPLES.iter().all(|s| s.name != **n));
    assert!(unknown.is_none(), "no sample {unknown:?}");
    binaries.push(PathBuf::from(env!("CARGO_BIN_EXE_dgf")));
    let chosen = |s: &&Sample| names.is_empty() || names.iter().any(|n| n == s.name);
    Args {
        binaries,
        runs,
        samples: SAMPLES.iter().filter(chosen).collect(),
    }
}

/// A repository of its own for binary `index`, with its packages installed.
fn repository(sample: &Sample, index: usize) -> PathBuf {
    let source = Path::new(ROOT)
        .join("benches/samples")
        .join(sample.repository);
    let name = format!("bench-{}-{index}", sample.repository);
    let dir = common::repository_of(&source.to_string_lossy(), &name);
    if sample.repository == "vitest" {
        // The versions the end-to-end tests use.
        for file in [
            "package.json",
            "package-lock.json",
            "tsconfig.json",
            ".gitignore",
        ] {
            std::fs::copy(
                Path::new(ROOT).join("tests/e2e/vitest").join(file),
                dir.join(file),
            )
            .unwrap();
        }
        if !dir.join("node_modules/vitest").exists() {
            let status = Command::new(NPM)
                .args([
                    "ci",
                    "--ignore-scripts",
                    "--no-audit",
                    "--no-fund",
                    "--silent",
                ])
                .current_dir(&dir)
                .status();
            assert!(status.is_ok_and(|s| s.success()), "npm ci failed");
        }
    }
    dir
}

/// A change to a test file that leaves its tests as they are.
fn edit(file: &Path) {
    let text = std::fs::read_to_string(file).unwrap();
    std::fs::write(file, text + "// edited\n").unwrap();
}

fn run(binary: &Path, repo: &Path, sample: &Sample) -> Run {
    if let Some(edited) = sample.edited {
        edit(&repo.join(edited));
    }
    let output = Command::new(binary)
        .args(["mutate", sample.file, "--run", "--min-complexity", "1"])
        .args(sample.edited.is_none().then_some("--no-cache"))
        .args(["--format", "json"])
        .current_dir(repo)
        .output()
        .unwrap_or_else(|err| panic!("{}: {err}", binary.display()));
    let report = common::report(&output);
    let time = |name: &str| report["timings"][name].as_u64().unwrap_or(0);
    Run {
        build: time("buildMs"),
        baseline: time("baselineMs"),
        mutants: time("mutantsMs"),
        test_runs: time("testRuns"),
        verdicts: verdicts(&report),
    }
}

fn verdicts(report: &Value) -> BTreeMap<String, String> {
    let functions = report["functions"].as_array().into_iter().flatten();
    functions
        .flat_map(|f| f["mutants"].as_array().into_iter().flatten())
        .map(|m| {
            let at = &m["mutant"];
            let change = format!(
                "{}:{} {} -> {}",
                at["line"], at["column"], at["original"], at["replacement"]
            );
            (change, m["outcome"].as_str().unwrap_or("untested").into())
        })
        .collect()
}

/// The middle value, and the lowest, in seconds.
fn times(runs: &[Run], of: impl Fn(&Run) -> u64) -> String {
    let mut all: Vec<u64> = runs.iter().map(of).collect();
    all.sort_unstable();
    let seconds = |ms: u64| ms as f64 / 1000.0;
    format!(
        "{:.2} ({:.2})",
        seconds(all[all.len() / 2]),
        seconds(all[0])
    )
}

/// Mutants whose outcome is not the same in every run of every binary.
fn differences(all: &[Vec<Run>]) -> Vec<String> {
    let mut seen: BTreeMap<&String, Vec<Vec<&str>>> = BTreeMap::new();
    for (index, runs) in all.iter().enumerate() {
        for (change, outcome) in runs.iter().flat_map(|r| &r.verdicts) {
            let of = seen
                .entry(change)
                .or_insert_with(|| vec![Vec::new(); all.len()]);
            if !of[index].contains(&outcome.as_str()) {
                of[index].push(outcome);
            }
        }
    }
    let differs = |of: &Vec<Vec<&str>>| of.iter().any(|o| o.len() != 1 || *o != of[0]);
    seen.iter()
        .filter(|(_, of)| differs(of))
        .map(|(change, of)| format!("{change}: {of:?}"))
        .collect()
}

/// Every binary's runs of `sample`. The binaries take turns, so what else the
/// machine does slows them all; the first round, which fills caches, is dropped.
fn measure(sample: &Sample, args: &Args) -> Vec<Vec<Run>> {
    let repos: Vec<PathBuf> = (0..args.binaries.len())
        .map(|index| repository(sample, index))
        .collect();
    let mut all: Vec<Vec<Run>> = args.binaries.iter().map(|_| Vec::new()).collect();
    for round in 0..=args.runs {
        for (index, binary) in args.binaries.iter().enumerate() {
            let run = run(binary, &repos[index], sample);
            if round > 0 {
                all[index].push(run);
            }
        }
    }
    all
}

fn print(binaries: &[PathBuf], all: &[Vec<Run>]) {
    for (binary, runs) in binaries.iter().zip(all) {
        println!(
            "  mutants {:<14} baseline {:<14} build {:<14} {:>3} test runs, {} mutants  {}",
            times(runs, |r| r.mutants),
            times(runs, |r| r.baseline),
            times(runs, |r| r.build),
            runs[0].test_runs,
            runs[0].verdicts.len(),
            binary.display()
        );
    }
    let differences = differences(all);
    for difference in &differences {
        println!("  verdict differs: {difference}");
    }
    if differences.is_empty() {
        println!("  the same verdicts in every run");
    }
}

fn main() {
    let args = args();
    println!("seconds: median (lowest) of {} runs", args.runs);
    for sample in &args.samples {
        let all = measure(sample, &args);
        println!("\n{}: {}", sample.name, sample.about);
        print(&args.binaries, &all);
    }
}
