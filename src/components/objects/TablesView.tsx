import { useMemo } from "react";
import { Import, PencilRuler, Plus, Table, Trash2, Upload } from "lucide-react";
import * as api from "../../lib/api";
import type { TableColumnKey } from "../../lib/engines";
import type { TableInfo } from "../../lib/types";
import { useCapabilities } from "../../stores/connections";
import { useTabs } from "../../stores/tabs";
import { ObjectListView, useSchemaList } from "./ObjectListView";
import type { ObjectColumn } from "./ObjectListView";
import type { ObjectAction } from "./ObjectToolbar";

/** Every column the list can show; the engine's capabilities pick which, and in what order. */
const COLUMNS: Record<TableColumnKey, ObjectColumn<TableInfo>> = {
  rows: { header: "Rows", align: "right", className: "tabular-nums", cell: (t) => t.rows?.toLocaleString() ?? "" },
  oid: { header: "OID", align: "right", className: "tabular-nums", cell: (t) => t.oid },
  owner: { header: "Owner", cell: (t) => t.owner },
  systemTable: { header: "System Table", cell: (t) => (t.systemTable ? "Yes" : "No") },
  comment: { header: "Comment", className: "max-w-xs truncate", cell: (t) => t.comment, title: (t) => t.comment ?? undefined },
};

/** Toolbar actions; Open opens the data editor, Design and New the table designer, the rest are placeholders. */
const actions = ({ connectionId, database, schema, selectedName }: TablesViewProps): ObjectAction[] => {
  const ref = { connectionId, database, schema };
  const { openDataEditor, openTableDesigner } = useTabs.getState();
  return [
  { icon: Table, label: "Open Table", needsSelection: true, onClick: () => selectedName && openDataEditor(ref, selectedName) },
  { icon: PencilRuler, label: "Design Table", needsSelection: true, onClick: () => selectedName && openTableDesigner(ref, selectedName) },
  { icon: Plus, label: "New Table", onClick: () => openTableDesigner(ref, null) },
  { icon: Trash2, label: "Delete Table", needsSelection: true },
  { icon: Import, label: "Import Wizard", needsSelection: true },
  { icon: Upload, label: "Export Wizard", needsSelection: true },
  ];
};

interface TablesViewProps {
  connectionId: string;
  database: string;
  schema: string;
  /** Table selected in the tree; the list highlights it. */
  selectedName?: string;
}

/** A schema's tables list. */
export function TablesView(props: TablesViewProps) {
  const keys = useCapabilities(props.connectionId).tableColumns;
  const columns = useMemo(() => keys.map((key) => COLUMNS[key]), [keys]);
  return (
    <ObjectListView
      {...useSchemaList(props, "tables", api.listTables)}
      selectedName={props.selectedName}
      icon={Table}
      columns={columns}
      actions={actions(props)}
      onOpen={(table) => useTabs.getState().openDataEditor(props, table.name)}
      emptyText="No tables"
    />
  );
}
