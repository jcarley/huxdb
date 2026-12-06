// SQLite's indexes and triggers belong to a table and are edited in its designer,
// on their sub-tab, from the tree, the lists and their menus.

import { PencilRuler } from "lucide-react";
import * as api from "../../lib/api";
import { useTabs } from "../../stores/tabs";
import type { SchemaRef } from "../../stores/tabs";
import type { MenuItem } from "../tree/ContextMenu";

export type OwnedKind = "indexes" | "triggers";

/** A row of the Indexes or Triggers list: its table, and a trigger's timing. */
interface Owned {
  table: string;
  timing?: string;
}

/** Opens the designer of the object's table on the index or trigger sub-tab. An INSTEAD OF
 * trigger belongs to a view, which has its own designer; its triggers show there read-only. */
export function designOwner(ref: SchemaRef, kind: OwnedKind, row: Owned) {
  if (row.timing === "INSTEAD OF") useTabs.getState().openViewDesigner(ref, row.table);
  else useTabs.getState().openTableDesigner(ref, row.table, kind);
}

/** The same from the object's name alone, as the tree knows it: the list says its table. */
export async function designOwnerOf(ref: SchemaRef, kind: OwnedKind, name: string) {
  const load: (connectionId: string, database: string, schema: string) => Promise<(Owned & { name: string })[]> =
    kind === "indexes" ? api.listIndexes : api.listTriggers;
  const rows = await load(ref.connectionId, ref.database, ref.schema).catch(() => []);
  const row = rows.find((r) => r.name === name);
  if (row) designOwner(ref, kind, row);
}

/** The right-click menu of an index or trigger. */
export const ownerMenu = (open: () => void): MenuItem[] => [{ label: "Design", icon: PencilRuler, onClick: open }];
