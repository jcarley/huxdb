//! Reads the `CREATE TABLE`, `CREATE INDEX` and `CREATE TRIGGER` text SQLite stores in
//! `sqlite_schema` into the table designer's model. Pure. The PRAGMAs don't give CHECK
//! constraints, constraint names, generated expressions, AUTOINCREMENT, collations or
//! conflict clauses, so the text is the source, and `designer::sqlite` checks it against
//! them. Clauses the model doesn't hold are listed in `unmodeled`, not dropped quietly.

use std::ops::Range;

use super::model::{
    CheckDesign, ColumnDesign, ForeignKeyAction, ForeignKeyDesign, IndexColumn, IndexDesign, TableOptions, TriggerDesign, TriggerTiming,
    UniqueDesign,
};
use crate::sql_sqlite::{Token, lex_spans};

/// A table's text as the designer holds it, before the PRAGMA cross-check.
#[derive(Debug, Default, PartialEq)]
pub struct ParsedTable {
    pub columns: Vec<ColumnDesign>,
    pub primary_key_name: Option<String>,
    pub uniques: Vec<UniqueDesign>,
    pub checks: Vec<CheckDesign>,
    pub foreign_keys: Vec<ForeignKeyDesign>,
    pub options: TableOptions,
    pub unmodeled: Vec<String>,
}

/// Words that end a column's type: the column constraints' first words.
const CONSTRAINT_START: [&str; 11] = ["CONSTRAINT", "PRIMARY", "NOT", "NULL", "UNIQUE", "CHECK", "DEFAULT", "COLLATE", "REFERENCES", "GENERATED", "AS"];

/// Words that start a table constraint.
const TABLE_CONSTRAINT_START: [&str; 5] = ["CONSTRAINT", "PRIMARY", "UNIQUE", "CHECK", "FOREIGN"];

struct Cursor<'a> {
    sql: &'a str,
    tokens: Vec<(Token, Range<usize>)>,
    at: usize,
}

impl<'a> Cursor<'a> {
    fn new(sql: &'a str) -> Self {
        let mut tokens = lex_spans(sql);
        if tokens.last().is_some_and(|(t, _)| t.is_punct(';')) {
            tokens.pop();
        }
        Cursor { sql, tokens, at: 0 }
    }

    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.at).map(|(t, _)| t)
    }

    fn peek_is(&self, keyword: &str) -> bool {
        self.peek().is_some_and(|t| t.is(keyword))
    }

    fn peek_punct(&self, c: char) -> bool {
        self.peek().is_some_and(|t| t.is_punct(c))
    }

    fn done(&self) -> bool {
        self.at >= self.tokens.len()
    }

    /// What the parser stopped at, for an error.
    fn near(&self) -> String {
        match self.tokens.get(self.at) {
            Some((_, range)) => {
                let rest = &self.sql[range.start..];
                let cut = rest.char_indices().nth(30).map_or(rest.len(), |(i, _)| i);
                format!("near \"{}\"", &rest[..cut])
            }
            None => "at the end".into(),
        }
    }

    fn fail<T>(&self) -> Result<T, String> {
        Err(format!("huxdb can't read this definition {}.", self.near()))
    }

    fn eat(&mut self, keyword: &str) -> bool {
        let found = self.peek_is(keyword);
        if found {
            self.at += 1;
        }
        found
    }

    fn expect(&mut self, keyword: &str) -> Result<(), String> {
        if self.eat(keyword) { Ok(()) } else { self.fail() }
    }

    fn eat_punct(&mut self, c: char) -> bool {
        let found = self.peek_punct(c);
        if found {
            self.at += 1;
        }
        found
    }

    fn expect_punct(&mut self, c: char) -> Result<(), String> {
        if self.eat_punct(c) { Ok(()) } else { self.fail() }
    }

    /// A name: a bare word, a quoted name, or a single-quoted string where SQLite
    /// takes one for a name.
    fn name(&mut self) -> Result<String, String> {
        match self.peek() {
            Some(Token::Word(text) | Token::Name(text) | Token::Str(text)) => {
                let text = text.clone();
                self.at += 1;
                Ok(text)
            }
            _ => self.fail(),
        }
    }

    /// `[schema.]name`, returning the name.
    fn object_name(&mut self) -> Result<String, String> {
        let first = self.name()?;
        if self.eat_punct('.') { self.name() } else { Ok(first) }
    }

    /// The source text of tokens `from..to`, comments inside included.
    fn text(&self, from: usize, to: usize) -> String {
        if from >= to {
            return String::new();
        }
        self.sql[self.tokens[from].1.start..self.tokens[to - 1].1.end].to_string()
    }

    /// A parenthesized group, returning the text inside it.
    fn group(&mut self) -> Result<String, String> {
        self.expect_punct('(')?;
        let start = self.at;
        let mut depth = 1;
        while let Some(token) = self.peek() {
            if token.is_punct('(') {
                depth += 1;
            } else if token.is_punct(')') {
                depth -= 1;
                if depth == 0 {
                    let text = self.text(start, self.at);
                    self.at += 1;
                    return Ok(text);
                }
            }
            self.at += 1;
        }
        self.fail()
    }

    /// `(name, name, …)`.
    fn name_list(&mut self) -> Result<Vec<String>, String> {
        self.expect_punct('(')?;
        let mut names = vec![self.name()?];
        while self.eat_punct(',') {
            names.push(self.name()?);
        }
        self.expect_punct(')')?;
        Ok(names)
    }

    /// `ON CONFLICT <resolution>`, noted as unmodeled for `what`.
    fn conflict(&mut self, what: &str, unmodeled: &mut Vec<String>) -> Result<(), String> {
        if self.peek_is("ON") && self.tokens.get(self.at + 1).is_some_and(|(t, _)| t.is("CONFLICT")) {
            self.at += 2;
            let resolution = self.name()?.to_uppercase();
            unmodeled.push(format!("ON CONFLICT {resolution} on {what}"));
        }
        Ok(())
    }
}

