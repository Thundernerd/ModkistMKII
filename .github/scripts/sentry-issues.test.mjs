import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const scriptsDir = path.dirname(fileURLToPath(import.meta.url));

// Runs sentry-issues.sh with one new Sentry issue whose latest event is `event`,
// and returns the titles of the GitHub issues it files. `curl`, `gh` and `date`
// are stubs: nothing leaves the machine.
function titlesFiledFor(t, event, env = {}) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "sentry-issues-"));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const issues = [
    { id: "1", shortId: "MODKIST-1", title: "boom", firstSeen: "2026-11-23T00:00:00Z" },
  ];
  fs.writeFileSync(path.join(dir, "issues.json"), JSON.stringify(issues));
  fs.writeFileSync(path.join(dir, "event.json"), event === null ? "" : JSON.stringify(event));
  const stub = (name, body) =>
    fs.writeFileSync(path.join(dir, name), `#!/usr/bin/env bash\n${body}\n`, { mode: 0o755 });
  stub(
    "curl",
    `case "\${@: -1}" in */events/latest/) ${event === null ? "exit 22" : `cat "${dir}/event.json"`} ;; *) cat "${dir}/issues.json" ;; esac`,
  );
  stub(
    "gh",
    `if [ "$1 $2" = "issue create" ]; then
       while [ "$1" != "--title" ]; do shift; done
       echo "$2" >> "${dir}/filed"; echo https://example.invalid/1
     fi`,
  );
  // Every time is the same, so the issue is always inside the lookback window.
  stub("date", "echo 1000");

  execFileSync("bash", [path.join(scriptsDir, "sentry-issues.sh")], {
    cwd: dir,
    env: {
      ...process.env,
      PATH: `${dir}${path.delimiter}${process.env.PATH}`,
      SENTRY_AUTH_TOKEN: "token",
      SENTRY_ORG: "org",
      SENTRY_PROJECTS: "project",
      GH_REPO: "owner/repo",
      MIN_RELEASE: "1.0.6",
      ...env,
    },
    stdio: "pipe",
  });

  const filed = path.join(dir, "filed");
  return fs.existsSync(filed) ? fs.readFileSync(filed, "utf8").trim().split("\n") : [];
}

const FILED = ["[Sentry] MODKIST-1: boom"];
const eventFrom = (version) => ({ eventID: "e", release: { version: `modkistmkii@${version}` } });

for (const version of ["1.0.0-rc.7", "1.0.3", "1.0.5", "1.0.6-rc.1", "0.9.99"]) {
  test(`files nothing for an event from ${version}, older than MIN_RELEASE`, (t) => {
    assert.deepEqual(titlesFiledFor(t, eventFrom(version)), []);
  });
}

for (const version of ["1.0.6", "1.0.10", "1.1.0", "1.1.0-rc.1", "2.0.0+build.5"]) {
  test(`files an event from ${version}, not older than MIN_RELEASE`, (t) => {
    assert.deepEqual(titlesFiledFor(t, eventFrom(version)), FILED);
  });
}

test("reads a release given as plain text", (t) => {
  assert.deepEqual(titlesFiledFor(t, { eventID: "e", release: "modkistmkii@1.0.3" }), []);
});

test("files an event without a release, or with one that is not a version", (t) => {
  assert.deepEqual(titlesFiledFor(t, { eventID: "e", release: null }), FILED);
  assert.deepEqual(titlesFiledFor(t, { eventID: "e", release: { version: "abc123" } }), FILED);
});

test("files an issue whose latest event could not be fetched", (t) => {
  assert.deepEqual(titlesFiledFor(t, null), FILED);
});

test("files every release when MIN_RELEASE is not set", (t) => {
  assert.deepEqual(titlesFiledFor(t, eventFrom("1.0.0-rc.1"), { MIN_RELEASE: "" }), FILED);
});
