import { SQLDialect, SQLite } from "@codemirror/lang-sql";

/** `lang-sql`'s SQLite, which also quotes names in `[…]` as SQLite does, and knows its newer keywords. */
export const SQLITE_DIALECT = SQLDialect.define({
  ...SQLite.spec,
  identifierQuotes: '`"[',
  // lang-sql lists the sqlite3 shell's dot commands (log, mode, changes…) as builtins; in SQL they're names.
  builtin: "",
  keywords: `${SQLite.spec.keywords} always generated materialized nothing nulls others returning rowid stored strict without window filter over partition range rows groups exclude ties unbounded preceding following current do`,
});
