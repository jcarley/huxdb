import { useEffect, useMemo, useState } from "react";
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
  rows: rowsColumn(new Map()),
  oid: { header: "OID", align: "right", className: "tabular-nums", cell: (t) => t.oid },
  owner: { header: "Owner", cell: (t) => t.owner },
  kind: { header: "Type", cell: (t) => t.kind },
  systemTable: { header: "System Table", cell: (t) => (t.systemTable ? "Yes" : "No") },
  comment: { header: "Comment", className: "max-w-xs truncate", cell: (t) => t.comment, title: (t) => t.comment ?? undefined },
};

/** Rows from the list itself, or from `counts` where the engine counts them afterwards. */
function rowsColumn(counts: Map<string, number | null>): ObjectColumn<TableInfo> {
  return {
    header: "Rows",
    align: "right",
    className: "tabular-nums",
    cell: (t) => (counts.get(t.name) ?? t.rows)?.toLocaleString() ?? "",
  };
}

/** Exact row counts, asked for after the list shows (SQLite); empty until they arrive, or when the engine doesn't count. */
function useRowCounts({ connectionId, database, schema }: TablesViewProps, enabled: boolean, reloadKey: unknown) {
  const [counts, setCounts] = useState(() => new Map<string, number | null>());
  useEffect(() => {
    if (!enabled) return;
    let ignore = false;
    setCounts(new Map());
    api
      .tableRowCounts(connectionId, database, schema)
      .then((list) => {
        if (!ignore) setCounts(new Map(list.map((c) => [c.name, c.rows])));
      })
      // The list shows its own errors; blank counts say enough here.
      .catch(() => {});
    return () => {
      ignore = true;
    };
  }, [enabled, connectionId, database, schema, reloadKey]);
  return counts;
}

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
  const { tableColumns: keys, countsRows } = useCapabilities(props.connectionId);
  const list = useSchemaList(props, "tables", api.listTables);
  const counts = useRowCounts(props, countsRows, list.reloadKey);
  const columns = useMemo(() => keys.map((key) => (key === "rows" ? rowsColumn(counts) : COLUMNS[key])), [keys, counts]);
  return (
    <ObjectListView
      {...list}
      selectedName={props.selectedName}
      icon={Table}
      columns={columns}
      actions={actions(props)}
      onOpen={(table) => useTabs.getState().openDataEditor(props, table.name)}
      emptyText="No tables"
    />
  );
}