/// Whether the token can start a table constraint.
fn starts_table_constraint(token: Option<&Token>) -> bool {
    token.is_some_and(|t| TABLE_CONSTRAINT_START.iter().any(|k| t.is(k)))
}

fn find_column<'c>(columns: &'c mut [ColumnDesign], name: &str) -> Option<&'c mut ColumnDesign> {
    let at = columns
        .iter()
        .position(|c| c.name == name)
        .or_else(|| columns.iter().position(|c| c.name.eq_ignore_ascii_case(name)))?;
    Some(&mut columns[at])
}

/// Reads a `CREATE TABLE` statement as stored in `sqlite_schema`.
pub fn parse_create_table(sql: &str) -> Result<ParsedTable, String> {
    let mut c = Cursor::new(sql);
    let mut table = ParsedTable::default();
    c.expect("CREATE")?;
    if !c.eat("TEMP") {
        c.eat("TEMPORARY");
    }
    c.expect("TABLE")?;
    if c.peek_is("IF") {
        c.expect("IF")?;
        c.expect("NOT")?;
        c.expect("EXISTS")?;
    }
    c.object_name()?;
    c.expect_punct('(')?;
    loop {
        if !table.columns.is_empty() && starts_table_constraint(c.peek()) {
            break;
        }
        column_def(&mut c, &mut table)?;
        if !c.eat_punct(',') {
            break;
        }
    }
    while !c.peek_punct(')') {
        table_constraint(&mut c, &mut table)?;
        c.eat_punct(',');
    }
    c.expect_punct(')')?;
    loop {
        if c.eat("WITHOUT") {
            c.expect("ROWID")?;
            table.options.without_rowid = true;
        } else if c.eat("STRICT") {
            table.options.strict = true;
        } else {
            break;
        }
        if !c.eat_punct(',') {
            break;
        }
    }
    if !c.done() {
        return c.fail();
    }
    Ok(table)
}

