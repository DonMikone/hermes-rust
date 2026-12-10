// Dot-path access into the nested config dict that GET/PUT /api/config exchange; the schema
// (GET /api/config/schema) is flat dot-path → field (hermes_cli/web_server_config.py:242).
import type { ConfigField } from "./api/types";

export function getPath(obj: Record<string, unknown>, path: string): unknown {
  let node: unknown = obj;
  for (const key of path.split(".")) {
    if (!node || typeof node !== "object" || Array.isArray(node)) return undefined;
    node = Reflect.get(node, key);
  }
  return node;
}

/** Returns a copy of `obj` with `path` set; intermediate dicts are created/copied, siblings kept. */
export function setPath(obj: Record<string, unknown>, path: string, value: unknown): Record<string, unknown> {
  const [head, ...rest] = path.split(".");
  if (!rest.length) return { ...obj, [head]: value };
  const child = obj[head];
  const base = child && typeof child === "object" && !Array.isArray(child) ? (child as Record<string, unknown>) : {};
  return { ...obj, [head]: setPath(base, rest.join("."), value) };
}

/** Form text → typed config value for a schema field. */
export function parseFieldValue(field: ConfigField, raw: string | boolean): unknown {
  if (field.type === "boolean") return raw === true || raw === "true";
  const text = String(raw);
  if (field.type === "number") {
    if (!text.trim()) return null;
    const n = Number(text);
    return Number.isFinite(n) ? n : text;
  }
  if (field.type === "list") return text.split("\n").map((s) => s.trim()).filter(Boolean);
  return text;
}

/** Typed config value → form text. */
export function fieldText(value: unknown): string {
  if (value === null || value === undefined) return "";
  if (Array.isArray(value)) return value.map((v) => (typeof v === "string" ? v : JSON.stringify(v))).join("\n");
  if (typeof value === "object") return JSON.stringify(value);
  return String(value);
}
