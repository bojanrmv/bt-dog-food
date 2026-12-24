// Added by dog-food (dgf mutate --run) in the mutation sandbox only. A Vitest
// runner that tries many mutants on a test in one load of its file: the test
// repeats, hooks included, with another mutant on each time.
//
// DGF_ATTEMPTS: "test<TAB>id:limit" lines, many per test. DGF_ATTEMPTED: what
// came of them, a line each as it happens: "try", "pass" or "fail", then the
// test and the mutant; "leak" and the test when it stops repeating.
//
// A failure can come from what an earlier attempt left behind, one of another test
// too, so it counts only when the test passes again with no mutant on. When it does
// not, the test leaks: it stops there, and dgf gives its other mutants a run each.
// A test's first attempt can also fail because it is the first, whatever is on. So
// there the mutant goes on once more, and its failure counts only when the test
// fails again. When it does not, "unsure", the test and the mutant say that only a
// new process can judge that one; also when the test leaks after its first attempt.
// When no mutant was on in the process before, that is "alone" instead: the mutant's
// failure, if the test passes in a process of its own.
//
// Only the tests with something to try run; the others of a file are skipped. A
// test can need one of those: when its first attempt fails, and it fails with no
// mutant on too, nothing is said but "whole" and the test, and dgf has its file
// run whole from then on: the files in DGF_WHOLE, a line each.
//
// Where tests of a file queue a mock's next value (DGF_GUARDED, a line for each
// file), a mutant can leave that value for whatever runs next. There a test also
// runs with no mutant on before each mutant, until it passes: that uses the
// leftovers up, and only then the next failure can be the mutant's. A file with
// one mutant on one test needs none of that.
//
// A test is known by its name, and by "file > name" where tests of other files
// have that name too: DGF_SHARED is a JSON file with those names and the folder
// the files are in.
//
// DGF_ONLY: a JSON file with the only tests to run, for a run that tries nothing
// and for loads (below).
//
// DGF_FAILING: a JSON file with the tests that fail without a mutant. Any other
// failure says what the run is for, so the rest of that test file is skipped: a
// mutant that keeps many tests waiting costs one time limit, not one for each.
//
// With DGF_ALONE it runs mutants alone, many in one run: "file<TAB>id" lines,
// one for each load of a test file, which takes the first line nobody took (a
// folder in DGF_ALONE_TAKEN) and has that mutant on from the start. A line can
// have several mutants ("1,2,3"), which are on together; then "on", the mutant
// and the file say which of them took effect.
// Where test files share a process, loads can too (DGF_LOADS_SHARE): every module
// loads again for each. What a load leaves elsewhere stays, so dgf checks what
// these say.
// DGF_ALONE_SAID: "pass" or "fail", the mutant and the test, and "end", the
// mutant and the file when the load came to its end. DGF_ALONE_TESTS: a JSON file
// with the tests each mutant needs; one that is not there needs all of its files.
//
// DGF_BLOCKED: how much processor time, in ms, this process may use while its event
// loop stands still. A mutant that makes a loop endless blocks everything, Vitest's
// own time limits too; after that time the process ends itself ("stuck" and its id in
// DGF_ATTEMPTED), and the run goes on without it.
import { appendFileSync, mkdirSync, readFileSync } from 'node:fs';
import { isMainThread, Worker } from 'node:worker_threads';
import * as vitest from 'vitest';

const olderVitest = 'vitest/runners';
const Base = vitest.TestRunner ?? (await import(/* @vite-ignore */ olderVitest)).VitestTestRunner;

const control = JSON.parse(readFileSync(process.env.DGF_CONTROL, 'utf8'));
// Runs in a thread of its own, which a blocked event loop does not stop.
const WATCH = `
  const { workerData } = require('node:worker_threads');
  const { beats, most, log } = workerData;
  let last = -1;
  let before = process.cpuUsage();
  setInterval(() => {
    const now = process.cpuUsage();
    const beat = Atomics.load(beats, 0);
    if (beat !== last) {
      last = beat;
      before = now;
    } else if (now.user + now.system - before.user - before.system > most * 1000) {
      if (log) require('node:fs').appendFileSync(log, 'stuck\\t' + process.pid + '\\n');
      process.kill(process.pid, 'SIGKILL');
    }
  }, 200);
`;

