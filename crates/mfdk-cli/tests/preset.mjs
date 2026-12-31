// Offline dry run. Pass the directory Renovate is installed in; ci.yml's
// RENOVATE_IMAGE names the version it runs on.
import assert from "node:assert/strict";
import { tmpdir } from "node:os";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { resolve } from "node:path";

const load = name => import(resolve(process.argv[2], "dist", name + ".js"));
await (await load("logger/index")).init();
const { GlobalConfig } = await load("config/global");
const localDir = mkdtempSync(resolve(tmpdir(), "mfdk-preset-"));
process.on("exit", () => rmSync(localDir, { recursive: true, force: true }));
GlobalConfig.set({ localDir });
const { fetchUpdates } = await load("workers/repository/process/fetch");
const { doAutoReplace } = await load("workers/repository/update/branch/auto-replace");
const { getDatasourceFor } = await load("modules/datasource/common");
const memory = await load("util/cache/memory/index");
const { applyPackageRules } = await load("util/package-rules/index");
const { getConfig } = await load("config/defaults");
const { branchifyUpgrades } = await load("workers/repository/updates/branchify");
const { resolveConfigPresets } = await load("config/presets/index");
const read = path => readFileSync(new URL(path, import.meta.url), "utf8");
const files = {};
for (const part of read("fixtures/new-demo.txt").split(/^==> /m).slice(1)) {
  const [path, body] = part.split(" <==\n");
  files[path] = body;
}
const consumer = JSON.parse(files["renovate.json"]);
assert.equal(consumer.extends.pop(), "github>qvest-digital/MFDK:mfdk");
const preset = JSON.parse(read("../../../mfdk.json"));
const { config } = await resolveConfigPresets({ ...consumer, ...preset });
const settings = { ...getConfig(), ...config, errors: [], warnings: [] };

const initial = "a".repeat(40);
const sha = "b".repeat(40);
// A raw Git revision must never race the versioned commit update.
const { extractPackageFile } = await load("modules/manager/cargo/index");
async function cargoPin(text) {
  const cargo = await extractPackageFile(text, "Cargo.toml", {});
  const dep = cargo.deps.find(dep => dep.depName === "mfdk");
  return applyPackageRules({ ...settings, manager: "cargo", ...dep });
}
const pin = await cargoPin(files["Cargo.toml"]);
assert.equal(pin.enabled, false);
const tagged = await cargoPin(files["Cargo.toml"].replace(/rev = "[a-f0-9]+"/, 'tag = "v0.0.0"'));
assert.equal(tagged.groupName, "mfdk");

files.Dockerfile += "\nFROM example/other:0.0.0\n";
const ci = ".github/workflows/ci.yml";
const container = files[ci].split("\n").find(line => line.includes("container:"));
files[ci] = files[ci].replace(container, "    # " + container + "\n" + container)
  + "\n  other:\n" + container + "\n";

// Only the feeds are synthetic. Run lookup, grouping and file replacement
// against the same base twice, as for an unmerged proposal.
async function plan(tag, image, from = "0.0.0", tags = undefined) {
  memory.init();
  const git = getDatasourceFor("github-tags");
  git.getReleases = async () => ({ releases: tags ?? [
    { version: "v0.0.0", newDigest: pin.currentDigest },
    { version: "v1.2.2", newDigest: initial },
    // No release tag, yet Renovate reads it as 9.0.0.
    { version: "v9.0", newDigest: "c".repeat(40) },
    ...(tag === "1.2.3" ? [{ version: "v1.2.3", newDigest: sha }] : []),
    // A candidate reaches no function on a final release.
    { version: "v1.2.4-rc.1", newDigest: "d".repeat(40) },
  ] });
  getDatasourceFor("docker").getReleases = async () => ({
    releases: [from, image].map(version => ({ version })),
  });
  const packages = {};
  async function extract(manager, packageFile, options = {}) {
    const { extractPackageFile } = await load("modules/manager/" + manager + "/index");
    const file = await extractPackageFile(files[packageFile], packageFile, options);
    for (const dep of file.deps) {
      dep.packageName ??= dep.depName;
      if (!dep.currentValue?.endsWith(from)) dep.enabled = false;
    }
    (packages[manager.split("/").pop()] ??= []).push({ ...file, packageFile });
  }
  await extract("dockerfile", "Dockerfile");
  await extract("github-actions", ".github/workflows/release.yml");
  for (const rule of preset.customManagers) {
    for (const path of Object.keys(files)) {
      if (rule.managerFilePatterns.some(p => new RegExp(p.slice(1, -1)).test(path))) {
        await extract("custom/regex", path, rule);
      }
    }
  }
  await fetchUpdates(settings, packages);
  const { branches } = await branchifyUpgrades(settings, packages);
  return branches;
}

async function rebuild(branch) {
  const writes = {};
  for (const update of branch.upgrades) {
    const path = update.packageFile;
    writes[path] = await doAutoReplace(update, writes[path] ?? files[path], false);
  }
  return writes;
}

