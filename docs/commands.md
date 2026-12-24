# Command reference

Every `dgf` command and option, and how they combine. `dgf <command> --help` prints the same options from the program itself.

- [How options combine](#how-options-combine)
- [`dgf analyze`](#dgf-analyze): score every function
- [`dgf changes`](#dgf-changes): only what your branch changed
- [`dgf baseline`](#dgf-baseline): accept today's problems, fail only on new ones
- [`dgf history`](#dgf-history): trends from saved runs
- [`dgf mutate`](#dgf-mutate): mutation testing
- [`dgf duplication`](#dgf-duplication): code that can be united
- [`dgf outline`, `dgf show`, `dgf refs`](#looking-code-up-dgf-outline-dgf-show-dgf-refs): look code up without reading whole files
- [`dgf coverage`](#dgf-coverage): line and branch coverage per file
- [`dgf init`](#dgf-init), [`dgf hook`](#dgf-hook), [`dgf skill`](#dgf-skill), [`dgf vscode`](#dgf-vscode): setup
- [Output formats](#output-formats), [exit codes](#exit-codes)

## How options combine

- **Every option can be combined with every other option of the same command**, in any order. The exceptions are named under each command (for example, `--scope lines` for `mutate` only means something with `--changes`).
- **Command line, then `dgf.toml`, then the default.** An option given on the command line wins over the same setting in `dgf.toml`, which wins over the built-in default. `--no-config` ignores `dgf.toml` entirely.
- **Lists add up.** `--exclude` adds to the `exclude` list in `dgf.toml`, and can be repeated. `--warn` and `--fail` replace the global limits from `dgf.toml` for this run; `[[limits.overrides]]` still apply to the paths they match (`--no-config` drops them).
- **Paths** on the command line are relative to the current folder; paths in `dgf.toml` are relative to the file. `dgf` finds `dgf.toml` in the current folder or the nearest parent.
- **Always skipped:** generated `*.d.ts`, `*.g.cs` and `*.Designer.cs` files. When walking folders (`analyze`, `baseline`), also hidden files and folders, and files ignored by `.gitignore` or `.ignore`, also outside a git repository.
- **Output:** every report command takes `--format <FORMAT>` and `-o, --output <FILE>`. Without `-o`, the report goes to the terminal; with it, to the file, and a one-line note to the terminal.
- **Progress:** while a command works, the terminal shows each step, what it found and how long it took, with a clock on the step under way (`finding copies: 236 groups in 2039 files (3.1 s)`). It goes to stderr and only to a terminal, so piped, in CI or run by an agent, the output is the report alone. `DGF_PROGRESS=0` turns it off; `DGF_PROGRESS=1` also prints the finished steps when the output is not a terminal, for example in a CI log. `dgf mutate --run` reports its runs this way as well.

## Common options

These appear on `analyze`, `changes`, `baseline` and `mutate` (`baseline` writes a file instead of a report, so it has no `--format` or `-o`). For `dgf changes`, `--warn` and `--fail` default to `[changes] warn` and `fail`, then `[limits]`.

| Option | Meaning | Default |
| --- | --- | --- |
| `--warn <N>` | Functions above this cyclomatic complexity are flagged `warn` | `warn` in `dgf.toml`, else 10 |
| `--fail <N>` (also `--threshold`) | Functions above this make the run exit with code 1 | `fail` in `dgf.toml`, else no fail limit |
| `--exclude <PATTERN>` | Skip files or folders, `.gitignore` syntax; repeatable | none beyond `dgf.toml` |
| `--no-config` | Ignore `dgf.toml` | off |
| `--format <FORMAT>` | Report format, see [Output formats](#output-formats) | `table` |
| `-o, --output <FILE>` | Write the report to a file | the terminal |

## `dgf analyze`

Scores every function in the given files and folders, worst first.

```
dgf analyze [OPTIONS] [PATHS]...
```

| Option | Meaning | Default |
| --- | --- | --- |
| `[PATHS]...` | Files or folders to analyze | `.` |
| `--top <N>` | Rows in the table, Markdown and agent output; 0 = all | `top` in `dgf.toml`, else 20 |
| `--coverage <PATH>` | A coverage report (Cobertura, OpenCover or LCOV) or a folder with reports; adds coverage and CRAP per function; repeatable | `[coverage] paths` in `dgf.toml` |
| `--no-baseline` | Do not apply `.dgf/baseline.json`; functions it accepted count again | baseline applied |
| `--save-history` | Also save this run as a snapshot for `dgf history` | off |
| plus the [common options](#common-options) | | |

Formats: `table`, `json`, `markdown`, `html`, `sarif`, `agent`.

```powershell
dgf analyze                                          # this folder, top 20 by complexity
dgf analyze src tests/Shop.Tests                     # several folders
dgf analyze src/Orders/OrderService.cs               # one file
dgf analyze --top 0                                  # every function
dgf analyze --exclude "**/Migrations/" --exclude "dist/"
dgf analyze --warn 8 --fail 15                       # stricter or looser than dgf.toml for this run
dgf analyze --no-config --warn 10                    # ignore dgf.toml entirely
dgf analyze --coverage TestResults                   # add CRAP: complex and untested first
dgf analyze --coverage TestResults --coverage web/coverage/lcov.info   # C# and TypeScript reports together
dgf analyze --no-baseline                            # see what the baseline hides
dgf analyze --save-history                           # also keep a snapshot for trends
dgf analyze --format html -o dgf-report.html         # charts in the browser
dgf analyze --format markdown >> "$GITHUB_STEP_SUMMARY"   # CI job summary
dgf analyze --format sarif -o dgf.sarif              # GitHub code scanning
dgf analyze --format json -o dgf.json                # for other tools
dgf analyze --format agent                           # for an AI assistant
dgf analyze src --coverage TestResults --fail 15 --format html -o report.html   # all at once
```

## `dgf changes`

Compares the functions your branch and uncommitted edits touched with the same functions on a base branch: new, worse, better, same, removed. Needs a git repository.

```
dgf changes [OPTIONS]
```

| Option | Meaning | Default |
| --- | --- | --- |
| `--base <REF>` | Branch or commit to compare with | `[changes] base` in `dgf.toml`, else `main`, else `master` |
| `--staged` | Compare only what is staged for the next commit, with `HEAD` (the pre-commit hook uses this) | off |
| `--scope lines` | Report functions that contain a changed line | default |
| `--scope files` | Report every function in a changed file | |
| `--fail-on new-or-worse` | Only new functions and functions whose score went up can fail the run | default |
| `--fail-on touched` | Every reported function above `--fail` fails the run, changed score or not | |
| plus the [common options](#common-options) | | |

Formats: `table`, `json`, `markdown`, `html`, `sarif`, `agent`.

Changed is everything between the merge base and the working tree, including what other branches and pull requests merged in brought. Only the files that came in when the branch merged its base again (`main` merged into the branch after the `--base` commit) are left out, with a warning that counts them. The base here is `--base`, `[changes] base`, `main` or `master`.

```powershell
dgf changes                                         # branch + uncommitted edits vs main
dgf changes --base develop
dgf changes --base origin/main                      # in CI, after fetching the base
dgf changes --base HEAD~3                           # the last three commits
dgf changes --staged                                # exactly what you are about to commit
dgf changes --scope files                           # every function in each changed file
dgf changes --fail-on touched --fail 10             # touching a complex function is enough to fail
dgf changes --format html -o dgf-changes.html       # before/after chart
dgf changes --base "origin/$GITHUB_BASE_REF" --format markdown >> "$GITHUB_STEP_SUMMARY"
dgf changes --format agent                          # what an AI assistant has to fix before finishing
```

## `dgf baseline`

Records every function that is above the limits today in `.dgf/baseline.json`. Later `analyze` runs report those functions as `ignored` until their score goes up, so only new problems fail. `dgf changes` does not read the baseline: an accepted function keeps its real status there, and `--fail-on touched` can fail it. Commit the file.

```
dgf baseline [OPTIONS] [PATHS]...
```

| Option | Meaning | Default |
| --- | --- | --- |
| `[PATHS]...` | Files or folders to record | `.` |
| `--file <FILE>` | Where to write the baseline. `analyze` reads only `.dgf/baseline.json` next to `dgf.toml`, so a file written elsewhere is not applied | `.dgf/baseline.json` next to `dgf.toml` |
| `--warn`, `--fail`, `--exclude`, `--no-config` | As in the [common options](#common-options) | |

```powershell
dgf baseline                         # accept today's state
dgf baseline --warn 15               # accept only what is above 15 (a lower fail in dgf.toml still counts)
dgf analyze                          # accepted functions show as "ignored"
dgf analyze --no-baseline            # everything, as if there were no baseline
```

To excuse one function for good instead, put `// dgf-ignore: <reason>` on the line above it.

## `dgf history`

Shows the snapshots saved with `dgf analyze --save-history`: how totals moved, and which functions moved most.

```
dgf history [OPTIONS]
```

| Option | Meaning | Default |
| --- | --- | --- |
| `--dir <DIR>` | Folder with the snapshots | `[history] dir` in `dgf.toml`, else `.dgf/history` |
| `--top <N>` | Movers listed in the table, Markdown and agent output; 0 = all | `top` in `dgf.toml`, else 20 |
| `--no-config`, `--format`, `-o` | As in the [common options](#common-options) | |

Formats: `table`, `json`, `markdown`, `html`, `agent` (not `sarif`).

```powershell
dgf analyze --save-history                         # once per merge, release or week
dgf history
dgf history --top 0
dgf history --format html -o dgf-history.html      # trend lines
```

## `dgf mutate`

Mutation testing: changes the code on purpose (`>` becomes `>=`, a condition becomes `false`) and checks that a test fails. Without `--run` it only chooses functions and lists their mutants, which takes a second. With `--run` it builds and tests them. C#, TypeScript and JavaScript are run; Rust mutants are listed only. The full guide is [mutation/](mutation/README.md).

```
dgf mutate [OPTIONS] [PATHS]...
```

**Choosing what to mutate**

| Option | Meaning | Default |
| --- | --- | --- |
| `[PATHS]...` | Files or folders (not used with `--changes`) | `.` |
| `--changes` | Only functions this branch and its uncommitted edits changed, plus functions whose tests changed | off |
| `--base <REF>` | Base for `--changes` | as for `dgf changes` |
| `--scope functions` | With `--changes`: every mutant of a changed function | default |
| `--scope lines` | With `--changes`: only mutants on changed lines | |
| `--min-complexity <N>` | Only functions at least this complex | 1 |
| `--level basic\|standard\|advanced` | How many kinds of mutation | `level` in `dgf.toml`, else `standard` |
| `--show` | List every mutant, not only the count per function | off |
| `--exclude`, `--warn`, `--fail`, `--no-config` | As in the [common options](#common-options); `[mutate] exclude` in `dgf.toml` also applies | |

**Running** (these need `--run`)

| Option | Meaning | Default |
| --- | --- | --- |
| `--run` | Build and test the mutants | off |
| `--test-filter <FILTER>` | `dotnet test --filter` for the runs: `"FILTER"` for every test project, `"Project.Tests:FILTER"` for one; repeatable; replaces `test_filter` in `dgf.toml` | all tests |
| `--exclude-test-project <GLOB>` | Leave out test projects matching this glob; repeatable | none |
| `--jobs <N>` | Test runs at the same time | `jobs` in `dgf.toml`, else CPU cores − 1 |
| `--build-jobs <N>` | Projects `dotnet build` builds at the same time (`-m:N`) | all cores |
| `--low-priority` | Run dgf, its builds and tests below normal priority | off |
| `--max-minutes <N>` | Stop after this long, keep what was tested, exit with code 4; 0 is no limit | `max_minutes` in dgf.toml, else no limit |
| `--fail-under <PERCENT>` (also `--break-at`) | Exit with code 1 when the mutation score is lower | `thresholds.break` in `dgf.toml` |
| `--timeout-factor <N>`, `--timeout-ms <MS>` | A test run counts as hanging after (startup + its tests' time) × N + MS | 1.5 and 5000 |
| `--sandbox closure\|full` | Copy only the projects the tests need, or the whole repository | `closure` |
| `--no-mix` | One mutant per test run instead of packing several | packing on |
| `--rerun-survivors` | Test survivors again even if nothing changed; kills still come from the cache, and so do survivors already tested again against the same tests | off |
| `--cached` | With `--run`: report the cached results only and test nothing, such as to render another format of the last run; mutants without a cached result are listed as not in the cache | off |
| `--neighbours` | With `--changes`: also mutate the lines of other functions (same language, not tests) that hold a string key of a changed function, such as `"MemberPlanId"` or a constant holding it; their survivors are listed under "next to your change" and left out of the score and exit code | off |
| `--no-cache` | Test everything again, ignoring cached results | cache on |

Formats: without `--run`, `table`, `json`, `agent`; with `--run`, `table`, `json`, `html`, `agent`, `mutation-report`.

```powershell
# List only: which functions, how many mutants (a second, nothing is built)
dgf mutate src/Orders
dgf mutate --changes                                  # what this branch changed
dgf mutate --changes --show                           # every mutant, before and after
dgf mutate --min-complexity 5 --level advanced

# Run: build, test, score
dgf mutate --changes --run                            # the everyday use
dgf mutate --changes --scope lines --run              # only mutants on lines you changed
dgf mutate src/Orders --run --format html -o mutation.html
dgf mutate --run --test-filter "Shop.Tests:FullyQualifiedName~Pricing" --exclude-test-project "**/*.Acceptance.Tests.csproj"
dgf mutate --changes --run --max-minutes 30 --jobs 2 --low-priority   # on a shared or busy machine
dgf mutate --changes --run --fail-under 70            # gate: exit 1 below 70%
dgf mutate --changes --run --format agent             # survivors and how to kill them, for an AI assistant
dgf mutate --changes --run --rerun-survivors          # after adding tests
dgf mutate --run --no-cache                           # everything again
dgf mutate --run --format mutation-report -o mutation.json   # mutation-testing-elements JSON
```

Turning single mutants off is done in code: `// dgf-disable-once <mutator>: <reason>`, `// dgf-disable-next-line`, `// dgf-disable` ... `// dgf-restore` (see [turning mutants off](mutation/turning-off.md)).

## `dgf duplication`

Code that can be united: copies, near misses, reordered or interleaved statements, long expressions copied into different statements, and C# that does the same thing written differently and repeated queries. `dgf dup` is short for it, and `dgf-dup` is the same tool on its own. It reads the coverage reports `dgf.toml` names, to give each group a CRAP score.

```powershell
dgf dup                                   # the current folder: the groups that save most first (riskiest first when dgf.toml names coverage)
dgf dup --coverage TestResults            # with CRAP scores, the riskiest first (--rank saves|risk)
dgf dup --confirm                         # C# rewrites, each confirmed by running it on generated inputs
dgf dup --changes --fail-on-copies        # a PR gate: exit 1 when the branch adds a copy
dgf dup --format html -o dup.html         # the review dashboard
```

| Option | Meaning | Default |
| --- | --- | --- |
| `[PATHS]...` | Files or folders to scan, without what `.gitignore` and the `exclude` list of `dgf.toml` name; a path given here is scanned even when `exclude` covers it | `.` |
| `--min-tokens <N>`, `--min-lines <N>` | The fewest tokens and lines a copy has | 50, 5 |
| `--tests` | Scan test code too | off |
| `--top <N>` | Groups to show; 0 = all | 20 |
| `--fail-above <PERCENT>` | Exit with code 1 when duplicated lines are above this share of all lines | none |
| `--changes` | Only findings with a copy in what this branch changed | off |
| `--base <BRANCH>` | With `--changes`: the branch to compare with | `main`, else `master` |
| `--fail-on-copies` | With `--changes`: exit with code 1 when the branch added a copy | off |
| `--no-semantic` | Do not run the C# engine | it runs when there is C# to scan, except with `--changes` |
| `--semantic` | Require the C# engine, and fail if it cannot run | off |
| `--semantic-engine <PATH>` | The C# engine to run; implies `--semantic` | see [the C# engine](duplication/csharp.md) |
| `--confirm` | Run each group of methods said to do the same thing on generated inputs; implies `--semantic` | off |
| `--decisions <FILE>` | Review decisions saved from the HTML report; groups marked intentional or a false positive are left out | none |
| `--coverage <PATH>...` | Coverage reports; each group gets the CRAP score of its riskiest copy | `[coverage] paths` in `dgf.toml` |
| `--rank <saves\|risk>` | How to order the groups | `risk` with coverage, else `saves` |
| `--format <FORMAT>`, `-o, --output <FILE>` | `table`, `agent`, `json` or `html`, and where to write it | `table`, the terminal |

All of it is explained in [duplication/](duplication/README.md).

## Looking code up: `dgf outline`, `dgf show`, `dgf refs`

Three commands that answer "what is in this file", "show me that function" and "who uses this name" in one call, for an AI assistant or a person. They read the files as they are now: no build, no index, so they work in any checkout or worktree. Each takes many targets at once, prints plain text with the line number on every row, and stops at `--max-lines` rows with a line that says what it left out.

```powershell
dgf outline src/Orders/OrderHandler.cs web/src/app/cart      # types and members, one line each, no bodies
dgf outline --changes                                         # the files this branch changed
dgf outline "src/**/*Handler.cs" --public --match "Handle"   # a glob, without private members, only matching ones
dgf show src/Cart.cs:Total web/price.ts:120 src/Item.cs:1-40 # a declaration by name, the one around a line, a range
dgf show Cart.Total --in src                                  # by name, wherever it is declared
dgf show src/Cart.cs:Total --signature                        # its first line and the comment above it
dgf refs PricingOptions Cart.Total --in src                   # every line that uses the name, with the declaration around it
```

`dgf outline` prints, per file, every namespace, type and member as `<first line>-<last line>  <signature>`, indented under what it is in. Bodies are left out, so functions inside functions are not listed.

`dgf show` prints code with `<line number><tab>` in front of each line. `FILE:Name` gives every declaration of that name in the file (all overloads), `FILE:Type.Member` only the one in that type, `FILE:LINE` the member around the line. A target that names nothing gets a line of its own with the nearest names, and the others still print.

`dgf refs` goes by the name alone, from the syntax tree: comments and strings are not matched, and a different declaration with the same name is listed too. Each row is the line number, `def` when the name is declared there, the declaration the line is in, and the line itself; files that declare the name come first and test files last.

| Option | On | Meaning | Default |
| --- | --- | --- | --- |
| `--max-lines <N>` | all | Rows or lines of code to print, shared between the targets; 0 = no limit | 200, 400 for `show` |
| `--exclude <PATTERN>`, `--no-config` | all | As for the other commands; a file named outright is always read | |
| `--changes`, `--base <REF>` | `outline` | The source files the branch and its uncommitted edits changed | off; base as for `dgf changes` |
| `--match <REGEX>` | `outline` | Only declarations whose signature matches, with the types they are in | all |
| `--public` | `outline` | Leave out private declarations (C#: `private` or no modifier in a class; TypeScript: `private`, `#name`, or not exported; Rust: no `pub`) | off |
| `--in <DIR>` | `show`, `refs` | Where a name is looked for | `.` |
| `--signature` | `show` | Only the first line of each declaration and the comment above it | off |
| `--context <N>` | `show` | Lines to add before and after | 0 |

They exit with 0 when at least one target was found, else 1.

## `dgf coverage`

Line and branch coverage per file, read from the reports your tests already write (Cobertura, OpenCover, LCOV): the numbers, the lines that never ran, and the lines that ran with only some of their branches.

```powershell
dgf coverage TestResults --changes --floor 90     # the files this branch changed; exit 1 when one is below 90%
dgf coverage coverage/lcov.info --functions       # every source file in the report, with a row per function
```

```
coverage: 2 changed source files against main (1a2b3c4) (1 changed test files left out), 1 reports
  line%  branch%  file
   83.3     50.0  src/Cart.cs  BELOW 90
                    not run: 17
                    branches partly taken: 15 (1/2)
      -        -  src/Shipping.cs  not in the reports  BELOW 90
total: 83.3% of lines (5/6), 50.0% of branches (1/2); 1 files with functions are not in the reports (no test ran them, or their project was not measured) and are not counted
floor 90: fail, 2 files are below it on lines or branches
```

| Option | Meaning | Default |
| --- | --- | --- |
| `[REPORTS]...` | Coverage reports or folders to search for them | `[coverage] paths` in `dgf.toml` |
| `--changes`, `--base <REF>` | Only the source files the branch and its uncommitted edits changed | every source file the reports have |
| `--floor <PERCENT>` | Exit with code 1 when a file is below this on lines or on branches | no floor |
| `--functions` | Also a row per function | off |
| `--max-lines <N>` | Files to list, the worst covered first; 0 = all | 200 |

Test code is left out, and so is what the `exclude` list of `dgf.toml` names. A changed file with functions that no report has counts as below the floor; a file without functions (an interface, a list of constants) does not. A file is matched to a report entry by its path, not by its name alone, so `src/Program.cs` is never read as `tests/Program.cs`. Branch counts are the report's own: a C# report counts the branches the compiler makes for `await`, `using` and `?.` as well.

## `dgf init`

Writes a commented `dgf.toml` in the current folder with the common settings explained; `crap_warn`, `crap_fail` and `[changes] warn` are in [configuration](configuration.md). It refuses to overwrite an existing one.

```powershell
dgf init
```

## `dgf hook`

```powershell
dgf hook install            # .git/hooks/pre-commit runs `dgf changes --staged` (honors core.hooksPath)
dgf hook install --force    # replace a pre-commit hook dgf did not write
dgf hook uninstall          # remove the hook dgf wrote
```

The hook blocks a commit that adds a function above the `fail` limit or makes one worse. `git commit --no-verify` skips it once.

## `dgf skill`

The Claude Code skill teaches the agent to run `dgf` and act on what it reports.

```powershell
dgf skill install           # .claude/skills/dog-food/SKILL.md in this repository
dgf skill install --global  # ~/.claude/skills, for every project of this user
dgf skill install --workflow  # also the four stages of a piece of work
dgf skill show              # print it; `dgf skill show dgf-clean` prints a stage
```

`--workflow` adds [four skills](integrations.md#workflow-skills) that take a piece of work from a request to hardened tests: `dgf-spec`, `dgf-build`, `dgf-clean` and `dgf-harden`.

## `dgf vscode`

The [VS Code extension](integrations.md#vs-code) is built into `dgf`.

```powershell
dgf vscode                  # write it as a .vsix file in the temp folder
dgf vscode -o dog-food.vsix # or to a file you name
```

It prints the `code --install-extension` command that installs the file. `dgf` does not run it: installing is left to you.

## Output formats

| Format | `analyze` | `changes` | `history` | `mutate` | `mutate --run` | For |
| --- | :-: | :-: | :-: | :-: | :-: | --- |
| `table` | ✓ | ✓ | ✓ | ✓ | ✓ | the terminal (default) |
| `json` | ✓ | ✓ | ✓ | ✓ | ✓ | other tools; carries a `schemaVersion` |
| `markdown` | ✓ | ✓ | ✓ | | | PR comments, CI job summaries |
| `html` | ✓ | ✓ | ✓ | | ✓ | one self-contained page with charts |
| `sarif` | ✓ | ✓ | | | | GitHub code scanning, editors |
| `agent` | ✓ | ✓ | ✓ | ✓ | ✓ | AI assistants: only what needs attention |
| `mutation-report` | | | | | ✓ | mutation-testing-elements JSON, for its report viewers |

## Exit codes

| Code | Meaning |
| --- | --- |
| 0 | Nothing above the `fail` limit (for `changes`: no new or worse function above it) |
| 1 | Something is above the `fail` limit, the mutation score is below `--fail-under`, `dgf dup` crossed `--fail-above` or `--fail-on-copies`, or a file is below `dgf coverage --floor`. The report is still complete. For `outline`, `show` and `refs`: nothing that was asked for was found. |
| 2 | Usage or settings error: unknown option, invalid `dgf.toml`, not a git repository for `changes`, a format the command does not support |
| 3 | A path to scan or the history folder does not exist, a file that `changes` should check could not be read, or a report could not be written. A missing `--coverage` path exits with 2. |
| 4 | `dgf mutate --max-minutes` ran out before every mutant was tested |
