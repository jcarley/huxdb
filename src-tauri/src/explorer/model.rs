//! What the object tree and the object lists show, for every engine. A field
//! an engine has no counterpart for is `None` (or empty) there, and the
//! frontend's `capabilities` keeps its column hidden.

use serde::Serialize;

/// A schema's objects for the tree; for SQLite, an attached database's.
#[derive(Debug, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SchemaObjects {
    pub tables: Vec<String>,
    pub views: Vec<String>,
    /// PostgreSQL only.
    pub materialized_views: Vec<String>,
    /// PostgreSQL only.
    pub functions: Vec<FunctionInfo>,
    /// SQLite only; PostgreSQL's indexes are edited in the table designer.
    pub indexes: Vec<String>,
    /// SQLite only.
    pub triggers: Vec<String>,
}

/// A function or procedure. `arguments` (identity argument types, e.g. `integer, text`)
/// tells overloads apart.
#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FunctionInfo {
    pub name: String,
    pub arguments: String,
}

/// One row of the details pane's tables list.
#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TableInfo {
    pub name: String,
    /// PostgreSQL: the planner estimate (`pg_class.reltuples`); `None` if never
    /// analyzed or partitioned. Before PostgreSQL 14 "never analyzed" was 0 rows
    /// in 0 pages rather than -1, so on those servers an analyzed empty table
    /// shows as unknown too. SQLite: always `None`; the list asks
    /// `table_row_counts` after it shows.
    pub rows: Option<i64>,
    /// PostgreSQL only.
    pub oid: Option<i64>,
    /// PostgreSQL only.
    pub owner: Option<String>,
    /// SQLite only: `Normal`, `WITHOUT ROWID`, `STRICT` (or both), `Virtual` or `Shadow`.
    pub kind: Option<String>,
    /// PostgreSQL: created by initdb (OID below `FirstNormalObjectId`, 16384).
    /// SQLite: a `sqlite_` name, or a virtual table's shadow table.
    pub system_table: bool,
    /// PostgreSQL only.
    pub comment: Option<String>,
}

/// One row of the details pane's views list.
#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ViewInfo {
    pub name: String,
    /// PostgreSQL only.
    pub oid: Option<i64>,
    /// PostgreSQL only.
    pub owner: Option<String>,
    /// PostgreSQL: created by initdb (OID below `FirstNormalObjectId`, 16384).
    /// SQLite: a `sqlite_` name.
    pub system_view: bool,
    /// PostgreSQL only.
    pub comment: Option<String>,
}

/// One row of the indexes list (SQLite).
#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct IndexInfo {
    pub name: String,
    pub table: String,
    pub unique: bool,
    /// Key columns in order, an expression shown as `<expression>`.
    pub columns: String,
    /// Has a `WHERE` clause.
    pub partial: bool,
}

/// One row of the triggers list (SQLite).
#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TriggerInfo {
    pub name: String,
    pub table: String,
    /// `BEFORE`, `AFTER` or `INSTEAD OF`.
    pub timing: String,
    /// `INSERT`, `DELETE`, `UPDATE` or `UPDATE OF <columns>`.
    pub event: String,
}

/// A table's row count, or `None` if counting took too long or failed.
#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RowCount {
    pub name: String,
    pub rows: Option<i64>,
}
