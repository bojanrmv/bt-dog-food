// Added by dog-food (dgf mutate --run), outside the repository. Finds the
// mutants the TypeScript compiler rejects.
//
// Every mutant gets a copy of its file with only that mutant in it, next to
// the original, in memory: nothing is written. One program holds many copies,
// so they share everything they import. Each file also has a copy without any
// mutant, and only errors that copy does not have count.
//
// argv: the request, a JSON file: {"package": folder, "root": folder, "files":
// [{"path", "source", "mutants": [{"id", "start", "end", "text"}]}]}, with
// offsets in UTF-8 bytes.
// stdout: "rejected<TAB>id<TAB>error", "unchecked<TAB>path<TAB>reason" lines, then "done".
import { readFileSync, readdirSync } from 'node:fs';
import { createRequire } from 'node:module';
import { basename, dirname, join } from 'node:path';
import { pathToFileURL } from 'node:url';

// Most copies, and characters in them, in one program.
const COPIES = 300;
const CHARACTERS = 12_000_000;

// What the project's own settings are checked with. What is about style, or
// about writing output, says nothing about a mutant.
const OPTIONS = {
  noEmit: true,
  composite: false,
  incremental: false,
  declaration: false,
  declarationMap: false,
  emitDeclarationOnly: false,
  isolatedDeclarations: false,
  noUnusedLocals: false,
  noUnusedParameters: false,
  noFallthroughCasesInSwitch: false,
  allowUnreachableCode: true,
  allowUnusedLabels: true,
  checkJs: false,
  skipLibCheck: true,
  // Copies of a file without imports would otherwise share their names.
  moduleDetection: 'force',
};

const slashes = (path) => path.split('\\').join('/');
const key = (path) => (process.platform === 'linux' ? slashes(path) : slashes(path).toLowerCase());
const say = (...parts) => process.stdout.write(`${parts.join('\t').replace(/[\r\n]+/g, ' ')}\n`);

// The files that exist in memory only, or differ there: path -> text.
const memory = new Map();
const inMemory = (path) => memory.get(key(path));

// TypeScript up to 6: the compiler itself.
function classic(ts) {
  const sources = new Map();
  const files = {
    ...ts.sys,
    fileExists: (path) => inMemory(path) !== undefined || ts.sys.fileExists(path),
    readFile: (path, encoding) => inMemory(path) ?? ts.sys.readFile(path, encoding),
    onUnRecoverableConfigFileDiagnostic: () => {},
  };
  const parse = (config) => ts.getParsedCommandLineOfConfigFile(config, {}, files);
  let last;
  return {
    filesOf: (config) => parse(config)?.fileNames ?? [],
    open(config) {
      const { options, fileNames } = parse(config);
      const host = ts.createCompilerHost(options);
      const read = host.getSourceFile;
      Object.assign(host, { fileExists: files.fileExists, readFile: files.readFile });
      host.getSourceFile = (path, ...rest) => {
        if (copyOf(path)) return read(path, ...rest);
        if (!sources.has(path)) sources.set(path, read(path, ...rest));
        return sources.get(path);
      };
      const program = ts.createProgram({ rootNames: fileNames, options, host, oldProgram: last });
      last = program;
      return (path) => {
        const file = program.getSourceFile(path);
        return [...program.getSyntacticDiagnostics(file), ...program.getSemanticDiagnostics(file)].map((d) => ({
          code: d.code,
          category: d.category,
          text: ts.flattenDiagnosticMessageText(d.messageText, ' '),
        }));
      };
    },
    close() {},
  };
}

// TypeScript 7: the native compiler, through its API.
function native({ API }) {
  const api = new API({
    fs: {
      readFile: inMemory,
      fileExists: (path) => (inMemory(path) === undefined ? undefined : true),
    },
  });
  let last;
  return {
    filesOf: (config) => api.parseConfigFile(config).fileNames,
    open(config) {
      const snapshot = api.updateSnapshot({ openProjects: [config], closeProjects: last ? [last] : [] });
      last = config;
      const { program } = snapshot.getProject(config);
      return (path) => [...program.getSyntacticDiagnostics(path), ...program.getSemanticDiagnostics(path)];
    },
    close: () => api.close(),
  };
}

async function compiler(folder) {
  const require = createRequire(join(folder, 'package.json'));
  let ts;
  try {
    ts = require('typescript');
  } catch {
    throw new Error('TypeScript is not installed');
  }
  if (typeof ts.createProgram === 'function') return classic(ts);
  try {
    return native(await import(pathToFileURL(require.resolve('typescript/unstable/sync'))));
  } catch (error) {
    throw new Error(`TypeScript ${ts.version} could not be used: ${error.message}`);
  }
}

// tsconfig.json first, the ones for tests and tools last.
function configsIn(folder) {
  const rank = (name) => (name === 'tsconfig.json' ? 0 : /spec|test|e2e|node/.test(name) ? 2 : 1);
  return readdirSync(folder)
    .filter((name) => /^tsconfig(\..+)?\.json$/.test(name))
    .sort((a, b) => rank(a) - rank(b) || (a < b ? -1 : 1))
    .map((name) => slashes(join(folder, name)));
}