fn column_def(c: &mut Cursor, table: &mut ParsedTable) -> Result<(), String> {
    let name = c.name()?;
    let mut column = ColumnDesign { original_name: Some(name.clone()), name: name.clone(), ..Default::default() };

    // The type: names up to a constraint's first word, then an optional (n[, m]).
    let mut words = Vec::new();
    while let Some(token @ (Token::Word(_) | Token::Name(_))) = c.peek() {
        if CONSTRAINT_START.iter().any(|k| token.is(k)) {
            break;
        }
        words.push(token.name().unwrap_or_default().to_string());
        c.at += 1;
    }
    column.data_type = words.join(" ");
    if !words.is_empty() && c.peek_punct('(') {
        let args = c.group()?;
        let numbers: Vec<Option<i32>> = args.split(',').map(|a| a.trim().trim_start_matches('+').parse().ok()).collect();
        match numbers.as_slice() {
            [Some(length)] => column.length = Some(*length),
            [Some(length), Some(scale)] => (column.length, column.scale) = (Some(*length), Some(*scale)),
            _ => column.data_type = format!("{}({args})", column.data_type),
        }
    }

    let mut constraint_name: Option<String> = None;
    while !(c.done() || c.peek_punct(',') || c.peek_punct(')')) {
        if c.eat("CONSTRAINT") {
            constraint_name = Some(c.name()?);
            continue;
        }
        let named = constraint_name.take();
        let unnamed_only = |what: &str, unmodeled: &mut Vec<String>| {
            if let Some(n) = &named {
                unmodeled.push(format!("the name \"{n}\" of {what} on \"{name}\""));
            }
        };
        if c.eat("PRIMARY") {
            c.expect("KEY")?;
            column.key_order = Some(1);
            table.primary_key_name = named.clone();
            if c.eat("DESC") {
                table.unmodeled.push(format!("PRIMARY KEY DESC on \"{name}\""));
            } else {
                c.eat("ASC");
            }
            c.conflict("the primary key", &mut table.unmodeled)?;
            column.autoincrement = c.eat("AUTOINCREMENT");
        } else if c.eat("NOT") {
            c.expect("NULL")?;
            column.not_null = true;
            unnamed_only("NOT NULL", &mut table.unmodeled);
            c.conflict(&format!("NOT NULL on \"{name}\""), &mut table.unmodeled)?;
        } else if c.eat("NULL") {
            unnamed_only("NULL", &mut table.unmodeled);
            c.conflict(&format!("NULL on \"{name}\""), &mut table.unmodeled)?;
        } else if c.eat("UNIQUE") {
            table.uniques.push(UniqueDesign { original_name: named.clone(), name: named.unwrap_or_default(), columns: vec![name.clone()], comment: None });
            c.conflict(&format!("UNIQUE on \"{name}\""), &mut table.unmodeled)?;
        } else if c.eat("CHECK") {
            let expression = c.group()?;
            table.checks.push(CheckDesign { original_name: named.clone(), name: named.unwrap_or_default(), expression, ..Default::default() });
        } else if c.eat("DEFAULT") {
            unnamed_only("DEFAULT", &mut table.unmodeled);
            column.default = Some(default_value(c)?);
        } else if c.eat("COLLATE") {
            unnamed_only("COLLATE", &mut table.unmodeled);
            column.collation = Some(c.name()?);
        } else if c.eat("REFERENCES") {
            let mut fk = ForeignKeyDesign { original_name: named.clone(), name: named.unwrap_or_default(), columns: vec![name.clone()], ..Default::default() };
            references(c, &mut fk, &mut table.unmodeled)?;
            table.foreign_keys.push(fk);
        } else if c.peek_is("GENERATED") || c.peek_is("AS") {
            if c.eat("GENERATED") {
                c.expect("ALWAYS")?;
            }
            c.expect("AS")?;
            unnamed_only("the generated expression", &mut table.unmodeled);
            column.generated = Some(c.group()?);
            column.generated_stored = c.eat("STORED");
            c.eat("VIRTUAL");
        } else {
            return c.fail();
        }
    }
    table.columns.push(column);
    Ok(())
}

