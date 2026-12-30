import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { IntlMessageFormat } from "intl-messageformat";

const load = (lang) =>
  JSON.parse(readFileSync(new URL(`../../../../locales/${lang}.json`, import.meta.url), "utf8"));
const locales = { en: load("en"), de: load("de") };

/** Names of all arguments of a message, including those nested in plural and select branches. */
function args(elements, found = new Set()) {
  for (const element of elements) {
    // Type 0 is literal text; `#` inside a plural branch has no value.
    if (element.type !== 0 && element.value !== undefined) found.add(element.value);
    for (const option of Object.values(element.options ?? {})) args(option.value, found);
  }
  return [...found].sort();
}

const parse = (lang, key) =>
  new IntlMessageFormat(locales[lang][key], lang, undefined, { ignoreTag: true }).getAst();

test("both languages have the same keys", () => {
  assert.deepEqual(Object.keys(locales.de).sort(), Object.keys(locales.en).sort());
});

test("every message parses and uses the same arguments in both languages", () => {
  for (const key of Object.keys(locales.en)) {
    assert.deepEqual(args(parse("de", key)), args(parse("en", key)), key);
  }
});
