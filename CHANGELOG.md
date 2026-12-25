# Changelog

What each version changed for people who use `dgf`. A version is not released without a section here: CI and the release workflow check it, and the section becomes the notes of the GitHub release ([releasing](docs/releasing.md)). Links inside a section are full URLs, because the release page shows it too.

## 0.1.13

Faster:

- `dgf mutate --run` with Vitest 3 or later, and with `ng test`, where many mutants are in code that runs while modules load: a test that passed in the run without mutants and later fails with no mutant to blame no longer gives each of these mutants a run of its own with every test. Its file runs twice with no mutant on; when it fails both times, it is left out, and a note names it.
- `dgf mutate --run` with Vitest 3 or later, and with `ng test`, from 2,000 mutants on: a mutant that passed seven tests goes on to the runs that have many mutants on, where it tried all its other tests one at a time first, dozens for code that many tests reach. When a test fails in such a run, the mutants it reaches try only the tests that failed.

Fixed:

- `dgf mutate --run` with Vitest 3 or later, and with `ng test`: a mutant no longer counts as killed by a test that fails now and then as the first of its process, or that passes only after another test file ran in the same process. A test's first failure counts when it passes without the mutant and fails with it again. A test that fails when only its file runs kills nothing, and a note names it. Verdicts of such mutants no longer change from run to run.
- `dgf mutate --run` with Vitest, Jest and `ng test`: when a mutant runs alone, also one in code that runs while modules load, a failing test kills it only when the test passes without it in a new process and fails with it once more.

## 0.1.12

Faster:

- `dgf mutate --run` with Vitest 3 or later, and with Angular's `ng test`: a run takes only the tests it is for, where it ran every test of their files. A slow test no longer costs its time again for each group of mutants another test of its file covers. A test that needs an earlier one of its file is noticed, and that file runs whole. How long a test file takes to load is measured now, so time limits fit better.
- `dgf mutate --run` with Vitest 3 or later, and with `ng test`, on large test suites: the extra test runners start with one test file, where each ran every test first and was given up for good when that took over ten minutes. A run holds as many tests as its processes can do in 10 s each, where it was at most 200, so there are fewer runs.
- `dgf mutate --run` on TypeScript and JavaScript: tests that have the same name in different test files are told apart. Mutants they reach share test runs like all others, where each was taken for one reached while modules load and got loads of whole test files. Reports call such a test `tests/a.test.ts > name`.
- `dgf mutate --run`: of the mutants that need a test run of their own, the one whose tests take longest goes first. Started last, it kept the whole run waiting while the other processors had nothing to do.
- `dgf mutate --run` with Vitest 3 or later, and with `ng test`: tests that queue a mock's next value (`mockReturnValueOnce` and the like) share test runs like all others. Each took one mutant per run, with a load of its test file every time. A test without a mutant in between uses up what a mutant left in the queue.
- `dgf mutate --run` with Vitest 3 or later, and with `ng test`: mutants that are likely to survive are confirmed all at once, in one run with all of them on, where each took a load of its test files. When a test fails, the mutants it reaches go on in smaller groups or alone. Mutants in code that runs while modules load are tried all at once too, and only the test files that notice something load again to find out which mutant it was. With `ng test` and `isolate: false`, each of those took a run with every test; now the test files that load again share a process too, with all modules loaded anew each time, so a load takes a fraction of a second.
- `dgf mutate --run` on C# with xUnit v2, NUnit and MSTest: mutants in code that runs once per process (static constructors, lazy caches) are tried all at once when there are many of them. Each took a new process and every test.
- `dgf mutate --run` on Angular: a mutant that leaves out a constructor's statement no longer changes the type of a property that has none written down (`readonly page;`). The component's template then did not compile, the error named no mutant, and dgf built the tests again and again, with half of the mutants each time, to find the cause.
- `dgf mutate --run` with `ng test`, and with Vitest 3 or later and `isolate: false`: the loads that find out which of many mutants a test noticed leave out the slowest tests of a file, unless one of those noticed something. A kill is checked with the quickest test that failed.
- `dgf mutate --run` with Vitest 3 or later, and with `ng test`: a test process that a mutant's endless loop blocks ends by itself after a few seconds of processor time, and the run goes on without it. The whole run waited for its time limit, which can be more than a minute where it has many tests.
- `dgf mutate --run` with Vitest 3 or later, and with `ng test`, where hundreds of mutants are in code that runs while modules load: finding the ones a test noticed takes far fewer loads of test files. A search asks each file only about the mutants it reaches, in steps of 64, 8 and 1, and finds what all its tests noticed at once, where every round found what one test noticed.

