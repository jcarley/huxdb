//! SQL text helpers that hold for every engine, and the [`Dialect`] that
//! names the engine's flavour where they don't.

/// The SQL flavour a piece of generated or scanned text is in. Each engine's
/// connections speak one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    Postgres,
    Sqlite,
}

impl Dialect {
    pub fn of(engine: crate::connections::model::Engine) -> Self {
        match engine {
            crate::connections::model::Engine::Postgres => Dialect::Postgres,
            crate::connections::model::Engine::Sqlite => Dialect::Sqlite,
        }
    }
}

/// Quotes an identifier, always, so case and special characters survive.
pub fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// `"schema"."name"`. For SQLite the schema is the attached database's alias.
pub fn qualified(schema: &str, name: &str) -> String {
    format!("{}.{}", quote_ident(schema), quote_ident(name))
}

/// The definition without a trailing semicolon. Wrapping it in a subquery (or
/// preparing it) rejects anything but a single query.
pub fn query_text(definition: &str) -> &str {
    let d = definition.trim();
    d.strip_suffix(';').unwrap_or(d).trim_end()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_names_and_trims_definitions() {
        assert_eq!(quote_ident(r#"a"b"#), r#""a""b""#);
        assert_eq!(qualified("public", "Items"), r#""public"."Items""#);
        assert_eq!(query_text("  select 1 ;  "), "select 1");
    }
}
