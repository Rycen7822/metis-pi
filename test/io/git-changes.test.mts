import test from "node:test";
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { appendFileSync, chmodSync, mkdirSync, renameSync, rmSync, statSync, utimesSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { temporaryDirectory as tempDir } from "../helpers/temp-dir.mjs";
import { git, committedRepository, trackedRepo, refreshAndExpectSample } from "../helpers/git.mts";
import { createLineCountCache, MAX_UNTRACKED_BYTES, MAX_UNTRACKED_FILES, readLineCount, resolveHead } from "../../src/appearance/git-changes.ts";

test("disposing a pending Git refresh isolates it from a restarted tracker", async t => {
  const dir = committedRepository(t, { "tracked.txt": "base\n" });
  const tracker = trackedRepo(t, dir);
  const pending = tracker.refresh();
  await tracker.dispose();
  await pending;
  assert.equal(tracker.snapshot(), undefined);
  appendFileSync(join(dir, "tracked.txt"), "new work\n");
  await refreshAndExpectSample(tracker, 1, 0, 1);
  const again = tracker.refresh();
  await tracker.dispose();
  await again;
  assert.equal(tracker.snapshot(), undefined);
});

test("readLineCount streams: text, no trailing newline, binary, oversized, missing", async (t) => {
  const dir = tempDir(t, "metis-pi-lines-");
  for (const [name, text, lines] of [
    ["text", "a\nb\n", 2], ["unterminated", "a\nb", 2], ["empty", "", 0],
    ["multiple chunks", `${"x".repeat(99)}\n`.repeat(2_000), 2_000],
    ["binary", Buffer.from([0x50, 0x00, 0x51]), undefined],
    ["oversized", "x".repeat(MAX_UNTRACKED_BYTES + 1), undefined],
  ] as const) {
    const file = join(dir, name);
    writeFileSync(file, text);
    assert.deepEqual(await readLineCount(file), lines === undefined ? undefined
      : { lines, size: Buffer.byteLength(text), mtimeMs: statSync(file).mtimeMs }, name);
  }
  assert.equal(await readLineCount(join(dir, "missing.txt")), undefined);
  assert.equal(await readLineCount(dir), undefined, "a directory is not a file");
});

test("one real repository tracks WIP, partial commits, renames and a damaged HEAD", async (t) => {
  const keepText = "line\n".repeat(999) + "extra\n";
  const dir = committedRepository(t, { "a.txt": "one\ntwo\nthree\n", "keep.txt": keepText });
  const file = join(dir, "a.txt");
  writeFileSync(file, "one\ntwo\nthree\nfour\n");
  writeFileSync(join(dir, "notes.md"), "alpha\nbeta\ngamma\n");
  const tracker = trackedRepo(t, dir);
  await refreshAndExpectSample(tracker, 4, 0, 2); // existing tracked +1 and untracked +3
  await refreshAndExpectSample(tracker, 4, 0, 2);

  git(dir, "add", "a.txt");
  appendFileSync(file, "five\n");
  await refreshAndExpectSample(tracker, 5, 0, 2); // staged +1 and unstaged +1 count once against HEAD
  git(dir, "add", "notes.md");
  await refreshAndExpectSample(tracker, 5, 0, 2); // a staged new file is no longer also untracked

  writeFileSync(file, `${"x".repeat(50)}\n`.repeat(1_000));
  await refreshAndExpectSample(tracker, 1_003, 3, 2);
  writeFileSync(file, "one\ntwo\nthree\nfour\nfive\n");
  await refreshAndExpectSample(tracker, 5, 0, 2); // returning to the WIP content erases rewrite history

  appendFileSync(join(dir, "keep.txt"), "preexisting\n");
  await refreshAndExpectSample(tracker, 6, 0, 3);
  git(dir, "add", "a.txt");
  git(dir, "commit", "-q", "-m", "partial", "--", "a.txt");
  await refreshAndExpectSample(tracker, 4, 0, 2); // committed +2 disappears; dirty keep and staged notes remain
  renameSync(join(dir, "keep.txt"), join(dir, "renamed.txt"));
  git(dir, "add", "-A");
  await refreshAndExpectSample(tracker, 4, 0, 2); // rename preserves 1000 unchanged lines, without a phantom deletion

  renameSync(join(dir, "renamed.txt"), join(dir, "keep.txt"));
  writeFileSync(join(dir, "keep.txt"), keepText);
  git(dir, "reset", "-q", "HEAD", "--", ".");
  rmSync(join(dir, "notes.md"));
  await refreshAndExpectSample(tracker, 0, 0, 0); // reverting all remaining WIP clears the segment

  appendFileSync(file, "last change\n");
  await refreshAndExpectSample(tracker, 1, 0, 1);
  const good = tracker.session();
  const branch = execFileSync("git", ["symbolic-ref", "HEAD"], { cwd: dir, encoding: "utf8" }).trim();
  const tree = execFileSync("git", ["rev-parse", "HEAD^{tree}"], { cwd: dir, encoding: "utf8" }).trim();
  for (const badRef of ["f".repeat(40), "not-a-sha", tree]) {
    writeFileSync(join(dir, ".git", branch), `${badRef}\n`);
    await refreshAndExpectSample(tracker, 1, 0, 1); // damaged HEAD retains the last good sample
    assert.deepEqual(tracker.session(), good, "a damaged HEAD does not publish an observation");
  }
});

test("real git: untracked text counts; ignored, binary and oversized do not", async (t) => {
  const dir = committedRepository(t, {
    "a.txt": "one\ntwo\nthree\n", ".gitignore": "ignored.txt\n", "b.bin": Buffer.from([0, 1, 2]),
  });
  writeFileSync(join(dir, "ignored.txt"), "x\ny\nz\n");
  writeFileSync(join(dir, "text.md"), "a\nb\nc\n");
  writeFileSync(join(dir, "bin.dat"), Buffer.from([0x50, 0x00, 0x51, 0x0a]));
  writeFileSync(join(dir, "huge.txt"), "x".repeat(MAX_UNTRACKED_BYTES + 1));
  const tracker = trackedRepo(t, dir);
  await refreshAndExpectSample(tracker, 3, 0, 1);

  // A tracked deletion counts its lines; a tracked binary change counts as a
  // file with no line counts — exactly what git reports.
  rmSync(join(dir, "a.txt"));
  writeFileSync(join(dir, "b.bin"), Buffer.from([0, 1, 2, 3]));
  await refreshAndExpectSample(tracker, 3, 3, 3);
});

test("rename and untracked paths with tabs and newlines count as whole paths", { skip: process.platform === "win32" }, async t => {
  const before = "before\tname\n.txt";
  const after = "renamed\n\tname.txt";
  const untracked = "new\t\nfile.txt";
  const dir = committedRepository(t, { [before]: "line\n".repeat(200) });
  renameSync(join(dir, before), join(dir, after));
  appendFileSync(join(dir, after), "appended\n");
  git(dir, "add", "-A");
  writeFileSync(join(dir, untracked), "same size");
  let notifications = 0;
  const tracker = trackedRepo(t, dir, { onUpdate: () => notifications++ });
  await refreshAndExpectSample(tracker, 2, 0, 2);
  const head = execFileSync("git", ["rev-parse", "HEAD"], { cwd: dir, encoding: "utf8" }).trim();
  assert.deepEqual(tracker.session(), { rev: head, observations: 1 });

  await refreshAndExpectSample(tracker, 2, 0, 2);
  assert.equal(notifications, 1);
  assert.deepEqual(tracker.session(), { rev: head, observations: 2 });

  writeFileSync(join(dir, untracked), "same\nsize");
  utimesSync(join(dir, untracked), 500, 500); // changed mtime, unchanged size
  await refreshAndExpectSample(tracker, 3, 0, 2);
  assert.equal(notifications, 2);
});

test("Git footer counts at most the first 200 untracked paths and at most 256 KiB per file", async t => {
  const dir = committedRepository(t, { "tracked.txt": "base\n" });
  writeFileSync(join(dir, "000.txt"), "a".repeat(MAX_UNTRACKED_BYTES));
  writeFileSync(join(dir, "001.txt"), "a".repeat(MAX_UNTRACKED_BYTES + 1));
  writeFileSync(join(dir, "002.txt"), "");
  for (let i = 3; i < MAX_UNTRACKED_FILES; i++) {
    writeFileSync(join(dir, `${String(i).padStart(3, "0")}.txt`), "line\n");
  }
  writeFileSync(join(dir, "z-after-limit.txt"), "not counted\nnot counted\n");
  const tracker = trackedRepo(t, dir);
  await refreshAndExpectSample(tracker, 198, 0, 199);

  rmSync(join(dir, "003.txt"));
  await refreshAndExpectSample(tracker, 199, 0, 199);
});

test("an unreadable untracked file is not counted as an empty file, even after being cached", {
  skip: process.platform === "win32" || process.getuid?.() === 0,
}, async t => {
  const dir = committedRepository(t, { "tracked.txt": "base\n" });
  const file = join(dir, "untracked.txt");
  writeFileSync(file, "a\n");
  const tracker = trackedRepo(t, dir);
  await refreshAndExpectSample(tracker, 1, 0, 1);
  chmodSync(file, 0o000);
  await refreshAndExpectSample(tracker, 0, 0, 0);
  chmodSync(file, 0o600);
  await refreshAndExpectSample(tracker, 1, 0, 1);
});

test("a subdirectory samples the whole repository independently of staging", async (t) => {
  const dir = committedRepository(t, { "tracked.txt": "base\n" });
  const sub = join(dir, "sub");
  mkdirSync(sub);
  writeFileSync(join(dir, "tracked.txt"), "base\nchanged\n");
  writeFileSync(join(dir, "outside-new.txt"), "outside-a\noutside-b\n");
  writeFileSync(join(sub, "inside-new.txt"), "inside-a\ninside-b\ninside-c\n");
  const root = trackedRepo(t, dir), child = trackedRepo(t, sub);
  await refreshAndExpectSample(root, 6, 0, 3);
  await refreshAndExpectSample(child, 6, 0, 3);
  git(dir, "add", "outside-new.txt");
  await refreshAndExpectSample(root, 6, 0, 3);
  await refreshAndExpectSample(child, 6, 0, 3);
});

test("real git: an unborn HEAD counts staged new files and their unstaged edits", async (t) => {
  const dir = tempDir(t, "metis-pi-unborn-");
  git(dir, "init", "-q");
  assert.deepEqual(await resolveHead(dir), { kind: "unborn" }, "a live branch with no commits");
  writeFileSync(join(dir, "staged.txt"), "a\nb\nc\n");
  git(dir, "add", "staged.txt");
  appendFileSync(join(dir, "staged.txt"), "d\ne\n");
  writeFileSync(join(dir, "untracked.txt"), "x\ny\n");
  const tracker = trackedRepo(t, dir);
  await refreshAndExpectSample(tracker, 7, 0, 2);
  assert.equal(tracker.session().rev, undefined, "no HEAD yet");

  // Staging the rest does not change the work-tree sample.
  git(dir, "add", "staged.txt");
  await refreshAndExpectSample(tracker, 7, 0, 2);

  // The first commit turns the empty-tree baseline into a real HEAD.
  git(dir, "add", "-A");
  git(dir, "commit", "-q", "-m", "first");
  await refreshAndExpectSample(tracker, 0, 0, 0);
  const head = await resolveHead(dir);
  assert.equal(head.kind, "head");
  assert.match(head.kind === "head" ? head.rev : "", /^[0-9a-f]{40}$/);
});

test("createLineCountCache reuses unchanged metadata and refreshes changed files", async (t) => {
  const dir = tempDir(t, "metis-pi-cache-");
  const file = join(dir, "f.txt");
  writeFileSync(file, "a\nb\n");
  let reads = 0;
  const cache = createLineCountCache({
    read: async (path) => {
      reads += 1;
      return await readLineCount(path);
    },
  });
  assert.equal((await cache.count(file))?.lines, 2);
  assert.equal((await cache.count(file))?.lines, 2);
  assert.equal(reads, 1, "unchanged size+mtime is served from the cache");
  writeFileSync(file, "a\nb\nc\n");
  assert.equal((await cache.count(file))?.lines, 3);
  assert.equal(reads, 2);
  cache.clear();
  assert.equal((await cache.count(file))?.lines, 3);
  assert.equal(reads, 3, "clear() drops the entry");
});
