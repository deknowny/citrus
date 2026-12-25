//! A TOML reader for Cargo manifests and lock files (`cargo.closure`,
//! `lock`): documents parse into a `Table` of `Value`s. Only reading; no
//! serde, no writing.
//!
//! `Debug` of a `Table` matches the `toml` crate's (`{"key": String("v")}`):
//! lock-file entries are hashed through it, so fingerprints made before this
//! module stay valid.

use std::collections::BTreeMap;
use std::fmt;

pub type Table = BTreeMap<String, Value>;
pub type Array = Vec<Value>;

#[derive(PartialEq, Clone, Debug)]
pub enum Value {
    String(String),
    Integer(i64),
    Float(f64),
    Boolean(bool),
    Datetime(Datetime),
    Array(Array),
    Table(Table),
}

/// A date, time or both, kept as written.
#[derive(PartialEq, Clone)]
pub struct Datetime(String);

impl fmt::Debug for Datetime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Value {
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.as_table()?.get(key)
    }
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::String(text) => Some(text),
            _ => None,
        }
    }
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Boolean(value) => Some(*value),
            _ => None,
        }
    }
    pub fn as_array(&self) -> Option<&Array> {
        match self {
            Value::Array(items) => Some(items),
            _ => None,
        }
    }
    pub fn as_table(&self) -> Option<&Table> {
        match self {
            Value::Table(table) => Some(table),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Error {
    line: usize,
    message: String,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "TOML parse error at line {}: {}",
            self.line, self.message
        )
    }
}

impl std::error::Error for Error {}

pub fn parse(text: &str) -> Result<Table, Error> {
    Parser {
        text: text.as_bytes(),
        src: text,
        pos: 0,
    }
    .document()
}

struct Parser<'a> {
    text: &'a [u8],
    src: &'a str,
    pos: usize,
}

/// How a table was made: tables named by a header may not be named again;
/// tables made implicitly (by `[a.b]` or a dotted key) may.
#[derive(Clone, Copy, PartialEq)]
enum Made {
    Header,
    Implicit,
    Inline,
}

impl<'a> Parser<'a> {
    fn error<T>(&self, message: impl Into<String>) -> Result<T, Error> {
        let line = self.text[..self.pos.min(self.text.len())]
            .iter()
            .filter(|&&b| b == b'\n')
            .count()
            + 1;
        Err(Error {
            line,
            message: message.into(),
        })
    }

    fn peek(&self) -> Option<u8> {
        self.text.get(self.pos).copied()
    }

    fn starts(&self, prefix: &str) -> bool {
        self.text[self.pos..].starts_with(prefix.as_bytes())
    }

    fn eat(&mut self, byte: u8) -> bool {
        if self.peek() == Some(byte) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, byte: u8) -> Result<(), Error> {
        if self.eat(byte) {
            Ok(())
        } else {
            self.error(format!("expected `{}`", byte as char))
        }
    }

