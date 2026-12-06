//! Object designer: loads a table's or view's design, previews the DDL for an
//! edit and saves it. The frontend side is `src/stores/tableDesigner.ts` and
//! `src/stores/viewDesigner.ts`.

mod model;
mod postgres;
mod view;
mod view_postgres;
mod sqlite;
mod sqlite_create;
mod sqlite_rebuild;
mod view_sqlite;

use model::TableDesign;
use view::ViewDesign;
use view::QueryResult;
use tauri::State;

use crate::connections::model::Engine;
use crate::connections::store::ConnectionStore;
use crate::db::{Db, db_for};
use crate::explorer::sessions::SessionManager;

#[tauri::command]
pub async fn load_table_design(
    store: State<'_, ConnectionStore>,
    sessions: State<'_, SessionManager>,
    connection_id: String,
    database: String,
    schema: String,
    table: String,
) -> Result<TableDesign, String> {
    match db_for(&store, &sessions, &connection_id, Some(&database))? {
        Db::Pg(pool) => postgres::load_table_design(&pool, &schema, &table).await,
        Db::Sqlite(pool) => sqlite::load_table_design(&pool, &schema, &table).await,
    }
}

/// Column names of a table, for a foreign key's referenced fields.
#[tauri::command]
pub async fn list_table_columns(
    store: State<'_, ConnectionStore>,
    sessions: State<'_, SessionManager>,
    connection_id: String,
    database: String,
    schema: String,
    table: String,
) -> Result<Vec<String>, String> {
    match db_for(&store, &sessions, &connection_id, Some(&database))? {
        Db::Pg(pool) => postgres::list_columns(&pool, &schema, &table).await,
        Db::Sqlite(pool) => sqlite::list_columns(&pool, &schema, &table).await,
    }
}

/// Roles, for the Owner option.
#[tauri::command]
pub async fn list_roles(
    store: State<'_, ConnectionStore>,
    sessions: State<'_, SessionManager>,
    connection_id: String,
    database: String,
) -> Result<Vec<String>, String> {
    match db_for(&store, &sessions, &connection_id, Some(&database))? {
        Db::Pg(pool) => postgres::list_roles(&pool).await,
        Db::Sqlite(_) => Err(crate::db::not_in_sqlite("roles")),
    }
}

/// Tablespaces, for the Tablespace option.
#[tauri::command]
pub async fn list_tablespaces(
    store: State<'_, ConnectionStore>,
    sessions: State<'_, SessionManager>,
    connection_id: String,
    database: String,
) -> Result<Vec<String>, String> {
    match db_for(&store, &sessions, &connection_id, Some(&database))? {
        Db::Pg(pool) => postgres::list_tablespaces(&pool).await,
        Db::Sqlite(_) => Err(crate::db::not_in_sqlite("tablespaces")),
    }
}

/// Functions a trigger can call (they return `trigger`).
#[tauri::command]
pub async fn list_trigger_functions(
    store: State<'_, ConnectionStore>,
    sessions: State<'_, SessionManager>,
    connection_id: String,
    database: String,
) -> Result<Vec<model::QualifiedName>, String> {
    match db_for(&store, &sessions, &connection_id, Some(&database))? {
        Db::Pg(pool) => postgres::list_trigger_functions(&pool).await,
        Db::Sqlite(_) => Err(crate::db::not_in_sqlite("trigger functions")),
    }
}

/// Normalizes and validates both designs by the engine's rules; the original is only
/// normalized, since it came from the server.
fn prepare(engine: Engine, original: Option<TableDesign>, edited: TableDesign) -> Result<(Option<TableDesign>, TableDesign), String> {
    match engine {
        Engine::Postgres => {
            let edited = edited.normalized();
            edited.validate()?;
            Ok((original.map(|o| o.normalized()), edited))
        }
        Engine::Sqlite => {
            let edited = edited.normalized_sqlite();
            sqlite::validate(&edited)?;
            Ok((original.map(|o| o.normalized_sqlite()), edited))
        }
    }
}

/// The statements Save would run, for the SQL Preview tab.
#[tauri::command]
pub fn preview_table_ddl(
    store: State<'_, ConnectionStore>,
    connection_id: String,
    original: Option<TableDesign>,
    edited: TableDesign,
) -> Result<Vec<String>, String> {
    let engine = store.get(&connection_id).ok_or("Connection not found.")?.engine;
    let (original, edited) = prepare(engine, original, edited)?;
    Ok(match engine {
        Engine::Postgres => postgres::generate_table_ddl(original.as_ref(), &edited),
        Engine::Sqlite => sqlite::generate_table_ddl(original.as_ref(), &edited)?.preview(),
    })
}

