//! JSON files (`read_json`, `read_ndjson`, `'x.json'`): schema inference
//! at compile time, following DuckDB's rules. The runtime's `JsonReader`
//! reads the values.
//!
//! A file holds a sequence of values (newline-delimited or not) or one
//! array of them. If every value is an object, its keys are the columns
//! (records); otherwise there is one column, `json`. Types: integers are
//! BIGINT (HUGEINT if both negative and non-negative ones occur, or one
//! above 2^63; DOUBLE beyond 2^64), other numbers DOUBLE,
//! strings VARCHAR unless every one is an ISO date, timestamp (with a UTC
//! offset: TIMESTAMP WITH TIME ZONE) or time, arrays lists and objects
//! structs. Values of different kinds make DuckDB's JSON type, which castql
//! holds as VARCHAR containing the (compact) JSON text.

use crate::functions::{cast, type_err};
use crate::ir::{Expr, ExprKind, Func, Lit};
use crate::temporal;
use crate::types::{Base, IntW, Ty};
use std::path::Path;

type R<T> = Result<T, String>;

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct JsonOpts {
    /// `format`: None (auto), Some(true) one array, Some(false) a sequence.
    pub array: Option<bool>,
    /// `records`: None (auto), or whether values are objects with columns.
    pub records: Option<bool>,
    /// `dateformat` / `timestampformat`: strptime formats of DATE and
    /// TIMESTAMP strings (else DuckDB's candidates are tried).
    pub dateformat: Option<String>,
    pub timestampformat: Option<String>,
}

/// DuckDB's candidate formats of DATE and TIMESTAMP strings: a column takes
/// the last one that reads all its strings.
const DATE_FMTS: [&str; 6] = [
    "%m-%d-%Y", "%m-%d-%y", "%d-%m-%Y", "%d-%m-%y", "%Y-%m-%d", "%y-%m-%d",
];
const TS_FMTS: [&str; 8] = [
    "%Y-%m-%d %H:%M:%S.%f",
    "%m-%d-%Y %I:%M:%S %p",
    "%m-%d-%y %I:%M:%S %p",
    "%d-%m-%Y %H:%M:%S",
    "%d-%m-%y %H:%M:%S",
    "%Y-%m-%d %H:%M:%S",
    "%y-%m-%d %H:%M:%S",
    "%Y-%m-%dT%H:%M:%S",
];

/// The formats tried for strings.
struct Fmts {
    date: Vec<String>,
    ts: Vec<String>,
    /// TIMESTAMP WITH TIME ZONE strings (ISO 8601 with an offset) are found
    /// unless `timestampformat` is given.
    auto_tz: bool,
}

impl Fmts {
    fn of(o: &JsonOpts) -> Fmts {
        let list = |given: &Option<String>, dflt: &[&str]| match given {
            Some(f) => vec![f.clone()],
            None => dflt.iter().map(|s| s.to_string()).collect(),
        };
        Fmts {
            date: list(&o.dateformat, &DATE_FMTS),
            ts: list(&o.timestampformat, &TS_FMTS),
            auto_tz: o.timestampformat.is_none(),
        }
    }
}

static DEFAULT_FMTS: std::sync::LazyLock<Fmts> =
    std::sync::LazyLock::new(|| Fmts::of(&JsonOpts::default()));

/// How the program reads the files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    pub array: Option<bool>,
    pub records: bool,
    /// Per column: which nodes of its type (pre-order) hold JSON text.
    pub json_nodes: Vec<String>,
    /// Per column: the strptime formats its nodes' digits name (joined by
    /// U+001F); DATE and TIMESTAMP nodes without one read ISO 8601.
    pub formats: Vec<String>,
}

/// An inferred type.
#[derive(Clone, Debug, PartialEq)]
enum Jt {
    Null,
    Bool,
    /// Integers fitting BIGINT: non-negative, negative.
    Pos,
    Neg,
    Huge,
    Double,
    Str(Sk),
    List(Box<Jt>),
    Struct(Vec<(String, Jt)>),
    Json,
}

/// What every string of a column is: DATE and TIMESTAMP with the formats
/// (bits of `Fmts::date` / `ts`) that read them all.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Sk {
    Date(u32),
    Timestamp(u32),
    TimestampTz,
    Time,
    Text,
}

