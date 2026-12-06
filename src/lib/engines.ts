// What the UI offers for each database engine. Components ask `capabilities`
// rather than testing the engine, so a new engine is one entry here. Data
// only: keys and flags, which the components map to their own labels, icons
// and column definitions.

import type { ObjectGroup } from "../stores/explorer";
import type { DesignerKind } from "../stores/tabs";
import type { ObjectKind } from "../stores/tableDesigner";
import { PG_TYPES } from "./pgTypes";
import type { Engine } from "./types";

/** Columns of the tables list after Name. */
export type TableColumnKey = "rows" | "oid" | "owner" | "kind" | "systemTable" | "comment";
/** Columns of the views list after Name. */
export type ViewColumnKey = "oid" | "owner" | "systemView" | "comment";
export type TableDesignerTab = "fields" | ObjectKind | "options" | "comment" | "sql";
export type ViewDesignerSection = "definition" | "advanced" | "comment" | "sql";
/** A CodeMirror `lang-sql` dialect, mapped to the object in `components/sqlDialect.ts`. */
export type SqlDialectName = "postgresql" | "sqlite";

/** How the table designer's fields and objects work on an engine. */
export interface TableDesignerRules {
  /** A field needs a declared type (SQLite allows none). */
  typeRequired: boolean;
  /** Primary key fields are always NOT NULL (in SQLite only a rowid alias is). */
  keysNotNull: boolean;
  /** Identity fields (PostgreSQL). */
  identity: boolean;
  /** COLLATE and AUTOINCREMENT on fields, STRICT types (SQLite). */
  sqliteFields: boolean;
  /** Fields and objects take comments. */
  comments: boolean;
  /** Index and constraint names share one namespace, so each must be unique, and an
   * existing one keeps its name (PostgreSQL). SQLite's constraints may be unnamed. */
  namedConstraints: boolean;
  /** Indexes need a name (SQLite picks none). */
  indexNameRequired: boolean;
  /** A foreign key may name no referenced fields, meaning the referenced table's primary key. */
  refKeyByDefault: boolean;
  /** Triggers carry their statements (SQLite) instead of calling a function, and have one event. */
  triggerBody: boolean;
  /** Names compare ignoring ASCII case. */
  ignoreCase: boolean;
  /** Fields can be inserted and reordered on an existing table, and its options changed,
   * because the change rebuilds the table (SQLite); PostgreSQL can't reorder columns. */
  rebuilds: boolean;
  /** Grid columns hidden per object tab, by column id. */
  hiddenColumns: Partial<Record<ObjectKind, readonly string[]>>;
}

export interface EngineCapabilities {
  /** For the connection dialog's title and engine picker. */
  label: string;
  /** Whether the tree has a schema level. Without one (SQLite), a database's
   * row is also its schema: its node ref has `schema` equal to `database`. */
  schemaLevel: boolean;
  /** The database a query tab starts in when nothing chose one; null for the profile's own. */
  defaultDatabase: string | null;
  /** A schema's groups in the object tree, in order. */
  treeGroups: readonly ObjectGroup[];
  tableColumns: readonly TableColumnKey[];
  viewColumns: readonly ViewColumnKey[];
  /** Tab kinds built for this engine; any other tab shows "Not yet available" instead of its editor. */
  tabKinds: readonly DesignerKind[];
  /** Stopping a write inside the data editor's transaction rolls back the whole transaction (SQLite). */
  stopRollsBackWrites: boolean;
  /** Said beside the filter's contains / begins with / ends with, if anything. */
  textMatchNote: string | null;
  /** Whether the tables list asks `tableRowCounts` after it shows, rather than getting rows with the list. */
  countsRows: boolean;
  /** The table designer's sub-tabs, in order. */
  tableDesignerTabs: readonly TableDesignerTab[];
  tableDesigner: TableDesignerRules;
  /** The view designer's sub-tabs, in order. */
  viewDesignerSections: readonly ViewDesignerSection[];
  /** The view designer edits a column list (`CREATE VIEW v (a, b) AS …`) beside the query. */
  viewColumnList: boolean;
  dialect: SqlDialectName;
  /** Suggestions for a field's type in the table designer. */
  types: readonly string[];
}

const POSTGRES: EngineCapabilities = {
  label: "PostgreSQL",
  schemaLevel: true,
  defaultDatabase: null,
  treeGroups: ["tables", "views", "materializedViews", "functions"],
  tableColumns: ["rows", "oid", "owner", "systemTable", "comment"],
  viewColumns: ["oid", "owner", "systemView", "comment"],
  tabKinds: ["table", "view", "data", "query", "diagram"],
  stopRollsBackWrites: false,
  textMatchNote: null,
  countsRows: false,
  tableDesignerTabs: ["fields", "indexes", "foreignKeys", "uniques", "checks", "excludes", "triggers", "rules", "options", "comment", "sql"],
  tableDesigner: {
    typeRequired: true,
    keysNotNull: true,
    identity: true,
    sqliteFields: false,
    comments: true,
    namedConstraints: true,
    indexNameRequired: false,
    refKeyByDefault: false,
    triggerBody: false,
    ignoreCase: false,
    rebuilds: false,
    hiddenColumns: { triggers: ["body"] },
  },
  viewDesignerSections: ["definition", "advanced", "comment", "sql"],
  viewColumnList: false,
  dialect: "postgresql",
  types: PG_TYPES,
};

/** STRICT tables' types first, then the affinity names other tools write. */
export const SQLITE_TYPES: readonly string[] = ["INTEGER", "TEXT", "REAL", "BLOB", "ANY", "INT", "NUMERIC", "BOOLEAN", "DATE", "DATETIME", "VARCHAR"];

const SQLITE: EngineCapabilities = {
  label: "SQLite",
  schemaLevel: false,
  defaultDatabase: "main",
  treeGroups: ["tables", "views", "indexes", "triggers"],
  tableColumns: ["rows", "kind", "systemTable"],
  viewColumns: ["systemView"],
  tabKinds: ["table", "view", "data", "query", "diagram"],
  stopRollsBackWrites: true,
  textMatchNote: "Ignores case for ASCII letters only (A–Z), as SQLite's LIKE does.",
  countsRows: true,
  tableDesignerTabs: ["fields", "indexes", "foreignKeys", "uniques", "checks", "triggers", "options", "sql"],
  tableDesigner: {
    typeRequired: false,
    keysNotNull: false,
    identity: false,
    sqliteFields: true,
    comments: false,
    namedConstraints: false,
    indexNameRequired: true,
    refKeyByDefault: true,
    triggerBody: true,
    ignoreCase: true,
    rebuilds: true,
    hiddenColumns: {
      indexes: ["method", "comment"],
      foreignKeys: ["refSchema", "comment"],
      uniques: ["comment"],
      checks: ["noInherit", "comment"],
      triggers: ["forEachRow", "eventTruncate", "function", "arguments", "enabled", "comment"],
    },
  },
  viewDesignerSections: ["definition", "sql"],
  viewColumnList: true,
  dialect: "sqlite",
  types: SQLITE_TYPES,
};

const CAPABILITIES: Record<Engine, EngineCapabilities> = { postgres: POSTGRES, sqlite: SQLITE };

/** Every engine, in the connection dialog's order. */
export const ENGINES: readonly Engine[] = ["postgres", "sqlite"];

/** What the UI offers for an engine. The result is a constant, so it is safe as a memo dependency. */
export function capabilities(engine: Engine): EngineCapabilities {
  return CAPABILITIES[engine];
}