    /// Spaces and tabs.
    fn blank(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t')) {
            self.pos += 1;
        }
    }

    fn comment(&mut self) -> Result<(), Error> {
        if self.eat(b'#') {
            while let Some(b) = self.peek() {
                if b == b'\n' || (b == b'\r' && self.text.get(self.pos + 1) == Some(&b'\n')) {
                    break;
                }
                if b < 0x20 && b != b'\t' || b == 0x7f {
                    return self.error("control character in a comment");
                }
                self.pos += 1;
            }
        }
        Ok(())
    }

    fn newline(&mut self) -> bool {
        if self.eat(b'\n') {
            return true;
        }
        if self.starts("\r\n") {
            self.pos += 2;
            return true;
        }
        false
    }

    /// Blanks, comments and newlines (inside arrays).
    fn space(&mut self) -> Result<(), Error> {
        loop {
            self.blank();
            self.comment()?;
            if !self.newline() {
                return Ok(());
            }
        }
    }

    /// The rest of a line after a statement: blanks, a comment, a newline.
    fn line_end(&mut self) -> Result<(), Error> {
        self.blank();
        self.comment()?;
        if self.pos < self.text.len() && !self.newline() {
            return self.error("expected a newline");
        }
        Ok(())
    }

    fn document(mut self) -> Result<Table, Error> {
        let mut root = Table::new();
        let mut made: BTreeMap<Vec<String>, Made> = BTreeMap::new();
        // The table that key/values go to: a path from the root, and for an
        // array of tables, its last element.
        let mut current: Vec<String> = Vec::new();
        loop {
            self.space()?;
            if self.pos >= self.text.len() {
                return Ok(root);
            }
            if self.starts("[[") {
                self.pos += 2;
                self.blank();
                let path = self.key()?;
                self.blank();
                if !self.starts("]]") {
                    return self.error("expected `]]`");
                }
                self.pos += 2;
                self.line_end()?;
                let (last, parents) = path.split_last().expect("a key has a part");
                let parent = self.walk(&mut root, parents, &mut made, Made::Implicit)?;
                let fresh = !parent.contains_key(last);
                match parent
                    .entry(last.clone())
                    .or_insert_with(|| Value::Array(Vec::new()))
                {
                    Value::Array(items) if fresh || made.get(&path) == Some(&Made::Header) => {
                        items.push(Value::Table(Table::new()));
                    }
                    _ => {
                        return self
                            .error(format!("`{}` is not an array of tables", path.join(".")));
                    }
                }
                // Tables under an earlier element are not this one's.
                made.retain(|key, _| !(key.len() > path.len() && key.starts_with(&path)));
                made.insert(path.clone(), Made::Header);
                current = path;
            } else if self.eat(b'[') {
                self.blank();
                let path = self.key()?;
                self.blank();
                self.expect(b']')?;
                self.line_end()?;
                let (last, parents) = path.split_last().expect("a key has a part");
                let parent = self.walk(&mut root, parents, &mut made, Made::Implicit)?;
                match parent.get(last) {
                    None => {
                        parent.insert(last.clone(), Value::Table(Table::new()));
                    }
                    Some(Value::Table(_)) if made.get(&path) == Some(&Made::Implicit) => {}
                    Some(_) => return self.error(format!("`{}` is defined twice", path.join("."))),
                }
                made.insert(path.clone(), Made::Header);
                current = path;
            } else {
                let table = self.walk(&mut root, &current, &mut made, Made::Implicit)?;
                self.key_value(table, &current, &mut made)?;
                self.line_end()?;
            }
        }
    }

    /// The table at `path` (the last element of an array of tables),
    /// creating missing tables as `how`.
    fn walk<'t>(
        &self,
        root: &'t mut Table,
        path: &[String],
        made: &mut BTreeMap<Vec<String>, Made>,
        how: Made,
    ) -> Result<&'t mut Table, Error> {
        let mut table = root;
        for (i, part) in path.iter().enumerate() {
            let value = table.entry(part.clone()).or_insert_with(|| {
                made.entry(path[..=i].to_vec()).or_insert(how);
                Value::Table(Table::new())
            });
            if made.get(&path[..=i]) == Some(&Made::Inline) {
                return self.error(format!(
                    "inline table `{}` cannot be extended",
                    path[..=i].join(".")
                ));
            }
            table = match value {
                Value::Table(inner) => inner,
                Value::Array(items) => match items.last_mut() {
                    Some(Value::Table(inner)) => inner,
                    _ => return self.error(format!("`{}` is not a table", path[..=i].join("."))),
                },
                _ => return self.error(format!("`{}` is not a table", path[..=i].join("."))),
            };
        }
        Ok(table)
    }

    /// `a.b = value` into `table` (whose path is `base`).
    fn key_value(
        &mut self,
        table: &mut Table,
        base: &[String],
        made: &mut BTreeMap<Vec<String>, Made>,
    ) -> Result<(), Error> {
        let key = self.key()?;
        self.blank();
        self.expect(b'=')?;
        self.blank();
        let value = self.value()?;
        let (last, parents) = key.split_last().expect("a key has a part");
        let mut full: Vec<String> = base.to_vec();
        let mut target = table;
        for part in parents {
            full.push(part.clone());
            let entry = target.entry(part.clone()).or_insert_with(|| {
                made.insert(full.clone(), Made::Implicit);
                Value::Table(Table::new())
            });
            if made.get(&full).is_some_and(|how| *how != Made::Implicit) {
                return self.error(format!("`{}` is defined twice", full.join(".")));
            }
            target = match entry {
                Value::Table(inner) => inner,
                _ => return self.error(format!("`{}` is not a table", full.join("."))),
            };
        }
        full.push(last.clone());
        if target.contains_key(last) {
            return self.error(format!("`{}` is defined twice", full.join(".")));
        }
        if matches!(value, Value::Table(_)) {
            made.insert(full, Made::Inline);
        }
        target.insert(last.clone(), value);
        Ok(())
    }

    /// A dotted key: its parts.
    fn key(&mut self) -> Result<Vec<String>, Error> {
        let mut parts = Vec::new();
        loop {
            self.blank();
            let part = match self.peek() {
                Some(b'"') => {
                    if self.starts("\"\"\"") {
                        return self.error("a key cannot be a multi-line string");
                    }
                    self.basic_string()?
                }
                Some(b'\'') => {
                    if self.starts("'''") {
                        return self.error("a key cannot be a multi-line string");
                    }
                    self.literal_string()?
                }
                _ => {
                    let start = self.pos;
                    while matches!(
                        self.peek(),
                        Some(b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-')
                    ) {
                        self.pos += 1;
                    }
                    if start == self.pos {
                        return self.error("expected a key");
                    }
                    self.src[start..self.pos].to_owned()
                }
            };
            parts.push(part);
            self.blank();
            if !self.eat(b'.') {
                return Ok(parts);
            }
        }
    }

    fn value(&mut self) -> Result<Value, Error> {
        match self.peek() {
            Some(b'"') if self.starts("\"\"\"") => self.multiline_basic().map(Value::String),
            Some(b'"') => self.basic_string().map(Value::String),
            Some(b'\'') if self.starts("'''") => self.multiline_literal().map(Value::String),
            Some(b'\'') => self.literal_string().map(Value::String),
            Some(b'[') => self.array(),
            Some(b'{') => self.inline_table(),
            Some(b't') if self.starts("true") => {
                self.pos += 4;
                Ok(Value::Boolean(true))
            }
            Some(b'f') if self.starts("false") => {
                self.pos += 5;
                Ok(Value::Boolean(false))
            }
            Some(_) => self.scalar(),
            None => self.error("expected a value"),
        }
    }

    fn array(&mut self) -> Result<Value, Error> {
        self.expect(b'[')?;
        let mut items = Vec::new();
        loop {
            self.space()?;
            if self.eat(b']') {
                return Ok(Value::Array(items));
            }
            items.push(self.value()?);
            self.space()?;
            if self.eat(b']') {
                return Ok(Value::Array(items));
            }
            self.expect(b',')?;
        }
    }

    fn inline_table(&mut self) -> Result<Value, Error> {
        self.expect(b'{')?;
        let mut table = Table::new();
        let mut made = BTreeMap::new();
        // TOML 1.1 allows newlines and a trailing comma in inline tables.
        self.space()?;
        if self.eat(b'}') {
            return Ok(Value::Table(table));
        }
        loop {
            self.space()?;
            if self.eat(b'}') {
                return Ok(Value::Table(table));
            }
            self.key_value(&mut table, &[], &mut made)?;
            self.space()?;
            if self.eat(b'}') {
                return Ok(Value::Table(table));
            }
            self.expect(b',')?;
        }
    }

    /// A number, a date/time, `inf` or `nan`.
    fn scalar(&mut self) -> Result<Value, Error> {
        let start = self.pos;
        while let Some(b) = self.peek() {
            let date_space = b == b' '
                && self.pos > start
                && self.src[start..self.pos].len() == 10
                && self.src.as_bytes()[start + 4] == b'-'
                && matches!(self.text.get(self.pos + 1), Some(b'0'..=b'9'));
            if b.is_ascii_alphanumeric()
                || matches!(b, b'+' | b'-' | b'_' | b'.' | b':')
                || date_space
            {
                self.pos += 1;
            } else {
                break;
            }
        }
        let raw = &self.src[start..self.pos];
        if raw.is_empty() {
            return self.error("expected a value");
        }
        if let Some(value) = number(raw) {
            return Ok(value);
        }
        if is_datetime(raw) {
            return Ok(Value::Datetime(Datetime(raw.to_owned())));
        }
        self.pos = start;
        self.error(format!("invalid value `{raw}`"))
    }

    fn basic_string(&mut self) -> Result<String, Error> {
        self.expect(b'"')?;
        let mut out = String::new();
        loop {
            match self.peek() {
                None | Some(b'\n') => return self.error("unterminated string"),
                Some(b'"') => {
                    self.pos += 1;
                    return Ok(out);
                }
                Some(b'\\') => self.escape(&mut out)?,
                Some(b) if (b < 0x20 && b != b'\t') || b == 0x7f => {
                    return self.error("control character in a string");
                }
                Some(_) => self.push_char(&mut out),
            }
        }
    }

    fn multiline_basic(&mut self) -> Result<String, Error> {
        self.pos += 3;
        self.newline();
        let mut out = String::new();
        loop {
            if self.starts("\"\"\"") {
                // Up to two quotes may close the content: `""""` is `"` + end.
                let mut quotes = 3;
                while self.text.get(self.pos + quotes) == Some(&b'"') && quotes < 5 {
                    quotes += 1;
                }
                out.extend(std::iter::repeat_n('"', quotes - 3));
                self.pos += quotes;
                return Ok(out);
            }
            match self.peek() {
                None => return self.error("unterminated string"),
                Some(b'\\') => {
                    // A line-ending backslash trims the newline and the
                    // whitespace after it.
                    let mut ahead = self.pos + 1;
                    while matches!(self.text.get(ahead), Some(b' ' | b'\t')) {
                        ahead += 1;
                    }
                    if matches!(self.text.get(ahead), Some(b'\n' | b'\r')) {
                        self.pos = ahead;
                        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
                            self.pos += 1;
                        }
                    } else {
                        self.escape(&mut out)?;
                    }
                }
                Some(b'\r') if self.starts("\r\n") => {
                    out.push('\n');
                    self.pos += 2;
                }
                Some(b'\n') => {
                    out.push('\n');
                    self.pos += 1;
                }
                Some(b) if (b < 0x20 && b != b'\t') || b == 0x7f => {
                    return self.error("control character in a string");
                }
                Some(_) => self.push_char(&mut out),
            }
        }
    }

    fn literal_string(&mut self) -> Result<String, Error> {
        self.expect(b'\'')?;
        let start = self.pos;
        loop {
            match self.peek() {
                None | Some(b'\n') => return self.error("unterminated string"),
                Some(b'\'') => {
                    let text = self.src[start..self.pos].to_owned();
                    self.pos += 1;
                    return Ok(text);
                }
                Some(b) if (b < 0x20 && b != b'\t') || b == 0x7f => {
                    return self.error("control character in a string");
                }
                Some(_) => self.pos += 1,
            }
        }
    }

    fn multiline_literal(&mut self) -> Result<String, Error> {
        self.pos += 3;
        self.newline();
        let mut out = String::new();
        loop {
            if self.starts("'''") {
                let mut quotes = 3;
                while self.text.get(self.pos + quotes) == Some(&b'\'') && quotes < 5 {
                    quotes += 1;
                }
                out.extend(std::iter::repeat_n('\'', quotes - 3));
                self.pos += quotes;
                return Ok(out);
            }
            match self.peek() {
                None => return self.error("unterminated string"),
                Some(b'\r') if self.starts("\r\n") => {
                    out.push('\n');
                    self.pos += 2;
                }
                Some(_) => self.push_char(&mut out),
            }
        }
    }

    fn push_char(&mut self, out: &mut String) {
        let c = self.src[self.pos..].chars().next().expect("a character");
        out.push(c);
        self.pos += c.len_utf8();
    }

    fn escape(&mut self, out: &mut String) -> Result<(), Error> {
        self.pos += 1;
        let c = match self.peek() {
            Some(b'b') => '\u{8}',
            Some(b't') => '\t',
            Some(b'n') => '\n',
            Some(b'f') => '\u{c}',
            Some(b'r') => '\r',
            Some(b'e') => '\u{1b}',
            Some(b'"') => '"',
            Some(b'\\') => '\\',
            Some(kind @ (b'x' | b'u' | b'U')) => {
                let len = match kind {
                    b'x' => 2,
                    b'u' => 4,
                    _ => 8,
                };
                let digits = self.src.get(self.pos + 1..self.pos + 1 + len).unwrap_or("");
                let Some(c) = u32::from_str_radix(digits, 16)
                    .ok()
                    .filter(|_| {
                        digits.len() == len && digits.bytes().all(|b| b.is_ascii_hexdigit())
                    })
                    .and_then(char::from_u32)
                else {
                    return self.error("invalid unicode escape");
                };
                self.pos += len;
                c
            }
            _ => return self.error("invalid escape"),
        };
        out.push(c);
        self.pos += 1;
        Ok(())
    }
}

