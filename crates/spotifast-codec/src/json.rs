//! RFC 8259 JSON parser and serializer.
//!
//! The parser is strict (no comments, no trailing commas, no single quotes),
//! decodes `\uXXXX` escapes including UTF-16 surrogate pairs and enforces a
//! nesting depth cap of [`MAX_DEPTH`] to protect against stack-overflow DoS.

use crate::CodecError;

/// Maximum nesting depth accepted by [`parse`].
pub const MAX_DEPTH: usize = 128;

/// A parsed JSON value.
///
/// Objects keep their key order and may contain duplicate keys, matching the
/// wire order of the source document.
#[derive(Debug, Clone, PartialEq)]
pub enum JsonValue {
    /// `null`
    Null,
    /// `true` / `false`
    Bool(bool),
    /// A JSON number (always stored as `f64`).
    Number(f64),
    /// A JSON string.
    String(String),
    /// A JSON array.
    Array(Vec<JsonValue>),
    /// A JSON object as ordered key/value pairs.
    Object(Vec<(String, JsonValue)>),
}

impl JsonValue {
    /// Looks up a member of an object.
    pub fn get(&self, key: &str) -> Option<&JsonValue> {
        match self {
            JsonValue::Object(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// Returns the string contents, if this is a string.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            JsonValue::String(s) => Some(s),
            _ => None,
        }
    }

    /// Returns the numeric value, if this is a number.
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            JsonValue::Number(n) => Some(*n),
            _ => None,
        }
    }

    /// Returns the value as `i64` if it is a number with an exact integral value.
    pub fn as_i64(&self) -> Option<i64> {
        let n = self.as_f64()?;
        if n.is_finite() && n.fract() == 0.0 && n >= i64::MIN as f64 && n <= i64::MAX as f64 {
            Some(n as i64)
        } else {
            None
        }
    }

    /// Returns the value as `u64` if it is a non-negative number with an exact
    /// integral value.
    pub fn as_u64(&self) -> Option<u64> {
        let n = self.as_f64()?;
        if n.is_finite() && n.fract() == 0.0 && n >= 0.0 && n <= u64::MAX as f64 {
            Some(n as u64)
        } else {
            None
        }
    }

    /// Returns the boolean, if this is a boolean.
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            JsonValue::Bool(b) => Some(*b),
            _ => None,
        }
    }

    /// Returns the array slice, if this is an array.
    pub fn as_array(&self) -> Option<&Vec<JsonValue>> {
        match self {
            JsonValue::Array(items) => Some(items),
            _ => None,
        }
    }

    /// Returns the object entries, if this is an object.
    pub fn as_object(&self) -> Option<&Vec<(String, JsonValue)>> {
        match self {
            JsonValue::Object(entries) => Some(entries),
            _ => None,
        }
    }

    /// Returns the element at `idx`, if this is an array with enough elements.
    pub fn index(&self, idx: usize) -> Option<&JsonValue> {
        match self {
            JsonValue::Array(items) => items.get(idx),
            _ => None,
        }
    }
}

/// Parses a complete JSON document.
///
/// # Errors
///
/// Returns [`CodecError::Json`] for malformed input and
/// [`CodecError::LimitExceeded`] when the nesting depth exceeds [`MAX_DEPTH`].
pub fn parse(input: &str) -> Result<JsonValue, CodecError> {
    let mut parser = Parser {
        input: input.as_bytes(),
        pos: 0,
        depth: 0,
    };
    parser.skip_ws();
    let value = parser.parse_value()?;
    parser.skip_ws();
    if parser.pos != parser.input.len() {
        return parser.error("trailing characters after JSON value");
    }
    Ok(value)
}

/// Serializes a value as compact JSON.
///
/// Non-finite numbers (`NaN`, `±inf`) cannot be represented in JSON and are
/// serialized as `null`.
pub fn stringify(val: &JsonValue) -> String {
    let mut out = String::new();
    write_value(val, &mut out);
    out
}

