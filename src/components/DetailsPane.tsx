import { isDiagramsSelection, isQueriesSelection, nodeKey, useExplorer } from "../stores/explorer";
import { ConnectionDetails } from "./ConnectionDetails";
import { DiagramsView } from "./objects/DiagramsView";
import { IndexesView } from "./objects/IndexesView";
import { QueriesView } from "./objects/QueriesView";
import { TablesView } from "./objects/TablesView";
import { TriggersView } from "./objects/TriggersView";
import { ViewsView } from "./objects/ViewsView";

/** Main pane: shows whatever fits the tree selection, falling back to connection details. */
export function DetailsPane() {
  const selected = useExplorer((s) => s.selected);

  if (selected?.kind === "group" || selected?.kind === "object") {
    const { connectionId, database, schema } = selected;
    const props = {
      // Keyed by schema so switching schemas starts with fresh state.
      key: nodeKey({ kind: "schema", connectionId, database, schema }),
      connectionId,
      database,
      schema,
      selectedName: selected.kind === "object" ? selected.name : undefined,
    };
    switch (selected.group) {
      case "tables":
        return <TablesView {...props} />;
      case "views":
        return <ViewsView {...props} />;
      case "indexes":
        return <IndexesView {...props} />;
      case "triggers":
        return <TriggersView {...props} />;
    }
  }

  if (isQueriesSelection(selected)) {
    const { connectionId } = selected;
    return <QueriesView key={connectionId} connectionId={connectionId} selectedId={selected.kind === "query" ? selected.id : undefined} />;
  }

  if (isDiagramsSelection(selected)) {
    const { connectionId } = selected;
    return <DiagramsView key={connectionId} connectionId={connectionId} selectedId={selected.kind === "diagram" ? selected.id : undefined} />;
  }

  return <ConnectionDetails />;
}