// Not where tests run in threads: ending the process would end Vitest.
if (control.DGF_BLOCKED && isMainThread && process.send && !globalThis.__dgfWatched) {
  globalThis.__dgfWatched = true;
  const beats = new Int32Array(new SharedArrayBuffer(4));
  setInterval(() => Atomics.add(beats, 0, 1), 100).unref();
  const workerData = { beats, most: Number(control.DGF_BLOCKED), log: control.DGF_ATTEMPTED };
  new Worker(WATCH, { eval: true, execArgv: [], workerData }).unref();
}

// What the switches read: each running test's mutant, and how often it may reach it.
const on = (globalThis.__dgfPlan ??= new Map());
const limits = (globalThis.__dgfLimits ??= new Map());
const killed = new Set();
// The first test that had a mutant on in this process.
let firstTried;

const queues = new Map();
for (const line of (control.DGF_ATTEMPTS ? readFileSync(control.DGF_ATTEMPTS, 'utf8') : '').split('\n')) {
  const tab = line.lastIndexOf('\t');
  if (tab < 1) continue;
  const [id, limit] = line.slice(tab + 1).split(':').map(Number);
  const test = line.slice(0, tab);
  if (!queues.has(test)) queues.set(test, []);
  queues.get(test).push({ id, limit });
}

const forward = (path) => path.split(String.fromCharCode(92)).join('/');
const slashes = (path) => forward(path).toLowerCase();
const shared = control.DGF_SHARED ? JSON.parse(readFileSync(control.DGF_SHARED, 'utf8')) : { root: '', names: [] };
const sharedNames = new Set(shared.names);

// The path of a test file as dgf has it.
function inPackage(path) {
  const inside = slashes(path).startsWith(`${shared.root.toLowerCase()}/`);
  return inside ? forward(path).slice(shared.root.length + 1) : forward(path);
}

const listed = (files) => (files ?? '').split('\n').filter(Boolean).map((file) => `/${slashes(file)}`);
const holds = (list, file) => list.some((name) => slashes(file.filepath).endsWith(name));
const whole = listed(control.DGF_WHOLE);
const guarded = listed(control.DGF_GUARDED);
const MOST_LEFTOVERS = 3;

// The tests of a file or a suite, those of the suites in it too.
const testsIn = (tasks) => tasks.flatMap((task) => (task.type === 'suite' ? testsIn(task.tasks) : [task]));

// Skips every test that is not `wanted`, and the suites that leaves without one:
// their hooks do not run. Returns whether it left any out. A test that repeats or
// has to fail by itself is tried once, so nothing would show that it needs another.
function runOnly(file, wanted) {
  const tests = testsIn(file.tasks);
  const asked = tests.filter((test) => wanted(nameOf(test)));
  const never = asked.length === 0 || asked.length === tests.length;
  if (never || holds(whole, file)) return false;
  if (asked.some((test) => test.repeats || test.fails)) return false;
  const keep = new Set(asked);
  const skip = (tasks) => {
    for (const task of tasks) {
      const runs = task.type === 'suite' ? testsIn(task.tasks).some((test) => keep.has(test)) : keep.has(task);
      if (!runs) task.mode = 'skip';
      else if (task.type === 'suite') skip(task.tasks);
    }
  };
  skip(file.tasks);
  return true;
}

// What dgf knows a test as.
function nameOf(test) {
  const names = [test.name];
  for (let suite = test.suite; suite; suite = suite.suite) {
    if (suite.name) names.unshift(suite.name);
  }
  const name = names.join(' > ');
  return sharedNames.has(name) ? `${inPackage(test.file.filepath)} > ${name}` : name;
}

// Vitest compares its count with `test.repeats` before every attempt, when the
// one before is over, its hooks included. Here that asks what comes next.
class Attempts {
  constructor(test, queue) {
    this.test = test;
    this.name = nameOf(test);
    this.queue = [...queue];
    this.first = true;
    this.guarded = test.file.dgfGuarded && !test.repeats && !test.fails;
    if (this.guarded) this.current = { guard: 1 };
    else this.take();
  }

  valueOf() {
    if (this.running) this.end(this.test.result?.state === 'pass');
    return this.current ? Infinity : -1;
  }

  take() {
    do this.current = this.queue.shift();
    while (this.current && killed.has(this.current.id));
    if (this.current) this.note('try', this.current.id);
  }

  note(what, ...id) {
    appendFileSync(control.DGF_ATTEMPTED, `${[what, this.name, ...id].join('\t')}\n`);
  }