Changed:

- `dgf mutate --run` saves results while it runs, about once a minute and after each language. A run that is stopped from outside, or a machine that restarts, loses only the last minutes: the same command goes on from there. They were saved only at the end.
- `dgf mutate --max-minutes 0` and `max_minutes = 0` mean no limit, so one run can go without the limit in dgf.toml. The run stopped at once before.
- `dgf mutate --run` tells apart how many mutants come from the cache and how many are ignored. Both counted as cached before, even with `--no-cache`.
- `dgf mutate --run` shows how many mutants are tested and how many are left, the test runs that ended and that go on, and the time: `812 of 3410 mutants tested, 2598 left; 96 test runs, 3 going on; 4:12`. It showed only the number of test runs. Where the output is no terminal, a line comes every 30 seconds instead of one for each test run.

Fixed:

- `dgf mutate --run` on TypeScript and JavaScript: a mutant in a module that a test imports as it runs (`await import(...)`, a lazy route) could survive although another test notices it. Such a module loads once for its process, in the first test that needs it, and only that test was tried. Now every test that can notice it is.
- `dgf mutate --run` with Vitest 3 or later, and with `ng test`: one test that failed in a run that confirms many survivors, by itself or because several mutants were on together, no longer gives each mutant of that run a run of its own with every test. With a large test suite that took hours.
- `dgf mutate --run` with Vitest 3 or later, and with `ng test`: a mutant no longer counts as killed because another mutant left something behind that makes a later test fail, or because a test fails now and then while the machine is busy. The first failure of a test was never checked; now the test has to pass again without the mutant.
- `dgf mutate --run`: a mutant counts as *timeout* only when it ran out of time twice. One run was enough when a processor was free meanwhile, although a test process that had just started, or a slow file, lock or database, could be the reason; such a mutant counted as detected and could hide a missing test. A new C# test process also runs one quick test without a mutant first, so that its start no longer counts against the mutants. Some *timeout* results become *survived* or *killed*.
- `dgf mutate --run` with Vitest 3 or later, and with `ng test`: a test runner that ends during a run (a mutant ended it, or the machine is short of memory) is started again. It was given up, and every run after it that found no other had to start its own. The test files that had no turn in that run get another one together; each of their mutants got a run of its own with every test.

## 0.1.11

Faster:

