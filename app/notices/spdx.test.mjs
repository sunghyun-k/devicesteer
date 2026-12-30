import { expect, test } from "vitest";
import { isPermissive } from "./spdx.mjs";

test.each([
  ["MIT", true],
  ["MIT/Apache-2.0", true],
  ["Apache-2.0 / MIT", true],
  ["MIT OR Apache-2.0 OR LGPL-2.1-or-later", true],
  ["Apache-2.0 WITH LLVM-exception OR MIT", true],
  ["(MIT OR Apache-2.0) AND Unicode-3.0", true],
  ["MPL-2.0", false],
  ["MIT AND MPL-2.0", false],
  ["MIT AND (GPL-3.0-only OR LGPL-3.0-only)", false],
  // AND binds tighter than OR.
  ["MIT OR GPL-3.0-only AND ISC", true],
  ["GPL-2.0-only WITH Classpath-exception-2.0", false],
])("%s", (expression, permissive) => {
  expect(isPermissive(expression)).toBe(permissive);
});

test.each(["", "MIT Apache-2.0", "(MIT", "MIT OR", "SEE LICENSE IN file AND"])("refuses %j", (expression) => {
  expect(() => isPermissive(expression)).toThrow();
});
