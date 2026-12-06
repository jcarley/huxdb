import { describe, expect, it } from "vitest";
import { capabilities } from "./engines";
import { PG_TYPES } from "./pgTypes";

describe("capabilities", () => {
  it("gives PostgreSQL today's tree, lists, designers, dialect and types", () => {
    const pg = capabilities("postgres");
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

  it("has no SQLite entry before SQLite phase 1", () => {
    expect(() => capabilities("sqlite")).toThrow();
  });
});
