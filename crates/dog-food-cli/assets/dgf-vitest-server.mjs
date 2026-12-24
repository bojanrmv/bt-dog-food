// Added by dog-food (dgf mutate --run), outside the repository. A Vitest
// reporter that keeps the test runner alive after its first run and runs test
// files on request, so that a run does not pay for a new `ng test` build.
//
// stdin: one JSON line per run, {"files": [...], "report": path, "log": path,
// "own": whether it runs with dgf's own runner, "alone": whether each load of
// a file needs a process of its own}; a file given more than once is loaded
// that often.
// it ends when stdin closes, so it never outlives dgf.
// stdout: lines starting with \x01dgf, the rest is the runner's own output.
import { existsSync, writeFileSync } from 'node:fs';
import { isAbsolute, join } from 'node:path';
import { createInterface } from 'node:readline';

const say = (...parts) => process.stdout.write(`\n\u0001dgf\t${parts.join('\t')}\n`);
const slashes = (path) => path.split(String.fromCharCode(92)).join('/');
const forward = (path) => slashes(path).toLowerCase();

function row(test) {
  const ancestorTitles = [];
  for (let parent = test.parent; parent && parent.type === 'suite'; parent = parent.parent) {
    ancestorTitles.unshift(parent.name);
  }
  const { state, errors = [] } = test.result();
  const failureMessages = errors.map((error) => error.stack || error.message);
  return { ancestorTitles, title: test.name, status: state, duration: test.diagnostic()?.duration, failureMessages };
}

// What a test file takes before its first test, in milliseconds.
function loadTime(module) {
  const { environmentSetupDuration = 0, prepareDuration = 0, collectDuration = 0, setupDuration = 0 } = module.diagnostic?.() ?? {};
  return environmentSetupDuration + prepareDuration + collectDuration + setupDuration;
}

// The file dgf reads: the shape of Vitest's JSON reporter.
function writeReport(path, modules, narrowed) {
  const testResults = modules.map((module) => ({
    name: module.moduleId,
    message: module.errors().map((error) => error.message).join('\n'),
    load: loadTime(module),
    assertionResults: [...module.children.allTests()].map(row),
  }));
  writeFileSync(path, JSON.stringify({ testResults, narrowed }));
}

function writeLog(path, modules, errors) {
  const text = [...errors, ...modules.flatMap((module) => module.errors())]
    .map((error) => `Error: ${error.stack || error.message}`)
    .join('\n');
  writeFileSync(path, text);
}

// A module's path on disk, with the slashes Vite wants, from how Vite writes
// an import of it; undefined for packages and for modules that are no file.
function fileOf(root, name) {
  const path = name.split('?')[0];
  if (path.includes('node_modules')) return undefined;
  if (path.startsWith('/@fs/')) return path.slice(/^\/@fs\/[a-z]:/i.test(path) ? 5 : 4);
  return [slashes(join(root, path)), path].find((file) => isAbsolute(path) && existsSync(file));
}