- `dgf mutate --run` on C#: code that runs many times in a test (loops, parsers) is tested several times faster with xUnit v2 and MSTest, because asking which mutant is on now takes about a nanosecond instead of a few hundred. The run that finds which tests reach which mutants is faster too.
- `dgf mutate --run` on C# with xUnit v2: a mutant's first test is the quick one more often. A test that has mutants already counted as half a second slower for each; now it counts as what running it again takes, fixtures included.
- `dgf mutate --run`: a mutant that loops forever is stopped in milliseconds instead of at its time limit (5 s or more), when the mutated code itself is in the loop: once a test has reached it a million times, and at least a hundred times as often as without mutants. It is a *timeout* as before. Loops that do not pass the mutated code, waits, and mutants in code that runs outside any test keep the time limit.
- `dgf mutate --run` with Vitest 3 or later: one run tries many mutants on the same test, where each mutant needed a run that loads the test file again. 27 mutants on one small test take 0.6 s where they took 6 s. A survivor still gets a run alone. Packages with a Vitest `runner` of their own, browser mode and Vitest 2 stay with one mutant per test and run.
- `dgf mutate --run`: a mutant gets its next tests as soon as a place is free. It waited until every test run of its round was done, so one test that hung held back all others until its time limit.
- `dgf mutate --run` with Vitest 3 or later: survivors are confirmed side by side, one run for many of them, where each had a run of its own after the other. Each still has its test files in processes of their own. Packages with several Vitest projects keep a run per survivor.
- `dgf mutate --run` with Vitest 3 or later: mutants in code that runs while modules load (constants, tables) go many in one run, where each needed up to three runs of its own. 21 such mutants: 2.6 s where they took 8.5 s. Angular's `ng test`, and packages with `isolate: false` or several Vitest projects, keep a run per mutant.
- `dgf mutate --run` on Angular: `ng test` also tries many mutants on a test in one run and confirms survivors side by side, each load of a test file in a process of its own. A small application with 43 mutants takes 11 s where it took 80 s. Vitest packages with `isolate: false` confirm their survivors the same way.
- `dgf mutate --run` on large solutions: choosing each mutant's next tests takes a fifth of the time. 10,000 mutants with 100 tests each: 1.1 s in the whole run where it took 5.7 s.
- `dgf mutate --run` after a change to a test file: a survivor runs only with the tests that are new or changed, where it ran with every test again. A change to a helper, a fixture or a data file of the tests still counts for all of them. A mutant whose killing test changed tries that test first. `--rerun-survivors` and `--no-cache` run every test, as before.
- `dgf mutate --run` on C#: a mutant that makes its test hang no longer holds back the mutants it shares a test run with, and runs alone while the others go on. One hung mutant among eight: 8 s where it took 13 s.
- `dgf mutate --run` on C# with xUnit v2: a test that a mutant fails is checked without the mutant in the same class and collection fixtures. They were built once more for that, which took longer than the tests where a fixture starts a host or a database.
- `dgf mutate --run` on C# with xUnit v2: where class or collection fixtures take 100 ms or more, they are built once for many mutants instead of once for each mutant of a test. 80 mutants, two broad tests and a fixture of 1 s: 2 s where it took 13 s.
- `dgf mutate --run` on C#: mutants in tables of constants (private static readonly fields of literals, and arrays and collections of them) run in warm test processes with the tests that read the field. Each needed a new process, and every test when none failed. 9 such mutants: 0.5 s where they took 5 s.
- `dgf mutate --run` on C# with several test projects: a mutant in code that runs outside any test (a static constructor, a lazy cache) starts with the test project whose tests ran that code, and the other projects do not run once a test failed.
- `dgf mutate --run` on C#: more mutants survive without a run when no test changes their value: conditions of `?:`, `&&` and `||` between simple values, and `a ?? b` that becomes `a`. The others of these run only with the tests that change their value.
- `dgf mutate --run` on C# with a test filter on categories, traits or other properties (`Category!=Slow`): the run that finds which tests reach which mutants is split over several workers, as it was only without such a filter.

Fixed:

