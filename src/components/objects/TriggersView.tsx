import { PencilRuler, Plus, Trash2, Zap } from "lucide-react";
import * as api from "../../lib/api";
import type { TriggerInfo } from "../../lib/types";
import { ObjectListView, useSchemaList } from "./ObjectListView";
import type { ObjectColumn } from "./ObjectListView";
import type { ObjectAction } from "./ObjectToolbar";

const COLUMNS: ObjectColumn<TriggerInfo>[] = [
  { header: "Table", cell: (t) => t.table },
  { header: "Timing", cell: (t) => t.timing },
  { header: "Event", className: "max-w-xs truncate", cell: (t) => t.event, title: (t) => t.event },
];

// Placeholders until the SQLite table designer (its Phase 6) edits triggers.
const ACTIONS: ObjectAction[] = [
  { icon: PencilRuler, label: "Design Trigger", needsSelection: true },
  { icon: Plus, label: "New Trigger" },
  { icon: Trash2, label: "Delete Trigger", needsSelection: true },
];

interface TriggersViewProps {
  connectionId: string;
  database: string;
  schema: string;
  /** Trigger selected in the tree; the list highlights it. */
  selectedName?: string;
}

/** A SQLite database's triggers list. */
export function TriggersView(props: TriggersViewProps) {
  return (
    <ObjectListView
      {...useSchemaList(props, "triggers", api.listTriggers)}
      selectedName={props.selectedName}
      icon={Zap}
      columns={COLUMNS}
      actions={ACTIONS}
      emptyText="No triggers"
    />
  );
}
