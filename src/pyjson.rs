//! Python-compatible JSON / `repr` rendering, so hashes and metadata files are byte-identical to the
//! ones the original Python tooling produced (`json.dumps` separators, `ensure_ascii`, float `repr`).

use serde_json::Value;

/// Python `repr(float)`.
pub fn float_repr(x: f64) -> String {
    if x.is_nan() {
        return "NaN".into();
    }
    if x.is_infinite() {
        return if x > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    if x == 0.0 {
        return if x.is_sign_negative() { "-0.0" } else { "0.0" }.into();
    }
    let s = format!("{:e}", x.abs());
    let (mant, exp) = s.split_once('e').unwrap();
    let exp: i32 = exp.parse().unwrap();
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    let decpt = exp + 1;
    let sign = if x < 0.0 { "-" } else { "" };
    let body = if !(-3..=16).contains(&decpt) {
        let rest = &digits[1..];
        let m = if rest.is_empty() {
            digits[..1].to_string()
        } else {
            format!("{}.{}", &digits[..1], rest)
        };
        format!("{m}e{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs())
    } else if decpt <= 0 {
        format!("0.{}{}", "0".repeat((-decpt) as usize), digits)
    } else if decpt as usize >= digits.len() {
        format!("{}{}.0", digits, "0".repeat(decpt as usize - digits.len()))
    } else {
        format!(
            "{}.{}",
            &digits[..decpt as usize],
            &digits[decpt as usize..]
        )
    };
    format!("{sign}{body}")
}

fn escape_str(s: &str, ensure_ascii: bool, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c if ensure_ascii && (c as u32) > 0x7e => {
                let mut b = [0u16; 2];
                for u in c.encode_utf16(&mut b) {
                    out.push_str(&format!("\\u{u:04x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

#[derive(Clone, Copy)]
pub struct Opts {
    pub indent: Option<usize>,
    pub sort_keys: bool,
    pub ensure_ascii: bool,
}

pub fn dumps(v: &Value, o: Opts) -> String {
    let mut out = String::new();
    write(v, o, 0, &mut out);
    out
}

fn number(n: &serde_json::Number) -> String {
    if let Some(i) = n.as_i64() {
        i.to_string()
    } else if let Some(u) = n.as_u64() {
        u.to_string()
    } else {
        float_repr(n.as_f64().unwrap_or(f64::NAN))
    }
}

fn write(v: &Value, o: Opts, depth: usize, out: &mut String) {
    let nl = |out: &mut String, d: usize| {
        if let Some(n) = o.indent {
            out.push('\n');
            out.push_str(&" ".repeat(n * d));
        }
    };
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&number(n)),
        Value::String(s) => escape_str(s, o.ensure_ascii, out),
        Value::Array(a) => {
            if a.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push_str(if o.indent.is_some() { "," } else { ", " });
                }
                nl(out, depth + 1);
                write(x, o, depth + 1, out);
            }
            nl(out, depth);
            out.push(']');
        }
        Value::Object(m) => {
            if m.is_empty() {
                out.push_str("{}");
                return;
            }
            let mut entries: Vec<_> = m.iter().collect();
            if o.sort_keys {
                entries.sort_by(|a, b| a.0.cmp(b.0));
            }
            out.push('{');
            for (i, (k, x)) in entries.into_iter().enumerate() {
                if i > 0 {
                    out.push_str(if o.indent.is_some() { "," } else { ", " });
                }
                nl(out, depth + 1);
                escape_str(k, o.ensure_ascii, out);
                out.push_str(": ");
                write(x, o, depth + 1, out);
            }
            nl(out, depth);
            out.push('}');
        }
    }
}

/// Python `repr(str)`.
pub fn str_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::new();
    out.push(quote);
    for c in s.chars() {
        match c {
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32))
            }
            c if (0x80..0xa0).contains(&(c as u32)) => {
                out.push_str(&format!("\\x{:02x}", c as u32))
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// Python `str(obj)` of a JSON-decoded value (lists/dicts use Python's repr syntax).
pub fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => py_repr(other),
    }
}

pub fn py_repr(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(b) => if *b { "True" } else { "False" }.into(),
        Value::Number(n) => number(n),
        Value::String(s) => str_repr(s),
        Value::Array(a) => format!("[{}]", a.iter().map(py_repr).collect::<Vec<_>>().join(", ")),
        Value::Object(m) => format!(
            "{{{}}}",
            m.iter()
                .map(|(k, x)| format!("{}: {}", str_repr(k), py_repr(x)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// A value as Python's `json.loads` returns it. Unlike `serde_json::Value` it keeps NaN/Infinity floats and ints of
/// any size (as their decimal digits), and dicts keep Python's duplicate-key rule (last value, first position).
#[derive(Debug, Clone, PartialEq)]
pub enum PyValue {
    None,
    Bool(bool),
    /// Canonical decimal digits of a Python `int` (`-0` is stored as `0`).
    Int(String),
    Float(f64),
    Str(String),
    List(Vec<PyValue>),
    Dict(PyDict),
}

pub type PyDict = Vec<(String, PyValue)>;

/// `dict.get(key)`.
pub fn dict_get<'a>(d: &'a [(String, PyValue)], key: &str) -> Option<&'a PyValue> {
    d.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

impl PyValue {
    /// Python truthiness.
    pub fn truthy(&self) -> bool {
        match self {
            PyValue::None => false,
            PyValue::Bool(b) => *b,
            PyValue::Int(s) => s != "0",
            PyValue::Float(f) => *f != 0.0,
            PyValue::Str(s) => !s.is_empty(),
            PyValue::List(l) => !l.is_empty(),
            PyValue::Dict(d) => !d.is_empty(),
        }
    }

    /// Lossy conversion for consumers that need `serde_json` (NaN/Infinity and ints beyond f64 become `null`).
    pub fn to_json(&self) -> Value {
        match self {
            PyValue::None => Value::Null,
            PyValue::Bool(b) => Value::Bool(*b),
            PyValue::Int(s) => {
                if let Ok(i) = s.parse::<i64>() {
                    Value::from(i)
                } else if let Ok(u) = s.parse::<u64>() {
                    Value::from(u)
                } else {
                    s.parse::<f64>()
                        .ok()
                        .and_then(serde_json::Number::from_f64)
                        .map_or(Value::Null, Value::Number)
                }
            }
            PyValue::Float(f) => {
                serde_json::Number::from_f64(*f).map_or(Value::Null, Value::Number)
            }
            PyValue::Str(s) => Value::String(s.clone()),
            PyValue::List(l) => Value::Array(l.iter().map(PyValue::to_json).collect()),
            PyValue::Dict(d) => {
                Value::Object(d.iter().map(|(k, v)| (k.clone(), v.to_json())).collect())
            }
        }
    }
}

/// Why `loads` failed, by the Python exception class it raises.
#[derive(Debug, Clone, PartialEq)]
pub enum LoadsError {
    /// `json.JSONDecodeError` (a `ValueError` subclass).
    Decode(String),
    /// Plain `ValueError`: an int literal over Python's 4300-digit `int` string-conversion limit.
    IntTooLong(usize),
    /// `RecursionError`: nesting deeper than Python's default recursion limit allows (approximate).
    Recursion,
}

impl LoadsError {
    pub fn class_name(&self) -> &'static str {
        match self {
            LoadsError::Decode(_) => "JSONDecodeError",
            LoadsError::IntTooLong(_) => "ValueError",
            LoadsError::Recursion => "RecursionError",
        }
    }
}

impl std::fmt::Display for LoadsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LoadsError::Decode(m) => write!(f, "{m}"),
            LoadsError::IntTooLong(n) => write!(
                f,
                "Exceeds the limit (4300 digits) for integer string conversion: value has {n} digits"
            ),
            LoadsError::Recursion => write!(f, "maximum recursion depth exceeded while decoding a JSON document"),
        }
    }
}

