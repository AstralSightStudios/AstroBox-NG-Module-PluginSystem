import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { mkdir, mkdtemp, readFile, rm, symlink, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import { inflateRawSync } from "node:zlib";
import { pack } from "../src/pack.js";

const cli = fileURLToPath(new URL("../bin/astrobox-pack.js", import.meta.url));
const execute = promisify(execFile);

// Use the central directory so tests also check file names/order independently of the ZIP writer.
function readArchive(bytes) {
  const end = bytes.length - 22;
  assert.equal(bytes.readUInt32LE(end), 0x06054b50);
  const count = bytes.readUInt16LE(end + 10);
  let offset = bytes.readUInt32LE(end + 16);
  const files = new Map();
  for (let i = 0; i < count; i++) {
    assert.equal(bytes.readUInt32LE(offset), 0x02014b50);
    const method = bytes.readUInt16LE(offset + 10);
    const size = bytes.readUInt32LE(offset + 20);
    const nameSize = bytes.readUInt16LE(offset + 28);
    const name = bytes.toString("utf8", offset + 46, offset + 46 + nameSize);
    const local = bytes.readUInt32LE(offset + 42);
    assert.equal(bytes.readUInt32LE(local), 0x04034b50);
    const start = local + 30 + bytes.readUInt16LE(local + 26) + bytes.readUInt16LE(local + 28);
    const payload = bytes.subarray(start, start + size);
    assert.ok(method === 0 || method === 8);
    assert.ok(!files.has(name));
    files.set(name, method === 8 ? inflateRawSync(payload) : payload);
    offset += 46 + nameSize + bytes.readUInt16LE(offset + 30) + bytes.readUInt16LE(offset + 32);
  }
  return files;
}

async function project(t, overrides = {}) {
  const root = await mkdtemp(path.join(os.tmpdir(), "astrobox-sdk-test-"));
  t.after(() => rm(root, { recursive: true, force: true }));
  const manifest = {
    name: "test-plugin", icon: "icon.svg", version: "1.0.0", description: "", author: "Test",
    website: "", entry: "backend/main.mjs", runtime: "javascript", wasi_version: 0,
    api_level: 5, permissions: [], additional_files: ["backend/helper.mjs", "backend/schema.json"],
    ...overrides,
  };
  async function write(name, contents) {
    const output = path.join(root, name);
    await mkdir(path.dirname(output), { recursive: true });
    await writeFile(output, contents);
  }
  await Promise.all([
    write("manifest.json", JSON.stringify(manifest)),
    write("icon.svg", '<svg xmlns="http://www.w3.org/2000/svg"/>'),
    write("backend/main.mjs", 'export { onLoad } from "./helper.mjs";'),
    write("backend/helper.mjs", "export function onLoad() {}"),
    write("backend/schema.json", "{}"),
    write("unlisted.txt", "not included"),
  ]);
  return { root, write };
}

const svg = '<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"><path d="M0 0h1v1z"/></svg>';

test("CLI packages only declared files and accepts a prebuilt web entry", async (t) => {
  const { root, write } = await project(t, { web_entry: "dist/app.html", enableSettingsButton: true });
  const html = "<!doctype html><title>Test</title><p>Hello 🌙</p>";
  await write("dist/app.html", html);
  const result = await execute(process.execPath, [cli, "pack", root]);
  const output = path.join(root, "test-plugin.abp");
  assert.equal(result.stdout.trim(), await pack({ project: root, out: output }));
  const archive = readArchive(await readFile(output));
  assert.deepEqual([...archive.keys()], ["manifest.json", "backend/helper.mjs", "backend/main.mjs", "backend/schema.json", "dist/app.html", "icon.svg"]);
  const manifest = JSON.parse(archive.get("manifest.json"));
  assert.deepEqual(manifest.additional_files, ["backend/helper.mjs", "backend/schema.json", "dist/app.html"]);
  assert.equal(manifest.icon, "icon.svg");
  assert.equal(manifest.enableSettingsButton, true);
  assert.equal(archive.get("dist/app.html").toString(), html);
});

test("build inlines JavaScript, CSS and web assets at the declared archive path", async (t) => {
  const { root, write } = await project(t, { web_entry: "dist/app.html" });
  await Promise.all([
    write("web/index.html", '<!doctype html><title>Example</title><link rel="stylesheet" href="./style.css"><img src="./shape.svg"><script type="module" src="./main.js"></script>'),
    write("web/main.js", 'import shape from "./shape.svg"; document.title = "packed from js" + shape;'),
    write("web/style.css", 'body { background: url("./shape.svg"); color: red }'),
    write("web/shape.svg", svg),
  ]);
  const archive = readArchive(await readFile(await pack({ project: root, web: "web/index.html" })));
  const html = archive.get("dist/app.html").toString();
  assert.match(html, /<script[^>]*>[^<]*packed from js/);
  assert.match(html, /<style\b[^>]*>[^<]+background:[^<]+data:image\/svg\+xml/);
  assert.match(html, /<img src="data:image\/svg\+xml/);
  assert.doesNotMatch(html, /(?:main\.js|style\.css|shape\.svg)/);
  assert.ok(![...archive.keys()].some((name) => name.startsWith("web/")));
});

test("rejects a web build that would require a second packaged web asset", async (t) => {
  const { root, write } = await project(t, { web_entry: "web/index.html" });
  await Promise.all([
    write("web/index.html", '<!doctype html><script type="module" src="./main.js"></script>'),
    write("web/main.js", 'import shape from "./shape.svg?no-inline"; document.title = shape;'),
    write("web/shape.svg", svg),
  ]);
  await assert.rejects(pack({ project: root, web: "web/index.html" }), /must emit only one HTML file/);
});

test("supports a headless package with the default component runtime", async (t) => {
  const { root, write } = await project(t, {
    runtime: undefined, entry: "plugin.wasm", additional_files: undefined, wasi_version: 2,
  });
  await write("plugin.wasm", Buffer.from([0x00, 0x61, 0x73, 0x6d, 0x0d, 0, 1, 0]));
  const archive = readArchive(await readFile(await pack({ project: root })));
  assert.deepEqual([...archive.keys()], ["manifest.json", "icon.svg", "plugin.wasm"]);
  assert.equal(JSON.parse(archive.get("manifest.json")).runtime, undefined);
  await assert.rejects(pack({ project: root, web: "index.html" }), /--web requires web_entry/);
});

test("rejects oversized or invalid UTF-8 prebuilt HTML", async (t) => {
  const { root, write } = await project(t, { web_entry: "app.html" });
  await write("app.html", Buffer.from([0xff]));
  await assert.rejects(pack({ project: root }), /app\.html must be UTF-8/);
  await write("app.html", Buffer.alloc(8 * 1024 * 1024 + 1, "a"));
  await assert.rejects(pack({ project: root }), /8 MiB HTML limit/);
});

test("rejects unsupported runtimes, nonportable paths, case collisions and missing staged files", async (t) => {
  for (const [overrides, expected] of [
    [{ runtime: "node" }, /runtime must be/],
    [{ api_level: 4 }, /api_level: 5/],
    [{ additional_files: ["../secret"] }, /portable, relative file path/],
    [{ additional_files: ["C:/secret"] }, /portable, relative file path/],
    [{ additional_files: ["backend/aux.json"] }, /portable, relative file path/],
    [{ additional_files: ["MANIFEST.JSON"] }, /root manifest\.json/],
    [{ additional_files: ["Backend/extra.json"] }, /Conflicting archive paths/],
    [{ additional_files: ["backend/missing.json"] }, /Cannot read project file/],
  ]) {
    const { root } = await project(t, overrides);
    await assert.rejects(pack({ project: root }), expected);
  }
});

test("does not follow symlinked staging paths", { skip: process.platform === "win32" }, async (t) => {
  const { root } = await project(t, { additional_files: ["link/a.txt"] });
  await symlink(os.tmpdir(), path.join(root, "link"));
  await assert.rejects(pack({ project: root }), /not a symlink or directory/);
});
