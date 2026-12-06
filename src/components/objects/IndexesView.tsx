import { ListTree, PencilRuler, Plus, Trash2 } from "lucide-react";
import * as api from "../../lib/api";
import type { IndexInfo } from "../../lib/types";
import { ObjectListView, useSchemaList } from "./ObjectListView";
import type { ObjectColumn } from "./ObjectListView";
import type { ObjectAction } from "./ObjectToolbar";

const yesNo = (value: boolean) => (value ? "Yes" : "No");

const COLUMNS: ObjectColumn<IndexInfo>[] = [
  { header: "Table", cell: (i) => i.table },
  { header: "Unique", cell: (i) => yesNo(i.unique) },
  { header: "Columns", className: "max-w-xs truncate", cell: (i) => i.columns, title: (i) => i.columns },
  { header: "Partial", cell: (i) => yesNo(i.partial) },
];

// Placeholders until the SQLite table designer (its Phase 6) edits indexes.
const ACTIONS: ObjectAction[] = [
  { icon: PencilRuler, label: "Design Index", needsSelection: true },
  { icon: Plus, label: "New Index" },
  { icon: Trash2, label: "Delete Index", needsSelection: true },
];

interface IndexesViewProps {
  connectionId: string;
  database: string;
  schema: string;
  /** Index selected in the tree; the list highlights it. */
  selectedName?: string;
}

/** A SQLite database's indexes list. */
export function IndexesView(props: IndexesViewProps) {
  return (
    <ObjectListView
      {...useSchemaList(props, "indexes", api.listIndexes)}
      selectedName={props.selectedName}
      icon={ListTree}
      columns={COLUMNS}
      actions={ACTIONS}
      emptyText="No indexes"
    />
  );
}