- Commands no longer pass when they checked nothing: `dgf dup` on a path that does not exist exits with 3, `dgf coverage` with 2 when the reports have no file of this repository, and a `--coverage` file that is not a coverage report is an error (exit code 2). `dgf analyze` warns when the reports have none of the scanned files.
- Source files in UTF-16 or Latin-1 are read. They were skipped with a warning, by `dgf dup` without one. `dgf mutate` still needs UTF-8.
- `dgf analyze --coverage` and `dgf dup --coverage` match files as strictly as `dgf coverage`: a file no longer gets the coverage of another one with the same name. The report's path must end like the file's path in the repository.
- `dgf changes` no longer passes a new function above the fail limit because another function has the same name (an overload, or anonymous functions side by side). Functions that share a name are matched by their text, then their parameters, then their order.
- `dgf baseline` accepts every overload it saved, whatever other overloads stand between them. Existing baseline files work as they are.
- `dgf analyze`: JSX in `.js`, `.mjs` and `.cjs` files is read; it was a syntax error, and components could be missing from the report.
- `dgf analyze` on Rust counts each `&&` of a `let` chain (`if let Some(x) = a && b`), so some scores go up.
- Cognitive complexity in C# and TypeScript: a `?:` inside the last part of another, and a loop right after `else`, count as nested, so some scores go up.
- `dgf mutate` on C#: a mutant in a method that fills a static value on first use (`built ??= Build()`) gets the same verdict in every run. It ran only with the test that happened to ask for the value first; now it runs with every test.
- `dgf mutate` on C#: an `if` condition that becomes `false` is no longer listed as a survivor without a run when evaluating it does more than read (`if (!seen.Add(x))`) or throws in a test. It runs with its tests.
- `dgf mutate` on Microsoft.Testing.Platform projects (xUnit v3, the MSTest runner, TUnit): test filters have the whole syntax of `dotnet test --filter`. `!=`, `!~`, `&` and categories ran the wrong tests or none.
- `dgf mutate` on C# with xUnit v2: where class or collection fixtures take seconds, killed mutants are no longer reported as timeouts. The time limit now counts the fixtures, and each such mutant waited for it twice.
- `dgf hook install` and the VS Code extension work on Windows with a `dgf` from `dotnet tool install -g dgf`, and the hook with one from a tool manifest. The hook blocked every commit, and the extension did not start. Run `dgf hook install` again in repositories that have the hook.
- `dgf changes --staged`, so the hook too, works before a repository's first commit.
- HTML reports: totals fit on a phone, empty cards stay hidden, and no function name can leave a page blank. The highest score has the colour of the function's own status, the changes chart shows the biggest changes in the colours of its legend, and long mutation and changes tables show 100 rows at a time. Mutants can be searched.
- `dgf dup --format html`: a decision loaded with `--decisions` can be cleared.

## 0.1.10

Fixed:

- `dgf mutate` on C#: a mutant in code that uses a static value filled on first use (`if (cached < 0) { cached = ...; }`) is no longer listed as a survivor because an earlier test run in the same process had filled it, and its verdict no longer changes from run to run. Such mutants run in a fresh process before they count as survivors. The static has to be in the same file.
- `dgf dup` leaves out what the `exclude` list of `dgf.toml` names, as the other commands do. A folder or file given on the command line is scanned even when `exclude` covers it. A `dgf.toml` that cannot be read is now an error here too (exit code 2).
- `dgf dup`: the C# engine scans the same files as the rest, so it no longer reports code in folders that git ignores. With a `dgf` built from source, update the engine too: `dotnet tool update -g dgf-dup-cs`.
- `dgf mutate --run`: a mutant that loops forever no longer runs a last time with at least 30 s more when the machine had a processor free, since nothing had slowed it. With Vitest and short tests such a mutant takes about 13 s where it took about 50 s. On a busy machine it still gets the longer run, so a run that is only slow does not count as a timeout.

## 0.1.9

New:

- `dgf mutate --run` type-checks TypeScript mutants, and reports the ones the compiler rejects as *did not compile*, as for C#. Vitest and Jest strip types without checking them, so `{ start: 0 }` -> `{}` ran although a required property is missing, and was listed as a survivor no test can kill. Such mutants no longer count, so a score can change. The check uses the project's own TypeScript (5, 6 or 7) and `tsconfig.json`, in memory, while the tests run without mutants. A note says when mutants could not be checked.
- `dgf mutate --run` with Vitest runs only the test files that import a mutated file, directly or through other modules, where it ran every test of the package first. In a package with 151 test files, mutating a file that one of them imports takes 4 s where it took 42 s. Test files whose imports cannot be told run as well (an import with a computed path, say), and every test runs when a setup file imports a mutated file or no test file does. A note says how many ran.

Fixed:

