// Added by dog-food (dgf mutate --run) in the mutation sandbox only. A Vitest
// runner that tries many mutants on a test in one load of its file: the test
// repeats, hooks included, with another mutant on each time.
//
// DGF_ATTEMPTS: "test<TAB>id:limit" lines, many per test. DGF_ATTEMPTED: what
// came of them, a line each as it happens: "try", "pass" or "fail", then the
// test and the mutant; "leak" and the test when it stops repeating.
//
// A failure is the mutant's on the test's first attempt. Later it can come from
// what an earlier attempt left behind, so it counts only when the test passes
// again with no mutant on. When it does not, the test leaks: it stops there, and
// dgf gives its other mutants a run each.
//
// With DGF_ALONE it runs mutants alone, many in one run: "file<TAB>id" lines,
// one for each load of a test file, which takes the first line nobody took (a
// folder in DGF_ALONE_TAKEN) and has that mutant on from the start.
// DGF_ALONE_SAID: "pass" or "fail", the mutant and the test, and "end", the
// mutant and the file when the load came to its end.
import { appendFileSync, mkdirSync, readFileSync } from 'node:fs';
import * as vitest from 'vitest';

const olderVitest = 'vitest/runners';
const Base = vitest.TestRunner ?? (await import(/* @vite-ignore */ olderVitest)).VitestTestRunner;

const control = JSON.parse(readFileSync(process.env.DGF_CONTROL, 'utf8'));
// What the switches read: each running test's mutant, and how often it may reach it.
const on = (globalThis.__dgfPlan ??= new Map());
const limits = (globalThis.__dgfLimits ??= new Map());
const killed = new Set();

const queues = new Map();
for (const line of (control.DGF_ATTEMPTS ? readFileSync(control.DGF_ATTEMPTS, 'utf8') : '').split('\n')) {
  const tab = line.lastIndexOf('\t');
  if (tab < 1) continue;
  const [id, limit] = line.slice(tab + 1).split(':').map(Number);
  const test = line.slice(0, tab);
  if (!queues.has(test)) queues.set(test, []);
  queues.get(test).push({ id, limit });
}

// The name Vitest gives the running test.
function nameOf(test) {
  const names = [test.name];
  for (let suite = test.suite; suite; suite = suite.suite) {
    if (suite.name) names.unshift(suite.name);
  }
  return names.join(' > ');
}

// Vitest compares its count with `test.repeats` before every attempt, when the
// one before is over, its hooks included. Here that asks what comes next.
class Attempts {
  constructor(test, queue) {
    this.test = test;
    this.name = nameOf(test);
    this.queue = [...queue];
    this.first = true;
    this.take();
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
    limits.set(this.name, limit);
  }

  end(passed) {
    const { id, suspect } = this.current;
    const first = this.first;
    this.running = this.first = false;
    if (id === undefined) return this.checked(passed, suspect);
    if (passed) {
      this.note('pass', id);
      return this.take();
    }
    if (first) this.fail(id);
    this.check(first ? undefined : id);
  }

  // Goes on with no mutant on: was it the mutant that failed, and can the test repeat?
  check(suspect) {
    if (suspect === undefined && this.queue.length === 0) this.take();
    else this.current = { suspect };
  }

  checked(passed, suspect) {
    if (!passed) {
      this.note('leak');
      this.queue = [];
    } else if (suspect !== undefined) this.fail(suspect);
    this.take();
  }

  fail(id) {
    killed.add(id);
    this.note('fail', id);
  }
}

class Repeating extends Base {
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

const slashes = (path) => path.split(String.fromCharCode(92)).join('/').toLowerCase();

// The line of the plan this load of `path` takes: the file and the mutant.
function take(path) {
  const lines = readFileSync(control.DGF_ALONE, 'utf8').split('\n');
  for (const [index, line] of lines.entries()) {
    const [file, id] = line.split('\t');
    if (!id || !slashes(path).endsWith(`/${slashes(file)}`)) continue;
    try {
      mkdirSync(`${control.DGF_ALONE_TAKEN}/${index}`);
      return { file, id: Number(id) };
    } catch {
      // Another load took it.
    }
  }
  return undefined;
}

class Alone extends Base {
  // The first thing that happens to a test file, before its imports.
  onCollectStart(file) {
    // Not a process of its own: what ran before could hide the mutant.
    if (globalThis.__dgfAlone === undefined) this.load = take(file.filepath);
    globalThis.__dgfAlone = this.load?.id ?? -1;
    return super.onCollectStart?.(file);
  }

  say(what, name) {
    if (this.load) appendFileSync(control.DGF_ALONE_SAID, `${what}\t${this.load.id}\t${name}\n`);
  }

  async onAfterRunTask(test) {
    await super.onAfterRunTask?.(test);
    const { state } = test.result ?? {};
    if (state === 'pass' || state === 'fail') this.say(state, nameOf(test));
  }

  async onAfterRunFiles(files) {
    await super.onAfterRunFiles?.(files);
    if (this.load && files.every((file) => file.result?.state === 'pass')) this.say('end', this.load.file);
  }
}

export default control.DGF_ALONE ? Alone : Repeating;
