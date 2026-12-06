//! Query editor: runs the SQL typed in a query tab on that tab's own
//! connection. The frontend side is `src/stores/queryEditor.ts`.

mod model;
mod scanner;
mod session_postgres;
pub(crate) mod session_sqlite;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use model::{QueryEvent, QueryTarget, RunScope, TextRange};
use scanner::{Offsets, Scope};
use session_postgres::RunRequest;
use tauri::State;
use tauri::ipc::Channel;

use crate::connections::store::ConnectionStore;
use crate::db::{self, ConnectOptions};
use crate::sql::Dialect;

/// A tab's session, of its connection's engine.
#[derive(Clone)]
enum QuerySession {
    Pg(Arc<session_postgres::QuerySession>),
    Sqlite(Arc<session_sqlite::QuerySession>),
}

impl QuerySession {
    fn connection_id(&self) -> &str {
        match self {
            QuerySession::Pg(session) => &session.connection_id,
            QuerySession::Sqlite(session) => &session.connection_id,
        }
    }

    async fn cancel(&self, run_id: u64) -> Result<(), String> {
        match self {
            QuerySession::Pg(session) => session.cancel(run_id).await,
            QuerySession::Sqlite(session) => {
                session.cancel(run_id);
                Ok(())
            }
        }
    }

    async fn end(&self, commit: bool) -> Result<(), String> {
        match self {
            QuerySession::Pg(session) => session.end(commit).await,
            QuerySession::Sqlite(session) => session.end(commit).await,
        }
    }

    async fn close(&self) {
        match self {
            QuerySession::Pg(session) => session.close().await,
            QuerySession::Sqlite(session) => session.close().await,
        }
    }
}

/// Each query tab's session, keyed by tab id.
#[derive(Default)]
pub struct QuerySessions {
    sessions: Mutex<HashMap<String, QuerySession>>,
}

impl QuerySessions {
    /// The tab's PostgreSQL session, made on first use.
    fn pg(&self, tab_id: &str, connection_id: &str) -> Arc<session_postgres::QuerySession> {
        let mut sessions = self.sessions.lock().unwrap();
        let session = sessions
            .entry(tab_id.to_string())
            .or_insert_with(|| QuerySession::Pg(Arc::new(session_postgres::QuerySession::new(connection_id))));
        match session {
            QuerySession::Pg(session) => session.clone(),
            QuerySession::Sqlite(_) => unreachable!("a profile's engine can't change"),
        }
    }

    /// The tab's SQLite session, made on first use.
    fn sqlite(&self, tab_id: &str, connection_id: &str) -> Arc<session_sqlite::QuerySession> {
        let mut sessions = self.sessions.lock().unwrap();
        let session = sessions
            .entry(tab_id.to_string())
            .or_insert_with(|| QuerySession::Sqlite(Arc::new(session_sqlite::QuerySession::new(connection_id))));
        match session {
            QuerySession::Sqlite(session) => session.clone(),
            QuerySession::Pg(_) => unreachable!("a profile's engine can't change"),
        }
    }

    fn find(&self, tab_id: &str) -> Option<QuerySession> {
        self.sessions.lock().unwrap().get(tab_id).cloned()
    }

    fn remove(&self, tab_id: &str) -> Option<QuerySession> {
        self.sessions.lock().unwrap().remove(tab_id)
    }

    /// Closes the sessions of a connection that was edited or deleted (its
    /// tabs close too). Closing a connection in the tree leaves them, as it
    /// leaves the tabs open.
    pub fn close_connection(&self, connection_id: &str) {
        let mut sessions = self.sessions.lock().unwrap();
        sessions.retain(|_, session| {
            let keep = session.connection_id() != connection_id;
            if !keep {
                let session = session.clone();
                tauri::async_runtime::spawn(async move { session.close().await });
            }
            keep
        });
    }
}

/// Bytes to the frontend's offsets, for a scope it sent.
fn byte_scope(sql: &str, scope: RunScope) -> Scope {
    let offsets = Offsets::new(sql);
    match scope {
        RunScope::All => Scope::All,
        RunScope::Selection { from, to } => {
            let (from, to) = (offsets.to_byte(from, sql), offsets.to_byte(to, sql));
            Scope::Selection { from: from.min(to), to: from.max(to) }
        }
        RunScope::Cursor { pos } => Scope::Cursor { pos: offsets.to_byte(pos, sql) },
    }
}

/// The statements in `sql`, split as the connection's engine does, for
/// highlighting the one under the cursor.
#[tauri::command]
pub fn query_split(store: State<'_, ConnectionStore>, connection_id: String, sql: String) -> Result<Vec<TextRange>, String> {
    let config = store.get(&connection_id).ok_or("That connection no longer exists.")?;
    let offsets = Offsets::new(&sql);
    Ok(scanner::split(&sql, Dialect::of(config.engine))
        .into_iter()
        .map(|s| TextRange { from: offsets.to_utf16(s.range.start), to: offsets.to_utf16(s.range.end) })
        .collect())
}

/// Runs the part of `sql` that `scope` covers, reporting over `on_event`. An
/// error means nothing ran; otherwise a `run-done` event ends the Run.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn query_run(
    store: State<'_, ConnectionStore>,
    queries: State<'_, QuerySessions>,
    tab_id: String,
    run_id: u64,
    target: QueryTarget,
    sql: String,
    scope: RunScope,
    continue_on_error: bool,
    on_event: Channel<QueryEvent>,
) -> Result<(), String> {
    let config = store.get(&target.connection_id).ok_or("That connection no longer exists.")?;
    // Fails only if the webview went away.
    let send = |event| {
        let _ = on_event.send(event);
    };
    match db::connect_options(&config, &target.database)? {
        ConnectOptions::Pg(options) => {
            let request = RunRequest {
                run_id,
                options,
                database: &target.database,
                schema: &target.schema,
                sql: &sql,
                scope: byte_scope(&sql, scope),
                continue_on_error,
            };
            queries.pg(&tab_id, &target.connection_id).run(request, send).await
        }
        // `target.database` is only completion's default here: every alias is attached.
        ConnectOptions::Sqlite(config) => {
            let request = session_sqlite::RunRequest { run_id, config: &config, sql: &sql, scope: byte_scope(&sql, scope), continue_on_error };
            queries.sqlite(&tab_id, &target.connection_id).run(request, send).await
        }
    }
}

/// Stop: cancels the Run `run_id`, if it's still going.
#[tauri::command]
pub async fn query_cancel(queries: State<'_, QuerySessions>, tab_id: String, run_id: u64) -> Result<(), String> {
    match queries.find(&tab_id) {
        Some(session) => session.cancel(run_id).await,
        None => Ok(()),
    }
}

/// Commits or rolls back the tab's transaction, for the close prompt.
#[tauri::command]
pub async fn query_end(queries: State<'_, QuerySessions>, tab_id: String, commit: bool) -> Result<(), String> {
    match queries.find(&tab_id) {
        Some(session) => session.end(commit).await,
        None => Ok(()),
    }
}

/// The tab was closed: stops it and closes its connection.
#[tauri::command]
pub async fn query_close(queries: State<'_, QuerySessions>, tab_id: String) -> Result<(), String> {
    if let Some(session) = queries.remove(&tab_id) {
        session.close().await;
    }
    Ok(())
}
