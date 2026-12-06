import { PencilRuler, Plus, Trash2, Zap } from "lucide-react";
import * as api from "../../lib/api";
import type { TriggerInfo } from "../../lib/types";
import { ObjectListView, useSchemaList } from "./ObjectListView";
import type { ObjectColumn } from "./ObjectListView";
import type { ObjectAction } from "./ObjectToolbar";
import { designOwner, designOwnerOf, ownerMenu } from "./ownerTable";

const COLUMNS: ObjectColumn<TriggerInfo>[] = [
  { header: "Table", cell: (t) => t.table },
  { header: "Timing", cell: (t) => t.timing },
  { header: "Event", className: "max-w-xs truncate", cell: (t) => t.event, title: (t) => t.event },
];

/** Design and New open the selected trigger's table on its Triggers tab (New then needs Add Trigger there), or a view's designer for an INSTEAD OF trigger; Delete is a placeholder. */
const actions = (props: TriggersViewProps): ObjectAction[] => {
  const open = () => props.selectedName && void designOwnerOf(props, "triggers", props.selectedName);
  return [
    { icon: PencilRuler, label: "Design Trigger", needsSelection: true, onClick: open },
    { icon: Plus, label: "New Trigger", needsSelection: true, onClick: open },
    { icon: Trash2, label: "Delete Trigger", needsSelection: true },
  ];
};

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
      actions={actions(props)}
      onOpen={(row: TriggerInfo) => designOwner(props, "triggers", row)}
      rowMenu={(row: TriggerInfo) => ownerMenu(() => designOwner(props, "triggers", row))}
      emptyText="No triggers"
    />
  );
}
