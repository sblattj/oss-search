import { test } from "node:test";
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

const ROOT = fileURLToPath(new URL("../../../", import.meta.url));
const OWN = JSON.parse(readFileSync(new URL("../package.json", import.meta.url), "utf8")).name;

/**
 * The packages that the npx and bunx examples in a markdown text run, in shell
 * lines and in JSON client settings alike. Only code counts, not prose.
 */
function packagesRun(markdown) {
  const code = markdown.match(/```[\s\S]*?```|`[^`\n]+`/g) ?? [];
  return code.flatMap((block) => {
    const words = block.replace(/#.*$/gm, "").match(/[\w@./-]+/g) ?? [];
    return words.flatMap((word, i) => {
      if (word !== "npx" && word !== "bunx") return [];
      const name = words.slice(i + 1).find((w) => !w.startsWith("-") && w !== "args");
      return name ? [name.replace(/(?<=.)@.*$/, "")] : [];
    });
  });
}

test("reads the package out of every form of example", () => {
  assert.deepEqual(packagesRun("```sh\nnpx -y some-tool --live # npx\n```"), ["some-tool"]);
  assert.deepEqual(packagesRun('```json\n{"command": "npx",\n "args": ["some-tool"]}\n```'), ["some-tool"]);
  assert.deepEqual(packagesRun('```json\n{"command": ["bunx", "@a/b@1.2.3"]}\n```'), ["@a/b"]);
  assert.deepEqual(packagesRun("the `npx` form, or npx in prose, or `npx some-tool`"), ["some-tool"]);
});

test("every npx and bunx example in the docs runs our own package", () => {
  const files = execFileSync("git", ["ls-files", "-z", "*.md"], { cwd: ROOT, encoding: "utf8" })
    .split("\0")
    .filter(Boolean);
  const found = files.flatMap((file) =>
    packagesRun(readFileSync(ROOT + file, "utf8")).map((name) => ({ file, name }))
  );
  assert.ok(found.length >= 4, `only ${found.length} examples found`);
  assert.deepEqual(found.filter(({ name }) => name !== OWN), []);
});
