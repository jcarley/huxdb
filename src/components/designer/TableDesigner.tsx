import { useEffect, useState } from "react";
import type { ComponentType } from "react";
import { ArrowDown, ArrowUp, KeyRound, ListPlus, Plus, RotateCw, Save, Trash2 } from "lucide-react";
import * as api from "../../lib/api";
import { columnErrors, objectErrors, optionErrors, rulesOf, useTableDesigner } from "../../stores/tableDesigner";
import type { Designer, ObjectKind } from "../../stores/tableDesigner";
import type { TableDesignerTab } from "../../lib/engines";
import { useCapabilities } from "../../stores/connections";
import { SqlEditor } from "../SqlEditor";
import { useSqlDialect } from "../sqlDialect";
import { FieldsGrid } from "./FieldsGrid";
import { NameDialog } from "./NameDialog";
import { ChecksGrid, ExcludesGrid, ForeignKeysGrid, IndexesGrid, RulesGrid, TriggersGrid, UniquesGrid } from "./ObjectGrids";
import { OptionsForm, SqliteOptionsForm } from "./OptionsForm";
import { ToolButton } from "../ToolButton";

type DesignerTabName = TableDesignerTab;

const SUB_TAB_LABELS: Record<DesignerTabName, string> = {
  fields: "Fields",
  indexes: "Indexes",
  foreignKeys: "Foreign Keys",
  uniques: "Uniques",
  checks: "Checks",
  excludes: "Excludes",
  triggers: "Triggers",
  rules: "Rules",
  options: "Options",
  comment: "Comment",
  sql: "SQL Preview",
};

/** What the toolbar's Add / Delete buttons call the rows of each object tab. */
const OBJECT_NOUNS: Record<ObjectKind, string> = {
  indexes: "Index",
  foreignKeys: "Foreign Key",
  uniques: "Unique",
  checks: "Check",
  excludes: "Exclude",
  triggers: "Trigger",
  rules: "Rule",
};

const OBJECT_GRIDS: Record<ObjectKind, ComponentType<{ id: string }>> = {
  indexes: IndexesGrid,
  foreignKeys: ForeignKeysGrid,
  uniques: UniquesGrid,
  checks: ChecksGrid,
  excludes: ExcludesGrid,
  triggers: TriggersGrid,
  rules: RulesGrid,
};

const isObjectTab = (tab: DesignerTabName): tab is ObjectKind => tab in OBJECT_NOUNS;

/** Whether a sub-tab has a cell to fix, once errors show. */
function tabHasErrors(designer: Designer, tab: DesignerTabName): boolean {
  if (!designer.showErrors) return false;
  const { edited } = designer;
  const rules = rulesOf(designer);
  if (tab === "fields") return edited.columns.some((_, row) => Object.keys(columnErrors(edited, row, rules)).length > 0);
  if (isObjectTab(tab)) return edited[tab].some((_, row) => Object.keys(objectErrors(edited, tab, row, rules)).length > 0);
  if (tab === "options") return Object.keys(optionErrors(edited, rules)).length > 0;
  return false;
}

