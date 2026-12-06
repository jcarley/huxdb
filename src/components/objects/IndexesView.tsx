import { ListTree, PencilRuler, Plus, Trash2 } from "lucide-react";
import * as api from "../../lib/api";
import type { IndexInfo } from "../../lib/types";
import { ObjectListView, useSchemaList } from "./ObjectListView";
import type { ObjectColumn } from "./ObjectListView";
import type { ObjectAction } from "./ObjectToolbar";
import { designOwner, designOwnerOf, ownerMenu } from "./ownerTable";

const yesNo = (value: boolean) => (value ? "Yes" : "No");

const COLUMNS: ObjectColumn<IndexInfo>[] = [
  { header: "Table", cell: (i) => i.table },
  { header: "Unique", cell: (i) => yesNo(i.unique) },
  { header: "Columns", className: "max-w-xs truncate", cell: (i) => i.columns, title: (i) => i.columns },
  { header: "Partial", cell: (i) => yesNo(i.partial) },
];

/** Design and New open the selected index's table on its Index tab (New then needs Add Index there); Delete is a placeholder. */
const actions = (props: IndexesViewProps): ObjectAction[] => {
  const open = () => props.selectedName && void designOwnerOf(props, "indexes", props.selectedName);
  return [
    { icon: PencilRuler, label: "Design Index", needsSelection: true, onClick: open },
    { icon: Plus, label: "New Index", needsSelection: true, onClick: open },
    { icon: Trash2, label: "Delete Index", needsSelection: true },
  ];
};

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
      actions={actions(props)}
      onOpen={(row: IndexInfo) => designOwner(props, "indexes", row)}
      rowMenu={(row: IndexInfo) => ownerMenu(() => designOwner(props, "indexes", row))}
      emptyText="No indexes"
    />
  );
}