fn number(raw: &str) -> Option<Value> {
    let (sign, digits) = match raw.as_bytes().first()? {
        b'+' => (1, &raw[1..]),
        b'-' => (-1, &raw[1..]),
        _ => (1, raw),
    };
    match digits {
        "inf" => return Some(Value::Float(f64::INFINITY * f64::from(sign))),
        "nan" => return Some(Value::Float(if sign < 0 { -f64::NAN } else { f64::NAN })),
        _ => {}
    }
    for (prefix, radix) in [("0x", 16), ("0o", 8), ("0b", 2)] {
        if let Some(rest) = raw.strip_prefix(prefix) {
            return underscored(rest)
                .and_then(|clean| i64::from_str_radix(&clean, radix).ok())
                .map(Value::Integer);
        }
    }
    let clean = underscored(digits)?;
    if !clean.bytes().next()?.is_ascii_digit() {
        return None;
    }
    let int_part = clean.split(['.', 'e', 'E']).next().unwrap_or("");
    if int_part.len() > 1 && int_part.starts_with('0') {
        return None;
    }
    if clean.bytes().all(|b| b.is_ascii_digit()) {
        let text = if sign < 0 { format!("-{clean}") } else { clean };
        return text.parse().ok().map(Value::Integer);
    }
    // A float: digits, an optional fraction with digits, an optional exponent.
    let valid = {
        let (mantissa, exponent) = match clean.find(['e', 'E']) {
            Some(at) => (&clean[..at], Some(&clean[at + 1..])),
            None => (clean.as_str(), None),
        };
        let mantissa_ok = match mantissa.split_once('.') {
            Some((a, b)) => !a.is_empty() && !b.is_empty() && b.bytes().all(|c| c.is_ascii_digit()),
            None => exponent.is_some(),
        };
        let exponent_ok = exponent.is_none_or(|e| {
            let e = e.strip_prefix(['+', '-']).unwrap_or(e);
            !e.is_empty() && e.bytes().all(|c| c.is_ascii_digit())
        });
        mantissa_ok && exponent_ok
    };
    if !valid {
        return None;
    }
    clean
        .parse::<f64>()
        .ok()
        .map(|value| Value::Float(value * f64::from(sign)))
}

