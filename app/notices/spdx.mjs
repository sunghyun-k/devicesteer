// Reads the license expressions Cargo.toml and package.json declare (SPDX, plus the old "MIT/Apache-2.0").

/** Licenses that ask for no more than their notice in a binary distribution. */
const PERMISSIVE = new Set([
  "0BSD", "Apache-2.0", "BSD-1-Clause", "BSD-2-Clause", "BSD-3-Clause", "BSL-1.0", "CC0-1.0",
  "CDLA-Permissive-2.0", "ISC", "MIT", "MIT-0", "Unicode-3.0", "Unlicense", "Zlib",
]);

/**
 * Whether the expression can be satisfied with permissive licenses alone: any side of an OR, every
 * side of an AND. Throws on what it can't read, so an odd expression stops the build.
 */
export function isPermissive(expression) {
  const tokens = expression.replaceAll("/", " OR ").match(/[()]|[^\s()]+/g) ?? [];
  let at = 0;
  const fail = () => {
    throw new Error(`can't read the license expression "${expression}"`);
  };
  const term = () => {
    const token = tokens[at++];
    if (token === "(") {
      const inner = either();
      if (tokens[at++] !== ")") fail();
      return inner;
    }
    if (!token || /^(\)|AND|OR|WITH)$/.test(token)) fail();
    // An exception only ever grants more.
    if (tokens[at] === "WITH") {
      at += 1;
      if (!tokens[at] || /^([()]|AND|OR|WITH)$/.test(tokens[at])) fail();
      at += 1;
    }
    return PERMISSIVE.has(token);
  };
  const both = () => {
    let ok = term();
    while (tokens[at] === "AND") {
      at += 1;
      const right = term();
      ok = ok && right;
    }
    return ok;
  };
  const either = () => {
    let ok = both();
    while (tokens[at] === "OR") {
      at += 1;
      const right = both();
      ok = ok || right;
    }
    return ok;
  };
  const ok = either();
  if (at !== tokens.length) fail();
  return ok;
}