// An import whose path is only known when it runs, as Vite leaves it.
const COMPUTED = /__vite_ssr_dynamic_import__\((?!\s*(["'])[^"'\n]*\1\s*[,)])/;
// Loads a module past its mock; not an import for Vite.
const ACTUAL = /\bimportActual\s*\(\s*(?:(["'`])([^"'`$]+)\1\s*[,)])?/g;

// The files a module imports; undefined when that cannot be told.
async function importsOf({ vite, config }, path) {
  try {
    const { code, deps = [], dynamicDeps = [] } = await vite.transformRequest(path, { ssr: true });
    const actual = [...code.matchAll(ACTUAL)].map((match) => match[2]);
    if (COMPUTED.test(code) || actual.includes(undefined)) return undefined;
    const loaded = await Promise.all(actual.map((name) => vite.pluginContainer.resolveId(name, path, { ssr: true })));
    const names = [...deps, ...dynamicDeps, ...loaded.flatMap((module) => module?.id ?? [])];
    return names.flatMap((name) => fileOf(config.root, name) ?? []);
  } catch {
    return undefined;
  }
}

// Every file `files` import, directly or through others, with the files that
// import it; and the ones whose imports cannot be told.
async function importersOf(project, files) {
  const importers = new Map(files.map((file) => [forward(file), []]));
  const unsure = [];
  // The files `file` imports that nothing before it did.
  const follow = ([file, imported]) => {
    if (!imported) unsure.push(forward(file));
    const fresh = (imported ?? []).filter((name) => !importers.has(forward(name)));
    for (const name of fresh) importers.set(forward(name), []);
    for (const name of imported ?? []) importers.get(forward(name)).push(forward(file));
    return fresh;
  };
  for (let next = files; next.length > 0; ) {
    const found = await Promise.all(next.map(async (file) => [file, await importsOf(project, file)]));
    next = [...new Set(found.flatMap(follow))];
  }
  return { importers, unsure };
}

// Those of a project's test files that import a mutated file, or may. All of
// them when a setup file does, since every test runs with it.
async function chosenIn(project, tests, mutated) {
  const setup = [project.config.setupFiles, project.config.globalSetup].flat().filter(Boolean);
  const { importers, unsure } = await importersOf(project, [...new Set([...tests, ...setup])]);
  const reached = new Set([...mutated.map(forward), ...unsure]);
  for (const file of reached) {
    for (const importer of importers.get(file) ?? []) reached.add(importer);
  }
  return setup.some((file) => reached.has(forward(file)))
    ? tests
    : tests.filter((file) => reached.has(forward(file)));
}

// Has the first run take only the test files that import a mutated file; how
// many that are, of how many. Undefined when every test runs: no test file
// imports one (they may use it in a way that imports do not show), or this
// Vitest does not let the choice be made here.
async function narrow(vitest, mutated) {
  if (mutated.length === 0 || typeof vitest.specifications?.filterTestsBySource !== 'function') return undefined;
  const all = await vitest.globTestSpecifications();
  const files = (specs) => [...new Set(specs.map((spec) => spec.moduleId))];
  const chosen = new Map();
  for (const project of new Set(all.map((spec) => spec.project))) {
    const tests = files(all.filter((spec) => spec.project === project));
    chosen.set(project, new Set(await chosenIn(project, tests, mutated)));
  }
  const runs = ({ project, moduleId }) => chosen.get(project)?.has(moduleId) ?? true;
  const count = files(all.filter(runs)).length;
  if (count === 0) return undefined;
  vitest.specifications.filterTestsBySource = async (specs) => specs.filter(runs);
  return [count, files(all).length];
}

// Has the first run take one test file, `file` where it is there: another
// runner next to the first only has to be up.
function runOne(vitest, file) {
  if (typeof vitest.specifications?.filterTestsBySource !== 'function') return;
  const wanted = (spec) => forward(spec.moduleId).endsWith(`/${forward(file)}`);
  vitest.specifications.filterTestsBySource = async (specs) => [specs.find(wanted) ?? specs[0]].filter(Boolean);
}

// Chooses what the first run takes; what `narrow` returns.
async function firstRun(vitest) {
  if (process.env.DGF_SPARE) return runOne(vitest, process.env.DGF_SPARE);
  return narrow(vitest, JSON.parse(process.env.DGF_MUTATED || '[]')).catch(() => undefined);
}

// Whether dgf's runner can take over from Vitest's: before Vitest 3, mocks are
// not reset when a test repeats.
function canRepeat({ version, projects }) {
  const config = (project) => project.config ?? {};
  return (
    Boolean(process.env.DGF_RUNNER) &&
    Number.parseInt(version, 10) >= 3 &&
    projects?.length > 0 &&
    projects.every((project) => !config(project).runner && !config(project).browser?.enabled)
  );
}

const shared = (options) => options?.isolate === false;

// Whether each load of a test file can get a process or a context of its own,
// so one run can load a file several times: it has one, or a run can ask for it.
function isolates({ projects }) {
  const [project, ...others] = projects ?? [];
  const { poolOptions = {}, pool } = project?.config ?? {};
  const can = !shared(project?.config) || ['forks', 'threads'].includes(pool);
  return others.length === 0 && can && !Object.values(poolOptions).some(shared);
}

export default class DgfServer {
  async onInit(vitest) {
    this.vitest = vitest;
    this.report = process.env.DGF_FIRST_REPORT;
    this.log = process.env.DGF_FIRST_LOG;
    if (typeof vitest.runTestSpecifications !== 'function') {
      say('refused', `Vitest ${vitest.version} cannot run test files on request`);
      return;
    }
    // Vitest uses half the processors when it watches.
    const jobs = Number(process.env.DGF_JOBS);
    if (jobs > 0) vitest.config.maxWorkers = jobs;
    this.narrowed = await firstRun(vitest);
    this.repeats = canRepeat(vitest);
    this.shares = vitest.projects?.some(({ config }) => shared(config)) ?? false;
    say('init', ...[this.repeats, this.repeats && isolates(vitest), this.shares].map(Number));
  }

  onTestRunEnd(modules, errors, reason) {
    const failed = reason === 'failed' || errors.length > 0 || modules.some((m) => !m.ok());
    writeReport(this.report, modules, this.narrowed);
    writeLog(this.log, modules, errors);
    this.failed = failed;
    if (!this.serving) {
      this.serving = true;
      say('done', failed ? 1 : 0);
      setTimeout(() => this.serve().catch((error) => {
        say('refused', error.message);
        process.exit(1);
      }), 0);
    }
  }

  configure(own, alone) {
    for (const { config } of this.vitest.projects) {
      config.runner = own ? process.env.DGF_RUNNER : undefined;
      if (this.shares) config.isolate = Boolean(alone);
    }
  }

  async serve() {
    const known = await this.vitest.globTestSpecifications();
    const specs = known.map((spec) => ({ spec, file: forward(spec.moduleId) }));
    for await (const line of createInterface({ input: process.stdin })) {
      const { files, report, log, own, alone } = JSON.parse(line);
      if (this.repeats) this.configure(own, alone);
      this.report = report;
      this.log = log;
      const wanted = files.map((file) => `/${forward(file)}`);
      const copies = (w) => wanted.filter((other) => other === w);
      const chosen = specs.flatMap(({ spec, file }) => {
        if (wanted.length === 0) return [spec];
        const found = wanted.find((w) => file.endsWith(w));
        return found ? copies(found).map(() => spec) : [];
      });
      await this.vitest.runTestSpecifications(chosen, false);
      say('done', this.failed ? 1 : 0);
    }
    process.exit(0);
  }
}
