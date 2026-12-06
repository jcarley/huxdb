import { PostgreSQL, SQLite } from "@codemirror/lang-sql";
import type { SQLDialect } from "@codemirror/lang-sql";
import type { SqlDialectName } from "../lib/engines";
import { useCapabilities } from "../stores/connections";

const DIALECTS: Record<SqlDialectName, SQLDialect> = { postgresql: PostgreSQL, sqlite: SQLite };

/** The CodeMirror dialect for a connection's engine, for `SqlEditor` and completion. */
export function useSqlDialect(connectionId: string): SQLDialect {
  return DIALECTS[useCapabilities(connectionId).dialect];
}
