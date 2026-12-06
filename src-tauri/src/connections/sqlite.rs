//! SQLite-specific connection code: how huxdb opens a profile's file and its
//! attached databases. Every connection, pooled or not, goes through
//! [`connect_options`] and [`attach_all`], so they all see the same databases.

use std::fs::OpenOptions;
use std::io::ErrorKind;
use std::path::Path;
use std::time::Duration;

use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection, SqlitePool, SqlitePoolOptions};
use sqlx::{AssertSqlSafe, Connection, Executor};

use super::model::{AttachedDatabase, ConnectionConfig};
use crate::sql::quote_ident;

/// How long a statement waits for another connection's lock before failing
/// with "database is locked".
pub(crate) const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
/// Readers run side by side; only one writer proceeds at a time anyway.
const MAX_CONNECTIONS: u32 = 4;
const IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(10);

/// Opens `config.path` read-write, never creating it: only Create New makes a
/// file. huxdb sets no file settings (journal mode, page size), only the
/// connection's own `busy_timeout` and `foreign_keys`.
pub(crate) fn connect_options(config: &ConnectionConfig) -> SqliteConnectOptions {
    SqliteConnectOptions::new()
        .filename(&config.path)
        .create_if_missing(false)
        .busy_timeout(BUSY_TIMEOUT)
        // The bundled build turns foreign keys on by default, so off is set too.
        .foreign_keys(config.enforce_foreign_keys)
}

/// A lazy pool that attaches the profile's databases to each new connection.
/// sqlx retries a failed `after_connect` until the acquire timeout and then
/// reports only "pool timed out", so callers that open a profile check it
/// first with [`check`], which fails at once and names the attachment.
/// Must be called inside a Tokio runtime.
pub(crate) fn pool(config: &ConnectionConfig) -> SqlitePool {
    let attached = config.attached.clone();
    SqlitePoolOptions::new()
        .max_connections(MAX_CONNECTIONS)
        .acquire_timeout(ACQUIRE_TIMEOUT)
        .idle_timeout(IDLE_TIMEOUT)
        .after_connect(move |conn, _| {
            let attached = attached.clone();
            Box::pin(async move { attach_all(conn, &attached).await.map_err(|e| sqlx::Error::Configuration(e.into())) })
        })
        .connect_lazy_with(connect_options(config))
}

/// Opens a connection of its own, with the attached databases.
pub(crate) async fn connect(config: &ConnectionConfig) -> Result<SqliteConnection, String> {
    let mut conn = SqliteConnection::connect_with(&connect_options(config)).await.map_err(|e| open_error(&config.path, e))?;
    attach_all(&mut conn, &config.attached).await?;
    Ok(conn)
}

/// Opens and closes a connection, so a missing file or attachment is reported
/// as itself rather than as a pool timeout.
pub(crate) async fn check(config: &ConnectionConfig) -> Result<(), String> {
    let conn = connect(config).await?;
    let _ = conn.close().await;
    Ok(())
}

fn open_error(path: &str, e: sqlx::Error) -> String {
    match e.as_database_error() {
        Some(db) => format!("Could not open {path}: {}", db.message()),
        None => format!("Could not open {path}: {e}"),
    }
}

/// Attaches each database read-write. The path goes in as a `mode=rw` URI, so
/// a missing file is an error rather than a new empty database.
pub(crate) async fn attach_all(conn: &mut SqliteConnection, attached: &[AttachedDatabase]) -> Result<(), String> {
    for a in attached {
        // The alias is quoted; the path is bound.
        let sql = AssertSqlSafe(format!("ATTACH DATABASE ? AS {}", quote_ident(&a.alias)));
        conn.execute(sqlx::query(sql).bind(file_uri(Path::new(&a.path)))).await.map_err(|e| {
            let reason = e.as_database_error().map(|db| db.message().to_string()).unwrap_or_else(|| e.to_string());
            format!("Could not attach {} as \"{}\": {reason}", a.path, a.alias)
        })?;
    }
    Ok(())
}