/** Navicat-style table designer for one tab: create a table, or alter an existing one. */
export function TableDesigner({ id }: { id: string }) {
  const designer = useTableDesigner((s) => s.designers[id]);
  const capabilities = useCapabilities(designer?.tab.connectionId ?? "");
  const subTabs = capabilities.tableDesignerTabs;
  if (!designer) return null;

  const store = useTableDesigner.getState();
  const subTab: DesignerTabName = subTabs.includes(designer.subTab) ? designer.subTab : "fields";
  const setSubTab = (tab: DesignerTabName) => store.setSubTab(id, tab);
  const readOnly = designer.edited.readOnly;
  const isNew = designer.original === null;
  // PostgreSQL can't reorder an existing table's columns; SQLite rebuilds the table.
  const reorders = isNew || capabilities.tableDesigner.rebuilds;
  const hasRow = designer.selectedRow !== null;
  const lastRow = designer.edited.columns.length - 1;
  const ObjectGrid = isObjectTab(subTab) ? OBJECT_GRIDS[subTab] : null;

  if (designer.status !== "loaded") {
    return (
      <div className="flex flex-1 flex-col items-center gap-3 p-6 text-sm">
        {designer.status === "loading" ? (
          <span className="loading loading-spinner loading-md" />
        ) : (
          <>
            <p className="text-error select-text">{designer.loadError}</p>
            <button type="button" className="btn btn-sm" onClick={() => store.load(id)}>
              <RotateCw className="size-4" /> Retry
            </button>
          </>
        )}
      </div>
    );
  }

  return (
    <section className="flex min-h-0 min-w-0 flex-1 flex-col">
      <div className="flex items-center gap-0.5 border-b border-base-300 bg-base-200/50 px-2 py-1">
        <ToolButton icon={Save} label="Save" disabled={designer.saving || readOnly !== null} onClick={() => store.requestSave(id)} />
        {subTab === "fields" && (
          <>
            <div className="divider divider-horizontal mx-1 my-1" />
            <ToolButton icon={Plus} label="Add Field" onClick={() => store.addColumn(id)} />
            {reorders && <ToolButton icon={ListPlus} label="Insert Field" onClick={() => store.insertColumn(id)} />}
            <ToolButton icon={Trash2} label="Delete Field" disabled={!hasRow} onClick={() => store.deleteColumn(id)} />
            <ToolButton icon={KeyRound} label="Primary Key" disabled={!hasRow} onClick={() => store.toggleKey(id)} />
            {reorders && (
              <>
                <ToolButton icon={ArrowUp} label="Move Up" disabled={!hasRow || designer.selectedRow === 0} onClick={() => store.moveColumn(id, -1)} />
                <ToolButton icon={ArrowDown} label="Move Down" disabled={!hasRow || designer.selectedRow === lastRow} onClick={() => store.moveColumn(id, 1)} />
              </>
            )}
          </>
        )}
        {isObjectTab(subTab) && (
          <>
            <div className="divider divider-horizontal mx-1 my-1" />
            <ToolButton icon={Plus} label={`Add ${OBJECT_NOUNS[subTab]}`} onClick={() => store.addObject(id, subTab)} />
            <ToolButton
              icon={Trash2}
              label={`Delete ${OBJECT_NOUNS[subTab]}`}
              disabled={designer.selectedObjects[subTab] === null}
              onClick={() => store.deleteObject(id, subTab)}
            />
          </>
        )}
        {designer.saving && <span className="loading loading-spinner loading-sm ml-2" />}
      </div>

      <div role="tablist" className="tabs tabs-border tabs-sm border-b border-base-300 px-2">
        {subTabs.map((tab) => (
          <button key={tab} type="button" role="tab" className={`tab gap-1 ${subTab === tab ? "tab-active" : ""}`} onClick={() => setSubTab(tab)}>
            {SUB_TAB_LABELS[tab]}
            {tabHasErrors(designer, tab) && <span className="status status-error" aria-label="Has errors" />}
          </button>
        ))}
      </div>

      {readOnly && (
        <div role="status" className="alert alert-warning alert-soft m-2 rounded-md py-2 text-sm">
          <span className="select-text">{readOnly} The designer shows it, but can't save it.</span>
        </div>
      )}

      {designer.saveError && (
        <div role="alert" className="alert alert-error alert-soft m-2 items-start rounded-md py-2 text-sm">
          <pre className="font-sans whitespace-pre-wrap select-text">{designer.saveError}</pre>
        </div>
      )}

      {subTab === "fields" && <FieldsGrid id={id} designer={designer} />}
      {ObjectGrid && <ObjectGrid id={id} />}
      {subTab === "options" && (capabilities.tableDesigner.sqliteFields ? <SqliteOptionsForm id={id} /> : <OptionsForm id={id} />)}
      {subTab === "comment" && (
        <textarea
          className="textarea m-3 min-h-40 w-auto max-w-2xl"
          placeholder="Table comment"
          value={designer.edited.comment ?? ""}
          onChange={(e) => store.setComment(id, e.target.value)}
        />
      )}
      {subTab === "sql" && <SqlPreview designer={designer} />}

      {designer.askingName && (
        <NameDialog
          noun="table"
          initial={designer.edited.name}
          onCancel={() => store.setAskingName(id, false)}
          onSave={(name) => {
            store.setAskingName(id, false);
            void store.save(id, name);
          }}
        />
      )}
    </section>
  );
}

/** A statement ends with `;`; a note that is only comments (SQLite's rebuild list) doesn't. */
const withSemicolon = (statement: string) => (statement.split("\n").every((line) => line.startsWith("--")) ? statement : `${statement};`);

/** The statements Save would run, regenerated whenever this tab is shown. */
function SqlPreview({ designer }: { designer: Designer }) {
  const { original, edited } = designer;
  const dialect = useSqlDialect(designer.tab.connectionId);
  const [text, setText] = useState("");

  useEffect(() => {
    let ignore = false;
    // A new table has no name until its first save.
    const design = edited.name.trim() ? edited : { ...edited, name: "Untitled" };
    api.previewTableDdl(designer.tab.connectionId, original, design).then(
      (statements) => !ignore && setText(statements.length ? statements.map(withSemicolon).join("\n\n") : "-- No changes"),
      (err) => !ignore && setText(`-- ${api.errorMessage(err)}`),
    );
    return () => {
      ignore = true;
    };
  }, [designer.tab.connectionId, original, edited]);

  return <SqlEditor value={text} dialect={dialect} readOnly className="flex-1" />;
}