impl std::error::Error for LoadsError {}

const INT_MAX_STR_DIGITS: usize = 4300;
const MAX_DEPTH: usize = 990;

struct Scanner<'a> {
    s: &'a [char],
}

type Scan<T> = Result<(T, usize), LoadsError>;

fn dec(msg: &str, pos: usize) -> LoadsError {
    LoadsError::Decode(format!("{msg}: char {pos}"))
}

impl Scanner<'_> {
    fn ws(&self, mut i: usize) -> usize {
        while i < self.s.len() && matches!(self.s[i], ' ' | '\t' | '\n' | '\r') {
            i += 1;
        }
        i
    }

    fn lit(&self, i: usize, word: &str) -> bool {
        let w: Vec<char> = word.chars().collect();
        self.s.len() >= i + w.len() && self.s[i..i + w.len()] == w[..]
    }

    fn value(&self, i: usize, depth: usize) -> Scan<PyValue> {
        let Some(&c) = self.s.get(i) else {
            return Err(dec("Expecting value", i));
        };
        match c {
            '"' => self.string(i + 1).map(|(s, e)| (PyValue::Str(s), e)),
            '{' => self.object(i + 1, depth + 1),
            '[' => self.array(i + 1, depth + 1),
            'n' if self.lit(i, "null") => Ok((PyValue::None, i + 4)),
            't' if self.lit(i, "true") => Ok((PyValue::Bool(true), i + 4)),
            'f' if self.lit(i, "false") => Ok((PyValue::Bool(false), i + 5)),
            'N' if self.lit(i, "NaN") => Ok((PyValue::Float(f64::NAN), i + 3)),
            'I' if self.lit(i, "Infinity") => Ok((PyValue::Float(f64::INFINITY), i + 8)),
            '-' if self.lit(i, "-Infinity") => Ok((PyValue::Float(f64::NEG_INFINITY), i + 9)),
            _ => self.number(i),
        }
    }

    fn number(&self, start: usize) -> Scan<PyValue> {
        let s = self.s;
        let digit = |j: usize| s.get(j).is_some_and(char::is_ascii_digit);
        let mut i = start;
        if s.get(i) == Some(&'-') {
            i += 1;
        }
        match s.get(i) {
            Some('1'..='9') => {
                i += 1;
                while digit(i) {
                    i += 1;
                }
            }
            Some('0') => i += 1,
            _ => return Err(dec("Expecting value", start)),
        }
        let mut is_float = false;
        if s.get(i) == Some(&'.') && digit(i + 1) {
            is_float = true;
            i += 2;
            while digit(i) {
                i += 1;
            }
        }
        if matches!(s.get(i), Some('e' | 'E')) {
            let mut j = i + 1;
            if matches!(s.get(j), Some('+' | '-')) {
                j += 1;
            }
            if digit(j) {
                while digit(j) {
                    j += 1;
                }
                is_float = true;
                i = j;
            }
        }
        let text: String = s[start..i].iter().collect();
        if is_float {
            return Ok((PyValue::Float(text.parse().unwrap_or(f64::NAN)), i));
        }
        let neg = text.starts_with('-');
        let digits = text.trim_start_matches('-');
        if digits.len() > INT_MAX_STR_DIGITS {
            return Err(LoadsError::IntTooLong(digits.len()));
        }
        let canon = if neg && digits != "0" {
            text.clone()
        } else {
            digits.to_string()
        };
        Ok((PyValue::Int(canon), i))
    }

    fn hex4(&self, i: usize) -> Option<u32> {
        if i + 4 > self.s.len() {
            return None;
        }
        let mut v = 0;
        for c in &self.s[i..i + 4] {
            v = v * 16 + c.to_digit(16)?;
        }
        Some(v)
    }

    /// `i` is just after the opening quote.
    fn string(&self, start: usize) -> Scan<String> {
        let s = self.s;
        let mut out = String::new();
        let mut i = start;
        loop {
            let Some(&c) = s.get(i) else {
                return Err(dec("Unterminated string starting at", start - 1));
            };
            match c {
                '"' => return Ok((out, i + 1)),
                '\\' => {
                    let Some(&e) = s.get(i + 1) else {
                        return Err(dec("Unterminated string starting at", start - 1));
                    };
                    i += 2;
                    match e {
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        '/' => out.push('/'),
                        'b' => out.push('\u{8}'),
                        'f' => out.push('\u{c}'),
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        'u' => {
                            let Some(mut cp) = self.hex4(i) else {
                                return Err(dec("Invalid \\uXXXX escape", i - 1));
                            };
                            i += 4;
                            if (0xd800..0xdc00).contains(&cp)
                                && i + 1 < s.len()
                                && s[i] == '\\'
                                && s[i + 1] == 'u'
                            {
                                let Some(lo) = self.hex4(i + 2) else {
                                    return Err(dec("Invalid \\uXXXX escape", i + 1));
                                };
                                if (0xdc00..0xe000).contains(&lo) {
                                    cp = 0x10000 + ((cp - 0xd800) << 10) + (lo - 0xdc00);
                                    i += 6;
                                }
                            }
                            // Python keeps a lone surrogate in the str; Rust strings cannot hold one.
                            out.push(char::from_u32(cp).unwrap_or('\u{fffd}'));
                        }
                        _ => return Err(dec("Invalid \\escape", i - 2)),
                    }
                }
                c if (c as u32) < 0x20 => return Err(dec("Invalid control character at", i)),
                c => {
                    out.push(c);
                    i += 1;
                }
            }
        }
    }

    fn object(&self, i: usize, depth: usize) -> Scan<PyValue> {
        if depth > MAX_DEPTH {
            return Err(LoadsError::Recursion);
        }
        let mut d: PyDict = Vec::new();
        let mut i = self.ws(i);
        if self.s.get(i) == Some(&'}') {
            return Ok((PyValue::Dict(d), i + 1));
        }
        loop {
            if self.s.get(i) != Some(&'"') {
                return Err(dec("Expecting property name enclosed in double quotes", i));
            }
            let (k, e) = self.string(i + 1)?;
            i = self.ws(e);
            if self.s.get(i) != Some(&':') {
                return Err(dec("Expecting ':' delimiter", i));
            }
            i = self.ws(i + 1);
            let (v, e) = self.value(i, depth)?;
            match d.iter_mut().find(|(x, _)| *x == k) {
                Some(slot) => slot.1 = v,
                None => d.push((k, v)),
            }
            i = self.ws(e);
            match self.s.get(i) {
                Some('}') => return Ok((PyValue::Dict(d), i + 1)),
                Some(',') => i = self.ws(i + 1),
                _ => return Err(dec("Expecting ',' delimiter", i)),
            }
        }
    }

    fn array(&self, i: usize, depth: usize) -> Scan<PyValue> {
        if depth > MAX_DEPTH {
            return Err(LoadsError::Recursion);
        }
        let mut a = Vec::new();
        let mut i = self.ws(i);
        if self.s.get(i) == Some(&']') {
            return Ok((PyValue::List(a), i + 1));
        }
        loop {
            let (v, e) = self.value(i, depth)?;
            a.push(v);
            i = self.ws(e);
            match self.s.get(i) {
                Some(']') => return Ok((PyValue::List(a), i + 1)),
                Some(',') => i = self.ws(i + 1),
                _ => return Err(dec("Expecting ',' delimiter", i)),
            }
        }
    }
}

