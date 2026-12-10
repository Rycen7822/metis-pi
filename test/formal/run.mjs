import { copyFileSync, existsSync, mkdirSync, mkdtempSync, readdirSync, statSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { spawn } from "node:child_process";
import { availableParallelism } from "node:os";
import { fileURLToPath } from "node:url";
import suites from "./condense/cases.mjs";

const here = dirname(fileURLToPath(import.meta.url));
const root = resolve(here, "../..");

function config(suite, item) {
  const constants = Object.entries({ ...suite.constants, ...item.constants }).map(([name, value]) => {
    if (typeof value === "object") return ` ${name} <- ${value.operator}`;
    const literal = typeof value === "boolean" ? String(value).toUpperCase() : JSON.stringify(value);
    return ` ${name} = ${literal}`;
  });
  const invariants = item.invariants ?? suite.invariants;
  const properties = item.properties ?? suite.properties ?? [];
  return [`SPECIFICATION ${item.spec ?? "Spec"}`, "CONSTANTS", ...constants,
    "INVARIANTS", ...invariants.map(name => ` ${name}`),
    ...(properties.length ? ["PROPERTIES", ...properties.map(name => ` ${name}`)] : []), ""].join("\n");
}

function runCase(jar, output, suite, item) {
  const name = `${suite.module}-${item.name}`;
  const tmpDir = join(output, `${name}-tmp`);
  mkdirSync(tmpDir, { recursive: true });
  writeFileSync(join(output, `${name}.cfg`), config(suite, item));
  return new Promise(resolveCase => {
    const child = spawn("java", [
      `-Djava.io.tmpdir=${tmpDir}`, "-Xmx1024m", "-XX:+UseParallelGC", "-XX:ActiveProcessorCount=1", "-cp", jar,
      "tlc2.TLC", "-cleanup", "-workers", "1", "-metadir", join(output, `${name}-states`),
      "-config", `${name}.cfg`, `${suite.module}.tla`],
    { cwd: output, stdio: ["ignore", "pipe", "pipe"] });
    const chunks = [];
    let spawnError;
    let timedOut = false;
    const timer = setTimeout(() => {
      timedOut = true;
      child.kill("SIGKILL");
    }, 90000);
    child.stdout.on("data", chunk => chunks.push(chunk));
    child.stderr.on("data", chunk => chunks.push(chunk));
    child.on("error", error => { spawnError = error; });
    child.on("close", (status, signal) => {
      clearTimeout(timer);
      const log = Buffer.concat(chunks).toString("utf8");
      writeFileSync(join(output, `${name}.log`), log);
      const invariant = /Invariant (\w+) is violated/.exec(log)?.[1];
      const expectedExit = item.expect?.temporal ? 13 : item.expect?.invariant ? 12 : item.expect?.deadlock ? 11 : 0;
      const completed = item.expect?.temporal ? /Temporal properties were violated/.test(log)
        : item.expect?.invariant ? invariant === item.expect.invariant
        : item.expect?.deadlock ? /Error:\s+Deadlock reached/.test(log)
        : /Model checking completed\. No error has been found/.test(log);
      const matched = !spawnError && !timedOut && !signal && status === expectedExit && completed;
      const error = spawnError?.message ?? (timedOut ? "TLC timed out after 90000ms" : undefined);
      resolveCase({
        name, expected: item.expect ?? "no error", exit: status, invariant, error, signal, matched,
        logTail: matched ? "" : log.slice(-6000),
      });
    });
  });
}

async function run() {
  const defaultJar = join(root, ".work/tla2tools.jar");
  const jarPath = process.env.TLA2TOOLS_JAR ?? (existsSync(defaultJar) ? defaultJar : "");
  if (!jarPath) throw new Error("Set TLA2TOOLS_JAR (or place .work/tla2tools.jar); see test/formal/README.md");
  const jar = resolve(jarPath);
  if (!statSync(jar).isFile()) throw new Error(`Not a JAR file: ${jar}`);
  const requested = process.argv.slice(2);
  const unknown = requested.filter(name => !suites.some(suite => suite.module === name));
  if (unknown.length) throw new Error(`Unknown formal suite: ${unknown.join(", ")}`);
  const selected = suites.filter(suite => !requested.length || requested.includes(suite.module));
  const cases = selected.flatMap(suite => suite.cases.map(item => ({ suite, item })));
  if (!cases.length) throw new Error("No formal cases selected");
  mkdirSync(join(root, ".work"), { recursive: true });
  const output = mkdtempSync(join(root, ".work/formal-"));
  for (const file of readdirSync(join(here, "condense")).filter(file => file.endsWith(".tla")))
    copyFileSync(join(here, "condense", file), join(output, file));
  const rawJobs = Number.parseInt(process.env.FORMAL_JOBS ?? "", 10);
  const jobs = Number.isFinite(rawJobs) && rawJobs > 0 ? rawJobs : Math.min(4, Math.max(1, availableParallelism()));
  console.log(`TLC logs/configs/states: ${output} (jobs=${jobs})`);
  const results = new Array(cases.length);
  let nextIdx = 0;
  let failed = false;
  const worker = async () => {
    while (!failed) {
      const idx = nextIdx++;
      if (idx >= cases.length) return;
      const { suite, item } = cases[idx];
      const res = await runCase(jar, output, suite, item);
      results[idx] = res;
      console.log(`${res.matched ? "OK" : "FAIL"} ${res.name} (${item.expect ? "expected counterexample" : "positive"})`);
      if (!res.matched) {
        failed = true;
        console.error(res.error ?? res.logTail);
        return;
      }
    }
  };
  await Promise.all(Array.from({ length: Math.min(jobs, cases.length) }, worker));
  const completedResults = results.filter(Boolean).map(({ logTail: _, ...rest }) => rest);
  const passed = completedResults.length === cases.length && completedResults.every(result => result.matched);
  writeFileSync(join(output, "results.json"), JSON.stringify({ requested: cases.length, passed, results: completedResults }, null, 2));
  console.log(`${completedResults.length}/${cases.length} checked; ${completedResults.filter(r => r.expected !== "no error").length} controls`);
  if (!passed) process.exitCode = 1;
}

run().catch(error => {
  console.error(error.message);
  process.exitCode = 1;
});