// The project settings a file is checked with: the nearest that list it, or
// else the nearest that list anything (they can reach it by an import).
function finder(compile, root) {
  const listed = new Map();
  const filesOf = (config) => {
    if (!listed.has(config)) listed.set(config, new Set(compile.filesOf(config).map(key)));
    return listed.get(config);
  };
  return (path) => {
    const configs = foldersUp(path, root).flatMap(configsIn);
    return configs.find((config) => filesOf(config).has(key(path)))
      ?? configs.find((config) => filesOf(config).size > 0);
  };
}

// The folders above a file, the nearest first, up to `root`.
function foldersUp(path, root) {
  const folders = [dirname(path)];
  while (key(folders.at(-1)) !== key(root) && folders.at(-1) !== dirname(folders.at(-1))) {
    folders.push(dirname(folders.at(-1)));
  }
  return folders;
}

const COPY = /\.dgf\d+(?=\.[cm]?tsx?$)/;
const copyOf = (path) => COPY.test(path);
const copyName = (path, number) => path.replace(/(\.[cm]?tsx?)$/, `.dgf${number}$1`);

// What is wrong in a copy: each error with how often it is there.
function errorsIn(check, path) {
  const found = new Map();
  for (const { code, category, text } of check(path)) {
    if (category !== 1) continue;
    const error = `TS${code}: ${text.replace(/\.dgf\d+/g, '')}`;
    found.set(error, (found.get(error) ?? 0) + 1);
  }
  return found;
}

const total = (errors) => [...errors.values()].reduce((sum, n) => sum + n, 0);

// The error a mutant brought in. Errors the code has anyway can read
// differently with a mutant in, so there have to be more of them too.
function broughtIn(errors, before) {
  if (total(errors) <= total(before)) return undefined;
  return [...errors].find(([error, n]) => n > (before.get(error) ?? 0))?.[0];
}

// Checks one program's worth of copies.
function checkBatch(compile, config, batch, number) {
  const copies = batch.flatMap(({ file, mutants }) => {
    const bytes = Buffer.from(file.source);
    const texts = mutants.map((m) =>
      Buffer.concat([bytes.subarray(0, m.start), Buffer.from(m.text), bytes.subarray(m.end)]).toString());
    return [file.source, ...texts].map((text, n) => [copyName(file.path, n), text]);
  });
  for (const [path, text] of copies) memory.set(key(path), text);
  const declarations = compile.filesOf(config).filter((path) => /\.d\.[cm]?ts$/.test(path));
  const own = slashes(join(dirname(config), `dgf-types-${number}.json`));
  memory.set(key(own), JSON.stringify({
    extends: `./${basename(config)}`,
    compilerOptions: OPTIONS,
    include: [],
    files: [...declarations, ...copies.map(([path]) => path)],
  }));
  const check = compile.open(own);
  for (const { file, mutants } of batch) {
    const before = errorsIn(check, copyName(file.path, 0));
    mutants.forEach((mutant, n) => {
      const error = broughtIn(errorsIn(check, copyName(file.path, n + 1)), before);
      if (error) say('rejected', mutant.id, error);
    });
  }
  for (const [path] of copies) memory.delete(key(path));
}

// The files' mutants in parts that fit one program.
function batches(files) {
  const all = [];
  let batch = [];
  let [copies, characters] = [0, 0];
  for (const file of files) {
    for (let at = 0; at < file.mutants.length; ) {
      const room = Math.min(COPIES - copies, Math.floor((CHARACTERS - characters) / file.source.length)) - 1;
      if (room < 1 && batch.length > 0) {
        all.push(batch);
        batch = [];
        [copies, characters] = [0, 0];
        continue;
      }
      const mutants = file.mutants.slice(at, at + Math.max(room, 1));
      batch.push({ file, mutants });
      at += mutants.length;
      copies += mutants.length + 1;
      characters += (mutants.length + 1) * file.source.length;
    }
  }
  return batch.length > 0 ? [...all, batch] : all;
}

// The files by the settings they are checked with.
function byConfig(files, configOf) {
  const found = new Map();
  for (const file of files) {
    const config = configOf(file.path);
    if (config) found.set(config, [...(found.get(config) ?? []), file]);
    else say('unchecked', file.path, 'no tsconfig.json covers it');
  }
  return found;
}

async function main() {
  const request = JSON.parse(readFileSync(process.argv[2], 'utf8'));
  const files = request.files.map((file) => ({ ...file, path: slashes(file.path) }));
  const compile = await compiler(request.package);
  // In the sandbox these have every mutant in them.
  for (const file of files) memory.set(key(file.path), file.source);
  const programs = [...byConfig(files, finder(compile, request.root))]
    .flatMap(([config, own]) => batches(own).map((batch) => [config, batch]));
  programs.forEach(([config, batch], number) => checkBatch(compile, config, batch, number));
  compile.close();
  say('done');
}

main().catch((error) => {
  say('failed', error.message);
  process.exit(1);
});
