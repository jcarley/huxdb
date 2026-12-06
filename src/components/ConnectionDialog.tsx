import { useRef, useState } from "react";
import type { FormEvent, ReactNode } from "react";
import { Check, FilePlus, FolderOpen, Plug, Plus, Trash2, X } from "lucide-react";
import { createSqliteFile, errorMessage, pickSqliteFile, testConnection } from "../lib/api";
import { aliasFor, MAX_ATTACHED, toConfig, toDraft, validateDraft } from "../lib/connectionForm";
import type { Draft } from "../lib/connectionForm";
import { capabilities, ENGINES } from "../lib/engines";
import { CONNECTION_COLORS, SSL_MODES } from "../lib/types";
import type { AttachedDatabase, ConnectionConfig, Engine } from "../lib/types";
import { useConnections } from "../stores/connections";
import { Modal } from "./Modal";

type Tab = "general" | "ssl";
type TestState =
  | { status: "idle" }
  | { status: "testing" }
  | { status: "ok"; version: string }
  | { status: "failed"; error: string };

export function ConnectionDialog() {
  const editing = useConnections((s) => s.editing);
  // Keyed so the form re-initializes for each connection opened.
  return editing ? <ConnectionForm key={editing.id || "new"} initial={editing} /> : null;
}

function ConnectionForm({ initial }: { initial: ConnectionConfig }) {
  const { connections, save, closeEditor } = useConnections();
  const [draft, setDraft] = useState(() => toDraft(initial));
  const [tab, setTab] = useState<Tab>("general");
  const [showErrors, setShowErrors] = useState(false);
  const [saving, setSaving] = useState(false);
  const [saveError, setSaveError] = useState<string | null>(null);
  const [test, setTest] = useState<TestState>({ status: "idle" });
  // Bumped on every edit/test so a slow test can't report on settings that have since changed.
  const testRun = useRef(0);

  const isNew = initial.id === "";
  const errors = validateDraft(
    draft,
    connections.filter((c) => c.id !== initial.id),
  );
  const isPostgres = draft.engine === "postgres";
  const valid = Object.keys(errors).length === 0;

  const update = <K extends keyof Draft>(key: K, value: Draft[K]) => {
    setDraft((d) => ({ ...d, [key]: value }));
    testRun.current++;
    setTest({ status: "idle" });
  };

  const config = (): ConnectionConfig => toConfig(initial.id, draft);

  /** Switching engine keeps the name and colour; each engine's own fields stay as they were. */
  const setEngine = (engine: Engine) => {
    update("engine", engine);
    setTab("general");
  };

  /** Shows field errors and jumps to the General tab, where all validated fields live. */
  const ensureValid = () => {
    if (valid) return true;
    setShowErrors(true);
    setTab("general");
    return false;
  };

  const onTest = async () => {
    if (!ensureValid()) return;
    const run = ++testRun.current;
    setTest({ status: "testing" });
    let result: TestState;
    try {
      result = { status: "ok", version: await testConnection(config()) };
    } catch (err) {
      result = { status: "failed", error: errorMessage(err) };
    }
    if (run === testRun.current) setTest(result);
  };

  const onSubmit = async (e: FormEvent) => {
    e.preventDefault();
    if (!ensureValid()) return;
    setSaving(true);
    setSaveError(null);
    try {
      await save(config());
    } catch (err) {
      setSaveError(errorMessage(err));
      setSaving(false);
    }
  };

  const fieldError = (key: string) => (showErrors ? errors[key] : undefined);

  return (
    <Modal title={isNew ? `New Connection - ${capabilities(draft.engine).label}` : `Edit Connection - ${initial.name}`} onClose={closeEditor} dismissible={!saving} className="max-w-xl">
      <form onSubmit={onSubmit} noValidate>
        {isNew && (
          // A saved connection's engine is fixed: its tabs, queries and diagrams are written for it.
          <div role="radiogroup" aria-label="Database type" className="join mb-3">
            {ENGINES.map((engine) => (
              <button
                key={engine}
                type="button"
                role="radio"
                aria-checked={draft.engine === engine}
                className={`btn btn-sm join-item ${draft.engine === engine ? "btn-active" : ""}`}
                onClick={() => setEngine(engine)}
              >
                {capabilities(engine).label}
              </button>
            ))}
          </div>
        )}
        <div role="tablist" className="tabs tabs-border mb-4">
          {(isPostgres ? (["general", "ssl"] as const) : (["general"] as const)).map((t) => (
            <button
              key={t}
              type="button"
              role="tab"
              className={`tab ${tab === t ? "tab-active" : ""}`}
              onClick={() => setTab(t)}
            >
              {t === "general" ? "General" : "SSL"}
            </button>
          ))}
        </div>

        {tab === "general" ? (
          <div className="space-y-3">
            <Field label="Connection Name" error={fieldError("name")}>
              <input
                className="input input-sm w-full"
                value={draft.name}
                onChange={(e) => update("name", e.target.value)}
                data-autofocus
              />
            </Field>
            {!isPostgres && <SqliteFields draft={draft} update={update} fieldError={fieldError} />}
            {isPostgres && (
              <>
            <Field label="Host" error={fieldError("host")}>
              <input
                className="input input-sm w-full"
                value={draft.host}
                onChange={(e) => update("host", e.target.value)}
                autoCapitalize="off"
                spellCheck={false}
              />
            </Field>
            <Field label="Port" error={fieldError("port")}>
              <input
                className="input input-sm w-28"
                inputMode="numeric"
                value={draft.port}
                onChange={(e) => update("port", e.target.value.replace(/\D/g, ""))}
              />
            </Field>
            <Field label="Initial Database">
              <input
                className="input input-sm w-full"
                value={draft.database}
                placeholder="(defaults to postgres)"
                onChange={(e) => update("database", e.target.value)}
                autoCapitalize="off"
                spellCheck={false}
              />
            </Field>
            <Field label="User Name" error={fieldError("username")}>
              <input
                className="input input-sm w-full"
                value={draft.username}
                onChange={(e) => update("username", e.target.value)}
                autoCapitalize="off"
                spellCheck={false}
              />
            </Field>
            <Field label="Password">
              <input
                type="password"
                className="input input-sm w-full"
                value={draft.password}
                onChange={(e) => update("password", e.target.value)}
              />
            </Field>
              </>
            )}
            <Field label="Color">
              <ColorPicker value={draft.color} onChange={(color) => update("color", color)} />
            </Field>
          </div>
        ) : (
          <div className="space-y-2">
            {SSL_MODES.map((mode) => (
              <label key={mode.value} className="flex cursor-pointer items-start gap-3">
                <input
                  type="radio"
                  name="sslMode"
                  className="radio radio-sm radio-primary mt-0.5"
                  checked={draft.sslMode === mode.value}
                  onChange={() => update("sslMode", mode.value)}
                />
                <span>
                  <span className="block text-sm font-medium">{mode.label}</span>
                  <span className="block text-xs text-base-content/60">{mode.description}</span>
                </span>
              </label>
            ))}
          </div>
        )}

        {test.status === "ok" && (
          <div className="alert alert-success mt-4 text-sm select-text">
            <Check className="size-4" /> Connection successful. <span className="truncate">{test.version}</span>
          </div>
        )}
        {test.status === "failed" && (
          <div className="alert alert-error mt-4 text-sm select-text">{test.error}</div>
        )}
        {saveError && <div className="alert alert-error mt-4 text-sm select-text">{saveError}</div>}

        <div className="modal-action items-center">
          <button type="button" className="btn btn-sm mr-auto" onClick={onTest} disabled={test.status === "testing"}>
            {test.status === "testing" ? <span className="loading loading-spinner loading-xs" /> : <Plug className="size-4" />}
            Test Connection
          </button>
          <button type="button" className="btn btn-sm" onClick={closeEditor} disabled={saving}>
            Cancel
          </button>
          <button type="submit" className="btn btn-sm btn-primary" disabled={saving}>
            {saving && <span className="loading loading-spinner loading-xs" />}
            Save
          </button>
        </div>
      </form>
    </Modal>
  );
}

