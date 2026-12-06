//! Object tree: lazily lists databases, schemas, and schema objects for a saved
//! connection. The frontend side is `src/stores/explorer.ts`.

pub mod model;
mod postgres;
pub(crate) mod sqlite;
pub mod sessions;

use model::{IndexInfo, RowCount, SchemaObjects, TableInfo, TriggerInfo, ViewInfo};
use model::CompletionCatalog;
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
        Db::Sqlite(pool) => {
            let config = store.get(&connection_id).ok_or("That connection no longer exists.")?;
            crate::connections::sqlite::check(&config).await?;
            sqlite::list_databases(&pool).await
        }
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
        // No schema level: an attached database is its own only schema.
        Db::Sqlite(_) => Ok(vec![database]),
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
        Db::Sqlite(pool) => sqlite::completion_catalog(&pool, &database).await,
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
        Db::Sqlite(pool) => sqlite::list_schema_objects(&pool, &schema).await,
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
        Db::Sqlite(pool) => sqlite::list_tables(&pool, &schema).await,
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
        Db::Sqlite(pool) => sqlite::list_views(&pool, &schema).await,
    }
}

/// Indexes of an attached database, for SQLite's Indexes list. PostgreSQL's
/// tree has no Indexes group.
#[tauri::command]
pub async fn list_indexes(
    store: State<'_, ConnectionStore>,
    sessions: State<'_, SessionManager>,
    connection_id: String,
    database: String,
    schema: String,
) -> Result<Vec<IndexInfo>, String> {
    match db_for(&store, &sessions, &connection_id, Some(&database))? {
        Db::Pg(_) => Err("PostgreSQL indexes are listed in the table designer.".into()),
        Db::Sqlite(pool) => sqlite::list_indexes(&pool, &schema).await,
    }
}

/// Triggers of an attached database, for SQLite's Triggers list.
#[tauri::command]
pub async fn list_triggers(
    store: State<'_, ConnectionStore>,
    sessions: State<'_, SessionManager>,
    connection_id: String,
    database: String,
    schema: String,
) -> Result<Vec<TriggerInfo>, String> {
    match db_for(&store, &sessions, &connection_id, Some(&database))? {
        Db::Pg(_) => Err("PostgreSQL triggers are listed in the table designer.".into()),
        Db::Sqlite(pool) => sqlite::list_triggers(&pool, &schema).await,
    }
}

/// Exact row counts for the Tables list, asked for after it shows. PostgreSQL's
/// list carries the planner's estimate instead.
#[tauri::command]
pub async fn table_row_counts(
    store: State<'_, ConnectionStore>,
    sessions: State<'_, SessionManager>,
    connection_id: String,
    database: String,
    schema: String,
) -> Result<Vec<RowCount>, String> {
    match db_for(&store, &sessions, &connection_id, Some(&database))? {
        Db::Pg(_) => Err("PostgreSQL row counts come with the tables list.".into()),
        Db::Sqlite(pool) => sqlite::count_rows(&pool, &schema).await,
    }
}