const first = await plan("1.2.2", "1.2.2");
const open = first.find(b => b.branchName === "renovate/mfdk-1.2.2");
assert.ok(open.upgrades.length >= open.minimumGroupSize);
const original = await rebuild(open);
assert.equal(Object.keys(original).length, 4);

// Existing branches bypass minimumGroupSize. A refresh must either retire
// the previous branch or reproduce all four files, including both commits.
const branches = await plan("1.2.3", "1.2.2");
const refresh = branches.find(b => b.branchName === open.branchName);
if (refresh) {
  const rebuilt = await rebuild(refresh);
  assert.deepEqual(Object.keys(rebuilt).sort(), Object.keys(original).sort());
  assert.deepEqual(rebuilt, original);
}
assert.equal(branches.length, 2);
const group = branches.find(b => b.branchName === "renovate/mfdk-1.2.3");
// A smaller minimum opens an update that misses a pin.
assert.equal(group.minimumGroupSize, group.upgrades.length);
for (const update of group.upgrades.filter(u => u.packageFile === ci)) {
  assert.equal(update.replaceString, "\n" + container);
}
assert.match(group.prTitle, /^deps\(mfdk\): /);
assert.deepEqual(group.upgrades.map(u => u.packageFile).sort(), [
  ".github/workflows/ci.yml", ".github/workflows/ci.yml",
  ".github/workflows/release.yml", "Cargo.toml", "Dockerfile", "Dockerfile",
]);
assert.equal(branches.find(b => b !== group).depName, "example/other");
const commits = group.upgrades.filter(u => u.currentDigest);
assert.equal(commits.length, 2);
for (const update of commits) {
  assert.equal(update.currentDigest, pin.currentDigest);
  const digest = await applyPackageRules({
    ...settings, packageName: update.packageName, updateType: "digest",
  });
  assert.equal(digest.enabled, false);
}
const writes = await rebuild(group);
for (const [path, content] of Object.entries(writes)) {
  assert.equal(content, original[path].replaceAll(initial, sha).replaceAll("1.2.2", "1.2.3"));
  if (path === ci) {
    assert.equal(content.split(container.replace("0.0.0", "1.2.3")).length - 1, 2);
  } else if (path === "Dockerfile") {
    assert.match(content, /mfdk-builder:1\.2\.3/);
    assert.match(content, /mfdk-runtime:1\.2\.3/);
  } else {
    assert.ok(content.includes(sha) && content.includes("# v1.2.3"));
  }
}

// A function on a release candidate moves to the next one in all six
// places, the suffix included.
const finals = { ...files };
for (const path of Object.keys(files)) {
  files[path] = files[path].replace(/(mfdk-(?:builder|runtime):|# v)0\.0\.0/g, (_, at) => at + "0.1.0-rc.1");
}
const candidates = await plan("0.1.0-rc.2", "0.1.0-rc.2", "0.1.0-rc.1", [
  { version: "v0.1.0-rc.1", newDigest: pin.currentDigest },
  { version: "v0.1.0-rc.2", newDigest: sha },
]);
const next = candidates.find(b => b.branchName === "renovate/mfdk-0.1.0");
assert.equal(next.upgrades.length, next.minimumGroupSize);
const moved = Object.values(await rebuild(next)).join("");
assert.equal(moved.split("0.1.0-rc.2").length - 1, 6);
assert.equal(moved.split(sha).length - 1, 2);
assert.ok(!moved.includes("rc.2-rc"));
Object.assign(files, finals);

// The scaffold pins every action by commit; an update moves the commit
// and the version beside it.
memory.init();
const actionTags = getDatasourceFor("github-tags");
actionTags.getReleases = async () => ({ releases: [{ version: "v99.0.0", newDigest: sha }] });
actionTags.getDigest = async () => sha;
const workflows = { "github-actions": [] };
const { extractPackageFile: extractActions } = await load("modules/manager/github-actions/index");
for (const path of Object.keys(files).filter(p => p.startsWith(".github/workflows/"))) {
  const file = await extractActions(files[path], path, {});
  const deps = file.deps.filter(d => d.depType === "action" && !d.depName.startsWith("qvest-digital/"));
  for (const dep of deps) dep.packageName ??= dep.depName;
  if (deps.length) workflows["github-actions"].push({ ...file, deps, packageFile: path });
}
const pinned = workflows["github-actions"].flatMap(f => f.deps);
assert.ok(pinned.length);
for (const dep of pinned) assert.match(dep.currentDigest ?? "", /^[0-9a-f]{40}$/, dep.depName);
await fetchUpdates(settings, workflows);
const updated = (await branchifyUpgrades(settings, workflows)).branches.flatMap(b => b.upgrades);
assert.equal(new Set(updated.map(u => u.depName)).size, new Set(pinned.map(d => d.depName)).size);
for (const update of updated) {
  const text = await doAutoReplace(update, files[update.packageFile], false);
  assert.ok(text.includes(`${update.depName}@${sha} # ${update.newValue}`), update.depName);
}