/// Python `json.loads(s)` for a `str` input (default, `strict=True` decoder).
pub fn loads(s: &str) -> Result<PyValue, LoadsError> {
    let chars: Vec<char> = s.chars().collect();
    if chars.first() == Some(&'\u{feff}') {
        return Err(dec("Unexpected UTF-8 BOM (decode using utf-8-sig)", 0));
    }
    let sc = Scanner { s: &chars };
    let (v, end) = sc.value(sc.ws(0), 0)?;
    let end = sc.ws(end);
    if end != chars.len() {
        return Err(dec("Extra data", end));
    }
    Ok(v)
}

/// Python `json.dumps(v, indent=..., ensure_ascii=...)` of a `PyValue` (default `allow_nan=True`).
pub fn dumps_py(v: &PyValue, indent: Option<usize>, ensure_ascii: bool) -> String {
    let mut out = String::new();
    write_py(v, indent, ensure_ascii, 0, &mut out);
    out
}

fn write_py(v: &PyValue, indent: Option<usize>, ascii: bool, depth: usize, out: &mut String) {
    let nl = |out: &mut String, d: usize| {
        if let Some(n) = indent {
            out.push('\n');
            out.push_str(&" ".repeat(n * d));
        }
    };
    let sep = if indent.is_some() { "," } else { ", " };
    match v {
        PyValue::None => out.push_str("null"),
        PyValue::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        PyValue::Int(s) => out.push_str(s),
        PyValue::Float(f) => out.push_str(&float_repr(*f)),
        PyValue::Str(s) => escape_str(s, ascii, out),
        PyValue::List(a) if a.is_empty() => out.push_str("[]"),
        PyValue::List(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push_str(sep);
                }
                nl(out, depth + 1);
                write_py(x, indent, ascii, depth + 1, out);
            }
            nl(out, depth);
            out.push(']');
        }
        PyValue::Dict(m) if m.is_empty() => out.push_str("{}"),
        PyValue::Dict(m) => {
            out.push('{');
            for (i, (k, x)) in m.iter().enumerate() {
                if i > 0 {
                    out.push_str(sep);
                }
                nl(out, depth + 1);
                escape_str(k, ascii, out);
                out.push_str(": ");
                write_py(x, indent, ascii, depth + 1, out);
            }
            nl(out, depth);
            out.push('}');
        }
    }
}