- `dgf mutate` on Angular: the options of a signal `input()`, `model()` or `output()` and the arguments of a query (`viewChild`, `contentChildren`) are no longer mutated. Angular reads them as written, and a mutant there stopped the build.
- `dgf mutate` on Angular: one mutant that Angular's own build refuses no longer ends the run with nothing tested. The errors of `ng test`'s build (a template that no longer fits a type a mutant changed, `NG1010`, syntax the bundler does not take) are read like a compiler's: the mutants behind them are marked *did not compile* and the others are tested. In a workspace with several projects, a project whose build failed is no longer passed over in silence.
- `dgf changes`, `dgf mutate --changes`, `dgf outline --changes` and `dgf coverage --changes`: a branch whose work arrived through merges (an integration branch that pull requests are merged into, or a branch compared with an older commit of itself) is no longer reported as `0 changed source files`. Only the files that came in when the branch merged its base again are left out.
- `dgf mutate` on TypeScript: a mutant in a condition that narrows a type (`read && read !== 'failed' ? read : null`) no longer changes the type its function returns, so it is tested instead of stopping the Angular build or costing a search by builds. On a file where that search took 28 builds, the build now passes the first time.
- `dgf mutate` with Vitest and `ng test`: a test run's time limit counts every test of the test files it runs, not only the tests it is for. In a large test file almost half of the runs hit the limit and ran again.
- `dgf dup --changes`: when changed files are test code, which is not scanned without `--tests`, the scope line says so and how many. A branch that only changed tests no longer reads as having no copies.
- `dgf mutate` on TypeScript: a run that was cut off, by its time limit or by `--max-minutes`, no longer turns a killed mutant into a survivor. This could happen to a mutant reached while modules load (a module-level constant), whose verdict then depended on the load of the machine. When the budget ends in the middle of its runs, the mutant is listed as not tested.
- `dgf mutate` on TypeScript: a mutant is a survivor only when every test file that loads it reported its tests, and the tests finished. A test whose process went away in the middle no longer counts as passed, and a mutant that stops a test file from loading is a *runtime error* also when another test file passes.
- `dgf mutate --run`: the debug log (`dgf-mutate.log`) has a line for every survivor the run found: where it is, the tests that ran with it and passed, and any test that reaches it and did not run.
- `serde_json`, which reads and writes `dgf`'s JSON, is updated to 1.0.157 for three security advisories: [RUSTSEC-2026-0649](https://rustsec.org/advisories/RUSTSEC-2026-0649), [0650](https://rustsec.org/advisories/RUSTSEC-2026-0650) and [0659](https://rustsec.org/advisories/RUSTSEC-2026-0659).

## 0.1.8

Nothing changes in what `dgf` does: this version is 0.1.7 with release notes.

- Every release now has notes. They are in `CHANGELOG.md` and on the release's page on GitHub, and a version without them is not released.

## 0.1.7

New:

- `dgf outline <files, folders or globs>` prints every type and member of a file with its lines and signature, without the bodies. `--changes` takes the files the branch changed, `--match` and `--public` narrow the list.
- `dgf show FILE:Name`, `FILE:Type.Member`, `FILE:LINE` or `FILE:FROM-TO` prints that code with line numbers. A bare name is looked for under `--in`; `--signature` prints only the first line and the comment above it.
- `dgf refs <names> --in <dir>` lists every line that uses a name, with the declaration it is in: declarations first, tests last. It goes by the name in the syntax tree, so comments and strings are not matched.
- `dgf coverage <reports>` prints line and branch coverage per file, the lines that never ran and the lines that ran with only some of their branches. `--changes` covers only what the branch changed, `--floor 90` exits with code 1 below 90%, `--functions` adds a row per function.
- `dgf skill install --workflow` adds four stage skills (`dgf-spec`, `dgf-build`, `dgf-clean`, `dgf-harden`) that take a piece of work from a request to hardened tests. `dgf skill show <name>` prints one.

The four lookup commands read the source files as they are, with no build and no index. Each takes many targets in one call and says what it left out.

Fixed:

- `dgf mutate` on TypeScript: a mutant of a chained `a ?? b ?? c` no longer stops the build. JavaScript does not allow `??` beside `&&` or `||` without parentheses, so the mutant now has them.
