import { describe, expect, it } from "vitest";
import { CANCELLED } from "./api";
import { describeFailure } from "./dataErrors";

describe("describeFailure", () => {
  it("treats Stop as a notice and anything unmarked as an error", () => {
    expect(describeFailure(CANCELLED, [])).toEqual({ notice: "Cancelled." });
    expect(describeFailure("boom", ["x"])).toEqual({ error: "boom" });
  });

  it("ends the transaction state when the backend says it's gone", () => {
    expect(describeFailure("[tx-ended] It was rolled back.", [])).toEqual({ error: "It was rolled back.", transactionEnded: true });
  });

  it("names the tabs that hold a transaction on a locked connection", () => {
    const locked = "[locked] The database is locked by another tab or program.";
    expect(describeFailure(locked, [])).toEqual({ error: "The database is locked by another tab or program." });
    expect(describeFailure(locked, ["items"]).error).toBe('The database is locked by another tab or program. This tab holds a transaction on it: "items".');
    expect(describeFailure(locked, ["a", "b"]).error).toMatch(/These tabs hold a transaction on it: "a", "b"\.$/);
  });
});
