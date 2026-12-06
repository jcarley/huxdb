use serde::{Deserialize, Serialize};

/// SSL negotiation mode, mirroring libpq's `sslmode` values.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SslMode {
    Disable,
    #[default]
    Prefer,
    Require,
    VerifyCa,
    VerifyFull,
}

/// The database engine a connection profile is for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Engine {
    /// Profiles saved before engines existed are PostgreSQL ones.
    #[default]
    Postgres,
    Sqlite,
}

/// A saved connection profile.
///
/// Serialized with camelCase keys so the same shape is used on disk and over the
/// Tauri IPC boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionConfig {
    /// Empty for a connection that has not been saved yet; the store assigns one.
    #[serde(default)]
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub engine: Engine,
    // PostgreSQL: server and login. Defaulted so a SQLite profile can leave them out.
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub username: String,
    /// Stored in plaintext in the connections file (user decision for v1).
    #[serde(default)]
    pub password: String,
    /// Initial database; when absent huxdb connects to `postgres`.
    #[serde(default)]
    pub database: Option<String>,
    #[serde(default)]
    pub ssl_mode: SslMode,
    /// Hex color tag shown in the sidebar, e.g. `#ef4444`.
    #[serde(default)]
    pub color: Option<String>,
    // SQLite: the database file, the files attached beside it, and `PRAGMA foreign_keys`.
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub attached: Vec<AttachedDatabase>,
    #[serde(default = "enabled")]
    pub enforce_foreign_keys: bool,
}

fn enabled() -> bool {
    true
}

/// A SQLite file attached on every connection huxdb opens for the profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachedDatabase {
    /// The schema name it is attached as.
    pub alias: String,
    pub path: String,
}

/// SQLite's default `SQLITE_MAX_ATTACHED`, which the bundled build keeps.
pub const MAX_ATTACHED: usize = 10;

impl ConnectionConfig {
    /// Trims text fields and turns blank optional fields into `None`.
    pub fn normalized(mut self) -> Self {
        self.name = self.name.trim().to_string();
        self.host = self.host.trim().to_string();
        self.username = self.username.trim().to_string();
        self.database = self
            .database
            .map(|d| d.trim().to_string())
            .filter(|d| !d.is_empty());
        self.color = self.color.filter(|c| !c.trim().is_empty());
        self.path = self.path.trim().to_string();
        for a in &mut self.attached {
            a.alias = a.alias.trim().to_string();
            a.path = a.path.trim().to_string();
        }
        self
    }

    /// Checks the fields that must be present for a usable connection.
    /// Expects a value that has already been through [`normalized`](Self::normalized).
    pub fn validate(&self) -> Result<(), String> {
        if self.name.is_empty() {
            return Err("Connection name is required.".into());
        }
        match self.engine {
            Engine::Postgres => self.validate_postgres(),
            Engine::Sqlite => self.validate_sqlite(),
        }
    }

    fn validate_postgres(&self) -> Result<(), String> {
        if self.host.is_empty() {
            return Err("Host is required.".into());
        }
        if self.port == 0 {
            return Err("Port must be between 1 and 65535.".into());
        }
        if self.username.is_empty() {
            return Err("User name is required.".into());
        }
        Ok(())
    }

    fn validate_sqlite(&self) -> Result<(), String> {
        if self.path.is_empty() {
            return Err("Database file is required.".into());
        }
        if !std::path::Path::new(&self.path).is_absolute() {
            return Err("Database file must be a full path.".into());
        }
        if self.attached.len() > MAX_ATTACHED {
            return Err(format!("SQLite can attach at most {MAX_ATTACHED} databases."));
        }
        let mut seen = std::collections::HashSet::new();
        for a in &self.attached {
            alias_error(&a.alias)?;
            if !seen.insert(a.alias.to_lowercase()) {
                return Err(format!("The alias \"{}\" is used twice.", a.alias));
            }
            if a.path.is_empty() {
                return Err(format!("The file attached as \"{}\" is missing.", a.alias));
            }
            if !std::path::Path::new(&a.path).is_absolute() {
                return Err(format!("The file attached as \"{}\" must be a full path.", a.alias));
            }
        }
        Ok(())
    }
}

