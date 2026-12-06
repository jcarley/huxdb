// The connection dialog's pure part: its form values and the checks that
// mirror `ConnectionConfig::validate` in `src-tauri/src/connections/model.rs`,
// so the dialog can show errors per field. Rust has the final say.

import type { AttachedDatabase, ConnectionConfig, Engine, SslMode } from "./types";

/** SQLite's default `SQLITE_MAX_ATTACHED`, as in `model.rs`. */
export const MAX_ATTACHED = 10;

/** Form values; port stays a string while being typed. */
export interface Draft {
  engine: Engine;
  name: string;
  host: string;
  port: string;
  username: string;
  password: string;
  database: string;
  sslMode: SslMode;
  color: string | null;
  path: string;
  attached: AttachedDatabase[];
  enforceForeignKeys: boolean;
}

/** Field errors: a draft key, or `attached.<row>` for an attached database's row. */
export type DraftErrors = Partial<Record<string, string>>;

export const toDraft = (c: ConnectionConfig): Draft => ({
  ...c,
  port: String(c.port),
  database: c.database ?? "",
  attached: c.attached.map((a) => ({ ...a })),
});

export const toConfig = (id: string, d: Draft): ConnectionConfig => ({
  id,
  engine: d.engine,
  name: d.name.trim(),
  host: d.host.trim(),
  port: Number(d.port),
  username: d.username.trim(),
  password: d.password,
  database: d.database.trim() || null,
  sslMode: d.sslMode,
  color: d.color,
  path: d.path.trim(),
  attached: d.attached.map((a) => ({ alias: a.alias.trim(), path: a.path.trim() })),
  enforceForeignKeys: d.enforceForeignKeys,
});

/** `/…` on Unix, `C:\…` or `\\server\…` on Windows, as Rust's `Path::is_absolute` decides on each. */
export const isFullPath = (path: string) => path.startsWith("/") || /^[A-Za-z]:[\\/]/.test(path) || path.startsWith("\\\\");

/** Why `alias` can't name an attached database, or null. SQLite ignores case, and `main` and `temp` are taken. */
export function aliasError(alias: string): string | null {
  if (!alias) return "An alias is required.";
  if (["main", "temp"].includes(alias.toLowerCase())) return `"${alias}" is reserved.`;
  if (!/^[\p{L}_][\p{L}\p{N}_]*$/u.test(alias)) return "Letters, digits and _ only, not starting with a digit.";
  return null;
}

/** An alias for a newly attached file: its name without the extension, made valid and unique. */
export function aliasFor(path: string, taken: readonly string[]): string {
  const file = path.split(/[\\/]/).pop() ?? "";
  const stem = file.includes(".") ? file.slice(0, file.lastIndexOf(".")) : file;
  let base = stem.replace(/[^\p{L}\p{N}_]+/gu, "_");
  if (!/^[\p{L}_]/u.test(base)) base = `db_${base}`;
  if (["main", "temp"].includes(base.toLowerCase())) base = `${base}_1`;
  const used = new Set(taken.map((t) => t.toLowerCase()));
  let alias = base;
  for (let n = 2; used.has(alias.toLowerCase()); n++) alias = `${base}_${n}`;
  return alias;
}

export function validateDraft(d: Draft, others: readonly ConnectionConfig[]): DraftErrors {
  const errors: DraftErrors = {};
  const name = d.name.trim();
  if (!name) errors.name = "Connection name is required.";
  else if (others.some((c) => c.name.toLowerCase() === name.toLowerCase())) errors.name = "A connection with this name already exists.";

  if (d.engine === "postgres") {
    if (!d.host.trim()) errors.host = "Host is required.";
    const port = Number(d.port);
    if (!Number.isInteger(port) || port < 1 || port > 65535) errors.port = "Port must be between 1 and 65535.";
    if (!d.username.trim()) errors.username = "User name is required.";
    return errors;
  }

  const path = d.path.trim();
  if (!path) errors.path = "Database file is required.";
  else if (!isFullPath(path)) errors.path = "Database file must be a full path.";
  if (d.attached.length > MAX_ATTACHED) errors.attachedList = `SQLite can attach at most ${MAX_ATTACHED} databases.`;
  const seen = new Set<string>();
  d.attached.forEach((a, row) => {
    const alias = a.alias.trim();
    const file = a.path.trim();
    const error =
      aliasError(alias) ??
      (seen.has(alias.toLowerCase()) ? `"${alias}" is used twice.` : null) ??
      (!file ? "A file is required." : !isFullPath(file) ? "The file must be a full path." : null);
    if (error) errors[`attached.${row}`] = error;
    seen.add(alias.toLowerCase());
  });
  return errors;
}