fn write_value(val: &JsonValue, out: &mut String) {
    match val {
        JsonValue::Null => out.push_str("null"),
        JsonValue::Bool(true) => out.push_str("true"),
        JsonValue::Bool(false) => out.push_str("false"),
        JsonValue::Number(n) => {
            if n.is_finite() {
                out.push_str(&format!("{n}"));
            } else {
                out.push_str("null");
            }
        }
        JsonValue::String(s) => write_string(s, out),
        JsonValue::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_value(item, out);
            }
            out.push(']');
        }
        JsonValue::Object(entries) => {
            out.push('{');
            for (i, (key, value)) in entries.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_string(key, out);
                out.push(':');
                write_value(value, out);
            }
            out.push('}');
        }
    }
}

fn write_string(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

struct Parser<'a> {
    input: &'a [u8],
    pos: usize,
    depth: usize,
}

impl Parser<'_> {
    fn error<T>(&self, msg: &str) -> Result<T, CodecError> {
        Err(CodecError::Json(format!("{msg} at byte {}", self.pos)))
    }

    fn peek(&self) -> Option<u8> {
        self.input.get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<u8> {
        let byte = self.peek()?;
        self.pos += 1;
        Some(byte)
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn expect_literal(&mut self, literal: &[u8]) -> Result<(), CodecError> {
        if self.input.len() - self.pos >= literal.len()
            && &self.input[self.pos..self.pos + literal.len()] == literal
        {
            self.pos += literal.len();
            Ok(())
        } else {
            self.error("invalid literal")
        }
    }

    fn parse_value(&mut self) -> Result<JsonValue, CodecError> {
        self.skip_ws();
        match self.peek() {
            Some(b'{') => self.parse_object(),
            Some(b'[') => self.parse_array(),
            Some(b'"') => self.parse_string().map(JsonValue::String),
            Some(b't') => {
                self.expect_literal(b"true")?;
                Ok(JsonValue::Bool(true))
            }
            Some(b'f') => {
                self.expect_literal(b"false")?;
                Ok(JsonValue::Bool(false))
            }
            Some(b'n') => {
                self.expect_literal(b"null")?;
                Ok(JsonValue::Null)
            }
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            Some(_) => self.error("unexpected character"),
            None => self.error("unexpected end of input"),
        }
    }

    fn enter(&mut self) -> Result<(), CodecError> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(CodecError::LimitExceeded(format!(
                "JSON nesting depth exceeds {MAX_DEPTH}"
            )));
        }
        Ok(())
    }

    fn parse_array(&mut self) -> Result<JsonValue, CodecError> {
        self.bump(); // '['
        self.enter()?;
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.bump();
            self.depth -= 1;
            return Ok(JsonValue::Array(items));
        }
        loop {
            let value = self.parse_value()?;
            items.push(value);
            self.skip_ws();
            match self.bump() {
                Some(b',') => continue,
                Some(b']') => break,
                _ => return self.error("expected ',' or ']'"),
            }
        }
        self.depth -= 1;
        Ok(JsonValue::Array(items))
    }

    fn parse_object(&mut self) -> Result<JsonValue, CodecError> {
        self.bump(); // '{'
        self.enter()?;
        let mut entries = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.bump();
            self.depth -= 1;
            return Ok(JsonValue::Object(entries));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return self.error("expected string key");
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.bump() != Some(b':') {
                return self.error("expected ':'");
            }
            let value = self.parse_value()?;
            entries.push((key, value));
            self.skip_ws();
            match self.bump() {
                Some(b',') => continue,
                Some(b'}') => break,
                _ => return self.error("expected ',' or '}'"),
            }
        }
        self.depth -= 1;
        Ok(JsonValue::Object(entries))
    }

    fn parse_number(&mut self) -> Result<JsonValue, CodecError> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return self.error("invalid number"),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return self.error("invalid number fraction");
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return self.error("invalid number exponent");
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        // The slice only contains ASCII digits and number punctuation.
        let text = std::str::from_utf8(&self.input[start..self.pos])
            .map_err(|_| CodecError::Json("invalid number encoding".into()))?;
        let number = text
            .parse::<f64>()
            .map_err(|_| CodecError::Json(format!("invalid number {text:?}")))?;
        Ok(JsonValue::Number(number))
    }

    fn parse_string(&mut self) -> Result<String, CodecError> {
        self.bump(); // '"'
        let mut out: Vec<u8> = Vec::new();
        loop {
            let byte = match self.bump() {
                Some(b) => b,
                None => return self.error("unterminated string"),
            };
            match byte {
                b'"' => break,
                b'\\' => self.parse_escape(&mut out)?,
                0x00..=0x1f => return self.error("control character in string"),
                other => out.push(other),
            }
        }
        String::from_utf8(out).map_err(|_| CodecError::Json("invalid UTF-8 in string".into()))
    }

    fn parse_escape(&mut self, out: &mut Vec<u8>) -> Result<(), CodecError> {
        let esc = match self.bump() {
            Some(b) => b,
            None => return self.error("unterminated escape"),
        };
        match esc {
            b'"' => out.push(b'"'),
            b'\\' => out.push(b'\\'),
            b'/' => out.push(b'/'),
            b'b' => out.push(0x08),
            b'f' => out.push(0x0c),
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b't' => out.push(b'\t'),
            b'u' => {
                let high = self.parse_hex4()?;
                let code_point = if (0xd800..=0xdbff).contains(&high) {
                    if self.bump() != Some(b'\\') || self.bump() != Some(b'u') {
                        return self.error("unpaired high surrogate");
                    }
                    let low = self.parse_hex4()?;
                    if !(0xdc00..=0xdfff).contains(&low) {
                        return self.error("invalid low surrogate");
                    }
                    0x1_0000 + ((u32::from(high) - 0xd800) << 10) + (u32::from(low) - 0xdc00)
                } else if (0xdc00..=0xdfff).contains(&high) {
                    return self.error("unpaired low surrogate");
                } else {
                    u32::from(high)
                };
                let ch = char::from_u32(code_point)
                    .ok_or_else(|| CodecError::Json("invalid code point".into()))?;
                let mut buf = [0u8; 4];
                out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
            }
            _ => return self.error("invalid escape sequence"),
        }
        Ok(())
    }

    fn parse_hex4(&mut self) -> Result<u16, CodecError> {
        let mut value = 0u16;
        for _ in 0..4 {
            let digit = match self.bump() {
                Some(b @ b'0'..=b'9') => b - b'0',
                Some(b @ b'a'..=b'f') => b - b'a' + 10,
                Some(b @ b'A'..=b'F') => b - b'A' + 10,
                Some(_) => return self.error("invalid \\u escape"),
                None => return self.error("truncated \\u escape"),
            };
            value = (value << 4) | u16::from(digit);
        }
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unwrap_ok(r: Result<JsonValue, CodecError>) -> JsonValue {
        match r {
            Ok(v) => v,
            Err(e) => panic!("expected ok, got {e}"),
        }
    }

    #[test]
    fn parses_scalars() {
        assert_eq!(unwrap_ok(parse("null")), JsonValue::Null);
        assert_eq!(unwrap_ok(parse("true")), JsonValue::Bool(true));
        assert_eq!(unwrap_ok(parse("false")), JsonValue::Bool(false));
        assert_eq!(unwrap_ok(parse("0")), JsonValue::Number(0.0));
        assert_eq!(unwrap_ok(parse("-12.5e2")), JsonValue::Number(-1250.0));
        assert_eq!(
            unwrap_ok(parse("\"hello\"")),
            JsonValue::String("hello".into())
        );
    }

    #[test]
    fn parses_nested_document() {
        let doc = r#"{"a": [1, 2, {"b": null}], "c": true, "d": "x"}"#;
        let value = unwrap_ok(parse(doc));
        assert_eq!(value.get("c").and_then(JsonValue::as_bool), Some(true));
        assert_eq!(value.get("d").and_then(JsonValue::as_str), Some("x"));
        let arr = value.get("a").and_then(JsonValue::as_array).unwrap();
        assert_eq!(arr.len(), 3);
        assert_eq!(arr[0].as_i64(), Some(1));
        assert_eq!(arr[1].as_u64(), Some(2));
        assert!(arr[2].get("b").unwrap() == &JsonValue::Null);
        assert_eq!(value.index(0), None);
    }

    #[test]
    fn parses_string_escapes() {
        let value = unwrap_ok(parse(r#""a\"b\\c\/d\b\f\n\r\t""#));
        assert_eq!(value.as_str(), Some("a\"b\\c/d\u{8}\u{c}\n\r\t"));
    }

    #[test]
    fn parses_unicode_escapes_and_surrogates() {
        assert_eq!(unwrap_ok(parse(r#""\u00e9""#)).as_str(), Some("é"),);
        // U+1F600 grinning face encoded as a surrogate pair.
        assert_eq!(unwrap_ok(parse(r#""\ud83d\ude00""#)).as_str(), Some("😀"),);
        // Raw multi-byte UTF-8 passes through untouched.
        assert_eq!(unwrap_ok(parse("\"héllo\"")).as_str(), Some("héllo"));
    }

    #[test]
    fn rejects_invalid_documents() {
        for bad in [
            "",
            "{",
            "[1,]",
            "{\"a\":}",
            "tru",
            "01",
            "1.",
            "\"unterminated",
            "\"\\q\"",
            "\"\\ud800\"",
            "\"\\udc00\"",
            "{\"a\":1}trailing",
            "nul",
        ] {
            assert!(parse(bad).is_err(), "expected error for {bad:?}");
        }
    }

    #[test]
    fn rejects_control_characters_in_strings() {
        assert!(parse("\"a\nb\"").is_err());
    }

    #[test]
    fn enforces_depth_limit() {
        let ok = format!("{}{}", "[".repeat(MAX_DEPTH), "]".repeat(MAX_DEPTH));
        assert!(parse(&ok).is_ok());
        let too_deep = format!("{}{}", "[".repeat(MAX_DEPTH + 1), "]".repeat(MAX_DEPTH + 1));
        assert!(matches!(
            parse(&too_deep),
            Err(CodecError::LimitExceeded(_))
        ));
    }

    #[test]
    fn stringify_roundtrips() {
        let doc = r#"{"a":[1,2,{"b":null}],"c":true,"d":"x","e":-1.25}"#;
        let value = unwrap_ok(parse(doc));
        let text = stringify(&value);
        assert_eq!(unwrap_ok(parse(&text)), value);
        assert_eq!(stringify(&JsonValue::Number(1.0)), "1");
        assert_eq!(stringify(&JsonValue::Number(f64::NAN)), "null");
    }

    #[test]
    fn stringify_escapes_control_characters() {
        let value = JsonValue::String("a\"b\\c\n\t\u{1}".into());
        assert_eq!(stringify(&value), r#""a\"b\\c\n\t\u0001""#);
    }

    #[test]
    fn accessors_return_none_for_wrong_types() {
        let value = JsonValue::Bool(true);
        assert_eq!(value.as_str(), None);
        assert_eq!(value.as_f64(), None);
        assert_eq!(value.as_i64(), None);
        assert_eq!(value.as_u64(), None);
        assert_eq!(value.as_array(), None);
        assert_eq!(value.as_object(), None);
        assert_eq!(value.get("x"), None);
        assert_eq!(value.index(0), None);
        assert_eq!(JsonValue::Number(3.5).as_i64(), None);
        assert_eq!(JsonValue::Number(-1.0).as_u64(), None);
    }
}
