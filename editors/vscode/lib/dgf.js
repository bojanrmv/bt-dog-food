// Runs the dgf command line tool: its report from stdout, its progress lines
// from stderr while it works, and a stop that takes its child processes too.
"use strict";

const { spawn, execFile } = require("child_process");
const fs = require("fs");
const path = require("path");

const WINDOWS = process.platform === "win32";

/* The program to start for `file`. On Windows, `dotnet tool install` puts a dgf.cmd on the PATH,
   which only a shell can start: this finds the dgf.exe that it names. */
function executable(file, env = process.env, windows = WINDOWS) {
  if (!windows) return file;
  const found = places(file, env).find(place => fs.existsSync(place));
  if (!found) return file;
  return /\.cmd$/i.test(found) ? behindShim(found) || file : found;
}

/* Where Windows looks for the program `file`, in order. */
function places(file, env) {
  const folders = /[\\/]/.test(file) ? [""] : (env.PATH || env.Path || "").split(";").filter(Boolean);
  const endings = path.extname(file) ? [""] : [".exe", ".cmd"];
  return folders.flatMap(folder => endings.map(ending => path.join(folder, file + ending)));
}

/* The .exe a shim starts: its line `"%~dp0.store\dgf\...\dgf.exe" %*`. */
function behindShim(shim) {
  const line = /"%~dp0([^"]+\.exe)"/i.exec(fs.readFileSync(shim, "utf8"));
  return line && path.join(path.dirname(shim), line[1]);
}

/* Starts dgf. `done` resolves to { code, stdout, stderr }; `stop()` ends the run. */
function start(file, args, { cwd, progress = () => {} }) {
  // DGF_PROGRESS: dgf only reports its steps to a terminal unless asked.
  // Off Windows it leads its own process group, so stop() reaches its children.
  const child = spawn(executable(file), args, { cwd, env: { ...process.env, DGF_PROGRESS: "1" }, windowsHide: true, detached: !WINDOWS });
  const out = [];
  const err = [];
  const lines = splitter(progress);
  child.stdout.on("data", chunk => out.push(chunk));
  child.stderr.on("data", chunk => {
    err.push(chunk);
    lines(chunk.toString("utf8"));
  });
  const run = { stopped: false };
  run.done = new Promise((resolve, reject) => {
    child.on("error", reject);
    child.on("close", code => resolve({ code, stopped: run.stopped, stdout: text(out), stderr: text(err) }));
  });
  run.stop = () => {
    run.stopped = true;
    stopTree(child);
  };
  return run;
}

const text = chunks => Buffer.concat(chunks).toString("utf8");

/* Progress arrives in pieces, and a counter rewrites its line with \r: hand over whole lines. */
function splitter(each) {
  let rest = "";
  return piece => {
    const parts = (rest + piece).split(/[\r\n]+/);
    rest = parts.pop();
    parts.map(line => line.trim()).filter(Boolean).forEach(each);
  };
}

/* dgf's builds and test runs are its children; ending dgf alone would leave them running. */
function stopTree(child) {
  if (child.exitCode !== null || !child.pid) return;
  if (WINDOWS) {
    execFile("taskkill", ["/pid", String(child.pid), "/T", "/F"], () => {});
    return;
  }
  try {
    process.kill(-child.pid, "SIGKILL");
  } catch {
    child.kill("SIGKILL");
  }
}

/* The report dgf printed, or an error that says why there is none. */
function report(result) {
  if (result.stopped) throw Object.assign(new Error("stopped"), { stopped: true });
  try {
    return JSON.parse(result.stdout);
  } catch {
    throw new Error(failure(result));
  }
}

/* What dgf said went wrong: its last lines that are not progress steps. */
function failure(result) {
  const said = result.stderr.split(/[\r\n]+/).filter(line => line && !line.startsWith(" "));
  return said.slice(-3).join(" ").trim() || `dgf ended with code ${result.code} and no report`;
}

module.exports = { start, executable, report, failure };
