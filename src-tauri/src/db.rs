//! The engine boundary. Commands get a [`Db`] from [`db_for`] and `match` on
//! it, calling the engine's own module (`postgres.rs`, later `sqlite.rs`) in
//! each arm, so adding an engine is a compile error at every place that has
//! to learn about it.

use sqlx::postgres::PgConnectOptions;
use sqlx::{PgPool, SqlitePool};

use crate::connections::model::{ConnectionConfig, Engine};
use crate::connections::{postgres, sqlite};
use crate::connections::store::ConnectionStore;
use crate::explorer::sessions::SessionManager;

/// A connection pool, of whichever engine the profile is for.
#[derive(Clone)]
pub enum Db {
    Pg(PgPool),
    Sqlite(SqlitePool),
}

impl Db {
    pub async fn close(&self) {
        match self {
            Db::Pg(pool) => pool.close().await,
            Db::Sqlite(pool) => pool.close().await,
        }
    }
}

/// Options for a connection of its own, outside the pool (a query tab's).
pub enum ConnectOptions {
    Pg(PgConnectOptions),
    /// The profile itself: a SQLite connection is opened as the pool's are, attachments and all.
    Sqlite(ConnectionConfig),
}

/// The error for a feature SQLite connections don't have yet.
pub fn not_yet() -> String {
    "Not yet available for SQLite.".into()
}

/// The error for a PostgreSQL feature SQLite has no counterpart of; the UI
/// that would call it is hidden for SQLite.
pub fn not_in_sqlite(what: &str) -> String {
    format!("SQLite has no {what}.")
}

/// The database a command means when it names none.
fn default_database(config: &ConnectionConfig) -> &str {
    match config.engine {
        Engine::Postgres => postgres::initial_database(config),
        // One file holds every attached database; `main` is the file itself.
        Engine::Sqlite => "main",
    }
}

/// Which pool serves `database`. A PostgreSQL connection is bound to one
/// database, so each gets a pool; one SQLite connection sees every attached
/// database, so a profile has a single pool.
pub(crate) fn pool_key(config: &ConnectionConfig, database: &str) -> (String, String) {
    match config.engine {
        Engine::Postgres => (config.id.clone(), database.to_string()),
        Engine::Sqlite => (config.id.clone(), String::new()),
    }
}

/// A new lazy pool for `config` and `database`. Must be called inside a Tokio runtime.
pub(crate) fn open_pool(config: &ConnectionConfig, database: &str) -> Result<Db, String> {
    match config.engine {
        Engine::Postgres => Ok(Db::Pg(postgres::pool(config, database))),
        Engine::Sqlite => Ok(Db::Sqlite(sqlite::pool(config))),
    }
}

/// Options for a connection of its own to `database`.
pub(crate) fn connect_options(config: &ConnectionConfig, database: &str) -> Result<ConnectOptions, String> {
    match config.engine {
        Engine::Postgres => Ok(ConnectOptions::Pg(postgres::connect_options(config, database))),
        Engine::Sqlite => Ok(ConnectOptions::Sqlite(config.clone())),
    }
}

/// The pool for a saved connection; `database` defaults to the profile's own.
pub(crate) fn db_for(
    store: &ConnectionStore,
    sessions: &SessionManager,
    connection_id: &str,
    database: Option<&str>,
) -> Result<Db, String> {
    let config = store.get(connection_id).ok_or("That connection no longer exists.")?;
    let database = database.unwrap_or_else(|| default_database(&config));
    sessions.pool(&config, database)
}
