// Writes src-tauri/THIRD_PARTY_LICENSES.txt, the notices file every bundle carries: DeviceSteer's
// license, THIRD_PARTY_NOTICES.md, and the license texts of what the bundle is built from. `npm run
// bundle` runs it (tauri.bundle.conf.json); a plain `cargo build` and `tauri dev` don't need it.
//
// What is in it comes from Cargo.lock and package-lock.json, and each text from the package's own
// source, so an update needs no edit here. It stops the build instead of leaving something out: for
// a package without a license text, or with a license that isn't permissive, add the entry the
// error names after reading the package's license.
//
// The file is the same for every platform. It covers macOS and Windows together, so the Windows
// build on a pull request also finds a problem in a macOS-only crate before the release Mac does.
import { execFileSync } from "node:child_process";
import { existsSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { basename, dirname, join, relative, resolve, sep } from "node:path";
import { isPermissive } from "./spdx.mjs";

const app = resolve(import.meta.dirname, "..");
const root = resolve(app, "..");
const output = join(app, "src-tauri/THIRD_PARTY_LICENSES.txt");

const BINARIES = ["devicesteer-app", "devicesteer-cli"];
const TARGETS = ["aarch64-apple-darwin", "x86_64-apple-darwin", "x86_64-pc-windows-msvc"];

/** Packages accepted although their license isn't permissive, by name, with that license. */
const REVIEWED = {
  // File-level copyleft: the notices say where the unmodified source is.
  "option-ext": "MPL-2.0",
};

/**
 * Texts for packages published without one, from texts/. Tied to versions: a new version may ship
 * its own file, or have changed its license.
 */
const SUPPLIED = [
  {
    packages: ["alloc-stdlib@0.3.0"],
    texts: ["alloc-stdlib.txt"],
    source: "https://github.com/dropbox/rust-alloc-no-stdlib/blob/0a81fd6928ea3b33c8cd484aa4575d50ffb98012/LICENSE",
  },
  {
    packages: ["clipboard-win@5.4.3"],
    texts: ["clipboard-win.txt"],
    source: "https://github.com/DoumanAsh/clipboard-win/blob/ed27008ae5d1f10cfbb266de039f0fb35fd05a56/LICENSE",
  },
  {
    // The repository added its texts after these versions; LICENSE.md in both says which crates are MIT only.
    packages: ["block2@0.6.2", "objc2@0.6.5", "objc2-encode@4.1.0", "objc2-foundation@0.3.2"],
    texts: ["objc2-MIT.txt"],
    source: "https://github.com/madsmtm/objc2 (LICENSE-MIT.txt)",
  },
  {
    packages: [
      "dispatch2@0.3.1", "objc2-app-kit@0.3.2", "objc2-core-foundation@0.3.2", "objc2-core-graphics@0.3.2",
      "objc2-exception-helper@0.1.1", "objc2-osa-kit@0.3.2", "objc2-quartz-core@0.3.2", "objc2-web-kit@0.3.2",
    ],
    texts: ["objc2-MIT.txt", "objc2-APACHE.txt", "objc2-ZLIB.txt"],
    source: "https://github.com/madsmtm/objc2 (LICENSE-MIT.txt, LICENSE-APACHE.txt, LICENSE-ZLIB.txt)",
  },
  {
    // Added to the repository after this version.
    packages: ["ns-keyed-archive@0.1.5"],
    texts: ["ns-keyed-archive-MIT.txt", "ns-keyed-archive-APACHE.txt"],
    source: "https://github.com/jkcoxson/ns_keyed_archive/tree/1814f8c12537f5c89e96b579e855c1ee86fbf22b",
  },
  {
    // No license file anywhere: the text says so, and names what Cargo.toml declares.
    packages: ["plist-macro@0.1.6"],
    texts: ["plist-macro.txt"],
    source: "Cargo.toml of the package; it publishes no license file",
  },
  {
    packages: ["webview2-com@0.39.1"],
    texts: ["webview2-com.txt"],
    source: "https://github.com/wravery/webview2-rs/blob/edc2caf886175ccaebe86078c9cfe1ae2a187328/LICENSE",
  },
  {
    // Also links Microsoft's WebView2LoaderStatic.lib, from the WebView2 SDK.
    packages: ["webview2-com-sys@0.39.1"],
    texts: ["webview2-com.txt", "webview2-sdk.txt"],
    source:
      "https://github.com/wravery/webview2-rs/blob/edc2caf886175ccaebe86078c9cfe1ae2a187328/LICENSE and LICENSE.txt of https://www.nuget.org/packages/Microsoft.Web.WebView2/1.0.3650.58",
  },
];

/** npm packages that ship only an SPDX summary; the crate of the same plugin has the texts. */
const TEXTS_FROM_CRATE = {
  "@tauri-apps/plugin-process": "tauri-plugin-process",
  "@tauri-apps/plugin-updater": "tauri-plugin-updater",
};

/** Development packages that put code of their own into the pages: module and preload helpers. */
const BUNDLER_PACKAGES = ["rolldown", "vite"];

/** What no lockfile names: Tauri's bundler makes the Windows installer from these. */
const INSTALLER = [
  {
    name: "NSIS",
    version: "3.13",
    license: "Zlib AND bzip2-1.0.6 AND CPL-1.0",
    url: "https://nsis.sourceforge.io",
    note: "in the Windows installer and uninstaller; the LZMA module is under the Common Public License 1.0",
    texts: ["nsis.txt"],
  },
  {
    name: "nsis-tauri-utils",
    version: "0.5.3",
    license: "MIT OR Apache-2.0",
    url: "https://github.com/tauri-apps/nsis-tauri-utils",
    note: "in the Windows installer",
    texts: ["nsis-tauri-utils-MIT.txt", "nsis-tauri-utils-APACHE.txt"],
  },
];

const problems = [];

function run(command, args) {
  const local = join(homedir(), ".cargo/bin", command);
  const options = { cwd: root, encoding: "utf8", maxBuffer: 1 << 28, stdio: ["ignore", "pipe", "inherit"] };
  try {
    return execFileSync(command, args, options);
  } catch (error) {
    // As in scripts/build-cli.sh: npm may run without ~/.cargo/bin on its PATH.
    if (error.code !== "ENOENT" || !existsSync(local)) throw error;
    return execFileSync(local, args, options);
  }
}

// ---------- texts: each distinct one is printed once, and packages refer to it by number ----------

const texts = new Map(); // text -> { number, users }

function tidy(text) {
  return text
    .replace(/^\uFEFF/, "")
    .split(/\r?\n/)
    .map((line) => line.trimEnd())
    .join("\n")
    .replace(/^\n+|\n+$/g, "");
}

function intern(text, user) {
  const key = tidy(text);
  let entry = texts.get(key);
  if (!entry) texts.set(key, (entry = { number: texts.size + 1, users: new Set() }));
  entry.users.add(user);
  return entry.number;
}

/** Whether a file holds license terms, rather than a pointer to them ("MIT OR Apache-2.0"). */
function hasTerms(text) {
  return /permission is hereby granted|permission to use, copy|redistribution and use|terms and conditions for use|mozilla public license version|free and unencumbered software|this software is provided 'as-is'|community data license agreement|cc0 1\.0 universal/i.test(
    text.replace(/\s+/g, " "),
  );
}

const LICENSE_FILE = /^(un)?licen[sc]e|^copying|^copyright|^notice/i;
const NOT_A_TEXT = /\.(rs|js|mjs|cjs|ts|json|toml|html|py|sh)$/i;
const SKIPPED_FOLDERS = new Set([".git", "node_modules", "target", "tests", "examples", "benches"]);

/** License files in a package, with those of code it vendors (ring's third_party/, for one). */
function licenseFiles(folder, deep = true) {
  return readdirSync(folder, { withFileTypes: true })
    .sort((a, b) => (a.name < b.name ? -1 : 1))
    .flatMap((entry) => {
      const path = join(folder, entry.name);
      if (entry.isDirectory()) return deep && !SKIPPED_FOLDERS.has(entry.name) ? licenseFiles(path) : [];
      return LICENSE_FILE.test(entry.name) && !NOT_A_TEXT.test(entry.name) ? [path] : [];
    });
}

const read = (path) => readFileSync(path, "utf8");
const suppliedText = (name) => read(join(import.meta.dirname, "texts", name));
const usedSupplies = new Set();

/** One line of the package list; records what is missing or needs a decision in `problems`. */
function describe({ name, version, license, url, note, folders }) {
  const id = `${name}@${version}`;
  if (!license) problems.push(`${id} declares no license`);
  else if (REVIEWED[name] !== license && !isPermissive(license))
    problems.push(`${id} is under ${license}, which isn't permissive: decide whether to ship it, then add it to REVIEWED`);

  let found = [];
  for (const { folder, deep } of folders) {
    found = licenseFiles(folder, deep).map(read);
    if (found.some(hasTerms)) break;
  }
  let source = "";
  if (!found.some(hasTerms)) {
    const supply = SUPPLIED.find((entry) => entry.packages.includes(id));
    if (supply) {
      usedSupplies.add(id);
      found = [...found, ...supply.texts.map(suppliedText)];
      source = `\n    License text from: ${supply.source}`;
    } else problems.push(`${id} (${license}, ${url}) has no license text: add the one from its repository to notices/texts and SUPPLIED`);
  }
  // Unfilled templates name nobody. (Apache-2.0's appendix has "[yyyy]" by design.)
  if (found.some((text) => /<year>|\[year\]|\[fullname\]|<copyright holders?>/i.test(text) && !/apache license/i.test(text)))
    problems.push(`${id} has a license template without its copyright line filled in`);
  const numbers = [...new Set(found.filter((text) => text.trim()).map((text) => intern(text, `${name} ${version}`)))];
  return line({ name, version, license, url, note, numbers }) + source;
}

function line({ name, version, license, url, note, numbers }) {
  const refs = numbers.map((number) => `[${number}]`).join(" ");
  return `${name} ${version}${note ? ` (${note})` : ""}\n    ${license}; ${url}\n    License text: ${refs}`;
}

// ---------- Rust crates ----------

function crates() {
  const metadata = JSON.parse(run("cargo", ["metadata", "--locked", "--format-version", "1"]));
  const ours = new Set(metadata.workspace_members);
  // `cargo tree`, not the graph in the metadata: that one has the features of the whole workspace,
  // build scripts included. Procedural macros run in the compiler and aren't in the binaries.
  const linked = new Set();
  for (const target of TARGETS)
    for (const binary of BINARIES) {
      const tree = run("cargo", [
        "tree", "--locked", "--package", binary, "--target", target,
        "--edges", "normal,no-proc-macro", "--prefix", "none", "--format", "{p}",
      ]);
      for (const row of tree.split(/\r?\n/).filter(Boolean)) {
        const [, name, version] = /^(\S+) v(\S+)/.exec(row) ?? [];
        if (!name) throw new Error(`can't read cargo tree's line "${row}"`);
        linked.add(`${name}@${version}`);
      }
    }

  const packages = [...linked].sort().flatMap((id) => {
    const matches = metadata.packages.filter((p) => `${p.name}@${p.version}` === id);
    if (matches.length !== 1) throw new Error(`${matches.length} packages in Cargo.lock are ${id}`);
    return ours.has(matches[0].id) ? [] : matches;
  });
  return packages.map((p) => {
    const folder = dirname(p.manifest_path);
    const folders = [{ folder, deep: true }];
    // A crate in a git repository (idevice) may have its license only at the repository's root.
    if (p.source?.startsWith("git+")) {
      let top = folder;
      while (!existsSync(join(top, ".git")) && dirname(top) !== top) top = dirname(top);
      if (existsSync(join(top, ".git"))) folders.push({ folder: top, deep: false });
    }
    const registry = p.source?.startsWith("registry+");
    return {
      name: p.name,
      version: p.version,
      license: p.license,
      url: registry ? `https://crates.io/crates/${p.name}/${p.version}` : (p.source?.replace(/^git\+/, "") ?? p.repository),
      note: REVIEWED[p.name] ? "unmodified; its source code is at the address below" : p.source ? "" : "modified, see above",
      folders,
    };
  });
}

// ---------- npm packages ----------

function npmPackages(rust) {
  const lock = JSON.parse(read(join(app, "package-lock.json"))).packages;
  return Object.entries(lock)
    .filter(([path, p]) => {
      const name = path.split("node_modules/").at(-1);
      return path && ((!p.dev && !p.devOptional) || BUNDLER_PACKAGES.includes(name));
    })
    .map(([path, p]) => {
      const name = path.split("node_modules/").at(-1);
      const folder = join(app, path);
      const manifest = join(folder, "package.json");
      const installed = existsSync(manifest) ? JSON.parse(read(manifest)).version : "nothing";
      if (installed !== p.version) throw new Error(`node_modules has ${installed} for ${name} ${p.version}: run npm ci in app/`);
      const crate = TEXTS_FROM_CRATE[name];
      const folders = [{ folder, deep: false }];
      if (crate) folders.push(...rust.find((r) => r.name === crate).folders);
      return {
        name,
        version: p.version,
        license: p.license,
        url: `https://www.npmjs.com/package/${name}/v/${p.version}`,
        note: BUNDLER_PACKAGES.includes(name) ? "helper code in the built pages" : "",
        folders,
      };
    });
}

// ---------- the Rust standard library ----------

/** The toolchain's own notices for the standard library that was linked, as plain text. */
function standardLibrary() {
  const docs = join(run("rustc", ["--print", "sysroot"]).trim(), "share/doc/rust");
  const path = join(docs, "COPYRIGHT-library.html");
  if (!existsSync(path)) throw new Error(`${path} is missing: build with a toolchain from rustup, which has it`);
  const plain = (html) =>
    html
      .replace(/<[^>]*>/g, "")
      .replace(/&#(\d+);/g, (_, code) => String.fromCodePoint(Number(code)))
      .replace(/&#x([0-9a-f]+);/gi, (_, code) => String.fromCodePoint(parseInt(code, 16)))
      .replaceAll("&lt;", "<")
      .replaceAll("&gt;", ">")
      .replaceAll("&quot;", '"')
      .replaceAll("&amp;", "&");
  const body = read(path)
    .replace(/^[\s\S]*?<body>/, "")
    .replace(/<h2>Table of Contents<\/h2>[\s\S]*?<\/ul>/, "")
    .replace(/<pre>([\s\S]*?)<\/pre>/g, (_, text) => `License text: [${intern(plain(text), "the Rust standard library")}]`);
  const text = tidy(plain(body))
    .split("\n")
    .map((row) => row.trim())
    .filter(Boolean)
    .join("\n");
  if (!text.includes("The Rust Project Developers") || !text.includes("License text: ["))
    throw new Error(`${path} doesn't read as expected: check standardLibrary() against it`);
  // The page only links to the licenses of the library's own files. These are templates: the
  // copyright holders are in the text above, so the unfilled line goes.
  const template = (name) => read(join(docs, "licenses", `${name}.txt`)).replace(/^Copyright.*<year>.*\r?\n/m, "");
  const own = ["MIT", "Apache-2.0", "LLVM-exception", "Unicode-3.0", "BSD-2-Clause"].map(
    (name) => `${name}: [${intern(template(name), "the Rust standard library")}]`,
  );
  return `${text}\n\nTexts of the licenses of the in-tree files:\n${own.join("\n")}`;
}

// ---------- the file ----------

// Gone first: a bundle can't pick up an old file when this fails (Tauri stops at a missing resource).
rmSync(output, { force: true });

const rust = crates();
const rustList = rust.map(describe);
const npmList = npmPackages(rust).map(describe);
const installerList = INSTALLER.map((entry) =>
  line({ ...entry, numbers: entry.texts.map((name) => intern(suppliedText(name), `${entry.name} ${entry.version}`)) }),
);
const std = standardLibrary();

for (const id of SUPPLIED.flatMap((entry) => entry.packages))
  if (!usedSupplies.has(id)) problems.push(`${id} is in SUPPLIED but isn't shipped, or has its own license text now: remove it`);
if (problems.length) {
  console.error(`notices: not written (${relative(root, import.meta.filename).split(sep).join("/")}):\n- ${problems.join("\n- ")}`);
  process.exit(1);
}

const rule = "=".repeat(80);
const section = (title, body) => `${rule}\n${title}\n${rule}\n\n${body}\n`;
const listed = [...texts].map(([text, { number, users }]) => `${"-".repeat(80)}\n[${number}] ${[...users].join(", ")}\n${"-".repeat(80)}\n\n${text}\n`);
const file = [
  "DeviceSteer: licenses and notices\n",
  "DeviceSteer's own license, then those of the third-party code in its macOS and Windows builds.\n" +
    "Some packages are in only one of the two. A number in brackets is a text in the last section.\n",
  section("DeviceSteer", tidy(read(join(root, "LICENSE")))),
  section("Adapted and vendored code (THIRD_PARTY_NOTICES.md)", tidy(read(join(root, "THIRD_PARTY_NOTICES.md")))),
  section("Rust crates", rustList.join("\n\n")),
  section("npm packages", npmList.join("\n\n")),
  section("Windows installer", installerList.join("\n\n")),
  section("Rust standard library", std),
  section("License texts", listed.join("\n")),
].join("\n");
writeFileSync(output, file);
console.log(
  `notices: ${basename(output)}, ${Math.round(file.length / 1024)} KB: ${rustList.length} crates, ${npmList.length} npm packages, ${texts.size} texts`,
);