/// A DEFAULT's value: a parenthesized expression (returned without its parentheses), or
/// a literal, signed number or bare word as written.
fn default_value(c: &mut Cursor) -> Result<String, String> {
    if c.peek_punct('(') {
        return c.group().map(|text| text.trim().to_string());
    }
    let start = c.at;
    if c.peek_punct('+') || c.peek_punct('-') {
        c.at += 1;
    }
    match c.peek() {
        Some(Token::Number(_) | Token::Str(_) | Token::Word(_)) => c.at += 1,
        _ => return c.fail(),
    }
    // A blob literal, `X'…'`, is a word and a string.
    if c.tokens[c.at - 1].0.is("X") && matches!(c.peek(), Some(Token::Str(_))) {
        c.at += 1;
    }
    Ok(c.text(start, c.at))
}

/// The part of a foreign key after REFERENCES.
fn references(c: &mut Cursor, fk: &mut ForeignKeyDesign, unmodeled: &mut Vec<String>) -> Result<(), String> {
    fk.ref_table = c.name()?;
    if c.peek_punct('(') {
        fk.ref_columns = c.name_list()?;
    }
    let what = || format!("the foreign key to \"{}\"", fk.ref_table);
    loop {
        if c.peek_is("ON") {
            c.expect("ON")?;
            let update = if c.eat("UPDATE") {
                true
            } else {
                c.expect("DELETE")?;
                false
            };
            let action = if c.eat("SET") {
                if c.eat("NULL") {
                    ForeignKeyAction::SetNull
                } else {
                    c.expect("DEFAULT")?;
                    ForeignKeyAction::SetDefault
                }
            } else if c.eat("CASCADE") {
                ForeignKeyAction::Cascade
            } else if c.eat("RESTRICT") {
                ForeignKeyAction::Restrict
            } else {
                c.expect("NO")?;
                c.expect("ACTION")?;
                ForeignKeyAction::NoAction
            };
            if update {
                fk.on_update = action;
            } else {
                fk.on_delete = action;
            }
        } else if c.eat("MATCH") {
            let kind = c.name()?;
            unmodeled.push(format!("MATCH {kind} on {}", what()));
        } else if c.peek_is("DEFERRABLE") || (c.peek_is("NOT") && c.tokens.get(c.at + 1).is_some_and(|(t, _)| t.is("DEFERRABLE"))) {
            let start = c.at;
            c.eat("NOT");
            c.expect("DEFERRABLE")?;
            if c.eat("INITIALLY") && !c.eat("DEFERRED") {
                c.expect("IMMEDIATE")?;
            }
            unmodeled.push(format!("{} on {}", c.text(start, c.at), what()));
        } else {
            return Ok(());
        }
    }
}

/// `(name [COLLATE x] [ASC | DESC] [AUTOINCREMENT], …)` of a table's PRIMARY KEY or UNIQUE.
fn key_list(c: &mut Cursor, what: &str, unmodeled: &mut Vec<String>) -> Result<(Vec<String>, bool), String> {
    c.expect_punct('(')?;
    let mut names = Vec::new();
    let mut autoincrement = false;
    loop {
        let name = c.name()?;
        if c.eat("COLLATE") {
            let collation = c.name()?;
            unmodeled.push(format!("COLLATE {collation} on \"{name}\" in {what}"));
        }
        if c.eat("DESC") {
            unmodeled.push(format!("DESC on \"{name}\" in {what}"));
        } else {
            c.eat("ASC");
        }
        autoincrement |= c.eat("AUTOINCREMENT");
        names.push(name);
        if !c.eat_punct(',') {
            break;
        }
    }
    c.expect_punct(')')?;
    Ok((names, autoincrement))
}

