//! What the diagram's commands send, for every engine.

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum DiagramObjectKind {
    Table,
    View,
    MaterializedView,
    Function,
    Procedure,
}

/// An object the picker can offer. A function's `oid` is negative, and `signature` tells
/// overloads apart.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagramCandidate {
    pub oid: i64,
    pub schema: String,
    pub name: String,
    pub kind: DiagramObjectKind,
    pub signature: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagramColumn {
    pub name: String,
    pub data_type: String,
    pub not_null: bool,
    pub primary_key: bool,
    pub comment: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagramTable {
    pub oid: i64,
    pub schema: String,
    pub name: String,
    pub kind: DiagramObjectKind,
    pub signature: Option<String>,
    pub comment: Option<String>,
    pub columns: Vec<DiagramColumn>,
    /// What Properties should say about the object that its lines can't: SQLite's foreign
    /// keys to a table that doesn't exist, or columns that couldn't be read.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// One constraint, one line: two foreign keys between a pair of tables are two of these.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagramForeignKey {
    pub oid: i64,
    pub name: String,
    pub child_oid: i64,
    pub parent_oid: i64,
    pub child_columns: Vec<String>,
    pub parent_columns: Vec<String>,
    /// The partition holding this key, when the line is drawn from its root.
    pub child_partition: Option<String>,
    /// The partition this key references, when the line is drawn to its root.
    pub parent_partition: Option<String>,
    /// `pg_constraint`'s codes: `s` simple, `f` full.
    pub match_type: String,
    /// `a` no action, `r` restrict, `c` cascade, `n` set null, `d` set default.
    pub on_update: String,
    pub on_delete: String,
    /// A row of the child table must have a parent. False for a key held by a partition.
    pub child_requires_parent: bool,
    /// The unique index holding a parent to at most one child, if there is one.
    pub unique_via: Option<String>,
    /// False for `NOT VALID`: existing rows weren't checked.
    pub validated: bool,
    /// False for `NOT ENFORCED`: no row is checked. Always true before PostgreSQL 18.
    pub enforced: bool,
    /// The catalog gives the key no name (SQLite), so `name` was made up.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub unnamed: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagramStructure {
    pub tables: Vec<DiagramTable>,
    pub foreign_keys: Vec<DiagramForeignKey>,
    pub dependencies: Vec<DiagramDependency>,
    /// SQLite: whether the connection checks foreign keys, which is a connection setting
    /// there, not the key's. None on PostgreSQL, where `enforced` says it per key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub foreign_keys_enforced: Option<bool>,
}

/// A line from a view, materialized view or function to something it reads or calls, both
/// ids signed as elsewhere.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagramDependency {
    pub dependent_oid: i64,
    pub source_oid: i64,
}

/// Where one of a view's output columns comes from, when it is a plain column of a table or
/// another view. `column: None` is a whole-row reference.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ColumnOrigin {
    pub schema: String,
    pub relation: String,
    pub column: Option<String>,
}

/// `source` is None for anything computed, a union, or a column that couldn't be resolved.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewColumnSource {
    pub column: String,
    pub source: Option<ColumnOrigin>,
}
