//! Object tree: lazily lists databases, schemas, and schema objects for a saved
//! connection. The frontend side is `src/stores/explorer.ts`.

mod postgres;
pub mod sessions;

use postgres::{CompletionCatalog, SchemaObjects, TableInfo, ViewInfo};
use sessions::SessionManager;
use tauri::State;

use crate::connections::store::ConnectionStore;
use crate::db::{Db, db_for};

/// Connects (via the initial database) and lists the server's databases.
#[tauri::command]
pub async fn open_connection(
    store: State<'_, ConnectionStore>,
    sessions: State<'_, SessionManager>,
    connection_id: String,
) -> Result<Vec<String>, String> {
    match db_for(&store, &sessions, &connection_id, None)? {
        Db::Pg(pool) => postgres::list_databases(&pool).await,
    }
}

#[tauri::command]
pub fn close_connection(sessions: State<'_, SessionManager>, connection_id: String) {
    sessions.close(&connection_id);
}

#[tauri::command]
pub async fn list_schemas(
    store: State<'_, ConnectionStore>,
    sessions: State<'_, SessionManager>,
    connection_id: String,
    database: String,
) -> Result<Vec<String>, String> {
    match db_for(&store, &sessions, &connection_id, Some(&database))? {
        Db::Pg(pool) => postgres::list_schemas(&pool).await,
    }
}

/// For the query editor's completion. Goes through the pool, not the tab's session.
#[tauri::command]
pub async fn completion_catalog(
    store: State<'_, ConnectionStore>,
    sessions: State<'_, SessionManager>,
    connection_id: String,
    database: String,
) -> Result<CompletionCatalog, String> {
    match db_for(&store, &sessions, &connection_id, Some(&database))? {
        Db::Pg(pool) => postgres::completion_catalog(&pool).await,
    }
}

#[tauri::command]
pub async fn list_schema_objects(
    store: State<'_, ConnectionStore>,
    sessions: State<'_, SessionManager>,
    connection_id: String,
    database: String,
    schema: String,
) -> Result<SchemaObjects, String> {
    match db_for(&store, &sessions, &connection_id, Some(&database))? {
        Db::Pg(pool) => postgres::list_schema_objects(&pool, &schema).await,
    }
}

/// Tables in a schema with the details pane's columns.
#[tauri::command]
pub async fn list_tables(
    store: State<'_, ConnectionStore>,
    sessions: State<'_, SessionManager>,
    connection_id: String,
    database: String,
    schema: String,
) -> Result<Vec<TableInfo>, String> {
    match db_for(&store, &sessions, &connection_id, Some(&database))? {
        Db::Pg(pool) => postgres::list_tables(&pool, &schema).await,
    }
}

/// Views in a schema with the details pane's columns.
#[tauri::command]
pub async fn list_views(
    store: State<'_, ConnectionStore>,
    sessions: State<'_, SessionManager>,
    connection_id: String,
    database: String,
    schema: String,
) -> Result<Vec<ViewInfo>, String> {
    match db_for(&store, &sessions, &connection_id, Some(&database))? {
        Db::Pg(pool) => postgres::list_views(&pool, &schema).await,
    }
}
