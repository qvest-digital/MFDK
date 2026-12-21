// Offline dry run. Pass the directory of an installed renovate@45.46.0.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";

const load = name => import(resolve(process.argv[2], "dist", name + ".js"));
await (await load("logger/index")).init();
const { GlobalConfig } = await load("config/global");
GlobalConfig.set({ localDir: import.meta.dirname });
const { compile } = await load("util/template/index");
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
const packages = {};
const sha = "b".repeat(40);
async function extract(manager, packageFile, options = {}) {
  const { extractPackageFile } = await load("modules/manager/" + manager + "/index");
  const file = await extractPackageFile(files[packageFile], packageFile, options);
  for (const dep of file.deps) {
    dep.packageName ??= dep.depName;
    const next = dep.currentValue === "v0.0.0" ? "v1.2.3" : "1.2.3";
    dep.updates = dep.currentValue?.endsWith("0.0.0")
      ? [{ updateType: "major", newValue: next, newVersion: next, newDigest: dep.currentDigest && sha }]
      : [];
  }
  (packages[manager.split("/").pop()] ??= []).push({ ...file, packageFile });
}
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
await extract("dockerfile", "Dockerfile");
await extract("github-actions", ".github/workflows/release.yml");
for (const rule of preset.customManagers) {
  for (const path of Object.keys(files)) {
    if (rule.managerFilePatterns.some(p => new RegExp(p.slice(1, -1)).test(path))) {
      await extract("custom/regex", path, rule);
    }
  }
}
const { branches } = await branchifyUpgrades(settings, packages);
assert.equal(branches.length, 2);
const group = branches.find(b => b.branchName === "renovate/mfdk");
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
  const replacement = compile(update.autoReplaceStringTemplate, update);
  assert.equal(replacement, update.replaceString.replace(pin.currentDigest, sha)
    .replace("v0.0.0", "v1.2.3"));
}