fn string_kind(s: &str, f: &Fmts) -> Sk {
    if s.len() < 4 || s.len() > 40 {
        return Sk::Text;
    }
    let mask = |fmts: &[String]| {
        fmts.iter()
            .enumerate()
            .filter(|(_, x)| temporal::strptime_matches(s, x))
            .fold(0u32, |m, (i, _)| m | 1 << i)
    };
    let m = mask(&f.date);
    if m != 0 {
        return Sk::Date(m);
    }
    if !s.contains('-') && s.contains(':') && temporal::parse_time(s).is_some() {
        return Sk::Time;
    }
    let m = mask(&f.ts);
    if m != 0 {
        return Sk::Timestamp(m);
    }
    if f.auto_tz && s.contains('-') && temporal::is_timestamptz(s) {
        return Sk::TimestampTz;
    }
    Sk::Text
}

/// The format of a column's strings: the last that reads them all.
fn pick(fmts: &[String], m: u32) -> &str {
    &fmts[31 - m.leading_zeros() as usize]
}

fn unify(a: Jt, b: Jt) -> Jt {
    use Jt::*;
    match (a, b) {
        (Null, x) | (x, Null) => x,
        (Json, _) | (_, Json) => Json,
        (Bool, Bool) => Bool,
        (Pos, Pos) => Pos,
        (Neg, Neg) => Neg,
        (Pos | Neg | Huge, Pos | Neg | Huge) => Huge,
        (Pos | Neg | Huge | Double, Pos | Neg | Huge | Double) => Double,
        (Str(Sk::Date(x)), Str(Sk::Date(y))) if x & y != 0 => Str(Sk::Date(x & y)),
        (Str(Sk::Timestamp(x)), Str(Sk::Timestamp(y))) if x & y != 0 => Str(Sk::Timestamp(x & y)),
        (Str(x), Str(y)) => Str(if x == y { x } else { Sk::Text }),
        (List(x), List(y)) => List(Box::new(unify(*x, *y))),
        (Struct(mut x), Struct(y)) => {
            for (k, t) in y {
                match x.iter_mut().find(|f| f.0 == k) {
                    Some(f) => {
                        let old = std::mem::replace(&mut f.1, Null);
                        f.1 = unify(old, t);
                    }
                    None => x.push((k, t)),
                }
            }
            Struct(x)
        }
        _ => Json,
    }
}

/// A JSON text's parser, producing types.
struct P<'a> {
    b: &'a [u8],
    p: usize,
    /// The formats of DATE and TIMESTAMP strings (None: DuckDB's).
    fmts: Option<&'a Fmts>,
}

impl<'a> P<'a> {
    fn err<T>(&self, what: &str) -> R<T> {
        let line = self.b[..self.p.min(self.b.len())]
            .iter()
            .filter(|&&c| c == b'\n')
            .count()
            + 1;
        Err(format!("invalid JSON at line {line}: {what}"))
    }