  begin() {
    this.running = true;
    this.turn(this.current);
    if (this.test.result) Object.assign(this.test.result, { state: 'run', errors: undefined });
  }

  turn({ id, limit }) {
    if (id === undefined) on.delete(this.name);
    else on.set(this.name, id);
    if (id !== undefined) firstTried ??= this.test;
    limits.set(this.name, limit);
  }

  end(passed) {
    const { id, limit, suspect, guard, again } = this.current;
    const first = this.first;
    this.running = this.first = false;
    if (guard) return this.used(passed, suspect, guard);
    if (this.guarded) return this.guard(passed, id);
    if (id === undefined) return this.checked(passed, this.current);
    if (again) return this.settled(passed, id);
    if (passed) {
      this.note('pass', id);
      return this.take();
    }
    // Goes on with no mutant on: was it the mutant that failed, and can the test repeat?
    this.current = { suspect: id, first, suspectLimit: limit, clean: 1 };
  }

  // After the second attempt of a mutant whose first one was the test's first too.
  settled(passed, id) {
    if (passed) this.note('unsure', id);
    else this.fail(id);
    this.take();
  }

  // After a mutant's attempt: its leftovers go before the next one's.
  guard(passed, id) {
    if (passed) this.note('pass', id);
    if (passed && this.queue.length === 0) return this.take();
    this.current = { guard: 1, suspect: passed ? undefined : id };
  }

  // After an attempt with no mutant on.
  used(passed, suspect, guard) {
    if (passed) {
      this.sound = true;
      if (suspect !== undefined) this.fail(suspect);
      return this.take();
    }
    if (guard < MOST_LEFTOVERS) {
      this.current = { guard: guard + 1, suspect };
      return undefined;
    }
    this.note(this.test.file.dgfPart && !this.sound ? 'whole' : 'leak');
    this.queue = [];
    return this.take();
  }

  checked(passed, { suspect, first, suspectLimit, clean }) {
    if (passed) return this.holds(suspect, first, suspectLimit);
    // What the mutant left in a mock's queue goes first.
    if (this.test.file.dgfQueues && clean < MOST_LEFTOVERS) {
      this.current.clean++;
      return undefined;
    }
    this.leaks(suspect, first);
    return this.take();
  }

  // The test passes with no mutant on, after `suspect` failed it.
  holds(suspect, first, limit) {
    if (first) {
      this.current = { id: suspect, limit, again: true };
      return undefined;
    }
    this.fail(suspect);
    return this.take();
  }

  // The test fails with no mutant on too, after `suspect`.
  leaks(suspect, first) {
    if (first && this.test.file.dgfPart) this.note('whole');
    else {
      if (first) this.note(this.judge(), suspect);
      if (!first || this.queue.length > 0) this.note('leak');
    }
    this.queue = [];
  }

  // Who can say whether a first failure in a test that cannot repeat is the mutant's.
  judge() {
    return firstTried === this.test ? 'alone' : 'unsure';
  }

  fail(id) {
    killed.add(id);
    this.note('fail', id);
  }
}

const only = control.DGF_ONLY && new Set(JSON.parse(readFileSync(control.DGF_ONLY, 'utf8')));

const failing = control.DGF_FAILING && new Set(JSON.parse(readFileSync(control.DGF_FAILING, 'utf8')));

// Empties what a browser keeps for a page: with "isolate: false", test files share
// it.
function emptyStorage() {
  if (!globalThis.document) return;
  for (const name of ['localStorage', 'sessionStorage']) globalThis[name]?.clear?.();
}

// Skips the tests of a file that come after one a mutant failed.
class Stopping extends Base {
  // In a run that tries many mutants at once, what a test file stored would keep
  // the next one from noticing its mutant.
  onCollectStart(file) {
    if (queues.size === 0) emptyStorage();
    return super.onCollectStart?.(file);
  }

  onBeforeRunTask(test) {
    if (test.file.dgfNoticed) test.mode = 'skip';
    return super.onBeforeRunTask?.(test);
  }

  onAfterRunTask(test) {
    if (failing && test.result?.state === 'fail' && !failing.has(nameOf(test))) test.file.dgfNoticed = true;
    return super.onAfterRunTask?.(test);
  }
}

