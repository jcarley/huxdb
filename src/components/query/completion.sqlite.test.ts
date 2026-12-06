import { CompletionContext } from "@codemirror/autocomplete";
import type { CompletionResult } from "@codemirror/autocomplete";
import { syntaxTree } from "@codemirror/language";
import { describe, expect, it } from "vitest";
import { SQLITE_DIALECT } from "../sqliteDialect";
import { buildIndex, findFunctions } from "./catalogIndex";
import { catalogSource, keywordSource } from "./completion";
import { cursorContext, nameAtCursor, visibleSources } from "./sqlScope";
import { sqliteCatalog, stateAt } from "./testCatalog";

const index = buildIndex(sqliteCatalog);

function labels(marked: string, explicit = false) {
  const { state, pos } = stateAt(marked, SQLITE_DIALECT);
  const result = catalogSource(index)(new CompletionContext(state, pos, explicit)) as CompletionResult | null;
  return result?.options.map((o) => o.label) ?? [];
}

function tables(marked: string) {
  const { state, pos } = stateAt(marked, SQLITE_DIALECT);
  const tree = syntaxTree(state);
  const slice = (from: number, to: number) => state.sliceDoc(from, to);
  const name = nameAtCursor(tree, slice, pos);
  return visibleSources(cursorContext(tree, slice, pos, name.from)!.scope).flatMap(({ source }) => (source.kind === "table" ? [source.path.join(".")] : []));
}

describe("SQLite completion", () => {
  it("finds tables and columns whatever the case, as SQLite does", () => {
    expect(labels("SELECT * FROM cu|")).toEqual(expect.arrayContaining(["Customers", "recent", "invoices", "main", "Sales"]));
    expect(labels("SELECT c.| FROM customers c")).toEqual(expect.arrayContaining(["Id", "full name", "order"]));
    expect(labels("SELECT c.| FROM CUSTOMERS c")).toContain("Id");
    expect(labels('SELECT c.| FROM "CUSTOMERS" c')).toContain("Id");
  });

  it("reads names quoted with brackets and backticks", () => {
    expect(tables("SELECT | FROM [Customers] JOIN `Recent` ON 1")).toEqual(["Customers", "Recent"]);
    expect(labels("SELECT c.| FROM [customers] c")).toContain("full name");
    expect(labels("SELECT | FROM `Customers`", true)).toContain("Id");
    expect(labels("SELECT * FROM [sales].|")).toContain("invoices");
  });

  it("qualifies with an attached database's alias", () => {
    expect(labels("SELECT * FROM sales.|")).toEqual(["invoices"]);
    expect(labels("SELECT * FROM main.|")).toEqual(expect.arrayContaining(["Customers", "recent", "substr"]));
    expect(labels("SELECT i.| FROM Sales.invoices i")).toEqual(expect.arrayContaining(["total", "customer_id"]));
    expect(labels("SELECT * FROM sales.invoices WHERE |", true)).toContain("customer_id");
  });

  it("inserts names that need it quoted", () => {
    const { state, pos } = stateAt("SELECT c.| FROM Customers c", SQLITE_DIALECT);
    const result = catalogSource(index)(new CompletionContext(state, pos, false)) as CompletionResult;
    expect(result.options.find((o) => o.label === "full name")?.apply).toBe('"full name"');
    expect(result.options.find((o) => o.label === "Id")?.apply).toBeUndefined();
  });

  it("knows SQLite's functions by arity and its keywords", () => {
    expect(findFunctions(index, ["SUBSTR"]).map((f) => f.maxArgs)).toEqual([2, 3]);
    expect(findFunctions(index, ["printf"])[0].variadic).toBe(true);
    const { state, pos } = stateAt("SELECT * FROM t WITHOU|", SQLITE_DIALECT);
    const keywords = keywordSource(SQLITE_DIALECT, true)(new CompletionContext(state, pos, false)) as CompletionResult;
    expect(keywords.options.map((o) => o.label)).toEqual(expect.arrayContaining(["WITHOUT", "PRAGMA", "RETURNING", "STRICT"]));
  });
});

describe("SQLite statement forms", () => {
  it.each([
    // Unquoted names fold; lookups ignore case.
    ["UPDATE OR REPLACE Customers SET |", ["customers"]],
    ["SELECT | FROM Customers INDEXED BY idx", ["customers"]],
    ["SELECT | FROM Customers c NOT INDEXED WHERE 1", ["customers"]],
    ["SELECT | FROM Customers WHERE Id GLOB '1*'", ["customers"]],
    ["DELETE FROM Customers WHERE |", ["customers"]],
  ])("%s sees its table", (sql, expected) => {
    expect(tables(sql)).toEqual(expected);
  });

  it("completes INSERT OR IGNORE's columns", () => {
    expect(labels("INSERT OR IGNORE INTO Customers (|)", true)).toContain("Id");
  });
  it("completes UPDATE OR REPLACE's columns", () => {
    expect(labels("UPDATE OR REPLACE Customers SET |", true)).toContain("Id");
  });
  it("completes through INDEXED BY", () => {
    expect(labels("SELECT c.| FROM Customers c INDEXED BY idx")).toContain("Id");
  });
  it("completes a plain INSERT's columns", () => {
    expect(labels("INSERT INTO Customers (|)", true)).toContain("Id");
  });
});

describe("SQLite names that are also shell commands", () => {
  it("treats log, mode and changes as names", () => {
    expect(labels("SELECT l.| FROM log l")).toEqual(expect.arrayContaining(["mode", "changes"]));
    expect(tables("SELECT | FROM log")).toEqual(["log"]);
    expect(labels("SELECT mo| FROM log")).toContain("mode");
    expect(labels("SELECT * FROM lo|")).toContain("log");
  });
});

describe("REPLACE INTO and names typed inside quotes", () => {
  it("completes REPLACE INTO's columns", () => {
    expect(labels("REPLACE INTO Customers (|)", true)).toContain("Id");
  });

  it("completes inside [ and `", () => {
    expect(labels("SELECT * FROM [cus|")).toContain("[Customers]");
    expect(labels("SELECT * FROM `cus|")).toContain("`Customers`");
    expect(labels('SELECT * FROM "cus|')).toContain('"Customers"');
  });
});

describe("SQLite's built-in functions", () => {
  it("rank below tables, as PostgreSQL's do", () => {
    const { state, pos } = stateAt("SELECT * FROM |", SQLITE_DIALECT);
    const result = catalogSource(index)(new CompletionContext(state, pos, true)) as CompletionResult;
    const boost = (label: string) => result.options.find((o) => o.label === label)?.boost ?? 0;
    expect(boost("substr")).toBeLessThan(boost("Customers"));
    expect(boost("substr")).toBeLessThan(0);
  });
});