/// Digits with single underscores between them, without the underscores.
fn underscored(text: &str) -> Option<String> {
    if text.is_empty() || text.starts_with('_') || text.ends_with('_') || text.contains("__") {
        return None;
    }
    let bytes = text.as_bytes();
    for (i, b) in bytes.iter().enumerate() {
        if *b == b'_'
            && !(bytes[i - 1].is_ascii_alphanumeric() && bytes[i + 1].is_ascii_alphanumeric())
        {
            return None;
        }
    }
    Some(text.replace('_', ""))
}

/// `1979-05-27`, `07:32:00`, `1979-05-27T07:32:00.5-07:00` and the like.
fn is_datetime(raw: &str) -> bool {
    let b = raw.as_bytes();
    let date = b.len() >= 10
        && b[..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[7] == b'-'
        && b[8..10].iter().all(u8::is_ascii_digit);
    let time = |t: &[u8]| {
        t.len() >= 5
            && t[..2].iter().all(u8::is_ascii_digit)
            && t[2] == b':'
            && t[3..5].iter().all(u8::is_ascii_digit)
            && t[5..]
                .iter()
                .all(|c| c.is_ascii_digit() || matches!(c, b':' | b'.' | b'Z' | b'z' | b'+' | b'-'))
    };
    if date {
        b.len() == 10 || (matches!(b[10], b'T' | b't' | b' ') && time(&b[11..]))
    } else {
        time(b)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(text: &str) -> Value {
        Value::String(text.to_owned())
    }

    #[test]
    fn cargo_manifest() {
        let table = parse(
            r#"
# A manifest.
[package]
name = "app"   # trailing comment
version = "0.1.0"
edition = '2021'
description = """
two \
  lines"""
build = "build.rs"

[dependencies]
serde = { version = "1", features = ["derive"], default-features = false }
lib = { path = "../lib" }
shared.workspace = true
"quoted.name" = "1"

[target.'cfg(unix)'.dependencies]
libc = "0.2"

[[bin]]
name = "a"
path = "src/a.rs"

[[bin]]
name = "b"

[profile.release]
lto = true
opt-level = 3
x = [
  1, # one
  2,
]
"#,
        )
        .unwrap();
        let package = table["package"].as_table().unwrap();
        assert_eq!(package["name"], s("app"));
        assert_eq!(package["edition"], s("2021"));
        assert_eq!(package["description"], s("two lines"));
        let deps = table["dependencies"].as_table().unwrap();
        assert_eq!(deps["lib"].get("path"), Some(&s("../lib")));
        assert_eq!(
            deps["shared"].get("workspace").and_then(Value::as_bool),
            Some(true)
        );
        assert_eq!(deps["quoted.name"], s("1"));
        assert_eq!(
            deps["serde"].get("features"),
            Some(&Value::Array(vec![s("derive")]))
        );
        let target = table["target"].get("cfg(unix)").unwrap();
        assert_eq!(
            target.get("dependencies").unwrap().get("libc"),
            Some(&s("0.2"))
        );
        let bins = table["bin"].as_array().unwrap();
        assert_eq!(bins.len(), 2);
        assert_eq!(bins[0].get("path"), Some(&s("src/a.rs")));
        assert_eq!(bins[1].get("name"), Some(&s("b")));
        let release = table["profile"].get("release").unwrap();
        assert_eq!(release.get("opt-level"), Some(&Value::Integer(3)));
        assert_eq!(
            release.get("x"),
            Some(&Value::Array(vec![Value::Integer(1), Value::Integer(2)]))
        );
    }

    /// The `toml` crate's `Debug`, which lock digests hash.
    #[test]
    fn debug_matches_the_toml_crate() {
        let table = parse(
            "version = 4\n\n[[package]]\nname = \"a\"\nversion = \"0.1.0\"\ndependencies = [\"b\", \"c 1.0\"]\nf = 1.5\nyes = true\n",
        )
        .unwrap();
        assert_eq!(
            format!("{table:?}"),
            r#"{"package": Array([Table({"dependencies": Array([String("b"), String("c 1.0")]), "f": Float(1.5), "name": String("a"), "version": String("0.1.0"), "yes": Boolean(true)})]), "version": Integer(4)}"#
        );
    }

    #[test]
    fn strings_and_numbers() {
        let table = parse(
            r#"
a = "tab\there \u00e9 \"q\" \\"
b = 'C:\path'
c = '''
raw ""
'''
d = 0xff
e = -1_000
f = 6.02e23
g = -inf
h = 1979-05-27T07:32:00Z
i = 1979-05-27
j = 1979-05-27 07:32:00
k = """""quoted"""""
l = {}
"#,
        )
        .unwrap();
        assert_eq!(table["a"], s("tab\there \u{e9} \"q\" \\"));
        assert_eq!(table["b"], s("C:\\path"));
        assert_eq!(table["c"], s("raw \"\"\n"));
        assert_eq!(table["d"], Value::Integer(255));
        assert_eq!(table["e"], Value::Integer(-1000));
        assert_eq!(table["f"], Value::Float(6.02e23));
        assert_eq!(table["g"], Value::Float(f64::NEG_INFINITY));
        assert!(matches!(table["h"], Value::Datetime(_)));
        assert!(matches!(table["i"], Value::Datetime(_)));
        assert_eq!(format!("{:?}", table["j"]), "Datetime(1979-05-27 07:32:00)");
        assert_eq!(table["k"], s("\"\"quoted\"\""));
        assert_eq!(table["l"], Value::Table(Table::new()));
    }

    #[test]
    fn invalid_documents_are_errors() {
        for text in [
            "a = 1\na = 2",
            "[a]\n[a]",
            "a = ",
            "a = \"open",
            "a = 01",
            "a = 1 b = 2",
            "[a\nb = 1",
            "a = { b = 1 }\n[a]\nc = 1",
            "a = [1, 2",
            "a = nope",
        ] {
            assert!(parse(text).is_err(), "{text:?} parsed");
        }
        assert!(parse("[a.b]\nx = 1\n[a]\ny = 2").is_ok());
        assert!(parse("[[p]]\n[p.q]\nx = 1\n[[p]]\n[p.q]\nx = 2").is_ok());
    }
}
