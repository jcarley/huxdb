// What the UI offers for each database engine. Components ask `capabilities`
// rather than testing the engine, so a new engine is one entry here. Data
// only: keys and flags, which the components map to their own labels, icons
// and column definitions.

import type { ObjectGroup } from "../stores/explorer";
import type { ObjectKind } from "../stores/tableDesigner";
import { PG_TYPES } from "./pgTypes";
import type { Engine } from "./types";

/** Columns of the tables list after Name. */
export type TableColumnKey = "rows" | "oid" | "owner" | "systemTable" | "comment";
/** Columns of the views list after Name. */
export type ViewColumnKey = "oid" | "owner" | "systemView" | "comment";
export type TableDesignerTab = "fields" | ObjectKind | "options" | "comment" | "sql";
export type ViewDesignerSection = "definition" | "advanced" | "comment" | "sql";
/** A CodeMirror `lang-sql` dialect, mapped to the object in `components/sqlDialect.ts`. */
export type SqlDialectName = "postgresql";

export interface EngineCapabilities {
  /** A schema's groups in the object tree, in order. */
  treeGroups: readonly ObjectGroup[];
  tableColumns: readonly TableColumnKey[];
  viewColumns: readonly ViewColumnKey[];
  /** The table designer's sub-tabs, in order. */
  tableDesignerTabs: readonly TableDesignerTab[];
  /** The view designer's sub-tabs, in order. */
  viewDesignerSections: readonly ViewDesignerSection[];
  dialect: SqlDialectName;
  /** Suggestions for a field's type in the table designer. */
  types: readonly string[];
}

const POSTGRES: EngineCapabilities = {
  treeGroups: ["tables", "views", "materializedViews", "functions"],
  tableColumns: ["rows", "oid", "owner", "systemTable", "comment"],
  viewColumns: ["oid", "owner", "systemView", "comment"],
  tableDesignerTabs: ["fields", "indexes", "foreignKeys", "uniques", "checks", "excludes", "triggers", "rules", "options", "comment", "sql"],
  viewDesignerSections: ["definition", "advanced", "comment", "sql"],
  dialect: "postgresql",
  types: PG_TYPES,
};

// SQLite's entry comes with SQLite phase 1; until then no connection can have that engine.
const CAPABILITIES: { [E in Engine]?: EngineCapabilities } = { postgres: POSTGRES };

/** What the UI offers for an engine. The result is a constant, so it is safe as a memo dependency. */
export function capabilities(engine: Engine): EngineCapabilities {
  const found = CAPABILITIES[engine];
  if (!found) throw new Error(`No UI capabilities for the ${engine} engine yet`);
  return found;
}