/// A SQLite URI naming `path` opened read-write, never created. Every byte
/// outside the unreserved set is percent-encoded, so `?`, `#` and `%` in a
/// name stay part of the path.
fn file_uri(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    let mut uri = String::from("file://");
    // A Windows path starts with its drive letter: `file:///C:/…`.
    if !text.starts_with('/') {
        uri.push('/');
    }
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' | b':' => uri.push(byte as char),
            _ => uri.push_str(&format!("%{byte:02X}")),
        }
    }
    uri.push_str("?mode=rw");
    uri
}

/// Opens the file and its attachments, reads each one's schema (which is what
/// fails for a file that isn't a database), and reports the SQLite version and
/// the journal mode, which huxdb only reads.
pub async fn test_connection(config: &ConnectionConfig) -> Result<String, String> {
    let mut conn = connect(config).await?;
    let names = std::iter::once("main").chain(config.attached.iter().map(|a| a.alias.as_str()));
    for name in names {
        let sql = AssertSqlSafe(format!("SELECT count(*) FROM {}.sqlite_schema", quote_ident(name)));
        sqlx::query_scalar::<_, i64>(sql).fetch_one(&mut conn).await.map_err(|e| {
            let reason = e.as_database_error().map(|db| db.message().to_string()).unwrap_or_else(|| e.to_string());
            format!("Could not read {name}: {reason}")
        })?;
    }
    let version: String = sqlx::query_scalar("SELECT sqlite_version()").fetch_one(&mut conn).await.map_err(|e| e.to_string())?;
    let journal: String = sqlx::query_scalar("PRAGMA main.journal_mode").fetch_one(&mut conn).await.map_err(|e| e.to_string())?;
    let _ = conn.close().await;
    Ok(format!("SQLite {version}, journal mode {journal}"))
}

