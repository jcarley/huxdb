import { describe, expect, it } from "vitest";
import { capabilities } from "./engines";
import { PG_TYPES } from "./pgTypes";

describe("capabilities", () => {
  it("gives PostgreSQL today's tree, lists, designers, dialect and types", () => {
    const pg = capabilities("postgres");
    expect(pg.label).toBe("PostgreSQL");
    expect(pg.treeGroups).toEqual(["tables", "views", "materializedViews", "functions"]);
    expect(pg.tableColumns).toEqual(["rows", "oid", "owner", "systemTable", "comment"]);
    expect(pg.viewColumns).toEqual(["oid", "owner", "systemView", "comment"]);
    expect(pg.tableDesignerTabs).toEqual([
      "fields",
      "indexes",
      "foreignKeys",
      "uniques",
      "checks",
      "excludes",
      "triggers",
      "rules",
      "options",
      "comment",
      "sql",
    ]);
    expect(pg.viewDesignerSections).toEqual(["definition", "advanced", "comment", "sql"]);
    expect(pg.dialect).toBe("postgresql");
    expect(pg.types).toBe(PG_TYPES);
    expect(pg.types).toContain("integer");
  });

  it("returns the same object each time, so it can be a memo dependency", () => {
    expect(capabilities("postgres")).toBe(capabilities("postgres"));
  });

  it("gives SQLite a tree without schemas, its own groups and list columns", () => {
    const sqlite = capabilities("sqlite");
    expect(sqlite.schemaLevel).toBe(false);
    expect(sqlite.treeGroups).toEqual(["tables", "views", "indexes", "triggers"]);
    expect(sqlite.tableColumns).toEqual(["rows", "kind", "systemTable"]);
    expect(sqlite.viewColumns).toEqual(["systemView"]);
    expect(sqlite.countsRows).toBe(true);
    expect(sqlite.tabKinds).toEqual(["table", "view", "data", "query", "diagram"]);
    expect(sqlite.tableDesigner.triggerBody).toBe(true);
    expect(sqlite.tableDesigner.rebuilds).toBe(true);
    expect(capabilities("postgres").tableDesigner.rebuilds).toBe(false);
    expect(sqlite.tableDesigner.hiddenColumns.triggers).toContain("function");
    expect(capabilities("postgres").tableDesigner.hiddenColumns.triggers).toEqual(["body"]);
    expect(sqlite.stopRollsBackWrites).toBe(true);
    expect(capabilities("postgres").stopRollsBackWrites).toBe(false);
    expect(capabilities("postgres").tabKinds).toEqual(["table", "view", "data", "query", "diagram"]);
    expect(sqlite.dialect).toBe("sqlite");
    expect(capabilities("postgres").schemaLevel).toBe(true);
    expect(capabilities("postgres").countsRows).toBe(false);
  });
});