class Repeating extends Stopping {
  onCollected(files) {
    if (only) files.forEach((file) => runOnly(file, (name) => only.has(name)));
    if (queues.size > 0) {
      for (const file of files) {
        file.dgfPart = runOnly(file, (name) => queues.has(name));
        const mutants = testsIn(file.tasks).flatMap((test) => queues.get(nameOf(test)) ?? []);
        file.dgfQueues = holds(guarded, file);
        file.dgfGuarded = mutants.length > 1 && file.dgfQueues;
      }
    }
    return super.onCollected?.(files);
  }

  onBeforeRunTask(test) {
    const queue = queues.get(nameOf(test));
    if (queue) {
      const attempts = new Attempts(test, queue);
      // One that repeats already, or that has to fail, tries one mutant.
      if (test.repeats || test.fails) {
        test.dgfOnce = attempts;
        attempts.turn(attempts.current ?? {});
      } else if (attempts.current) test.repeats = attempts;
    }
    return super.onBeforeRunTask?.(test);
  }

  onBeforeTryTask(test, options) {
    if (test.repeats instanceof Attempts && !options?.retry) test.repeats.begin();
    return super.onBeforeTryTask?.(test, options);
  }

  onAfterRunTask(test) {
    const { dgfOnce } = test;
    if (dgfOnce?.current) dgfOnce.note(test.result?.state === 'pass' ? 'pass' : 'fail', dgfOnce.current.id);
    on.delete(nameOf(test));
    return super.onAfterRunTask?.(test);
  }
}

// The line of the plan this load of `path` takes: the file and the mutant.
function take(path) {
  const lines = readFileSync(control.DGF_ALONE, 'utf8').split('\n');
  for (const [index, line] of lines.entries()) {
    const [file, id] = line.split('\t');
    if (!id || !slashes(path).endsWith(`/${slashes(file)}`)) continue;
    try {
      mkdirSync(`${control.DGF_ALONE_TAKEN}/${index}`);
      return { file, ids: id.split(',').map(Number) };
    } catch {
      // Another load took it.
    }
  }
  return undefined;
}

class Alone extends Stopping {
  // The first thing that happens to a test file, before its imports.
  onCollectStart(file) {
    const again = globalThis.__dgfAlone !== undefined;
    // Test files that share a process anyway get modules of their own in it.
    const shares = this.config.isolate === false;
    if (again && shares) this.forget();
    // Otherwise what ran before could hide the mutant.
    this.load = again && !shares ? undefined : take(file.filepath);
    globalThis.__dgfAlone = this.load?.ids.join(',') ?? -1;
    return super.onCollectStart?.(file);
  }

  // Has every module load again, as in a new process, and with it the mutants.
  forget() {
    this.moduleRunner?.mocker?.reset?.();
    vitest.vi.resetModules();
    delete globalThis.__dgfState;
  }

  onCollected(files) {
    const needed = this.load && JSON.parse(readFileSync(control.DGF_ALONE_TESTS, 'utf8'))[this.load.ids[0]];
    const tests = needed ? new Set(needed) : only;
    if (tests) for (const file of files) runOnly(file, (name) => tests.has(name));
    return super.onCollected?.(files);
  }

  say(what, name) {
    this.sayOf(this.load?.ids ?? [], what, name);
  }

  sayOf(ids, what, name) {
    if (ids.length > 0) appendFileSync(control.DGF_ALONE_SAID, ids.map((id) => `${what}\t${id}\t${name}\n`).join(''));
  }

  async onAfterRunTask(test) {
    await super.onAfterRunTask?.(test);
    const { state } = test.result ?? {};
    if (state === 'pass' || state === 'fail') this.say(state, nameOf(test));
  }

  async onAfterRunFiles(files) {
    await super.onAfterRunFiles?.(files);
    if (!this.load) return;
    this.sayOf(this.tookEffect(globalThis.__dgfState ?? {}), 'on', this.load.file);
    if (files.every((file) => file.result?.state === 'pass')) this.say('end', this.load.file);
  }

  // The mutants of this load that took effect. With none on: those it could notice.
  tookEffect({ on = [], seen = new Map() }) {
    if (control.DGF_REACH) return idsOf(seen.keys());
    // A mutant that is on alone is not noted.
    const took = new Set(idsOf(on));
    return this.load.ids.length > 1 ? this.load.ids.filter((id) => took.has(id)) : [];
  }
}

function idsOf(keys) {
  return [...new Set([...keys].map((key) => Number(key.split('\t')[1])))];
}

export default control.DGF_ALONE ? Alone : Repeating;