type Update = <K extends keyof Draft>(key: K, value: Draft[K]) => void;

/** File, attached databases and foreign keys, for a SQLite profile. */
function SqliteFields({ draft, update, fieldError }: { draft: Draft; update: Update; fieldError: (key: string) => string | undefined }) {
  const [fileError, setFileError] = useState<string | null>(null);
  const setAttached = (attached: AttachedDatabase[]) => update("attached", attached);

  /** Runs a file dialog; a failure shows under the file field. */
  const withDialog = async (dialog: () => Promise<string | null>, use: (path: string) => void) => {
    setFileError(null);
    try {
      const path = await dialog();
      if (path) use(path);
    } catch (err) {
      setFileError(errorMessage(err));
    }
  };

  const attach = () =>
    withDialog(pickSqliteFile, (path) => {
      const alias = aliasFor(path, draft.attached.map((a) => a.alias));
      setAttached([...draft.attached, { alias, path }]);
    });

  const editRow = (row: number, change: Partial<AttachedDatabase>) =>
    setAttached(draft.attached.map((a, i) => (i === row ? { ...a, ...change } : a)));

  return (
    <>
      <Field label="Database File" error={fieldError("path") ?? fileError ?? undefined}>
        <div className="flex gap-1.5">
          <input
            className="input input-sm min-w-0 flex-1"
            value={draft.path}
            placeholder="/path/to/database.sqlite"
            onChange={(e) => update("path", e.target.value)}
            autoCapitalize="off"
            spellCheck={false}
          />
          <button type="button" className="btn btn-sm" title="Open an existing file" onClick={() => withDialog(pickSqliteFile, (p) => update("path", p))}>
            <FolderOpen className="size-4" /> Browse…
          </button>
          <button type="button" className="btn btn-sm" title="Create a new, empty database file" onClick={() => withDialog(createSqliteFile, (p) => update("path", p))}>
            <FilePlus className="size-4" /> Create New…
          </button>
        </div>
      </Field>
      <Field label="Attached" error={fieldError("attachedList")}>
        <div className="space-y-1.5">
          {draft.attached.map((a, row) => (
            <div key={row}>
              <div className="flex gap-1.5">
                <input
                  className="input input-sm w-28"
                  value={a.alias}
                  aria-label="Alias"
                  placeholder="alias"
                  onChange={(e) => editRow(row, { alias: e.target.value })}
                  autoCapitalize="off"
                  spellCheck={false}
                />
                <input
                  className="input input-sm min-w-0 flex-1"
                  value={a.path}
                  aria-label="File"
                  onChange={(e) => editRow(row, { path: e.target.value })}
                  autoCapitalize="off"
                  spellCheck={false}
                />
                <button type="button" className="btn btn-sm btn-ghost btn-square" title="Browse…" onClick={() => withDialog(pickSqliteFile, (path) => editRow(row, { path }))}>
                  <FolderOpen className="size-4" />
                </button>
                <button type="button" className="btn btn-sm btn-ghost btn-square" title="Detach" onClick={() => setAttached(draft.attached.filter((_, i) => i !== row))}>
                  <Trash2 className="size-4" />
                </button>
              </div>
              {fieldError(`attached.${row}`) && <span className="mt-1 block text-xs text-error">{fieldError(`attached.${row}`)}</span>}
            </div>
          ))}
          <button type="button" className="btn btn-sm" onClick={attach} disabled={draft.attached.length >= MAX_ATTACHED}>
            <Plus className="size-4" /> Attach Database…
          </button>
        </div>
      </Field>
      <Field label="Foreign Keys">
        <label className="flex cursor-pointer items-center gap-2 text-sm">
          <input
            type="checkbox"
            className="checkbox checkbox-sm"
            checked={draft.enforceForeignKeys}
            onChange={(e) => update("enforceForeignKeys", e.target.checked)}
          />
          Enforce foreign keys
        </label>
      </Field>
    </>
  );
}

function Field({ label, error, children }: { label: string; error?: string; children: ReactNode }) {
  return (
    <div className="grid grid-cols-[9rem_1fr] items-center gap-x-3">
      <span className="text-right text-sm">{label}:</span>
      <div>{children}</div>
      {error && <span className="col-start-2 mt-1 text-xs text-error">{error}</span>}
    </div>
  );
}

function ColorPicker({ value, onChange }: { value: string | null; onChange: (color: string | null) => void }) {
  return (
    <div className="flex items-center gap-1.5">
      <button
        type="button"
        title="No color"
        className={`flex size-6 items-center justify-center rounded-full border border-base-300 ${value === null ? "ring-2 ring-primary ring-offset-1" : ""}`}
        onClick={() => onChange(null)}
      >
        <X className="size-3 text-base-content/50" />
      </button>
      {CONNECTION_COLORS.map((color) => (
        <button
          key={color}
          type="button"
          title={color}
          className={`size-6 rounded-full ${value === color ? "ring-2 ring-primary ring-offset-1" : ""}`}
          style={{ backgroundColor: color }}
          onClick={() => onChange(color)}
        />
      ))}
    </div>
  );
}
