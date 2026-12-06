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

/// What code completion knows about a database.
#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CompletionCatalog {
    /// Schemas an unqualified name is looked for in, in order: PostgreSQL's
    /// `current_schemas(true)` on a fresh connection; for SQLite, the asked-for
    /// database first, then the rest.
    pub search_path: Vec<String>,
    pub schemas: Vec<CatalogSchema>,
    /// Names match whatever their case, quoted or not (SQLite).
    pub ignore_case: bool,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CatalogSchema {
    pub name: String,
    /// See [`CatalogColumn::quoted`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quoted: Option<String>,
    pub relations: Vec<CatalogRelation>,
    pub functions: Vec<CatalogFunction>,
}

/// One overload. Aggregates and procedures count; trigger functions and those
/// only the server can call (taking or returning `internal`) don't.
#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CatalogFunction {
    pub name: String,
    /// See [`CatalogColumn::quoted`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quoted: Option<String>,
    /// `pg_get_function_arguments`: names, types and defaults, as written.
    pub arguments: String,
    /// `pg_get_function_result`; none for a procedure.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    /// Input arguments without a default.
    pub min_args: i32,
    /// All input arguments, counting a variadic one once.
    pub max_args: i32,
    pub variadic: bool,
    /// Built into the engine, so completion ranks it last. PostgreSQL's are
    /// the ones in `pg_catalog`, which the frontend tells by schema.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub system: bool,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CatalogRelation {
    pub name: String,
    /// See [`CatalogColumn::quoted`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quoted: Option<String>,
    pub kind: RelationKind,
    pub columns: Vec<CatalogColumn>,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum RelationKind {
    Table,
    View,
    MaterializedView,
}


#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CatalogColumn {
    pub name: String,
    /// `quote_ident` of the name, when that isn't the name: it knows the
    /// reserved words, which the frontend doesn't.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quoted: Option<String>,
    pub data_type: String,
}
