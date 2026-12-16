//! Small SQL toolkit: statement splitting, syntax highlighting tokens, and
//! identifier/literal quoting. It intentionally has no heavy parser dependency;
//! it understands the lexical rules that matter for an interactive client
//! (quotes, dollar-quoted bodies, comments, and SQLite trigger bodies).

use crate::vault::DbKind;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenKind {
    Whitespace,
    Keyword,
    Function,
    String,
    Number,
    Comment,
    Operator,
    Punctuation,
    Identifier,
    QuotedIdent,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HighlightSpan {
    pub start: usize, // char index, inclusive
    pub end: usize,   // char index, exclusive
    pub kind: TokenKind,
}

// ---------------------------------------------------------------------------
// Statement splitting
// ---------------------------------------------------------------------------

/// Split a SQL script into executable statements.
///
/// Semicolons inside `'strings'`, `"identifiers"`, comments, PostgreSQL
/// dollar-quoted bodies and SQLite `CREATE TRIGGER ... BEGIN ... END` bodies
/// are kept intact. Statements containing only whitespace/comments are dropped.
pub fn split_statements(sql: &str, dialect: DbKind) -> Vec<String> {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut out = Vec::new();
    let mut start = skip_leading_trivia(bytes, 0);
    let mut i = start;
    let mut has_code = false;

    // SQLite trigger state (only relevant while scanning one statement).
    let mut prefix_words: Vec<String> = Vec::new();
    let mut trigger_mode = false;
    let mut trigger_depth: i32 = 0;
    let mut trigger_decided = false;

    let finish = |out: &mut Vec<String>, start: usize, end: usize, has_code: bool| {
        if has_code {
            let stmt = sql[start..end].trim();
            if !stmt.is_empty() {
                out.push(stmt.to_string());
            }
        }
    };

    while i < len {
        let b = bytes[i];
        // Skip a quoted region and return the index just past it.
        match b {
            b'-' if i + 1 < len && bytes[i + 1] == b'-' => {
                // line comment
                i += 2;
                while i < len && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'/' if i + 1 < len && bytes[i + 1] == b'*' => {
                // block comment, supporting nesting (PostgreSQL)
                let mut depth = 1;
                i += 2;
                while i < len && depth > 0 {
                    if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                        depth += 1;
                        i += 2;
                    } else if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                        depth -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                continue;
            }
            b'\'' => {
                has_code = true;
                let escape_backslash = dialect == DbKind::Postgres
                    && i > 0
                    && matches!(bytes[i - 1], b'e' | b'E')
                    && (i < 2 || !is_ident_byte(bytes[i - 2]));
                i += 1;
                while i < len {
                    if escape_backslash && bytes[i] == b'\\' {
                        i = (i + 2).min(len);
                    } else if bytes[i] == b'\'' {
                        if i + 1 < len && bytes[i + 1] == b'\'' {
                            i += 2;
                        } else {
                            i += 1;
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
                continue;
            }
            b'"' => {
                has_code = true;
                i += 1;
                while i < len {
                    if bytes[i] == b'"' {
                        if i + 1 < len && bytes[i + 1] == b'"' {
                            i += 2;
                        } else {
                            i += 1;
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
                continue;
            }
            b'`' => {
                has_code = true;
                i += 1;
                while i < len {
                    if bytes[i] == b'`' {
                        if i + 1 < len && bytes[i + 1] == b'`' {
                            i += 2;
                        } else {
                            i += 1;
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
                continue;
            }
            b'[' if dialect == DbKind::Sqlite => {
                has_code = true;
                i += 1;
                while i < len && bytes[i] != b']' {
                    i += 1;
                }
                if i < len {
                    i += 1;
                }
                continue;
            }
            b'$' if dialect == DbKind::Postgres => {
                if let Some((tag, tag_end)) = dollar_tag(bytes, i) {
                    has_code = true;
                    if let Some(rel) = find_subslice(&bytes[tag_end..], &tag) {
                        i = tag_end + rel + tag.len();
                    } else {
                        i = len;
                    }
                    continue;
                }
                has_code = true;
                i += 1;
                continue;
            }
            _ => {}
        }

        if is_ident_start(b) {
            let wstart = i;
            i += 1;
            while i < len && is_ident_byte(bytes[i]) {
                i += 1;
            }
            has_code = true;
            let upper = sql[wstart..i].to_ascii_uppercase();
            if dialect == DbKind::Sqlite && !trigger_decided {
                prefix_words.push(upper.clone());
                match classify_trigger_prefix(&prefix_words) {
                    TriggerPrefix::Confirmed => {
                        trigger_mode = true;
                        trigger_decided = true;
                    }
                    TriggerPrefix::NotTrigger => {
                        trigger_mode = false;
                        trigger_decided = true;
                    }
                    TriggerPrefix::Possible => {}
                }
            }
            if trigger_mode {
                match upper.as_str() {
                    "BEGIN" => trigger_depth += 1,
                    "CASE" => trigger_depth += 1,
                    "END" => {
                        trigger_depth -= 1;
                        if trigger_depth < 0 {
                            trigger_depth = 0;
                        }
                    }
                    _ => {}
                }
            }
            continue;
        }

        if b == b';' {
            if trigger_mode && trigger_depth > 0 {
                // Semicolon inside a trigger body.
                i += 1;
                continue;
            }
            finish(&mut out, start, i + 1, has_code);
            i += 1;
            start = skip_leading_trivia(bytes, i);
            i = start;
            has_code = false;
            prefix_words.clear();
            trigger_mode = false;
            trigger_depth = 0;
            trigger_decided = false;
            continue;
        }

        if !b.is_ascii_whitespace() {
            has_code = true;
        }
        i += 1;
    }
    finish(&mut out, start, len, has_code);
    out
}

/// Skip whitespace, `--` line comments and nested `/* ... */` block comments.
/// Used between statements so comments don't become part of the next one.
fn skip_leading_trivia(bytes: &[u8], mut i: usize) -> usize {
    let len = bytes.len();
    loop {
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i + 1 < len && bytes[i] == b'-' && bytes[i + 1] == b'-' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            let mut depth = 1usize;
            i += 2;
            while i < len && depth > 0 {
                if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        break;
    }
    i
}

enum TriggerPrefix {
    Possible,
    Confirmed,
    NotTrigger,
}

/// Decide whether the leading words of a SQLite statement still could be
/// `CREATE [TEMP|TEMPORARY] TRIGGER ...`.
fn classify_trigger_prefix(words: &[String]) -> TriggerPrefix {
    match words {
        [a] if a == "CREATE" => TriggerPrefix::Possible,
        [a, b] if a == "CREATE" && b == "TRIGGER" => TriggerPrefix::Confirmed,
        [a, b] if a == "CREATE" && (b == "TEMP" || b == "TEMPORARY") => TriggerPrefix::Possible,
        [a, b, c] if a == "CREATE" && (b == "TEMP" || b == "TEMPORARY") && c == "TRIGGER" => {
            TriggerPrefix::Confirmed
        }
        _ => TriggerPrefix::NotTrigger,
    }
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b >= 0x80
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80
}

/// If `bytes[pos..]` begins a PostgreSQL dollar-quote delimiter (`$$` or
/// `$tag$`), return the full delimiter bytes and the index just past it.
fn dollar_tag(bytes: &[u8], pos: usize) -> Option<(Vec<u8>, usize)> {
    debug_assert_eq!(bytes[pos], b'$');
    let mut i = pos + 1;
    if i < bytes.len() && bytes[i] == b'$' {
        return Some((b"$$".to_vec(), i + 1));
    }
    if i >= bytes.len() {
        return None;
    }
    let first = bytes[i];
    if !(first.is_ascii_alphabetic() || first == b'_' || first >= 0x80) {
        return None;
    }
    i += 1;
    while i < bytes.len()
        && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] >= 0x80)
    {
        i += 1;
    }
    if i < bytes.len() && bytes[i] == b'$' {
        Some((bytes[pos..=i].to_vec(), i + 1))
    } else {
        None
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

// ---------------------------------------------------------------------------
// Syntax highlighting
// ---------------------------------------------------------------------------

const KEYWORDS: &[&str] = &[
    "ABORT",
    "ACTION",
    "ADD",
    "AFTER",
    "ALL",
    "ALTER",
    "ALWAYS",
    "ANALYZE",
    "AND",
    "ANY",
    "AS",
    "ASC",
    "ATTACH",
    "AUTOINCREMENT",
    "BEFORE",
    "BEGIN",
    "BETWEEN",
    "BIGINT",
    "BLOB",
    "BOOLEAN",
    "BOTH",
    "BY",
    "CALL",
    "CASCADE",
    "CASE",
    "CAST",
    "CHAR",
    "CHARACTER",
    "CHECK",
    "COLLATE",
    "COLUMN",
    "COMMIT",
    "CONFLICT",
    "CONSTRAINT",
    "CREATE",
    "CROSS",
    "CURRENT",
    "CURRENT_DATE",
    "CURRENT_TIME",
    "CURRENT_TIMESTAMP",
    "DATABASE",
    "DATE",
    "DECIMAL",
    "DEFAULT",
    "DEFERRABLE",
    "DEFERRED",
    "DELETE",
    "DESC",
    "DETACH",
    "DISABLE",
    "DISTINCT",
    "DO",
    "DOUBLE",
    "DROP",
    "EACH",
    "ELSE",
    "ENABLE",
    "END",
    "ESCAPE",
    "EXCEPT",
    "EXCLUDED",
    "EXISTS",
    "EXPLAIN",
    "FALSE",
    "FETCH",
    "FILTER",
    "FIRST",
    "FLOAT",
    "FOLLOWING",
    "FOR",
    "FOREIGN",
    "FROM",
    "FULL",
    "FUNCTION",
    "GENERATED",
    "GLOB",
    "GRANT",
    "GROUP",
    "GROUPS",
    "HAVING",
    "IF",
    "ILIKE",
    "IMMEDIATE",
    "IN",
    "INDEX",
    "INDEXED",
    "INITIALLY",
    "INNER",
    "INSERT",
    "INSTEAD",
    "INT",
    "INTEGER",
    "INTERSECT",
    "INTERVAL",
    "INTO",
    "IS",
    "ISNULL",
    "JOIN",
    "JSON",
    "JSONB",
    "KEY",
    "LANGUAGE",
    "LAST",
    "LATERAL",
    "LEFT",
    "LEVEL",
    "LIKE",
    "LIMIT",
    "LOCK",
    "LOCKED",
    "MATERIALIZED",
    "MATCH",
    "NATURAL",
    "NO",
    "NOT",
    "NOTHING",
    "NOTNULL",
    "NOWAIT",
    "NULL",
    "NULLS",
    "NUMERIC",
    "OF",
    "OFFSET",
    "ON",
    "ONLY",
    "OR",
    "ORDER",
    "OTHERS",
    "OUTER",
    "OVER",
    "OWNER",
    "PARTITION",
    "PLAN",
    "POLICY",
    "PRAGMA",
    "PRECEDING",
    "PRIMARY",
    "PROCEDURE",
    "QUERY",
    "RAISE",
    "RANGE",
    "REAL",
    "RECURSIVE",
    "REFERENCES",
    "REFRESH",
    "REGEXP",
    "REINDEX",
    "RELEASE",
    "RENAME",
    "REPLACE",
    "RESTRICT",
    "RETURNING",
    "RETURNS",
    "REVOKE",
    "RIGHT",
    "ROLE",
    "ROLLBACK",
    "ROW",
    "ROWS",
    "SAVEPOINT",
    "SCHEMA",
    "SEARCH",
    "SECURITY",
    "SELECT",
    "SERIAL",
    "SET",
    "SHARE",
    "SIMILAR",
    "SMALLINT",
    "SOME",
    "STORED",
    "STRICT",
    "TABLE",
    "TEMP",
    "TEMPORARY",
    "TEXT",
    "THEN",
    "TIES",
    "TIMESTAMP",
    "TIMESTAMPTZ",
    "TO",
    "TRANSACTION",
    "TRIGGER",
    "TRUE",
    "TRUNCATE",
    "UNBOUNDED",
    "UNION",
    "UNIQUE",
    "UPDATE",
    "USING",
    "VACUUM",
    "VALUES",
    "VARCHAR",
    "VARYING",
    "VIEW",
    "VIRTUAL",
    "WHEN",
    "WHERE",
    "WINDOW",
    "WITH",
    "WITHOUT",
    "UUID",
    "ARRAY",
];

fn is_keyword(upper: &str) -> bool {
    KEYWORDS.contains(&upper)
}

/// Tokenize every line of `lines` for highlighting. The returned vector has one
/// entry per input line; spans are contiguous (including whitespace) and use
/// character indices.
pub fn highlight_lines(lines: &[String]) -> Vec<Vec<HighlightSpan>> {
    let mut state = HlState::default();
    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        out.push(highlight_line(line, &mut state));
    }
    out
}

#[derive(Default)]
struct HlState {
    block_comment_depth: u32,
    single_quote: bool,
    double_quote: bool,
    backtick: bool,
    dollar_tag: Option<String>,
}

fn push_span(spans: &mut Vec<HighlightSpan>, start: usize, end: usize, kind: TokenKind) {
    if start >= end {
        return;
    }
    if let Some(last) = spans.last_mut()
        && last.kind == kind
        && last.end == start
    {
        last.end = end;
        return;
    }
    spans.push(HighlightSpan { start, end, kind });
}

fn highlight_line(line: &str, state: &mut HlState) -> Vec<HighlightSpan> {
    let chars: Vec<char> = line.chars().collect();
    let n = chars.len();
    let mut spans = Vec::new();
    let mut i = 0usize;
    while i < n {
        // Continue multi-line constructs.
        if state.block_comment_depth > 0 {
            let start = i;
            while i < n && state.block_comment_depth > 0 {
                if chars[i] == '/' && i + 1 < n && chars[i + 1] == '*' {
                    state.block_comment_depth += 1;
                    i += 2;
                } else if chars[i] == '*' && i + 1 < n && chars[i + 1] == '/' {
                    state.block_comment_depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            push_span(&mut spans, start, i, TokenKind::Comment);
            continue;
        }
        if let Some(tag) = state.dollar_tag.clone() {
            let start = i;
            let tag_chars: Vec<char> = tag.chars().collect();
            let mut closed = false;
            while i < n {
                if chars[i..].starts_with(&tag_chars[..]) {
                    i += tag_chars.len();
                    state.dollar_tag = None;
                    closed = true;
                    break;
                }
                i += 1;
            }
            push_span(&mut spans, start, i, TokenKind::String);
            let _ = closed;
            continue;
        }
        if state.single_quote {
            let start = i;
            let mut closed = false;
            while i < n {
                if chars[i] == '\'' {
                    if i + 1 < n && chars[i + 1] == '\'' {
                        i += 2;
                    } else {
                        i += 1;
                        state.single_quote = false;
                        closed = true;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            push_span(&mut spans, start, i, TokenKind::String);
            let _ = closed;
            continue;
        }
        if state.double_quote {
            let start = i;
            while i < n {
                if chars[i] == '"' {
                    if i + 1 < n && chars[i + 1] == '"' {
                        i += 2;
                    } else {
                        i += 1;
                        state.double_quote = false;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            push_span(&mut spans, start, i, TokenKind::QuotedIdent);
            continue;
        }
        if state.backtick {
            let start = i;
            while i < n {
                if chars[i] == '`' {
                    if i + 1 < n && chars[i + 1] == '`' {
                        i += 2;
                    } else {
                        i += 1;
                        state.backtick = false;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            push_span(&mut spans, start, i, TokenKind::QuotedIdent);
            continue;
        }

        let c = chars[i];
        if c.is_whitespace() {
            let start = i;
            while i < n && chars[i].is_whitespace() {
                i += 1;
            }
            push_span(&mut spans, start, i, TokenKind::Whitespace);
            continue;
        }
        if c == '-' && i + 1 < n && chars[i + 1] == '-' {
            push_span(&mut spans, i, n, TokenKind::Comment);
            break;
        }
        if c == '/' && i + 1 < n && chars[i + 1] == '*' {
            let start = i;
            state.block_comment_depth = 1;
            i += 2;
            while i < n && state.block_comment_depth > 0 {
                if chars[i] == '/' && i + 1 < n && chars[i + 1] == '*' {
                    state.block_comment_depth += 1;
                    i += 2;
                } else if chars[i] == '*' && i + 1 < n && chars[i + 1] == '/' {
                    state.block_comment_depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            push_span(&mut spans, start, i, TokenKind::Comment);
            continue;
        }
        if c == '\'' {
            let start = i;
            i += 1;
            let mut closed = false;
            while i < n {
                if chars[i] == '\'' {
                    if i + 1 < n && chars[i + 1] == '\'' {
                        i += 2;
                    } else {
                        i += 1;
                        closed = true;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            if !closed {
                state.single_quote = true;
            }
            push_span(&mut spans, start, i, TokenKind::String);
            continue;
        }
        if c == '"' {
            let start = i;
            i += 1;
            let mut closed = false;
            while i < n {
                if chars[i] == '"' {
                    if i + 1 < n && chars[i + 1] == '"' {
                        i += 2;
                    } else {
                        i += 1;
                        closed = true;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            if !closed {
                state.double_quote = true;
            }
            push_span(&mut spans, start, i, TokenKind::QuotedIdent);
            continue;
        }
        if c == '`' {
            let start = i;
            i += 1;
            let mut closed = false;
            while i < n {
                if chars[i] == '`' {
                    if i + 1 < n && chars[i + 1] == '`' {
                        i += 2;
                    } else {
                        i += 1;
                        closed = true;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            if !closed {
                state.backtick = true;
            }
            push_span(&mut spans, start, i, TokenKind::QuotedIdent);
            continue;
        }
        if c == '[' {
            // SQLite bracket-quoted identifier.
            let start = i;
            i += 1;
            while i < n && chars[i] != ']' {
                i += 1;
            }
            if i < n {
                i += 1;
            }
            push_span(&mut spans, start, i, TokenKind::QuotedIdent);
            continue;
        }
        if c == '$' {
            // Dollar-quoted string (PostgreSQL) or positional parameter.
            let mut j = i + 1;
            if j < n && chars[j] == '$' {
                push_span(&mut spans, i, j + 1, TokenKind::String);
                state.dollar_tag = Some("$$".to_string());
                i = j + 1;
                continue;
            }
            if j < n && (chars[j].is_alphabetic() || chars[j] == '_') {
                while j < n && (chars[j].is_alphanumeric() || chars[j] == '_') {
                    j += 1;
                }
                if j < n && chars[j] == '$' {
                    let tag: String = chars[i..=j].iter().collect();
                    push_span(&mut spans, i, j + 1, TokenKind::String);
                    state.dollar_tag = Some(tag);
                    i = j + 1;
                    continue;
                }
            }
            if j < n && chars[j].is_ascii_digit() {
                while j < n && chars[j].is_ascii_digit() {
                    j += 1;
                }
                push_span(&mut spans, i, j, TokenKind::Number);
                i = j;
                continue;
            }
            push_span(&mut spans, i, i + 1, TokenKind::Operator);
            i += 1;
            continue;
        }
        if c.is_ascii_digit() {
            let start = i;
            i = scan_number(&chars, i);
            push_span(&mut spans, start, i, TokenKind::Number);
            continue;
        }
        if c.is_alphabetic() || c == '_' || !c.is_ascii() {
            let start = i;
            i += 1;
            while i < n
                && (chars[i].is_alphanumeric()
                    || chars[i] == '_'
                    || chars[i] == '$'
                    || !chars[i].is_ascii())
            {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            let upper = word.to_ascii_uppercase();
            let mut j = i;
            while j < n && chars[j].is_whitespace() {
                j += 1;
            }
            let kind = if is_keyword(&upper) {
                TokenKind::Keyword
            } else if j < n && chars[j] == '(' {
                TokenKind::Function
            } else {
                TokenKind::Identifier
            };
            push_span(&mut spans, start, i, kind);
            continue;
        }
        if "()[],;.".contains(c) {
            push_span(&mut spans, i, i + 1, TokenKind::Punctuation);
            i += 1;
            continue;
        }
        let start = i;
        while i < n && "+-*/%=<>!|&^~:@?#".contains(chars[i]) {
            i += 1;
        }
        if i == start {
            i += 1;
        }
        push_span(&mut spans, start, i, TokenKind::Operator);
    }
    spans
}

fn scan_number(chars: &[char], mut i: usize) -> usize {
    let n = chars.len();
    if chars[i] == '0' && i + 1 < n && matches!(chars[i + 1], 'x' | 'X') {
        i += 2;
        while i < n && chars[i].is_ascii_hexdigit() {
            i += 1;
        }
        return i;
    }
    while i < n && chars[i].is_ascii_digit() {
        i += 1;
    }
    if i < n && chars[i] == '.' && !(i + 1 < n && chars[i + 1] == '.') {
        i += 1;
        while i < n && chars[i].is_ascii_digit() {
            i += 1;
        }
    }
    if i < n && matches!(chars[i], 'e' | 'E') {
        let mut j = i + 1;
        if j < n && matches!(chars[j], '+' | '-') {
            j += 1;
        }
        if j < n && chars[j].is_ascii_digit() {
            i = j;
            while i < n && chars[i].is_ascii_digit() {
                i += 1;
            }
        }
    }
    i
}

// ---------------------------------------------------------------------------
// Quoting + misc helpers
// ---------------------------------------------------------------------------

/// Quote an identifier for SQLite or PostgreSQL (both use doubled `"`).
pub fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// `schema.table` when a schema is present, otherwise just the quoted table.
pub fn qualified_table(schema: Option<&str>, name: &str) -> String {
    match schema {
        Some(s) if !s.is_empty() => format!("{}.{}", quote_ident(s), quote_ident(name)),
        _ => quote_ident(name),
    }
}

/// Escape a string as a SQL single-quoted literal. NUL bytes are emitted using
/// a concatenation-compatible form only by the SQLite dump writer; here we
/// replace them with `char(0)` only when needed (rare).
pub fn sql_text_literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// Escape a string as a PostgreSQL escape-string literal (`E'...'`). This is
/// safe regardless of the server's `standard_conforming_strings` setting:
/// backslashes and single quotes are both doubled/escaped.
pub fn pg_text_literal(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 3);
    out.push_str("E'");
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("''"),
            '\0' => {}
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

pub fn to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Collapse whitespace/newlines into single spaces and truncate by characters.
pub fn compact_preview(sql: &str, max_chars: usize) -> String {
    let collapsed = sql.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        collapsed
    } else {
        let mut out: String = collapsed
            .chars()
            .take(max_chars.saturating_sub(1))
            .collect();
        out.push('…');
        out
    }
}

/// Remove SQL comments and collapse whitespace; used as a fallback for AI
/// generated SQL that is wrapped in prose without fences.
pub fn looks_like_sql(text: &str) -> bool {
    let first = text
        .split_whitespace()
        .find(|w| !w.starts_with("--"))
        .unwrap_or("")
        .trim_start_matches('(')
        .to_ascii_uppercase();
    const STARTS: &[&str] = &[
        "SELECT", "WITH", "INSERT", "UPDATE", "DELETE", "CREATE", "ALTER", "DROP", "PRAGMA",
        "EXPLAIN", "BEGIN", "COMMIT", "ROLLBACK", "VACUUM", "ANALYZE", "REINDEX", "ATTACH",
        "DETACH", "REPLACE", "TRUNCATE", "GRANT", "REVOKE", "SHOW", "SET", "VALUES", "TABLE", "DO",
        "CALL",
    ];
    STARTS
        .iter()
        .any(|k| first == *k || first.starts_with(&format!("{k}(")))
}

/// Strip a single trailing semicolon (and whitespace) from a SQL fragment.
pub fn trim_trailing_semicolon(sql: &str) -> &str {
    let mut s = sql.trim();
    while let Some(stripped) = s.strip_suffix(';') {
        s = stripped.trim_end();
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_basic_statements() {
        let sql = "SELECT 1; SELECT 2;\n-- trailing comment\n";
        let parts = split_statements(sql, DbKind::Sqlite);
        assert_eq!(parts, vec!["SELECT 1;", "SELECT 2;"]);
    }

    #[test]
    fn keeps_semicolons_in_strings_and_comments() {
        let sql = "INSERT INTO t VALUES ('a;b', 'it''s; fine'); -- c;d\nSELECT 2 /* ; */;";
        let parts = split_statements(sql, DbKind::Postgres);
        assert_eq!(parts.len(), 2);
        assert!(parts[0].contains("'a;b'"));
        assert!(parts[1].starts_with("SELECT 2"));
    }

    #[test]
    fn handles_postgres_dollar_quotes() {
        let sql = r#"
CREATE FUNCTION f() RETURNS int AS $body$
BEGIN
  RETURN 1; -- not a separator
END;
$body$ LANGUAGE plpgsql;
SELECT f();
"#;
        let parts = split_statements(sql, DbKind::Postgres);
        assert_eq!(parts.len(), 2, "{parts:?}");
        assert!(parts[0].contains("$body$"));
        assert_eq!(parts[1], "SELECT f();");

        // Inside dollar-quoted body, nested-looking tags and semicolons are safe.
        let sql2 = "SELECT $tag$ a; $$ ; $tag$, 1; SELECT 2";
        let parts = split_statements(sql2, DbKind::Postgres);
        assert_eq!(parts.len(), 2, "{parts:?}");
        assert_eq!(parts[1], "SELECT 2");
    }

    #[test]
    fn handles_sqlite_trigger_bodies() {
        let sql = r#"
CREATE TABLE t(a);
CREATE TRIGGER trg AFTER INSERT ON t
BEGIN
  UPDATE t SET a = CASE WHEN a > 0 THEN a ELSE 0 END;
  INSERT INTO log VALUES (NEW.a, 'x;y');
END;
INSERT INTO t VALUES (5);
"#;
        let parts = split_statements(sql, DbKind::Sqlite);
        assert_eq!(parts.len(), 3, "{parts:#?}");
        assert_eq!(parts[0], "CREATE TABLE t(a);");
        assert!(parts[1].starts_with("CREATE TRIGGER"));
        assert!(parts[1].ends_with("END;"));
        assert_eq!(parts[2], "INSERT INTO t VALUES (5);");
    }

    #[test]
    fn skips_comment_only_statements() {
        let parts = split_statements("-- hello\n/* world */ ;\n;;", DbKind::Sqlite);
        assert!(parts.is_empty());
        let parts = split_statements("  SELECT 1 -- no semicolon", DbKind::Postgres);
        assert_eq!(parts, vec!["SELECT 1 -- no semicolon"]);
    }

    #[test]
    fn identifier_and_literal_quoting() {
        assert_eq!(quote_ident("weird\"name"), "\"weird\"\"name\"");
        assert_eq!(
            qualified_table(Some("public"), "users"),
            "\"public\".\"users\""
        );
        assert_eq!(sql_text_literal("O'Reilly"), "'O''Reilly'");
        assert_eq!(pg_text_literal(r"a\b'c"), r"E'a\\b''c'");
        assert_eq!(to_hex(&[0xde, 0xad, 0xbe, 0xef]), "DEADBEEF");
        assert_eq!(
            compact_preview("SELECT\n  *\nFROM t", 50),
            "SELECT * FROM t"
        );
    }

    #[test]
    fn highlight_produces_contiguous_spans() {
        let lines = vec![
            "SELECT id, count(*) FROM users -- list".to_string(),
            "WHERE name = 'O''Brien' AND x = /* c */ 42;".to_string(),
        ];
        let spans = highlight_lines(&lines);
        for (line, spans) in lines.iter().zip(&spans) {
            let total = line.chars().count();
            let mut cursor = 0;
            for span in spans {
                assert_eq!(span.start, cursor);
                cursor = span.end;
            }
            assert_eq!(cursor, total);
        }
        let kinds: Vec<TokenKind> = spans[0].iter().map(|s| s.kind).collect();
        assert!(kinds.contains(&TokenKind::Keyword));
        assert!(kinds.contains(&TokenKind::Function));
        assert!(kinds.contains(&TokenKind::Comment));
        assert!(spans[1].iter().any(|s| s.kind == TokenKind::String));
    }

    #[test]
    fn highlight_multiline_constructs() {
        let lines = vec![
            "/* start".to_string(),
            "still comment */ SELECT $$hello".to_string(),
            "world$$;".to_string(),
        ];
        let spans = highlight_lines(&lines);
        assert_eq!(spans[0][0].kind, TokenKind::Comment);
        assert!(spans[1].iter().any(|s| s.kind == TokenKind::String));
        assert_eq!(spans[2][0].kind, TokenKind::String);
    }

    #[test]
    fn looks_like_sql_detection() {
        assert!(looks_like_sql("SELECT 1"));
        assert!(looks_like_sql("  with x as (select 1) select * from x"));
        assert!(!looks_like_sql("Here is an explanation of your query."));
    }
}
