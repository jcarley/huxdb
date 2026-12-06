import { PostgreSQL } from "@codemirror/lang-sql";
import type { SQLDialect } from "@codemirror/lang-sql";
import type { SqlDialectName } from "../lib/engines";
import { useCapabilities } from "../stores/connections";
import { SQLITE_DIALECT } from "./sqliteDialect";

const DIALECTS: Record<SqlDialectName, SQLDialect> = { postgresql: PostgreSQL, sqlite: SQLITE_DIALECT };

/** The CodeMirror dialect for a connection's engine, for `SqlEditor` and completion. */
export function useSqlDialect(connectionId: string): SQLDialect {
  return DIALECTS[useCapabilities(connectionId).dialect];
}