fn table_constraint(c: &mut Cursor, table: &mut ParsedTable) -> Result<(), String> {
    let named = if c.eat("CONSTRAINT") { Some(c.name()?) } else { None };
    if c.eat("PRIMARY") {
        c.expect("KEY")?;
        let (names, autoincrement) = key_list(c, "the primary key", &mut table.unmodeled)?;
        for (i, name) in names.iter().enumerate() {
            let Some(column) = find_column(&mut table.columns, name) else { return Err(format!("The primary key names a field \"{name}\" the table doesn't have.")) };
            column.key_order = Some(i as u32 + 1);
            column.autoincrement |= autoincrement;
        }
        table.primary_key_name = named;
        c.conflict("the primary key", &mut table.unmodeled)?;
    } else if c.eat("UNIQUE") {
        let what = format!("UNIQUE {}", named.as_deref().map(|n| format!("\"{n}\"")).unwrap_or_default());
        let (columns, _) = key_list(c, what.trim_end(), &mut table.unmodeled)?;
        c.conflict(what.trim_end(), &mut table.unmodeled)?;
        table.uniques.push(UniqueDesign { original_name: named.clone(), name: named.unwrap_or_default(), columns, comment: None });
    } else if c.eat("CHECK") {
        let expression = c.group()?;
        table.checks.push(CheckDesign { original_name: named.clone(), name: named.unwrap_or_default(), expression, ..Default::default() });
    } else if c.eat("FOREIGN") {
        c.expect("KEY")?;
        let columns = c.name_list()?;
        c.expect("REFERENCES")?;
        let mut fk = ForeignKeyDesign { original_name: named.clone(), name: named.unwrap_or_default(), columns, ..Default::default() };
        references(c, &mut fk, &mut table.unmodeled)?;
        table.foreign_keys.push(fk);
    } else {
        return c.fail();
    }
    Ok(())
}

/// Strips parentheses that wrap the whole of `text`.
fn unwrap_parens(text: &str) -> &str {
    let mut text = text.trim();
    while text.starts_with('(') && text.ends_with(')') {
        let inner = &text[1..text.len() - 1];
        // Only if the first `(` closes at the end, e.g. not `(a) + (b)`.
        let mut depth = 0;
        let balanced = lex_spans(inner).iter().all(|(t, _)| {
            if t.is_punct('(') {
                depth += 1;
            } else if t.is_punct(')') {
                depth -= 1;
            }
            depth >= 0
        });
        if !balanced || depth != 0 {
            break;
        }
        text = inner.trim();
    }
    text
}

/// Reads a `CREATE INDEX` statement. A key that is a single name is a column; any other
/// is an expression, held as its text, which the generator puts in parentheses.
pub fn parse_create_index(sql: &str) -> Result<IndexDesign, String> {
    let mut c = Cursor::new(sql);
    c.expect("CREATE")?;
    let unique = c.eat("UNIQUE");
    c.expect("INDEX")?;
    if c.eat("IF") {
        c.expect("NOT")?;
        c.expect("EXISTS")?;
    }
    let name = c.object_name()?;
    c.expect("ON")?;
    c.name()?;
    c.expect_punct('(')?;
    let mut columns = Vec::new();
    loop {
        // One key: tokens up to a comma or the closing parenthesis at depth 0.
        let start = c.at;
        let mut depth = 0;
        while let Some(t) = c.peek() {
            if depth == 0 && (t.is_punct(',') || t.is_punct(')')) {
                break;
            }
            if t.is_punct('(') {
                depth += 1;
            } else if t.is_punct(')') {
                depth -= 1;
            }
            c.at += 1;
        }
        let mut end = c.at;
        let token = |i: usize| &c.tokens[i].0;
        let descending = end > start && token(end - 1).is("DESC");
        if end > start && (descending || token(end - 1).is("ASC")) {
            end -= 1;
        }
        let mut collation = None;
        if end >= start + 2 && token(end - 2).is("COLLATE") {
            collation = token(end - 1).name().map(str::to_string);
            end -= 2;
        }
        let column = match (end - start, token(start)) {
            (1, Token::Word(n) | Token::Name(n) | Token::Str(n)) => n.clone(),
            (0, _) => return c.fail(),
            _ => unwrap_parens(&c.text(start, end)).to_string(),
        };
        columns.push(IndexColumn { column, descending, collation });
        if !c.eat_punct(',') {
            break;
        }
    }
    c.expect_punct(')')?;
    let predicate = if c.eat("WHERE") {
        let start = c.at;
        c.at = c.tokens.len();
        Some(c.text(start, c.at))
    } else {
        None
    };
    if !c.done() {
        return c.fail();
    }
    Ok(IndexDesign { original_name: Some(name.clone()), name, columns, method: String::new(), unique, predicate, comment: None })
}

