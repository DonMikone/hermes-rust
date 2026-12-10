// Tiny dictionary i18n: en is the source of keys, de must cover every one (compile-time check).
import { derived, get, writable } from "svelte/store";
import { de } from "./i18n/de";
import { en } from "./i18n/en";

export type MessageKey = keyof typeof en;
export type Lang = "en" | "de";

const dictionaries: Record<Lang, Record<MessageKey, string>> = { en, de };
const LANG_KEY = "hermes-rs.webui.lang";

export function detectLang(stored: string | null, browser: readonly string[]): Lang {
  if (stored === "en" || stored === "de") return stored;
  return browser.some((l) => l.toLowerCase().startsWith("de")) ? "de" : "en";
}

function initialLang(): Lang {
  if (typeof window === "undefined") return "en";
  let stored: string | null = null;
  try {
    stored = window.localStorage.getItem(LANG_KEY);
  } catch {
    /* storage blocked */
  }
  return detectLang(stored, window.navigator.languages ?? [window.navigator.language]);
}

export const lang = writable<Lang>(initialLang());

export function setLang(next: Lang): void {
  lang.set(next);
  try {
    window.localStorage.setItem(LANG_KEY, next);
  } catch {
    /* not persisted */
  }
  document.documentElement.lang = next;
}

export function hasMessage(key: string): key is MessageKey {
  return Object.hasOwn(en, key);
}

/** `{name}` placeholders are replaced from `vars`; unknown placeholders stay visible. */
export function format(template: string, vars?: Record<string, string | number>): string {
  if (!vars) return template;
  return template.replace(/\{(\w+)\}/g, (m, name: string) => (name in vars ? String(vars[name]) : m));
}

export function translate(key: MessageKey, vars?: Record<string, string | number>, to: Lang = get(lang)): string {
  return format(dictionaries[to][key] ?? en[key], vars);
}

/** Reactive translator for components: `$t("nav.chat")`. */
export const t = derived(lang, (l) => (key: MessageKey, vars?: Record<string, string | number>) => translate(key, vars, l));