/// Why `alias` can't name an attached database. SQLite compares names ignoring
/// case, and `main` and `temp` are taken.
fn alias_error(alias: &str) -> Result<(), String> {
    if alias.is_empty() {
        return Err("Every attached database needs an alias.".into());
    }
    if ["main", "temp"].contains(&alias.to_lowercase().as_str()) {
        return Err(format!("\"{alias}\" is reserved; choose another alias."));
    }
    let mut chars = alias.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_alphabetic() || c == '_');
    if !first_ok || !chars.all(|c| c.is_alphanumeric() || c == '_') {
        return Err(format!("The alias \"{alias}\" must start with a letter or _ and hold only letters, digits and _."));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn sample(name: &str) -> ConnectionConfig {
    ConnectionConfig {
        id: String::new(),
        name: name.into(),
        engine: Engine::Postgres,
        host: "localhost".into(),
        port: 5432,
        username: "postgres".into(),
        password: "secret".into(),
        database: None,
        ssl_mode: SslMode::Prefer,
        color: None,
        path: String::new(),
        attached: Vec::new(),
        enforce_foreign_keys: true,
    }
}

#[cfg(test)]
pub(crate) fn sample_sqlite(name: &str, path: &str) -> ConnectionConfig {
    ConnectionConfig {
        engine: Engine::Sqlite,
        host: String::new(),
        port: 0,
        username: String::new(),
        password: String::new(),
        path: path.into(),
        ..sample(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalized_trims_and_drops_blank_optionals() {
        let mut c = sample("  prod  ");
        c.database = Some("   ".into());
        c.color = Some("".into());
        let c = c.normalized();
        assert_eq!(c.name, "prod");
        assert_eq!(c.database, None);
        assert_eq!(c.color, None);
    }

    #[test]
    fn validate_rejects_missing_required_fields() {
        assert!(sample("ok").validate().is_ok());
        assert!(sample("").validate().is_err());
        assert!(ConnectionConfig { host: "".into(), ..sample("a") }.validate().is_err());
        assert!(ConnectionConfig { port: 0, ..sample("a") }.validate().is_err());
        assert!(ConnectionConfig { username: "".into(), ..sample("a") }.validate().is_err());
    }

    #[test]
    fn profiles_without_an_engine_are_postgres() {
        let old = r#"{"id":"a","name":"old","host":"h","port":5432,"username":"u"}"#;
        let config: ConnectionConfig = serde_json::from_str(old).unwrap();
        assert_eq!(config.engine, Engine::Postgres);
        let saved = serde_json::to_value(&config).unwrap();
        assert_eq!(saved["engine"], "postgres");
        assert_eq!(serde_json::to_string(&Engine::Sqlite).unwrap(), "\"sqlite\"");
    }

    #[test]
    fn old_profiles_enforce_foreign_keys_and_attach_nothing() {
        let old = r#"{"id":"a","name":"old","host":"h","port":5432,"username":"u"}"#;
        let config: ConnectionConfig = serde_json::from_str(old).unwrap();
        assert!(config.enforce_foreign_keys);
        assert!(config.attached.is_empty());
        assert_eq!(config.path, "");
    }

    #[test]
    fn a_sqlite_profile_needs_a_file_and_no_server() {
        assert!(sample_sqlite("s", "/x.db").validate().is_ok());
        assert!(sample_sqlite("s", "").validate().unwrap_err().contains("file"));
        assert!(sample_sqlite("s", "x.db").validate().unwrap_err().contains("full path"));
        let json = r#"{"name":"s","engine":"sqlite","path":"/x.db"}"#;
        let config: ConnectionConfig = serde_json::from_str(json).unwrap();
        assert!(config.validate().is_ok());
    }

    #[test]
    fn attach_aliases_are_checked() {
        let with = |aliases: &[&str]| ConnectionConfig {
            attached: aliases.iter().map(|a| AttachedDatabase { alias: a.to_string(), path: "/o.db".into() }).collect(),
            ..sample_sqlite("s", "/x.db")
        };
        assert!(with(&["other", "_b2", "été"]).validate().is_ok());
        for bad in [&["Main"][..], &["TEMP"], &["a", "A"], &[""], &["1a"], &["a b"], &["a.b"]] {
            assert!(with(bad).validate().is_err(), "{bad:?}");
        }
        let missing = ConnectionConfig {
            attached: vec![AttachedDatabase { alias: "o".into(), path: " ".into() }],
            ..sample_sqlite("s", "/x.db")
        };
        assert!(missing.normalized().validate().is_err());
        let many: Vec<String> = (0..=MAX_ATTACHED).map(|i| format!("a{i}")).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        assert!(with(&many).validate().is_err());
    }

    #[test]
    fn ssl_mode_uses_libpq_spelling() {
        let json = serde_json::to_string(&SslMode::VerifyFull).unwrap();
        assert_eq!(json, "\"verify-full\"");
    }
}
