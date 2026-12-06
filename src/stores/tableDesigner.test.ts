import { describe, expect, it, vi } from "vitest";
import { capabilities } from "../lib/engines";
import { newColumn, newForeignKey, newIndex, newOptions, newTrigger, newUnique } from "../lib/types";
import type { TableDesign } from "../lib/types";
import { columnErrors, objectErrors, optionErrors } from "./tableDesigner";

vi.mock("../lib/api", () => ({ errorMessage: (err: unknown) => String(err) }));

const sqlite = capabilities("sqlite").tableDesigner;
const pg = capabilities("postgres").tableDesigner;

const design = (patch: Partial<TableDesign> = {}): TableDesign => ({
  schema: "main",
  name: "t",
  comment: null,
  primaryKeyName: null,
  columns: [
    { ...newColumn(), name: "id", dataType: "INTEGER", keyOrder: 1 },
    { ...newColumn(), name: "note", dataType: "" },
  ],
  indexes: [],
  foreignKeys: [],
  uniques: [],
  checks: [],
  excludes: [],
  triggers: [],
  options: newOptions(),
  rules: [],
  readOnly: null,
  unmodeled: [],
  ...patch,
});

describe("columnErrors", () => {
  it("lets a SQLite field go without a type, which PostgreSQL requires", () => {
    expect(columnErrors(design(), 1, sqlite)).toEqual({});
    expect(columnErrors(design(), 1, pg).dataType).toBe("Type is required.");
  });

  it("compares SQLite field names ignoring case", () => {
    const d = design({ columns: [{ ...newColumn(), name: "Id", dataType: "INT" }, { ...newColumn(), name: "ID", dataType: "INT" }] });
    expect(columnErrors(d, 1, sqlite).name).toBe("Name is used more than once.");
    expect(columnErrors(d, 1, pg).name).toBeUndefined();
  });

  it("holds a STRICT table to its types and AUTOINCREMENT to an INTEGER key", () => {
    const strict = design({ options: { ...newOptions(), strict: true } });
    expect(columnErrors(strict, 1, sqlite).dataType).toMatch(/STRICT/);
    expect(columnErrors(strict, 0, sqlite)).toEqual({});
    const d = design();
    d.columns[0] = { ...d.columns[0], autoincrement: true, dataType: "INT" };
    expect(columnErrors(d, 0, sqlite).autoincrement).toMatch(/INTEGER/);
  });
});

describe("objectErrors", () => {
  it("lets SQLite constraints go unnamed and share names", () => {
    const d = design({
      uniques: [{ ...newUnique(), name: "u", columns: ["note"] }, { ...newUnique(), originalName: null, name: "u", columns: ["id"] }],
    });
    expect(objectErrors(d, "uniques", 1, sqlite)).toEqual({});
    expect(objectErrors(d, "uniques", 1, pg).name).toMatch(/used by another/);
  });

  it("needs a SQLite index named, uniquely ignoring case", () => {
    const d = design({ indexes: [{ ...newIndex(), name: "", columns: [{ column: "id", descending: false, collation: null }] }] });
    expect(objectErrors(d, "indexes", 0, sqlite).name).toBe("Name is required.");
    expect(objectErrors(d, "indexes", 0, pg).name).toBeUndefined();
  });

  it("takes a SQLite foreign key with no referenced fields as the primary key", () => {
    const d = design({ foreignKeys: [{ ...newForeignKey("main"), columns: ["note"], refTable: "p" }] });
    expect(objectErrors(d, "foreignKeys", 0, sqlite)).toEqual({});
    expect(objectErrors(d, "foreignKeys", 0, pg).refColumns).toBeDefined();
  });

  it("wants one event and statements from a SQLite trigger, not a function", () => {
    const t = { ...newTrigger(), name: "tr", onInsert: true, onDelete: true };
    const errors = objectErrors(design({ triggers: [t] }), "triggers", 0, sqlite);
    expect(errors.events).toMatch(/one event/);
    expect(errors.body).toMatch(/statements/);
    expect(errors.function).toBeUndefined();
    const ok = objectErrors(design({ triggers: [{ ...t, onDelete: false, body: "SELECT 1;" }] }), "triggers", 0, sqlite);
    expect(ok).toEqual({});
  });
});

describe("optionErrors", () => {
  it("needs a primary key for WITHOUT ROWID", () => {
    const d = design({ options: { ...newOptions(), withoutRowid: true } });
    expect(optionErrors(d, sqlite)).toEqual({});
    d.columns[0] = { ...d.columns[0], keyOrder: null };
    expect(optionErrors(d, sqlite).withoutRowid).toMatch(/primary key/);
  });
});
