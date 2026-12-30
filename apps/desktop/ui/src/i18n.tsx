// All visible text comes from locales/, formatted here; numbers and dates through Intl.
import IntlMessageFormat from "intl-messageformat";
import { createContext, useContext } from "react";

import de from "../../../../locales/de.json";
import en from "../../../../locales/en.json";

const catalogs = { en, de };

export type Lang = keyof typeof catalogs;
export type Key = keyof typeof en;
type Values = Record<string, string | number>;

export function resolveLanguage(setting: string): Lang {
  if (setting === "de" || setting === "en") return setting;
  return navigator.language.toLowerCase().startsWith("de") ? "de" : "en";
}

const UNITS = ["byte", "kilobyte", "megabyte", "gigabyte", "terabyte"] as const;

export function createTranslator(lang: Lang) {
  const cache = new Map<Key, IntlMessageFormat<Values>>();
  const t = (key: Key, values?: Values): string => {
    let message = cache.get(key);
    if (!message) {
      const text: string = catalogs[lang][key] ?? en[key];
      message = new IntlMessageFormat<Values>(text, lang, undefined, { ignoreTag: true });
      cache.set(key, message);
    }
    return String(message.format(values as Values));
  };
  const number = (value: number) => new Intl.NumberFormat(lang).format(value);
  // 1024 based, like the file manager of the system.
  const bytes = (value: number) => {
    let unit = 0;
    while (value >= 1024 && unit < UNITS.length - 1) {
      value /= 1024;
      unit += 1;
    }
    if (unit === 0) return t("size.bytes", { count: value });
    return new Intl.NumberFormat(lang, {
      style: "unit",
      unit: UNITS[unit],
      maximumFractionDigits: value < 100 ? 1 : 0,
    }).format(value);
  };
  /** `ms` since 1970: "today, 10:42" or the date and time. */
  const time = (ms: number) => {
    const date = new Date(ms);
    const clock = new Intl.DateTimeFormat(lang, { timeStyle: "short" }).format(date);
    if (date.toDateString() === new Date().toDateString()) return t("time.today", { time: clock });
    return new Intl.DateTimeFormat(lang, { dateStyle: "medium", timeStyle: "short" }).format(date);
  };
  return { lang, t, number, bytes, time };
}

export type Translator = ReturnType<typeof createTranslator>;

export const I18n = createContext<Translator>(createTranslator(resolveLanguage("system")));

export const useI18n = () => useContext(I18n);

/** The last part of a path with `/`. */
export const fileName = (path: string) => path.slice(path.lastIndexOf("/") + 1);

/** Keeps the start and the end of a long name; the full one belongs into a tooltip. */
export function shorten(name: string, max = 48): string {
  if (name.length <= max) return name;
  const half = Math.floor((max - 1) / 2);
  return `${name.slice(0, half)}…${name.slice(-half)}`;
}
