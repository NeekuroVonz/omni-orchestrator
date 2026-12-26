// Writes THIRD-PARTY-LICENSES.txt, which goes into the installers: every library that ends up
// in the app on macOS or Windows, with its license. Runs before each `tauri build`.
import { execFileSync } from "node:child_process";
import { readdirSync, readFileSync, writeFileSync } from "node:fs";
import { basename, dirname, join } from "node:path";

const root = join(import.meta.dirname, "..");
const TARGETS = [
  "aarch64-apple-darwin",
  "x86_64-apple-darwin",
  "aarch64-pc-windows-msvc",
  "x86_64-pc-windows-msvc",
];
// Tailwind is a build tool, but its base styles are part of the app.
const NPM = ["@tauri-apps/api", "react", "react-dom", "scheduler", "tailwindcss"];

const MIT = `Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.`;
const mit = (holder) => `MIT License\n\nCopyright (c) ${holder}\n\n${MIT}`;

// Code that no package's own license file covers.
const OTHERS = [
  ["Rust standard library", "https://github.com/rust-lang/rust", "MIT OR Apache-2.0", mit("The Rust Project contributors")],
  [
    "Microsoft WebView2 loader (Windows only)",
    "https://www.nuget.org/packages/Microsoft.Web.WebView2",
    "BSD-3-Clause",
    `Copyright (C) Microsoft Corporation. All rights reserved.

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are
met:

   * Redistributions of source code must retain the above copyright
notice, this list of conditions and the following disclaimer.
   * Redistributions in binary form must reproduce the above
copyright notice, this list of conditions and the following disclaimer
in the documentation and/or other materials provided with the
distribution.
   * The name of Microsoft Corporation, or the names of its contributors
may not be used to endorse or promote products derived from this
software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS
"AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT
LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR
A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT
OWNER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL,
SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT
LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE,
DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY
THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT
(INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.`,
  ],
];

const read = (path) => readFileSync(path, "utf8").replaceAll("\r\n", "\n").trim();

/** Rust packages that are linked into the app, without build tools and macros. */
function crates() {
  const found = new Map();
  for (const target of TARGETS) {
    const args = ["metadata", "--format-version", "1", "--locked", "--filter-platform", target];
    const metadata = JSON.parse(
      execFileSync("cargo", args, {
        cwd: join(root, "src-tauri"),
        encoding: "utf8",
        maxBuffer: 2 ** 28,
        stdio: ["ignore", "pipe", "inherit"],
      }),
    );
    const packages = new Map(metadata.packages.map((item) => [item.id, item]));
    const nodes = new Map(metadata.resolve.nodes.map((node) => [node.id, node]));
    const seen = new Set();
    const queue = [metadata.resolve.root];
    for (let id = queue.pop(); id; id = queue.pop()) {
      const item = packages.get(id);
      if (seen.has(id) || item.targets.some(({ kind }) => kind.includes("proc-macro"))) continue;
      seen.add(id);
      if (id !== metadata.resolve.root) found.set(`${item.name} ${item.version}`, item);
      for (const { pkg, dep_kinds } of nodes.get(id).deps)
        if (dep_kinds.some(({ kind }) => kind === null)) queue.push(pkg);
    }
  }
  return [...found.values()];
}

/** The license files of a package, including those of code it contains. */
function licenseFiles({ manifest_path, license }) {
  const folder = dirname(manifest_path);
  const files = readdirSync(folder, { recursive: true, withFileTypes: true })
    .filter(
      (entry) =>
        entry.isFile() &&
        /^(un)?licen[cs]e|^copying|^notice|^copyright/i.test(entry.name) &&
        !/\.(rs|spdx|html)$/i.test(entry.name) &&
        // Not compiled: an encrypted variant of SQLite, and tests.
        !/[\\/](sqlcipher|tests?)([\\/]|$)/.test(entry.parentPath.slice(folder.length)),
    )
    .map((entry) => join(entry.parentPath, entry.name))
    .sort();
  // With a choice of licenses, MIT is enough.
  const choice = !/\bAND\b/.test(license);
  const mitOnly = files.filter((file) => dirname(file) === folder && /mit/i.test(basename(file)));
  if (!choice || mitOnly.length === 0) return files;
  return files.filter(
    (file) => !/apache|unlicense|zlib|bsd/i.test(basename(file)) || mitOnly.includes(file),
  );
}

// Some files only name the license. This tells them from the license itself.
const COMPLETE =
  /permission is hereby granted|permission to use, copy|redistribution and use|terms and conditions for use|mozilla public license version|free and unencumbered|boost software license|provided 'as-is'|cc0 1\.0 universal/i;
const isComplete = (texts) => texts.some((text) => COMPLETE.test(text));

const rust = crates();
const withFiles = rust.map((item) => ({ item, texts: licenseFiles(item).map(read) }));

/** For a package without the text of its license. */
function standardText(item) {
  const has = (test) => withFiles.find(({ item: other, texts }) => isComplete(texts) && test(other));
  const sibling = has((other) => item.repository && other.repository === item.repository && other.license === item.license);
  if (sibling) return sibling.texts;
  if (/\bMIT\b(?!-)/.test(item.license))
    return [mit(item.authors.join(", ") || `the authors of ${item.repository}`)];
  const same = has((other) => other.license === item.license);
  if (same) return same.texts;
  throw new Error(`${item.name} ${item.version} (${item.license}) has no license text`);
}

const entries = [
  ...withFiles.map(({ item, texts }) => ({
    name: `${item.name} ${item.version}`,
    license: item.license,
    source: item.repository ?? `https://crates.io/crates/${item.name}`,
    texts: isComplete(texts) ? texts : [...texts, ...standardText(item)],
  })),
  ...NPM.map((name) => {
    const folder = join(root, "node_modules", name);
    const { version, license } = JSON.parse(readFileSync(join(folder, "package.json"), "utf8"));
    const files = readdirSync(folder).filter((file) => /^licen[cs]e/i.test(file)).sort();
    if (files.length === 0) throw new Error(`${name} has no license file`);
    return {
      name: `${name} ${version}`,
      license,
      source: `https://www.npmjs.com/package/${name}`,
      texts: files.map((file) => read(join(folder, file))),
    };
  }),
  ...OTHERS.map(([name, source, license, text]) => ({ name, source, license, texts: [text] })),
];

// Libraries with the same text share one section.
const sections = new Map();
for (const { name, license, source, texts } of entries.sort((a, b) => (a.name < b.name ? -1 : 1)))
  for (const text of new Set(texts)) {
    const key = text.replace(/\s+/g, " ");
    if (!sections.has(key)) sections.set(key, { text, used: [] });
    sections.get(key).used.push(`${name} (${license})\n  ${source}`);
  }

const line = "=".repeat(80);
writeFileSync(
  join(root, "THIRD-PARTY-LICENSES.txt"),
  `OmniOrchestrator contains the software below. Each part keeps its own license.
Libraries under MPL-2.0 are used unchanged. Their source code is at the address given.

${[...sections.values()].map(({ text, used }) => `${line}\n${used.join("\n")}\n${line}\n\n${text}\n`).join("\n")}`,
);
console.log(`${entries.length} libraries, ${sections.size} license texts`);
