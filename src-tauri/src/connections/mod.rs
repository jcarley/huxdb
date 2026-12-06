//! Saved connection profiles: model, on-disk store, and the Tauri commands the
//! frontend calls (see `src/lib/api.ts`).

pub mod model;
pub(crate) mod postgres;
pub(crate) mod sqlite;
pub mod store;

use model::{ConnectionConfig, Engine};
use store::ConnectionStore;
use tauri::{AppHandle, State};
use tauri_plugin_dialog::DialogExt;
use tokio::sync::oneshot;

use crate::diagram::store::DiagramStore;
use crate::editor::EditorSessions;
use crate::explorer::sessions::SessionManager;
use crate::query::QuerySessions;
use crate::saved_queries::picked;
use crate::saved_queries::store::SavedQueryStore;

#[tauri::command]
pub fn list_connections(store: State<'_, ConnectionStore>) -> Vec<ConnectionConfig> {
    store.list()
}

/// Creates the connection when `config.id` is empty, otherwise updates it.
#[tauri::command]
pub fn save_connection(
    store: State<'_, ConnectionStore>,
    sessions: State<'_, SessionManager>,
    editors: State<'_, EditorSessions>,
    queries: State<'_, QuerySessions>,
    config: ConnectionConfig,
) -> Result<ConnectionConfig, String> {
    let saved = store.save(config)?;
    // Open pools were built from the old settings; drop them.
    editors.close_connection(&saved.id);
    queries.close_connection(&saved.id);
    sessions.close(&saved.id);
    Ok(saved)
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub fn delete_connection(
    store: State<'_, ConnectionStore>,
    sessions: State<'_, SessionManager>,
    editors: State<'_, EditorSessions>,
    queries: State<'_, QuerySessions>,
    saved: State<'_, SavedQueryStore>,
    diagrams: State<'_, DiagramStore>,
    id: String,
    delete_files: bool,
) -> Result<(), String> {
    store.delete(&id)?;
    editors.close_connection(&id);
    queries.close_connection(&id);
    sessions.close(&id);
    if delete_files {
        // The connection is gone either way, and files left behind harm nothing.
        if let Err(err) = saved.delete_connection(&id) {
            eprintln!("huxdb: could not delete the saved queries of connection {id}: {err}");
        }
        if let Err(err) = diagrams.delete_connection(&id) {
            eprintln!("huxdb: could not delete the diagrams of connection {id}: {err}");
        }
    }
    Ok(())
}

/// Tests the given (possibly unsaved) settings; returns the server version string.
#[tauri::command]
pub async fn test_connection(config: ConnectionConfig) -> Result<String, String> {
    let config = config.normalized();
    config.validate()?;
    match config.engine {
        Engine::Postgres => postgres::test_connection(&config).await,
        Engine::Sqlite => sqlite::test_connection(&config).await,
    }
}

/// Browse… for a SQLite profile's file: an existing file's path, or `None` if cancelled.
#[tauri::command]
pub async fn pick_sqlite_file(app: AppHandle) -> Result<Option<String>, String> {
    let (sender, receiver) = oneshot::channel();
    app.dialog().file().set_title("Open SQLite Database").pick_file(move |path| {
        let _ = sender.send(path);
    });
    Ok(picked(receiver).await?.map(|path| path.display().to_string()))
}

/// Create New… for a SQLite profile: asks where, and makes an empty database
/// there. The only way huxdb creates a database file. A file that already
/// exists is kept and opened as it is, even if the dialog offered to replace it.
#[tauri::command]
pub async fn create_sqlite_file(app: AppHandle) -> Result<Option<String>, String> {
    let (sender, receiver) = oneshot::channel();
    app.dialog().file().set_title("New SQLite Database").set_file_name("database.sqlite").save_file(move |path| {
        let _ = sender.send(path);
    });
    let Some(path) = picked(receiver).await? else { return Ok(None) };
    sqlite::create_file(&path)?;
    Ok(Some(path.display().to_string()))
}