/// Create New: makes an empty file at `path`, which SQLite opens as an empty
/// database. An existing file is left as it is and opened instead.
pub fn create_file(path: &Path) -> Result<(), String> {
    match OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(format!("Could not create {}: {e}", path.display())),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::connections::model::sample_sqlite;

    fn profile(dir: &Path, file: &str) -> ConnectionConfig {
        sample_sqlite("s", &dir.join(file).to_string_lossy())
    }

    pub(crate) async fn make_db(path: &Path, sql: &str) {
        let options = SqliteConnectOptions::new().filename(path).create_if_missing(true);
        let mut conn = SqliteConnection::connect_with(&options).await.unwrap();
        sqlx::raw_sql(AssertSqlSafe(sql.to_string())).execute(&mut conn).await.unwrap();
        conn.close().await.unwrap();
    }

    #[test]
    fn uris_escape_what_sqlite_would_read_as_syntax() {
        assert_eq!(file_uri(Path::new("/a b/c?d#e%f'g.db")), "file:///a%20b/c%3Fd%23e%25f%27g.db?mode=rw");
        assert_eq!(file_uri(Path::new("/é.db")), "file:///%C3%A9.db?mode=rw");
        assert_eq!(file_uri(Path::new(r"C:\data\x.db")), "file:///C:/data/x.db?mode=rw");
    }

    #[tokio::test]
    async fn a_missing_file_is_an_error_and_is_not_created() {
        let dir = tempfile::tempdir().unwrap();
        let config = profile(dir.path(), "missing.db");
        assert!(test_connection(&config).await.is_err());
        assert!(!dir.path().join("missing.db").exists());
    }

    #[tokio::test]
    async fn a_missing_attachment_is_an_error_and_is_not_created() {
        let dir = tempfile::tempdir().unwrap();
        make_db(&dir.path().join("main.db"), "CREATE TABLE t (x)").await;
        let mut config = profile(dir.path(), "main.db");
        let missing = dir.path().join("gone.db");
        config.attached = vec![AttachedDatabase { alias: "other".into(), path: missing.to_string_lossy().into() }];
        let error = test_connection(&config).await.unwrap_err();
        assert!(error.contains("other"), "{error}");
        assert!(!missing.exists());
    }

    #[tokio::test]
    async fn a_file_that_is_not_a_database_fails_the_test() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("notes.txt"), "This is not a database, just some text that is long enough.".repeat(20)).unwrap();
        let error = test_connection(&profile(dir.path(), "notes.txt")).await.unwrap_err();
        assert!(error.contains("not a database"), "{error}");
    }

    #[tokio::test]
    async fn test_reports_the_version_and_reaches_awkward_attached_names() {
        let dir = tempfile::tempdir().unwrap();
        make_db(&dir.path().join("main.db"), "CREATE TABLE t (x)").await;
        let odd = dir.path().join("a b'c?d#e%é.db");
        make_db(&odd, "CREATE TABLE u (y)").await;
        let mut config = profile(dir.path(), "main.db");
        config.attached = vec![AttachedDatabase { alias: "odd".into(), path: odd.to_string_lossy().into() }];
        let message = test_connection(&config).await.unwrap();
        assert!(message.starts_with("SQLite 3."), "{message}");
        assert!(message.contains("journal mode delete"), "{message}");

        let mut conn = connect(&config).await.unwrap();
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM odd.u").fetch_one(&mut conn).await.unwrap();
        assert_eq!(n, 0);
    }

    #[tokio::test]
    async fn created_files_open_empty_and_existing_ones_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new.db");
        create_file(&path).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
        test_connection(&profile(dir.path(), "new.db")).await.unwrap();

        let kept = dir.path().join("kept.db");
        make_db(&kept, "CREATE TABLE t (x); INSERT INTO t VALUES (1)").await;
        create_file(&kept).unwrap();
        let mut conn = connect(&profile(dir.path(), "kept.db")).await.unwrap();
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM t").fetch_one(&mut conn).await.unwrap();
        assert_eq!(n, 1);
    }

    #[tokio::test]
    async fn foreign_keys_follow_the_profile() {
        let dir = tempfile::tempdir().unwrap();
        make_db(&dir.path().join("main.db"), "CREATE TABLE t (x)").await;
        for enforce in [true, false] {
            let config = ConnectionConfig { enforce_foreign_keys: enforce, ..profile(dir.path(), "main.db") };
            let pool = pool(&config);
            let on: i64 = sqlx::query_scalar("PRAGMA foreign_keys").fetch_one(&pool).await.unwrap();
            assert_eq!(on == 1, enforce);
            pool.close().await;
        }
    }

    #[tokio::test]
    async fn pooled_connections_see_the_attached_databases() {
        let dir = tempfile::tempdir().unwrap();
        make_db(&dir.path().join("main.db"), "CREATE TABLE t (x)").await;
        make_db(&dir.path().join("o.db"), "CREATE TABLE u (y)").await;
        let mut config = profile(dir.path(), "main.db");
        config.attached = vec![AttachedDatabase { alias: "o".into(), path: dir.path().join("o.db").to_string_lossy().into() }];
        let pool = pool(&config);
        let names: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_database_list ORDER BY seq").fetch_all(&pool).await.unwrap();
        assert_eq!(names, ["main", "o"]);
        pool.close().await;
    }

    #[tokio::test]
    async fn a_pool_on_a_missing_file_fails_at_once_and_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let pool = pool(&profile(dir.path(), "missing.db"));
        let started = std::time::Instant::now();
        let error = sqlx::query("SELECT 1").execute(&pool).await.unwrap_err().to_string();
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
        assert!(error.contains("unable to open"), "{error}");
        assert!(!dir.path().join("missing.db").exists());
    }

    #[tokio::test]
    async fn the_bundled_build_attaches_up_to_max_attached() {
        use crate::connections::model::MAX_ATTACHED;
        let dir = tempfile::tempdir().unwrap();
        make_db(&dir.path().join("main.db"), "CREATE TABLE t (x)").await;
        let mut attached = Vec::new();
        for i in 0..=MAX_ATTACHED {
            let path = dir.path().join(format!("a{i}.db"));
            make_db(&path, "CREATE TABLE t (x)").await;
            attached.push(AttachedDatabase { alias: format!("a{i}"), path: path.to_string_lossy().into() });
        }
        let mut conn = SqliteConnection::connect_with(&connect_options(&profile(dir.path(), "main.db"))).await.unwrap();
        attach_all(&mut conn, &attached[..MAX_ATTACHED]).await.unwrap();
        let error = attach_all(&mut conn, &attached[MAX_ATTACHED..]).await.unwrap_err();
        assert!(error.contains("too many attached databases"), "{error}");
    }
}
