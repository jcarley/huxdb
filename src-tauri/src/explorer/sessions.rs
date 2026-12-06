use std::collections::HashMap;
use std::sync::Mutex;

use crate::connections::model::ConnectionConfig;
use crate::db::{self, Db};

/// Open connection pools, keyed by [`db::pool_key`]: one per (saved connection
/// id, database) for PostgreSQL, whose connections are bound to a single
/// database, so browsing another database in the tree needs its own pool.
#[derive(Default)]
pub struct SessionManager {
    /// Each pool remembers the settings it was built from (see [`pool`](Self::pool)).
    pools: Mutex<HashMap<(String, String), (ConnectionConfig, Db)>>,
}

impl SessionManager {
    /// Returns the pool for `config` + `database`, creating it if needed. Pools connect
    /// lazily, so bad credentials surface as an error on the first query. A cached pool
    /// built from different settings (the connection was edited) is replaced, so a request
    /// racing with a save can't leave a stale-credential pool behind.
    /// Must be called inside a Tokio runtime.
    pub fn pool(&self, config: &ConnectionConfig, database: &str) -> Result<Db, String> {
        let key = db::pool_key(config, database);
        let mut pools = self.pools.lock().unwrap();
        if let Some((built_from, pool)) = pools.get(&key) {
            if built_from == config {
                return Ok(pool.clone());
            }
            close_in_background(pool.clone());
        }
        let pool = db::open_pool(config, database)?;
        pools.insert(key, (config.clone(), pool.clone()));
        Ok(pool)
    }

    /// Removes every pool belonging to `connection_id` and closes them in the background.
    pub fn close(&self, connection_id: &str) {
        let mut pools = self.pools.lock().unwrap();
        pools.retain(|(id, _), (_, pool)| {
            let keep = id != connection_id;
            if !keep {
                close_in_background(pool.clone());
            }
            keep
        });
    }

    #[cfg(test)]
    fn keys(&self) -> Vec<(String, String)> {
        let mut keys: Vec<_> = self.pools.lock().unwrap().keys().cloned().collect();
        keys.sort();
        keys
    }
}

fn close_in_background(pool: Db) {
    tauri::async_runtime::spawn(async move { pool.close().await });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connections::model::{sample, sample_sqlite};

    fn with_id(id: &str) -> ConnectionConfig {
        ConnectionConfig { id: id.into(), ..sample(id) }
    }

    fn pg(db: Db) -> sqlx::PgPool {
        match db {
            Db::Pg(pool) => pool,
            Db::Sqlite(_) => panic!("expected a PostgreSQL pool"),
        }
    }

    #[tokio::test]
    async fn pools_are_reused_per_database_and_closed_per_connection() {
        let sessions = SessionManager::default();
        let (a, b) = (with_id("a"), with_id("b"));

        sessions.pool(&a, "db1").unwrap();
        sessions.pool(&a, "db1").unwrap();
        sessions.pool(&a, "db2").unwrap();
        sessions.pool(&b, "db1").unwrap();
        assert_eq!(sessions.keys().len(), 3);

        sessions.close("a");
        assert_eq!(sessions.keys(), vec![("b".to_string(), "db1".to_string())]);
    }

    #[tokio::test]
    async fn edited_settings_replace_the_cached_pool() {
        let sessions = SessionManager::default();
        let old = with_id("a");
        let first = pg(sessions.pool(&old, "db").unwrap());
        assert!(!first.is_closed());

        let edited = ConnectionConfig { password: "new".into(), ..old.clone() };
        sessions.pool(&edited, "db").unwrap();
        // Closing runs on Tauri's runtime; give it a moment.
        for _ in 0..100 {
            if first.is_closed() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(first.is_closed());
        assert_eq!(sessions.keys().len(), 1);
    }

    #[tokio::test]
    async fn a_sqlite_profile_has_one_pool_for_every_attached_database() {
        let sessions = SessionManager::default();
        let sqlite = ConnectionConfig { id: "s".into(), ..sample_sqlite("s", "/nowhere.db") };
        assert!(matches!(sessions.pool(&sqlite, "main").unwrap(), Db::Sqlite(_)));
        sessions.pool(&sqlite, "other").unwrap();
        assert_eq!(sessions.keys(), vec![("s".to_string(), String::new())]);
    }
}
