import { describe, expect, it } from "vitest";
import { aliasFor, MAX_ATTACHED, toConfig, toDraft, validateDraft } from "./connectionForm";
import { newConnection } from "./types";

const sqlite = (path: string, attached: { alias: string; path: string }[] = []) => toDraft({ ...newConnection("sqlite"), name: "s", path, attached });

describe("validateDraft", () => {
  it("asks PostgreSQL for a server and login", () => {
    const draft = { ...toDraft(newConnection()), name: "pg", host: " ", port: "0", username: "" };
    expect(Object.keys(validateDraft(draft, []))).toEqual(["host", "port", "username"]);
  });

  it("asks SQLite for a full path and nothing about a server", () => {
    const draft = { ...sqlite("/data/app.db"), host: "", port: "", username: "" };
    expect(validateDraft(draft, [])).toEqual({});
    expect(validateDraft(sqlite(""), []).path).toMatch(/required/);
    expect(validateDraft(sqlite("app.db"), []).path).toMatch(/full path/);
    expect(validateDraft(sqlite("C:\\data\\app.db"), [])).toEqual({});
  });

  it("checks each attached database's alias and file", () => {
    const errors = validateDraft(
      sqlite("/a.db", [
        { alias: "other", path: "/o.db" },
        { alias: "OTHER", path: "/p.db" },
        { alias: "Main", path: "/m.db" },
        { alias: "2x", path: "/x.db" },
        { alias: "ok", path: "" },
        { alias: "fine", path: "rel.db" },
        { alias: "été_1", path: "/e.db" },
      ]),
      [],
    );
    expect(errors).toEqual({
      "attached.1": expect.stringMatching(/twice/),
      "attached.2": expect.stringMatching(/reserved/),
      "attached.3": expect.stringMatching(/digit/),
      "attached.4": expect.stringMatching(/required/),
      "attached.5": expect.stringMatching(/full path/),
    });
  });

  it("caps the attach list", () => {
    const many = Array.from({ length: MAX_ATTACHED + 1 }, (_, i) => ({ alias: `a${i}`, path: `/a${i}.db` }));
    expect(validateDraft(sqlite("/a.db", many), []).attachedList).toBeDefined();
  });
});

describe("aliasFor", () => {
  it("names an attached file after itself, valid and unique", () => {
    expect(aliasFor("/data/sales 2024.sqlite", [])).toBe("sales_2024");
    expect(aliasFor("C:\\data\\sales.db", ["sales"])).toBe("sales_2");
    expect(aliasFor("/data/2024.db", [])).toBe("db_2024");
    expect(aliasFor("/data/main.db", [])).toBe("main_1");
    expect(aliasFor("/data/noext", [])).toBe("noext");
  });
});

describe("toConfig", () => {
  it("trims the SQLite fields", () => {
    const config = toConfig("id", sqlite(" /a.db ", [{ alias: " o ", path: " /o.db " }]));
    expect(config.path).toBe("/a.db");
    expect(config.attached).toEqual([{ alias: "o", path: "/o.db" }]);
    expect(config.enforceForeignKeys).toBe(true);
  });
});