    fn ws(&mut self) {
        while self.p < self.b.len() && matches!(self.b[self.p], b' ' | b'\t' | b'\n' | b'\r') {
            self.p += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.b.get(self.p).copied()
    }

    fn lit(&mut self, s: &[u8]) -> R<()> {
        if self.b[self.p..].starts_with(s) {
            self.p += s.len();
            Ok(())
        } else {
            self.err("unexpected character")
        }
    }

    fn string(&mut self) -> R<String> {
        self.p += 1; // "
        let mut out = Vec::new();
        loop {
            let Some(c) = self.peek() else {
                return self.err("unterminated string");
            };
            self.p += 1;
            match c {
                b'"' => break,
                b'\\' => {
                    let Some(e) = self.peek() else {
                        return self.err("unterminated string");
                    };
                    self.p += 1;
                    match e {
                        b'"' | b'\\' | b'/' => out.push(e),
                        b'b' => out.push(8),
                        b'f' => out.push(12),
                        b'n' => out.push(b'\n'),
                        b'r' => out.push(b'\r'),
                        b't' => out.push(b'\t'),
                        b'u' => {
                            let mut cp = self.hex4()?;
                            if (0xd800..0xdc00).contains(&cp)
                                && self.b[self.p..].starts_with(b"\\u")
                            {
                                self.p += 2;
                                let lo = self.hex4()?;
                                cp = 0x10000
                                    + ((cp - 0xd800) << 10)
                                    + (lo.wrapping_sub(0xdc00) & 0x3ff);
                            }
                            let ch = char::from_u32(cp).unwrap_or('\u{fffd}');
                            let mut buf = [0u8; 4];
                            out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                        }
                        _ => return self.err("bad escape"),
                    }
                }
                _ => out.push(c),
            }
        }
        String::from_utf8(out).or_else(|_| self.err("invalid UTF-8"))
    }

    fn hex4(&mut self) -> R<u32> {
        let h = self
            .b
            .get(self.p..self.p + 4)
            .ok_or("invalid JSON: bad \\u escape")?;
        self.p += 4;
        u32::from_str_radix(std::str::from_utf8(h).unwrap_or("x"), 16)
            .map_err(|_| "invalid JSON: bad \\u escape".to_string())
    }

    fn number(&mut self) -> R<Jt> {
        let s = self.p;
        while self.p < self.b.len()
            && matches!(
                self.b[self.p],
                b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E'
            )
        {
            self.p += 1;
        }
        let t = std::str::from_utf8(&self.b[s..self.p]).unwrap();
        if let Ok(i) = t.parse::<i64>() {
            Ok(if i < 0 { Jt::Neg } else { Jt::Pos })
        } else if t.parse::<u64>().is_ok() {
            Ok(Jt::Huge)
        } else if t.parse::<f64>().is_ok() {
            Ok(Jt::Double)
        } else {
            self.err("bad number")
        }
    }

    fn value(&mut self, depth: u32) -> R<Jt> {
        if depth > 1000 {
            return self.err("nested too deeply");
        }
        self.ws();
        match self.peek() {
            None => self.err("unexpected end"),
            Some(b'n') => self.lit(b"null").map(|_| Jt::Null),
            Some(b't') => self.lit(b"true").map(|_| Jt::Bool),
            Some(b'f') => self.lit(b"false").map(|_| Jt::Bool),
            Some(b'"') => {
                let s = self.string()?;
                Ok(Jt::Str(string_kind(&s, self.fmts.unwrap_or(&DEFAULT_FMTS))))
            }
            Some(b'[') => {
                self.p += 1;
                let mut t = Jt::Null;
                self.ws();
                if self.peek() == Some(b']') {
                    self.p += 1;
                    return Ok(Jt::List(Box::new(t)));
                }
                loop {
                    t = unify(t, self.value(depth + 1)?);
                    self.ws();
                    match self.peek() {
                        Some(b',') => self.p += 1,
                        Some(b']') => {
                            self.p += 1;
                            return Ok(Jt::List(Box::new(t)));
                        }
                        _ => return self.err("expected , or ]"),
                    }
                }
            }
            Some(b'{') => {
                self.p += 1;
                let mut fields: Vec<(String, Jt)> = vec![];
                self.ws();
                if self.peek() == Some(b'}') {
                    self.p += 1;
                    return Ok(Jt::Struct(fields));
                }
                loop {
                    self.ws();
                    if self.peek() != Some(b'"') {
                        return self.err("expected a key");
                    }
                    let k = self.string()?;
                    self.ws();
                    if self.peek() != Some(b':') {
                        return self.err("expected :");
                    }
                    self.p += 1;
                    let v = self.value(depth + 1)?;
                    match fields.iter_mut().find(|f| f.0 == k) {
                        // A duplicate key: the last value wins.
                        Some(f) => f.1 = v,
                        None => fields.push((k, v)),
                    }
                    self.ws();
                    match self.peek() {
                        Some(b',') => self.p += 1,
                        Some(b'}') => {
                            self.p += 1;
                            return Ok(Jt::Struct(fields));
                        }
                        _ => return self.err("expected , or }"),
                    }
                }
            }
            Some(b'-' | b'0'..=b'9') => self.number(),
            Some(_) => self.err("unexpected character"),
        }
    }
}

/// The castql type of an inferred type, and its JSON nodes (pre-order): 'j'
/// JSON text, a digit a DATE or TIMESTAMP read with that format of `fl`.
fn to_ty(t: &Jt, top: bool, nodes: &mut String, f: &Fmts, fl: &mut Vec<String>) -> Ty {
    let mark = |nodes: &mut String, j: bool| nodes.push(if j { 'j' } else { '.' });
    // The digit of a format in `fl` (None past ten).
    let mut digit = |fmt: &str| {
        let i = match fl.iter().position(|x| x == fmt) {
            Some(i) => i,
            None => {
                fl.push(fmt.to_string());
                fl.len() - 1
            }
        };
        (i < 10).then(|| char::from(b'0' + i as u8))
    };
    let base = match t {
        Jt::Null if top => {
            mark(nodes, false);
            Base::Null
        }
        Jt::Null | Jt::Json => {
            mark(nodes, true);
            Base::Json
        }
        Jt::Bool => {
            mark(nodes, false);
            Base::Bool
        }
        Jt::Pos | Jt::Neg => {
            mark(nodes, false);
            Base::BIGINT
        }
        Jt::Huge => {
            mark(nodes, false);
            Base::Int(IntW::I128)
        }
        Jt::Double => {
            mark(nodes, false);
            Base::Float
        }
        Jt::Str(k) => {
            let (fmt, b) = match k {
                Sk::Date(m) => (Some(pick(&f.date, *m)), Base::Date),
                Sk::Timestamp(m) => (Some(pick(&f.ts, *m)), Base::Timestamp),
                Sk::TimestampTz => (None, Base::TimestampTz),
                Sk::Time => (None, Base::Time),
                Sk::Text => (None, Base::Text),
            };
            match fmt.map(|x| digit(x)) {
                Some(Some(d)) => {
                    nodes.push(d);
                    b
                }
                Some(None) => {
                    mark(nodes, false);
                    Base::Text
                }
                None => {
                    mark(nodes, false);
                    b
                }
            }
        }
        Jt::List(e) => {
            mark(nodes, false);
            Base::list(to_ty(e, false, nodes, f, fl))
        }
        Jt::Struct(fs) if fs.is_empty() => {
            // `{}`: a MAP(VARCHAR, JSON).
            nodes.push_str("..j");
            Base::map_of(Ty::non_null(Base::Text), Ty::new(Base::Json, true))
        }
        Jt::Struct(fs) => {
            mark(nodes, false);
            let fields = fs
                .iter()
                .map(|(k, t)| (k.clone(), to_ty(t, false, nodes, f, fl)))
                .collect();
            Base::struct_of(fields)
        }
    };
    Ty::new(base, true)
}

/// Whether a file is one array of values: its first value is an array and
/// nothing follows it.
fn is_array(b: &[u8]) -> R<bool> {
    let mut p = P {
        b,
        p: 0,
        fmts: None,
    };
    p.ws();
    if p.peek() != Some(b'[') {
        return Ok(false);
    }
    p.value(0)?;
    p.ws();
    Ok(p.p >= b.len())
}

/// The columns (name, type) of JSON files, and how to read them.
pub fn infer(paths: &[&Path], opts: &JsonOpts) -> R<(Vec<(String, Ty)>, Layout)> {
    let fmts = Fmts::of(opts);
    let mut all = Jt::Null;
    let mut objects = true;
    let mut any = false;
    for path in paths {
        let b = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let err = |e: String| format!("{}: {e}", path.display());
        let array = match opts.array {
            Some(a) => a,
            None => is_array(&b).map_err(err)?,
        };
        let mut p = P {
            b: &b,
            p: 0,
            fmts: Some(&fmts),
        };
        p.ws();
        if array {
            if p.peek() != Some(b'[') {
                return Err(err("expected a JSON array (format='array')".into()));
            }
            p.p += 1;
        }
        loop {
            p.ws();
            match p.peek() {
                None if !array => break,
                None => return Err(err("unterminated array".into())),
                Some(b']') if array => {
                    p.p += 1;
                    p.ws();
                    if p.peek().is_some() {
                        return Err(err("data after the array".into()));
                    }
                    break;
                }
                Some(b',') if array && any => {
                    p.p += 1;
                    continue;
                }
                _ => {}
            }
            let t = p.value(0).map_err(err)?;
            any = true;
            objects &= matches!(t, Jt::Struct(_));
            all = unify(all, t);
        }
    }
    let records = match opts.records {
        Some(r) => r,
        None => objects && any,
    };
    let mut cols = vec![];
    let mut nodes = vec![];
    let mut formats = vec![];
    if records {
        let Jt::Struct(fs) = all else {
            return Err("records=true needs JSON objects".into());
        };
        for (k, t) in fs {
            let (mut n, mut fl) = (String::new(), vec![]);
            let ty = to_ty(&t, true, &mut n, &fmts, &mut fl);
            formats.push(fl.join("\u{1f}"));
            cols.push((k, ty));
            nodes.push(n);
        }
        if cols.is_empty() {
            return Err("the JSON objects have no keys".into());
        }
    } else {
        let (mut n, mut fl) = (String::new(), vec![]);
        let ty = to_ty(&all, true, &mut n, &fmts, &mut fl);
        formats.push(fl.join("\u{1f}"));
        cols.push(("json".to_string(), ty));
        nodes.push(n);
    }
    Ok((
        cols,
        Layout {
            array: opts.array,
            records,
            json_nodes: nodes,
            formats,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ty(s: &str) -> (String, String) {
        let mut p = P {
            b: s.as_bytes(),
            p: 0,
            fmts: None,
        };
        let t = p.value(0).unwrap();
        let mut n = String::new();
        let ty = to_ty(&t, true, &mut n, &DEFAULT_FMTS, &mut vec![]);
        (ty.base.sql_name(), n)
    }

    #[test]
    fn inference() {
        assert_eq!(ty("1").0, "BIGINT");
        assert_eq!(ty("[1, 2]").0, "BIGINT[]");
        assert_eq!(ty("[1, -2]").0, "HUGEINT[]");
        assert_eq!(ty("[-1, -2]").0, "BIGINT[]");
        assert_eq!(ty("18446744073709551615").0, "HUGEINT");
        assert_eq!(ty("1e400").0, "DOUBLE");
        assert_eq!(ty(r#""2024-01-02""#).0, "DATE");
        assert_eq!(
            ty(r#""2024-01-02T10:00:00Z""#).0,
            "TIMESTAMP WITH TIME ZONE"
        );
        assert_eq!(ty(r#""10:00""#).0, "TIME");
        assert_eq!(ty(r#""123""#).0, "VARCHAR");
        assert_eq!(ty("[1, 2.5]").0, "DOUBLE[]");
        assert_eq!(ty(r#"[1, "x"]"#), ("JSON[]".to_string(), ".j".to_string()));
        assert_eq!(
            ty("{}"),
            ("MAP(VARCHAR, JSON)".to_string(), "..j".to_string())
        );
        assert_eq!(ty(r#"{"a": [{"b": null}], "c": "é"}"#).1, "...j.");
    }
}

// ------------------------------------------------------------ JSON functions

/// A parsed JSON value (for constant arguments such as structures).
enum Value {
    Str(String),
    Arr(Vec<Value>),
    Obj(Vec<(String, Value)>),
    Other,
}

fn parse(s: &str) -> R<Value> {
    fn value(p: &mut P, depth: u32) -> R<Value> {
        if depth > 1000 {
            return p.err("nested too deeply");
        }
        p.ws();
        match p.peek() {
            Some(b'"') => Ok(Value::Str(p.string()?)),
            Some(b'[') => {
                p.p += 1;
                let mut a = vec![];
                p.ws();
                if p.peek() == Some(b']') {
                    p.p += 1;
                    return Ok(Value::Arr(a));
                }
                loop {
                    a.push(value(p, depth + 1)?);
                    p.ws();
                    match p.peek() {
                        Some(b',') => p.p += 1,
                        Some(b']') => {
                            p.p += 1;
                            return Ok(Value::Arr(a));
                        }
                        _ => return p.err("expected , or ]"),
                    }
                }
            }
            Some(b'{') => {
                p.p += 1;
                let mut o = vec![];
                p.ws();
                if p.peek() == Some(b'}') {
                    p.p += 1;
                    return Ok(Value::Obj(o));
                }
                loop {
                    p.ws();
                    let k = p.string()?;
                    p.ws();
                    if p.peek() != Some(b':') {
                        return p.err("expected :");
                    }
                    p.p += 1;
                    o.push((k, value(p, depth + 1)?));
                    p.ws();
                    match p.peek() {
                        Some(b',') => p.p += 1,
                        Some(b'}') => {
                            p.p += 1;
                            return Ok(Value::Obj(o));
                        }
                        _ => return p.err("expected , or }"),
                    }
                }
            }
            _ => {
                p.value(depth)?;
                Ok(Value::Other)
            }
        }
    }
    let mut p = P {
        b: s.as_bytes(),
        p: 0,
        fmts: None,
    };
    let v = value(&mut p, 0)?;
    p.ws();
    if p.p != p.b.len() {
        return p.err("unexpected text after the value");
    }
    Ok(v)
}

fn call(f: Func, args: Vec<Expr>, ty: Ty) -> Expr {
    Expr {
        kind: ExprKind::Call(f, args),
        ty,
    }
}

fn text_lit(s: &str) -> Expr {
    Expr::lit(Lit::Text(s.into()), Ty::non_null(Base::Text))
}

/// A JSON argument: JSON or VARCHAR text (a NULL is a NULL VARCHAR).
fn doc(x: Expr, name: &str) -> R<Expr> {
    match x.ty.base {
        Base::Json | Base::Text => Ok(x),
        Base::Null => Ok(cast(x, Base::Text)),
        _ => Err(type_err(&format!("{name}() needs JSON"), &[&x])),
    }
}

/// `x` as JSON text (to_json; VARCHAR is quoted, JSON kept).
pub fn to_json(x: Expr) -> Expr {
    if x.ty.base == Base::Null {
        return Expr::lit(Lit::Null, Ty::new(Base::Json, true));
    }
    let nodes = text_lit(&x.ty.base.json_nodes());
    let ty = Ty::new(Base::Json, x.ty.nullable);
    call(Func::RtVar("to_json"), vec![x, nodes], ty)
}

/// Whether a constant JSON path selects several values (wildcards).
fn multi_path(p: &str) -> bool {
    p.starts_with('$') && (p.contains("[*]") || p.contains(".*") || p.contains(".."))
}

/// The type a `json_transform` structure describes: `"INTEGER"`, `[T]`,
/// `{"k": T}`.
fn structure_type(v: &Value) -> R<Base> {
    Ok(match v {
        Value::Str(s) => crate::functions::type_base(s)?,
        Value::Arr(a) if a.len() == 1 => Base::list(Ty::new(structure_type(&a[0])?, true)),
        Value::Obj(o) => Base::struct_of(
            o.iter()
                .map(|(k, v)| Ok((k.clone(), Ty::new(structure_type(v)?, true))))
                .collect::<R<_>>()?,
        ),
        _ => return Err("json_transform() needs a structure like '{\"a\": \"INTEGER\"}'".into()),
    })
}

/// DuckDB's JSON functions; Err(args) if `name` is not one.
pub fn scalar(name: &str, mut args: Vec<Expr>) -> R<Result<Expr, Vec<Expr>>> {
    let arity = |lo: usize, hi: usize, args: &[Expr]| -> R<()> {
        if args.len() < lo || args.len() > hi {
            Err(format!(
                "{name}() takes {lo} to {hi} argument(s), got {}",
                args.len()
            ))
        } else {
            Ok(())
        }
    };
    let any_null = |args: &[Expr]| args.iter().any(|a| a.ty.nullable);
    let text_list = || Base::list(Ty::new(Base::Text, true));
    let e = match name {
        "json_extract" | "json_extract_path" | "json_extract_string" | "json_extract_path_text" => {
            arity(2, 2, &args)?;
            let string = name.ends_with("string") || name.ends_with("text");
            let path = args.pop().unwrap();
            let j = doc(args.pop().unwrap(), name)?;
            let (one, all) = if string {
                ("json_extract_string", "json_extract_string_all")
            } else {
                ("json_extract", "json_extract_all")
            };
            let out = if string { Base::Text } else { Base::Json };
            match path.ty.base {
                Base::Int(_) => {
                    let p = cast(path, Base::BIGINT);
                    call(Func::Rt(one), vec![j, p], Ty::new(out, true))
                }
                Base::List(_) => {
                    let p = cast(path, text_list());
                    let n = j.ty.nullable || p.ty.nullable;
                    call(
                        Func::Rt(one),
                        vec![j, p],
                        Ty::new(Base::list(Ty::new(out, true)), n),
                    )
                }
                Base::Text | Base::Null => {
                    let multi = matches!(&path.kind, ExprKind::Lit(Lit::Text(p)) if multi_path(p));
                    let p = cast(path, Base::Text);
                    if multi {
                        let n = j.ty.nullable || p.ty.nullable;
                        call(
                            Func::Rt(all),
                            vec![j, p],
                            Ty::new(Base::list(Ty::new(out, true)), n),
                        )
                    } else {
                        call(Func::Rt(one), vec![j, p], Ty::new(out, true))
                    }
                }
                _ => return Err(type_err(&format!("{name}() needs a path"), &[&path])),
            }
        }
        "json_exists" | "json_contains" => {
            arity(2, 2, &args)?;
            let n = any_null(&args);
            let args = args
                .into_iter()
                .map(|a| doc(a, name))
                .collect::<R<Vec<_>>>()?;
            call(
                Func::Rt(if name == "json_exists" {
                    "json_exists"
                } else {
                    "json_contains"
                }),
                args,
                Ty::new(Base::Bool, n),
            )
        }
        "json_type" | "json_array_length" | "json_keys" => {
            arity(1, 2, &args)?;
            let args = args
                .into_iter()
                .map(|a| doc(a, name))
                .collect::<R<Vec<_>>>()?;
            let (f, b) = match name {
                "json_type" => ("json_type", Base::Text),
                "json_array_length" => ("json_array_length", Base::Int(IntW::U64)),
                _ => ("json_keys", text_list()),
            };
            call(Func::Rt(f), args, Ty::new(b, true))
        }
        "json_structure" => {
            arity(1, 1, &args)?;
            let a = doc(args.pop().unwrap(), name)?;
            let n = a.ty.nullable;
            call(Func::Rt("json_structure"), vec![a], Ty::new(Base::Json, n))
        }
        "json_serialize_sql" => {
            // DuckDB's own parse tree: from DuckDB's library.
            arity(1, 1, &args)?;
            let mut a = args.pop().unwrap();
            if a.ty.base == Base::Null {
                a.ty.base = Base::Text;
            }
            if a.ty.base != Base::Text {
                return Err(crate::functions::type_err(
                    "json_serialize_sql() needs a VARCHAR argument",
                    &[&a],
                ));
            }
            let n = a.ty.nullable;
            call(
                Func::Rt("json_serialize_sql"),
                vec![a],
                Ty::new(Base::Json, n),
            )
        }
        "json_valid" => {
            arity(1, 1, &args)?;
            let a = doc(args.pop().unwrap(), name)?;
            let n = a.ty.nullable;
            call(Func::Rt("json_valid"), vec![a], Ty::new(Base::Bool, n))
        }
        "json" | "json_pretty" => {
            arity(1, 1, &args)?;
            let a = doc(args.pop().unwrap(), name)?;
            let n = a.ty.nullable;
            let (f, b) = if name == "json" {
                ("json", Base::Json)
            } else {
                ("json_pretty", Base::Text)
            };
            call(Func::Rt(f), vec![a], Ty::new(b, n))
        }
        "json_merge_patch" => {
            if args.len() < 2 {
                return Err("json_merge_patch() takes at least 2 arguments".into());
            }
            let mut it = args.into_iter();
            let mut acc = doc(it.next().unwrap(), name)?;
            for b in it {
                let b = doc(b, name)?;
                let n = acc.ty.nullable || b.ty.nullable;
                acc = call(
                    Func::Rt("json_merge_patch"),
                    vec![acc, b],
                    Ty::new(Base::Json, n),
                );
            }
            acc
        }
        "to_json" | "json_quote" | "array_to_json" | "row_to_json" => {
            arity(1, 1, &args)?;
            to_json(args.pop().unwrap())
        }
        "json_object" => {
            if args.len() % 2 != 0 {
                return Err("json_object() needs key/value pairs".into());
            }
            let mut out = vec![];
            for (i, a) in args.into_iter().enumerate() {
                out.push(if i % 2 == 0 {
                    cast(a, Base::Text)
                } else {
                    to_json(a)
                });
            }
            call(Func::RtVar("json_object"), out, Ty::non_null(Base::Json))
        }
        "json_array" => {
            let out = args.into_iter().map(to_json).collect();
            call(Func::RtVar("json_array"), out, Ty::non_null(Base::Json))
        }
        "__json_group_object" => {
            let v = args.pop().unwrap();
            let k = cast(args.pop().unwrap(), text_list());
            let v = cast(v, Base::list(Ty::new(Base::Json, true)));
            let n = k.ty.nullable;
            call(
                Func::Rt("json_group_object"),
                vec![k, v],
                Ty::new(Base::Json, n),
            )
        }
        "json_transform" | "from_json" | "json_transform_strict" | "from_json_strict" => {
            arity(2, 2, &args)?;
            let s = args.pop().unwrap();
            let ExprKind::Lit(Lit::Text(st)) = &s.kind else {
                return Err(format!("{name}() needs a constant structure"));
            };
            let v = parse(st).map_err(|e| format!("{name}(): invalid structure: {e}"))?;
            let b = structure_type(&v)?;
            let mut j = doc(args.pop().unwrap(), name)?;
            j.ty.base = Base::Json;
            cast(j, b)
        }
        _ => return Ok(Err(args)),
    };
    Ok(Ok(e))
}
