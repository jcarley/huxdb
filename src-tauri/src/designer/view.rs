//! The view designer's edit state. Like tables, the frontend keeps the design
//! as loaded and as edited, and the DDL generator diffs them.

use serde::{Deserialize, Serialize};

/// `WITH [LOCAL | CASCADED] CHECK OPTION` for auto-updatable views.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum CheckOption {
    Local,
    Cascaded,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ViewDesign {
    pub schema: String,
    pub name: String,
    /// The SELECT, as PostgreSQL normalized it (`pg_get_viewdef`) or as typed.
    pub definition: String,
    /// `None` on a new view means the current user.
    pub owner: Option<String>,
    pub comment: Option<String>,
    pub check_option: Option<CheckOption>,
    pub security_barrier: bool,
    /// PostgreSQL 15+.
    pub security_invoker: bool,
    /// Read-only: whether the server has `security_invoker` (15+). Not diffed.
    #[serde(default)]
    pub supports_security_invoker: bool,
    /// SQLite: the column list of `CREATE VIEW name (a, b) AS …`, as written between the
    /// parentheses. PostgreSQL folds a column list into the definition, so None there.
    #[serde(default)]
    pub column_names: Option<String>,
    /// SQLite, read-only: the `CREATE TRIGGER` text of the view's triggers, which Save
    /// drops with the view and runs again. Shown in SQL Preview; Save reads them afresh.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub triggers: Vec<String>,
    /// Sent back by Save, never read: other views the save broke (SQLite, which doesn't
    /// check them when a view is dropped).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

fn clean(value: &Option<String>) -> Option<String> {
    value.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

impl ViewDesign {
    /// Trims text and drops the definition's trailing semicolon.
    pub fn normalized(&self) -> Self {
        let definition = self.definition.trim();
        Self {
            name: self.name.trim().to_string(),
            definition: definition.strip_suffix(';').unwrap_or(definition).trim_end().to_string(),
            owner: clean(&self.owner),
            column_names: clean(&self.column_names),
            comment: clean(&self.comment),
            ..self.clone()
        }
    }

    /// Checks a normalized design; PostgreSQL validates the SELECT itself.
    pub fn validate(&self) -> Result<(), String> {
        if self.name.is_empty() {
            return Err("View name is required.".into());
        }
        if self.definition.is_empty() {
            return Err("The view definition is required.".into());
        }
        Ok(())
    }
}

/// Rows of a Preview, every value as text (`None` for NULL).
#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
    /// More rows exist than were returned.
    pub truncated: bool,
}

pub const PREVIEW_ROWS: usize = 100;