/// Creates or alters the table in one transaction and returns it as reloaded.
#[tauri::command]
pub async fn save_table_design(
    store: State<'_, ConnectionStore>,
    sessions: State<'_, SessionManager>,
    connection_id: String,
    database: String,
    original: Option<TableDesign>,
    edited: TableDesign,
) -> Result<TableDesign, String> {
    let engine = store.get(&connection_id).ok_or("Connection not found.")?.engine;
    let (original, edited) = prepare(engine, original, edited)?;
    match db_for(&store, &sessions, &connection_id, Some(&database))? {
        Db::Pg(pool) => postgres::save_table_design(&pool, original.as_ref(), &edited).await,
        Db::Sqlite(pool) => sqlite::save_table_design(&pool, original.as_ref(), &edited).await,
    }
}

// View designer ----------------------------------------------------------------

#[tauri::command]
pub async fn load_view_design(
    store: State<'_, ConnectionStore>,
    sessions: State<'_, SessionManager>,
    connection_id: String,
    database: String,
    schema: String,
    view: String,
) -> Result<ViewDesign, String> {
    match db_for(&store, &sessions, &connection_id, Some(&database))? {
        Db::Pg(pool) => view_postgres::load_view_design(&pool, &schema, &view).await,
        Db::Sqlite(pool) => view_sqlite::load_view_design(&pool, &schema, &view).await,
    }
}

fn prepare_view(original: Option<ViewDesign>, edited: ViewDesign) -> Result<(Option<ViewDesign>, ViewDesign), String> {
    let edited = edited.normalized();
    edited.validate()?;
    Ok((original.map(|o| o.normalized()), edited))
}

/// The statements Save would run, for the SQL Preview tab. SQLite's include the view's
/// triggers as loaded.
#[tauri::command]
pub fn preview_view_ddl(
    store: State<'_, ConnectionStore>,
    connection_id: String,
    original: Option<ViewDesign>,
    edited: ViewDesign,
    recreate: bool,
) -> Result<Vec<String>, String> {
    let engine = store.get(&connection_id).ok_or("Connection not found.")?.engine;
    let (original, edited) = prepare_view(original, edited)?;
    Ok(match engine {
        Engine::Postgres => view_postgres::generate_view_ddl(original.as_ref(), &edited, recreate),
        Engine::Sqlite => view_sqlite::generate_view_ddl(original.as_ref(), &edited, original.as_ref().map_or(&[][..], |o| &o.triggers)),
    })
}

/// Creates, replaces or (with `recreate`) drops and re-creates the view in one
/// transaction. A column change that needs `recreate` fails with an error
/// starting with `[recreate] `.
#[tauri::command]
pub async fn save_view_design(
    store: State<'_, ConnectionStore>,
    sessions: State<'_, SessionManager>,
    connection_id: String,
    database: String,
    original: Option<ViewDesign>,
    edited: ViewDesign,
    recreate: bool,
) -> Result<ViewDesign, String> {
    let (original, edited) = prepare_view(original, edited)?;
    match db_for(&store, &sessions, &connection_id, Some(&database))? {
        Db::Pg(pool) => view_postgres::save_view_design(&pool, original.as_ref(), &edited, recreate).await,
        // SQLite always drops and re-creates, so `recreate` changes nothing there.
        Db::Sqlite(pool) => view_sqlite::save_view_design(&pool, original.as_ref(), &edited).await,
    }
}

/// Runs an unsaved view definition read-only and returns its first rows.
#[tauri::command]
pub async fn preview_view_rows(
    store: State<'_, ConnectionStore>,
    sessions: State<'_, SessionManager>,
    connection_id: String,
    database: String,
    definition: String,
) -> Result<QueryResult, String> {
    match db_for(&store, &sessions, &connection_id, Some(&database))? {
        Db::Pg(pool) => view_postgres::preview_rows(&pool, &definition).await,
        Db::Sqlite(pool) => view_sqlite::preview_rows(&pool, &definition).await,
    }
}

/// EXPLAIN (without ANALYZE) of an unsaved view definition.
#[tauri::command]
pub async fn explain_view(
    store: State<'_, ConnectionStore>,
    sessions: State<'_, SessionManager>,
    connection_id: String,
    database: String,
    definition: String,
) -> Result<Vec<String>, String> {
    match db_for(&store, &sessions, &connection_id, Some(&database))? {
        Db::Pg(pool) => view_postgres::explain(&pool, &definition).await,
        Db::Sqlite(pool) => view_sqlite::explain(&pool, &definition).await,
    }
}
