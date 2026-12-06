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
    let chars: Vec<char> = sql.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
        } else if c == '-' && chars.get(i + 1) == Some(&'-') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            while i < chars.len() && !(chars[i] == '*' && chars.get(i + 1) == Some(&'/')) {
                i += 1;
            }
            i += 2;
        } else if matches!(c, '"' | '`' | '[' | '\'') {
            let close = if c == '[' { ']' } else { c };
            let mut text = String::new();
            i += 1;
            while i < chars.len() {
                if chars[i] == close {
                    // A doubled quote is one quote character, except in brackets.
                    if close != ']' && chars.get(i + 1) == Some(&close) {
                        text.push(close);
                        i += 2;
                        continue;
                    }
                    break;
                }
                text.push(chars[i]);
                i += 1;
            }
            i += 1;
            out.push(if c == '\'' { Token::Str(text) } else { Token::Name(text) });
        } else if in_word(c) && !c.is_ascii_digit() {
            let start = i;
            while i < chars.len() && in_word(chars[i]) {
                i += 1;
            }
            out.push(Token::Word(chars[start..i].iter().collect()));
        } else if c.is_ascii_digit() || (c == '.' && chars.get(i + 1).is_some_and(char::is_ascii_digit)) {
            let start = i;
            while i < chars.len() && (in_word(chars[i]) || chars[i] == '.' || (matches!(chars[i], '+' | '-') && matches!(chars[i - 1], 'e' | 'E'))) {
                i += 1;
            }
            out.push(Token::Number(chars[start..i].iter().collect()));
        } else {
            out.push(Token::Punct(c));
            i += 1;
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
        assert_eq!(lex("1.5e-3+x"), vec![Token::Number("1.5e-3".into()), Token::Punct('+'), Token::Word("x".into())]);
    }
}
