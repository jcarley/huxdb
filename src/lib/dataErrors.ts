// How the data editor reads a failed operation's error text. The backend
// marks two SQLite cases (`editor/session_sqlite.rs`): the user's transaction
// was rolled back under the tab, and another connection holds the lock.

import { CANCELLED } from "./api";

export const TX_ENDED_MARKER = "[tx-ended] ";
export const LOCKED_MARKER = "[locked] ";

export interface Failure {
  notice?: string;
  error?: string;
  /** The tab's transaction is gone: it leaves its transaction state. */
  transactionEnded?: boolean;
}

/** `holders` names the other tabs on the same connection that hold a transaction. */
export function describeFailure(message: string, holders: readonly string[]): Failure {
  if (message === CANCELLED) return { notice: "Cancelled." };
  if (message.startsWith(TX_ENDED_MARKER)) return { error: message.slice(TX_ENDED_MARKER.length), transactionEnded: true };
  if (message.startsWith(LOCKED_MARKER)) {
    const text = message.slice(LOCKED_MARKER.length);
    if (holders.length === 0) return { error: text };
    const tabs = holders.map((h) => `"${h}"`).join(", ");
    return { error: `${text} ${holders.length === 1 ? "This tab holds" : "These tabs hold"} a transaction on it: ${tabs}.` };
  }
  return { error: message };
}