/// Reads a `CREATE TRIGGER` on a table. One it can't read comes back with its whole
/// text in `definition`, which the designer keeps or drops but doesn't edit.
pub fn parse_create_trigger(name: &str, sql: &str) -> TriggerDesign {
    read_trigger(sql).unwrap_or_else(|| TriggerDesign {
        original_name: Some(name.to_string()),
        name: name.to_string(),
        for_each_row: true,
        definition: Some(sql.trim().to_string()),
        ..Default::default()
    })
}

fn read_trigger(sql: &str) -> Option<TriggerDesign> {
    let mut c = Cursor::new(sql);
    c.expect("CREATE").ok()?;
    if !c.eat("TEMP") {
        c.eat("TEMPORARY");
    }
    c.expect("TRIGGER").ok()?;
    if c.eat("IF") {
        c.expect("NOT").ok()?;
        c.expect("EXISTS").ok()?;
    }
    let name = c.object_name().ok()?;
    let mut t = TriggerDesign { original_name: Some(name.clone()), name, for_each_row: true, ..Default::default() };
    if c.eat("AFTER") {
        t.timing = TriggerTiming::After;
    } else if !c.eat("BEFORE") && c.peek_is("INSTEAD") {
        return None; // INSTEAD OF fires only on views
    }
    if c.eat("INSERT") {
        t.on_insert = true;
    } else if c.eat("DELETE") {
        t.on_delete = true;
    } else {
        c.expect("UPDATE").ok()?;
        t.on_update = true;
        if c.eat("OF") {
            t.update_columns.push(c.name().ok()?);
            while c.eat_punct(',') {
                t.update_columns.push(c.name().ok()?);
            }
        }
    }
    c.expect("ON").ok()?;
    c.object_name().ok()?;
    if c.eat("FOR") {
        c.expect("EACH").ok()?;
        c.expect("ROW").ok()?;
    }
    if c.eat("WHEN") {
        let start = c.at;
        while !c.done() && !c.peek_is("BEGIN") {
            c.at += 1;
        }
        t.when = Some(c.text(start, c.at));
    }
    c.expect("BEGIN").ok()?;
    let last = c.tokens.len().checked_sub(1)?;
    if last < c.at || !c.tokens[last].0.is("END") {
        return None;
    }
    t.body = Some(c.text(c.at, last));
    Some(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn col(table: &ParsedTable, name: &str) -> ColumnDesign {
        table.columns.iter().find(|c| c.name == name).cloned().unwrap()
    }

    #[test]
    fn reads_columns_and_their_constraints() {
        let t = parse_create_table(
            "CREATE TABLE \"main\".'b' (\n  id INTEGER CONSTRAINT pk PRIMARY KEY AUTOINCREMENT,\n  -- a comment\n  [d] \"unsigned big int\" DEFAULT -1,\n  e double precision NOT NULL DEFAULT (1 + 2) COLLATE nocase,\n  f AS (id * 2) STORED,\n  g,\n  h VARCHAR(20) NULL UNIQUE CHECK (length(h) > 0) REFERENCES p (x) ON DELETE CASCADE,\n  n DECIMAL(10, 2) DEFAULT 'it''s',\n  z GENERATED ALWAYS AS (g || 'x') VIRTUAL\n)",
        )
        .unwrap();
        assert_eq!(t.columns.len(), 8);
        let id = col(&t, "id");
        assert_eq!((id.data_type.as_str(), id.key_order, id.autoincrement, id.not_null), ("INTEGER", Some(1), true, false));
        assert_eq!(t.primary_key_name.as_deref(), Some("pk"));
        assert_eq!(col(&t, "d").data_type, "unsigned big int");
        assert_eq!(col(&t, "d").default.as_deref(), Some("-1"));
        let e = col(&t, "e");
        assert_eq!((e.data_type.as_str(), e.not_null, e.default.as_deref(), e.collation.as_deref()), ("double precision", true, Some("1 + 2"), Some("nocase")));
        let f = col(&t, "f");
        assert_eq!((f.data_type.as_str(), f.generated.as_deref(), f.generated_stored), ("", Some("id * 2"), true));
        assert_eq!(col(&t, "g").data_type, "");
        let h = col(&t, "h");
        assert_eq!((h.data_type.as_str(), h.length, h.not_null), ("VARCHAR", Some(20), false));
        assert_eq!(t.uniques, [UniqueDesign { columns: vec!["h".into()], ..Default::default() }]);
        assert_eq!(t.checks[0].expression, "length(h) > 0");
        assert_eq!(t.foreign_keys[0].ref_table, "p");
        assert_eq!(t.foreign_keys[0].ref_columns, ["x"]);
        assert_eq!(t.foreign_keys[0].on_delete, ForeignKeyAction::Cascade);
        assert_eq!(parse_create_table("CREATE TABLE t (b BLOB DEFAULT x'00ff' NOT NULL)").unwrap().columns[0].default.as_deref(), Some("x'00ff'"));
        let n = col(&t, "n");
        assert_eq!((n.length, n.scale, n.default.as_deref()), (Some(10), Some(2), Some("'it''s'")));
        let z = col(&t, "z");
        assert_eq!((z.generated.as_deref(), z.generated_stored), (Some("g || 'x'"), false));
        assert!(t.unmodeled.is_empty(), "{:?}", t.unmodeled);
        assert_eq!(t.options, TableOptions::default());
    }

    #[test]
    fn reads_table_constraints_and_options() {
        // SQLite takes table constraints with or without commas between them.
        let t = parse_create_table(
            "create temp table if not exists t (a INT, b TEXT, c, CONSTRAINT pk PRIMARY KEY (b, a) UNIQUE (c) CONSTRAINT positive CHECK (a > 0), \
             CONSTRAINT fk FOREIGN KEY (c, a) REFERENCES other ON UPDATE SET NULL ON DELETE NO ACTION) WITHOUT ROWID, STRICT",
        )
        .unwrap();
        assert_eq!(col(&t, "b").key_order, Some(1));
        assert_eq!(col(&t, "a").key_order, Some(2));
        assert_eq!(t.primary_key_name.as_deref(), Some("pk"));
        assert_eq!(t.uniques[0].columns, ["c"]);
        assert_eq!(t.uniques[0].original_name, None);
        assert_eq!((t.checks[0].name.as_str(), t.checks[0].expression.as_str()), ("positive", "a > 0"));
        let fk = &t.foreign_keys[0];
        assert_eq!((fk.name.as_str(), fk.columns.clone(), fk.ref_columns.is_empty(), fk.on_update), ("fk", vec!["c".to_string(), "a".into()], true, ForeignKeyAction::SetNull));
        assert!(t.options.without_rowid && t.options.strict);
    }

    #[test]
    fn notes_what_the_model_doesnt_hold() {
        let t = parse_create_table(
            "CREATE TABLE t (a INTEGER PRIMARY KEY DESC ON CONFLICT REPLACE, b CONSTRAINT nn NOT NULL ON CONFLICT IGNORE, \
             c REFERENCES p MATCH FULL DEFERRABLE INITIALLY DEFERRED, UNIQUE (b COLLATE nocase DESC) ON CONFLICT FAIL)",
        )
        .unwrap();
        assert_eq!(
            t.unmodeled,
            [
                "PRIMARY KEY DESC on \"a\"",
                "ON CONFLICT REPLACE on the primary key",
                "the name \"nn\" of NOT NULL on \"b\"",
                "ON CONFLICT IGNORE on NOT NULL on \"b\"",
                "MATCH FULL on the foreign key to \"p\"",
                "DEFERRABLE INITIALLY DEFERRED on the foreign key to \"p\"",
                "COLLATE nocase on \"b\" in UNIQUE",
                "DESC on \"b\" in UNIQUE",
                "ON CONFLICT FAIL on UNIQUE",
            ]
        );
    }

    #[test]
    fn reads_text_that_alter_table_rewrote() {
        // As SQLite stores it after ADD COLUMN and RENAME COLUMN.
        let t = parse_create_table("CREATE TABLE 'b' (\"c c\" int, [d] \"unsigned big int\" DEFAULT -1, f AS (\"c c\"*2) STORED, g, h text default 'z')").unwrap();
        assert_eq!(t.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["c c", "d", "f", "g", "h"]);
        assert_eq!(col(&t, "f").generated.as_deref(), Some("\"c c\"*2"));
        assert_eq!(col(&t, "h").default.as_deref(), Some("'z'"));
        // The `table-level AUTOINCREMENT` form, and a key named in another case.
        let t = parse_create_table("CREATE TABLE t (Id INTEGER, PRIMARY KEY (id AUTOINCREMENT))").unwrap();
        assert!(col(&t, "Id").autoincrement);
        assert_eq!(col(&t, "Id").key_order, Some(1));
    }

    #[test]
    fn refuses_what_it_cant_read() {
        for sql in ["CREATE VIRTUAL TABLE t USING fts5(a)", "CREATE TABLE t (a INT", "CREATE TABLE t (a INT) WITHOUT", "CREATE TABLE t (a INT DEFAULT)", "CREATE TABLE t (a INT CHECK a)", "CREATE TABLE t (a, PRIMARY KEY (zz))"] {
            assert!(parse_create_table(sql).is_err(), "{sql}");
        }
    }

    #[test]
    fn reads_indexes() {
        let x = parse_create_index("CREATE UNIQUE INDEX \"main\".ix ON t (a COLLATE nocase DESC, (lower(b)), b + 1, \"c d\") WHERE a > 0 AND (b IS NOT NULL)").unwrap();
        assert!(x.unique);
        assert_eq!(x.original_name.as_deref(), Some("ix"));
        assert_eq!(
            x.columns,
            [
                IndexColumn { column: "a".into(), descending: true, collation: Some("nocase".into()) },
                IndexColumn { column: "lower(b)".into(), descending: false, collation: None },
                IndexColumn { column: "b + 1".into(), descending: false, collation: None },
                IndexColumn { column: "c d".into(), descending: false, collation: None },
            ]
        );
        assert_eq!(x.predicate.as_deref(), Some("a > 0 AND (b IS NOT NULL)"));
        assert_eq!(unwrap_parens("(a) + (b)"), "(a) + (b)");
        assert_eq!(unwrap_parens("((a + b))"), "a + b");
    }

    #[test]
    fn reads_triggers() {
        let t = parse_create_trigger(
            "tr",
            "CREATE TRIGGER tr AFTER UPDATE OF a, \"b c\" ON t FOR EACH ROW WHEN new.a > old.a BEGIN\n  INSERT INTO log VALUES (CASE WHEN new.a THEN 1 END);\n  DELETE FROM x;\nEND",
        );
        assert_eq!(t.definition, None);
        assert_eq!(t.timing, TriggerTiming::After);
        assert!(t.on_update && !t.on_insert && t.for_each_row);
        assert_eq!(t.update_columns, ["a", "b c"]);
        assert_eq!(t.when.as_deref(), Some("new.a > old.a"));
        assert_eq!(t.body.as_deref(), Some("INSERT INTO log VALUES (CASE WHEN new.a THEN 1 END);\n  DELETE FROM x;"));
        let t = parse_create_trigger("d", "CREATE TRIGGER d DELETE ON t BEGIN SELECT 1; END");
        assert_eq!((t.timing, t.on_delete), (TriggerTiming::Before, true));
        let t = parse_create_trigger("odd", "CREATE TRIGGER odd INSTEAD OF INSERT ON t BEGIN SELECT 1; END");
        assert_eq!(t.definition.as_deref(), Some("CREATE TRIGGER odd INSTEAD OF INSERT ON t BEGIN SELECT 1; END"));
    }
}
