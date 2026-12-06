//! A lexer for SQLite's SQL, enough to read the heads and clauses of schema objects'
//! `CREATE` text: a trigger's timing, a table's foreign key names, a view's sources.
//! The query editor's statement splitter is `query/scanner.rs`.

/// One token. Comments and whitespace are dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Token {
    /// A bare word: a keyword or a name, as written.
    Word(String),
    /// A quoted name (`"…"`, `` `…` `` or `[…]`), unquoted.
    Name(String),
    /// A string literal, unquoted.
    Str(String),
    /// A numeric literal, as written.
    Number(String),
    /// Any other single character.
    Punct(char),
}

impl Token {
    /// A name this token can be: a bare word or a quoted name.
    pub fn name(&self) -> Option<&str> {
        match self {
            Token::Word(text) | Token::Name(text) => Some(text),
            _ => None,
        }
    }

    /// A bare word equal to `keyword`, ignoring ASCII case. A quoted name never is.
    pub fn is(&self, keyword: &str) -> bool {
        matches!(self, Token::Word(text) if text.eq_ignore_ascii_case(keyword))
    }

    pub fn is_punct(&self, c: char) -> bool {
        *self == Token::Punct(c)
    }

    /// The token's text, quotes removed.
    pub fn into_text(self) -> String {
        match self {
            Token::Word(text) | Token::Name(text) | Token::Str(text) | Token::Number(text) => text,
            Token::Punct(c) => c.to_string(),
        }
    }
}

fn in_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

pub fn lex(sql: &str) -> Vec<Token> {
    lex_spans(sql).into_iter().map(|(token, _)| token).collect()
}

/// Tokens with the byte range each covers in `sql`, quotes included.
pub fn lex_spans(sql: &str) -> Vec<(Token, std::ops::Range<usize>)> {
    let chars: Vec<(usize, char)> = sql.char_indices().collect();
    let at = |i: usize| chars.get(i).map(|&(_, c)| c);
    let byte = |i: usize| chars.get(i).map_or(sql.len(), |&(b, _)| b);
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i].1;
        let start = i;
        if c.is_whitespace() {
            i += 1;
        } else if c == '-' && at(i + 1) == Some('-') {
            while i < chars.len() && chars[i].1 != '\n' {
                i += 1;
            }
        } else if c == '/' && at(i + 1) == Some('*') {
            i += 2;
            while i < chars.len() && !(chars[i].1 == '*' && at(i + 1) == Some('/')) {
                i += 1;
            }
            i = (i + 2).min(chars.len());
        } else if matches!(c, '"' | '`' | '[' | '\'') {
            let close = if c == '[' { ']' } else { c };
            let mut text = String::new();
            i += 1;
            while i < chars.len() {
                if chars[i].1 == close {
                    // A doubled quote is one quote character, except in brackets.
                    if close != ']' && at(i + 1) == Some(close) {
                        text.push(close);
                        i += 2;
                        continue;
                    }
                    break;
                }
                text.push(chars[i].1);
                i += 1;
            }
            i = (i + 1).min(chars.len());
            out.push((if c == '\'' { Token::Str(text) } else { Token::Name(text) }, byte(start)..byte(i)));
        } else if in_word(c) && !c.is_ascii_digit() {
            while i < chars.len() && in_word(chars[i].1) {
                i += 1;
            }
            out.push((Token::Word(sql[byte(start)..byte(i)].to_string()), byte(start)..byte(i)));
        } else if c.is_ascii_digit() || (c == '.' && at(i + 1).is_some_and(|d| d.is_ascii_digit())) {
            while i < chars.len() && (in_word(chars[i].1) || chars[i].1 == '.' || (matches!(chars[i].1, '+' | '-') && matches!(chars[i - 1].1, 'e' | 'E'))) {
                i += 1;
            }
            out.push((Token::Number(sql[byte(start)..byte(i)].to_string()), byte(start)..byte(i)));
        } else {
            i += 1;
            out.push((Token::Punct(c), byte(start)..byte(i)));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_names_from_keywords_and_strings() {
        let tokens = lex("SELECT \"from\", [a b], `c``d`, 'it''s' FROM t -- x\n/* y */ WHERE 1");
        assert!(tokens[0].is("select"));
        assert_eq!(tokens[1], Token::Name("from".into()));
        assert!(!tokens[1].is("from"));
        assert_eq!(tokens[3], Token::Name("a b".into()));
        assert_eq!(tokens[5], Token::Name("c`d".into()));
        assert_eq!(tokens[7], Token::Str("it's".into()));
        assert!(tokens[8].is("FROM"));
        assert_eq!(tokens[9].name(), Some("t"));
        assert!(tokens[10].is("where"));
        assert_eq!(tokens[11], Token::Number("1".into()));
        assert_eq!(tokens.len(), 12);
        let spans: Vec<_> = lex_spans("é [a b] 'x'").into_iter().map(|(_, r)| r).collect();
        assert_eq!(spans, [0..2, 3..8, 9..12]);
        assert_eq!(lex("1.5e-3+x"), vec![Token::Number("1.5e-3".into()), Token::Punct('+'), Token::Word("x".into())]);
    }
}
