//! Static types and schemas. Every column of every relation has a type known
//! at compile time, which lets the generated C++ use plain structs instead of
//! dynamically typed values.

use crate::temporal;
use std::path::Path;

/// Integer widths, as in DuckDB (TINYINT .. HUGEINT, UTINYINT .. UBIGINT).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum IntW {
    I8,
    I16,
    I32,
    I64,
    I128,
    U8,
    U16,
    U32,
    U64,
}

impl IntW {
    pub fn bits(self) -> u32 {
        use IntW::*;
        match self {
            I8 | U8 => 8,
            I16 | U16 => 16,
            I32 | U32 => 32,
            I64 | U64 => 64,
            I128 => 128,
        }
    }

    pub fn signed(self) -> bool {
        matches!(
            self,
            IntW::I8 | IntW::I16 | IntW::I32 | IntW::I64 | IntW::I128
        )
    }

    pub fn min(self) -> i128 {
        if self.signed() {
            if self == IntW::I128 {
                i128::MIN
            } else {
                -(1i128 << (self.bits() - 1))
            }
        } else {
            0
        }
    }

    pub fn max(self) -> i128 {
        match self {
            IntW::I128 => i128::MAX,
            w if w.signed() => (1i128 << (w.bits() - 1)) - 1,
            w => (1i128 << w.bits()) - 1,
        }
    }

    pub fn fits(self, v: i128) -> bool {
        v >= self.min() && v <= self.max()
    }

    /// The narrowest signed type holding `v` (literals start at INTEGER).
    pub fn of_literal(v: i128) -> IntW {
        if IntW::I32.fits(v) {
            IntW::I32
        } else if IntW::I64.fits(v) {
            IntW::I64
        } else {
            IntW::I128
        }
    }

    pub fn cpp(self) -> &'static str {
        use IntW::*;
        match self {
            I8 => "int8_t",
            I16 => "int16_t",
            I32 => "int32_t",
            I64 => "int64_t",
            I128 => "__int128",
            U8 => "uint8_t",
            U16 => "uint16_t",
            U32 => "uint32_t",
            U64 => "uint64_t",
        }
    }

    pub fn sql_name(self) -> &'static str {
        use IntW::*;
        match self {
            I8 => "TINYINT",
            I16 => "SMALLINT",
            I32 => "INTEGER",
            I64 => "BIGINT",
            I128 => "HUGEINT",
            U8 => "UTINYINT",
            U16 => "USMALLINT",
            U32 => "UINTEGER",
            U64 => "UBIGINT",
        }
    }

    /// Digits of the DECIMAL type holding every value (DuckDB).
    pub fn digits(self) -> u8 {
        use IntW::*;
        match self {
            I8 | U8 => 3,
            I16 | U16 => 5,
            I32 | U32 => 10,
            I64 => 19,
            U64 => 20,
            I128 => 38,
        }
    }

    /// The common type of two integer types (CASE, COALESCE, UNION, ...):
    /// with mixed signedness, a signed type wider than the unsigned one, or
    /// else the signed type twice as wide as the unsigned one (DuckDB).
    pub fn unify(a: IntW, b: IntW) -> IntW {
        Self::common(a, b, false)
    }

    /// The type integer arithmetic is done in: like `unify`, but mixed
    /// signedness gives BIGINT (HUGEINT for UBIGINT), as DuckDB's overloads.
    pub fn arith(a: IntW, b: IntW) -> IntW {
        Self::common(a, b, true)
    }

    fn common(a: IntW, b: IntW, arith: bool) -> IntW {
        use IntW::*;
        if a.signed() == b.signed() {
            return if a.bits() >= b.bits() { a } else { b };
        }
        let (s, u) = if a.signed() { (a, b) } else { (b, a) };
        if s.bits() > u.bits() {
            return s;
        }
        match u {
            U64 => I128,
            _ if arith => I64,
            U8 => I16,
            U16 => I32,
            _ => I64,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Base {
    Int(IntW),
    Float,
    Text,
    Bool,
    /// Days since 1970-01-01.
    Date,
    /// Microseconds since 1970-01-01 00:00:00.
    Timestamp,
    /// TIMESTAMP WITH TIME ZONE: microseconds since 1970-01-01 00:00:00
    /// UTC, shown in the session time zone.
    TimestampTz,
    /// Microseconds since midnight (0 ..= 24:00:00).
    Time,
    /// (months, days, microseconds), as in DuckDB.
    Interval,
    /// DECIMAL(width, scale): a 128-bit integer scaled by 10^scale.
    Decimal(u8, u8),
    /// Type of the bare `NULL` literal; unifies with every other type.
    Null,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ty {
    pub base: Base,
    pub nullable: bool,
    /// The collation of a VARCHAR (`COLL_*` bits; 0 compares bytes). It
    /// travels with the value, as in DuckDB; comparisons, sorting,
    /// grouping and DISTINCT use the collated key (see `collate.rs`).
    pub coll: u8,
}

pub const COLL_NOCASE: u8 = 1;
pub const COLL_NOACCENT: u8 = 2;

impl Base {
    pub const TINYINT: Base = Base::Int(IntW::I8);
    pub const SMALLINT: Base = Base::Int(IntW::I16);
    pub const INTEGER: Base = Base::Int(IntW::I32);
    pub const BIGINT: Base = Base::Int(IntW::I64);
    pub const HUGEINT: Base = Base::Int(IntW::I128);

    pub fn is_int(&self) -> bool {
        matches!(self, Base::Int(_))
    }
}

impl Ty {
    pub fn new(base: Base, nullable: bool) -> Self {
        Ty {
            base,
            nullable,
            coll: 0,
        }
    }

    pub fn non_null(base: Base) -> Self {
        Ty::new(base, false)
    }

    pub fn with_coll(self, coll: u8) -> Self {
        Ty { coll, ..self }
    }

    pub fn is_numeric(&self) -> bool {
        matches!(self.base, Base::Int(_) | Base::Float | Base::Decimal(..))
    }

    pub fn is_temporal(&self) -> bool {
        matches!(self.base, Base::Date | Base::Timestamp)
    }

    /// Types stored in a relation never have the `Null` base.
    pub fn storable(self) -> Ty {
        if self.base == Base::Null {
            Ty::new(Base::Text, true)
        } else {
            self
        }
    }

    pub fn cpp(&self) -> String {
        let b = self.base.cpp();
        if self.nullable {
            format!("std::optional<{b}>")
        } else {
            b.to_string()
        }
    }

    pub fn sql_name(&self) -> String {
        let b = self.base.sql_name();
        if self.nullable {
            b
        } else {
            format!("{b} NOT NULL")
        }
    }
}

impl Base {
    pub fn cpp(&self) -> String {
        match self {
            Base::Int(w) => w.cpp().into(),
            Base::Float => "double".into(),
            Base::Text | Base::Null => "std::string".into(),
            Base::Bool => "bool".into(),
            Base::Date => "sqlc::Date".into(),
            Base::Time => "sqlc::Time".into(),
            Base::Timestamp => "sqlc::Timestamp".into(),
            Base::TimestampTz => "sqlc::TimestampTz".into(),
            Base::Interval => "sqlc::Interval".into(),
            Base::Decimal(_, s) => format!("sqlc::Dec<{s}>"),
        }
    }

    pub fn sql_name(&self) -> String {
        match self {
            Base::Int(w) => w.sql_name().into(),
            Base::Float => "DOUBLE".into(),
            Base::Text => "VARCHAR".into(),
            Base::Bool => "BOOLEAN".into(),
            Base::Date => "DATE".into(),
            Base::Time => "TIME".into(),
            Base::Timestamp => "TIMESTAMP".into(),
            Base::TimestampTz => "TIMESTAMP WITH TIME ZONE".into(),
            Base::Interval => "INTERVAL".into(),
            Base::Decimal(w, s) => format!("DECIMAL({w},{s})"),
            Base::Null => "NULL".into(),
        }
    }

    /// The DECIMAL type that holds every value of a numeric type exactly
    /// (BIGINT is DECIMAL(19,0), INTEGER DECIMAL(10,0), as in DuckDB).
    pub fn as_decimal(&self) -> Option<(u8, u8)> {
        match self {
            Base::Decimal(w, s) => Some((*w, *s)),
            Base::Int(w) => Some((w.digits(), 0)),
            _ => None,
        }
    }
}

/// DECIMAL(w, s) with the width capped at DuckDB's maximum of 38.
pub fn decimal(int_digits: u32, scale: u32) -> Base {
    let s = scale.min(38);
    Base::Decimal((int_digits + s).clamp(1, 38) as u8, s as u8)
}

/// Least common type of two types, used for CASE, COALESCE, UNION, join keys.
pub fn unify(a: Ty, b: Ty) -> Option<Ty> {
    let nullable = a.nullable || b.nullable;
    let base = match (a.base, b.base) {
        (x, y) if x == y => x,
        (Base::Null, y) => y,
        (x, Base::Null) => x,
        (Base::Int(x), Base::Int(y)) => Base::Int(IntW::unify(x, y)),
        (Base::Int(_), Base::Float) | (Base::Float, Base::Int(_)) => Base::Float,
        (Base::Decimal(..), Base::Float) | (Base::Float, Base::Decimal(..)) => Base::Float,
        (Base::Decimal(..) | Base::Int(_), Base::Decimal(..) | Base::Int(_)) => {
            let (w1, s1) = a.base.as_decimal()?;
            let (w2, s2) = b.base.as_decimal()?;
            let s = s1.max(s2) as u32;
            decimal((w1 - s1).max(w2 - s2) as u32, s)
        }
        (Base::Date, Base::Timestamp) | (Base::Timestamp, Base::Date) => Base::Timestamp,
        (Base::Date | Base::Timestamp, Base::TimestampTz)
        | (Base::TimestampTz, Base::Date | Base::Timestamp) => Base::TimestampTz,
        _ => return None,
    };
    // Collations: one wins over none; two different ones don't combine.
    let coll = match (a.coll, b.coll) {
        (x, y) if x == y => x,
        (0, y) => y,
        (x, 0) => x,
        _ => return None,
    };
    Some(Ty::new(base, nullable).with_coll(coll))
}

#[derive(Clone, Debug)]
pub struct Col {
    pub name: String,
    pub ty: Ty,
}

#[derive(Clone, Debug, Default)]
pub struct Schema {
    pub cols: Vec<Col>,
    /// The order the rows are known to be in (e.g. the output of a query
    /// ending in ORDER BY): column indexes with direction, most significant
    /// first. Empty if unknown.
    pub order: Vec<OrderCol>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OrderCol {
    pub col: usize,
    pub desc: bool,
    pub nulls_first: bool,
}

impl Schema {
    /// One line per column: escaped name, tab, type, tab, `null` / `not null`.
    pub(crate) fn encode(&self) -> String {
        let mut s = String::new();
        for c in &self.cols {
            for ch in c.name.chars() {
                match ch {
                    '\\' => s.push_str("\\\\"),
                    '\t' => s.push_str("\\t"),
                    '\n' => s.push_str("\\n"),
                    '\r' => s.push_str("\\r"),
                    ch => s.push(ch),
                }
            }
            let null = if c.ty.nullable { "null" } else { "not null" };
            s += &format!("\t{}\t{null}\n", c.ty.base.sql_name());
        }
        // A line no column line can be (a column's type is never empty).
        if !self.order.is_empty() {
            s += "\t\torder";
            for o in &self.order {
                s += &format!(
                    "\t{} {} {}",
                    o.col,
                    if o.desc { "desc" } else { "asc" },
                    if o.nulls_first {
                        "nulls_first"
                    } else {
                        "nulls_last"
                    }
                );
            }
            s += "\n";
        }
        s
    }

    pub(crate) fn decode(text: &str) -> Option<Schema> {
        let mut cols = vec![];
        let mut order = vec![];
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("\t\torder") {
                for item in rest.split('\t').skip(1) {
                    let mut w = item.split(' ');
                    let col = w.next()?.parse().ok()?;
                    let desc = w.next()? == "desc";
                    let nulls_first = w.next()? == "nulls_first";
                    order.push(OrderCol {
                        col,
                        desc,
                        nulls_first,
                    });
                }
                continue;
            }
            let mut parts = line.split('\t');
            let (raw, ty, null) = (parts.next()?, parts.next()?, parts.next()?);
            let mut name = String::new();
            let mut it = raw.chars();
            while let Some(ch) = it.next() {
                name.push(match ch {
                    '\\' => match it.next()? {
                        't' => '\t',
                        'n' => '\n',
                        'r' => '\r',
                        c => c,
                    },
                    c => c,
                });
            }
            let base = crate::functions::type_base(ty).ok()?;
            let nullable = match null {
                "null" => true,
                "not null" => false,
                _ => return None,
            };
            cols.push(Col {
                name,
                ty: Ty::new(base, nullable),
            });
        }
        Some(Schema { cols, order })
    }

    pub fn describe(&self) -> String {
        self.cols
            .iter()
            .map(|c| format!("{} {}", c.name, c.ty.sql_name()))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Header cells may carry a type annotation, `name:<int>` or the DataFrame
/// style `name:10:<int>`; useful for columns without values to infer from. Returns the bare name and the annotated type, if any.
pub fn parse_header_cell(cell: &str) -> (String, Option<Base>) {
    if let Some(pos) = cell.find(":") {
        if cell.contains(":<") {
            let ann = cell.rsplit(":<").next().unwrap_or("").trim_end_matches('>');
            let ann = ann.to_ascii_lowercase();
            let base = match ann.as_str() {
                "int" | "integer" | "int4" | "int32" | "signed" | "uint" => Some(Base::INTEGER),
                "bigint" | "long" | "int8" | "int64" | "longlong" | "ulong" => Some(Base::BIGINT),
                "smallint" | "short" | "int2" | "int16" => Some(Base::SMALLINT),
                "tinyint" | "int1" | "char" => Some(Base::TINYINT),
                "hugeint" | "int128" => Some(Base::HUGEINT),
                "utinyint" => Some(Base::Int(IntW::U8)),
                "usmallint" => Some(Base::Int(IntW::U16)),
                "uinteger" => Some(Base::Int(IntW::U32)),
                "ubigint" => Some(Base::Int(IntW::U64)),
                "double" | "float" | "real" => Some(Base::Float),
                "bool" | "boolean" => Some(Base::Bool),
                "string" | "str" | "text" | "varchar" => Some(Base::Text),
                "date" => Some(Base::Date),
                "time" => Some(Base::Time),
                "timestamp" | "datetime" => Some(Base::Timestamp),
                "timestamptz" => Some(Base::TimestampTz),
                "interval" => Some(Base::Interval),
                _ => parse_decimal_type(&ann),
            };
            return (cell[..pos].to_string(), base);
        }
    }
    (cell.to_string(), None)
}

/// `decimal(w,s)`, `decimal(w)`, `decimal` / `numeric` (DuckDB's default
/// is DECIMAL(18,3)).
pub fn parse_decimal_type(s: &str) -> Option<Base> {
    let s = s.trim().to_ascii_lowercase();
    let rest = ["decimal", "numeric", "dec"]
        .iter()
        .find_map(|p| s.strip_prefix(p))?
        .trim();
    if rest.is_empty() {
        return Some(Base::Decimal(18, 3));
    }
    let inner = rest.strip_prefix('(')?.strip_suffix(')')?;
    let mut it = inner.split(',').map(|x| x.trim().parse::<u8>());
    let w = it.next()?.ok()?;
    let sc = match it.next() {
        Some(x) => x.ok()?,
        None => 0,
    };
    if it.next().is_some() || w == 0 || w > 38 || sc > w {
        return None;
    }
    Some(Base::Decimal(w, sc))
}

pub fn is_bool_literal(s: &str) -> bool {
    s.eq_ignore_ascii_case("true") || s.eq_ignore_ascii_case("false")
}

/// Infers the schema of a CSV file at compile time by scanning all of it.
/// Empty cells are NULL. Each column gets the narrowest of
/// BOOLEAN < BIGINT < DOUBLE < DATE < TIMESTAMP < TEXT that fits every
/// non-empty value (dates and timestamps in ISO 8601 form).
/// `infer_csv_schema`, cached on disk in `cache_dir`. An entry is keyed by
/// the file's path, size and modification time, and by the sqlc binary
/// (so a new sqlc with other inference rules never reuses old entries).
pub fn infer_csv_schema(path: &Path) -> Result<Schema, String> {
    let err = |e: &dyn std::fmt::Display| format!("{}: {}", path.display(), e);
    let mut rdr = csv::ReaderBuilder::new()
        .has_headers(true)
        .from_path(path)
        .map_err(|e| err(&e))?;
    let headers = rdr.headers().map_err(|e| err(&e))?.clone();
    struct Acc {
        name: String,
        annotated: Option<Base>,
        nullable: bool,
        seen: bool,
        can_bool: bool,
        can_int: bool,
        can_float: bool,
        can_date: bool,
        can_ts: bool,
        can_tstz: bool,
        can_time: bool,
    }
    let mut acc: Vec<Acc> = headers
        .iter()
        .map(|h| {
            let (name, annotated) = parse_header_cell(h);
            Acc {
                name,
                annotated,
                nullable: false,
                seen: false,
                can_bool: true,
                can_int: true,
                can_float: true,
                can_date: true,
                can_ts: true,
                can_tstz: true,
                can_time: true,
            }
        })
        .collect();
    let mut rec = csv::StringRecord::new();
    while rdr.read_record(&mut rec).map_err(|e| err(&e))? {
        for (i, a) in acc.iter_mut().enumerate() {
            let v = rec.get(i).unwrap_or("");
            if v.is_empty() {
                a.nullable = true;
                continue;
            }
            a.seen = true;
            if a.can_bool && !is_bool_literal(v) {
                a.can_bool = false;
            }
            // An integer is a valid float and a date a valid timestamp, so
            // the wider check only runs when the narrower one fails.
            if a.can_int && v.parse::<i64>().is_err() {
                a.can_int = false;
            }
            if a.can_float && !a.can_int && v.parse::<f64>().is_err() {
                a.can_float = false;
            }
            if a.can_date && temporal::parse_date(v).is_none() {
                a.can_date = false;
            }
            if a.can_ts && !a.can_date && temporal::parse_timestamp(v).is_none() {
                a.can_ts = false;
            }
            if a.can_tstz
                && !a.can_ts
                && temporal::parse_timestamp(v).is_none()
                && !temporal::is_timestamptz(v)
            {
                a.can_tstz = false;
            }
            if a.can_time && (v.contains('-') || temporal::parse_time(v).is_none()) {
                a.can_time = false;
            }
        }
    }
    let mut schema = Schema::default();
    for a in acc {
        let base = if let Some(b) = a.annotated {
            b
        } else if !a.seen {
            Base::Text
        } else if a.can_bool {
            Base::Bool
        } else if a.can_int {
            Base::BIGINT
        } else if a.can_float {
            Base::Float
        } else if a.can_date {
            Base::Date
        } else if a.can_ts {
            Base::Timestamp
        } else if a.can_tstz {
            Base::TimestampTz
        } else if a.can_time {
            Base::Time
        } else {
            Base::Text
        };
        if schema
            .cols
            .iter()
            .any(|c| c.name.eq_ignore_ascii_case(&a.name))
        {
            return Err(err(&format!("duplicate column `{}`", a.name)));
        }
        schema.cols.push(Col {
            name: a.name,
            ty: Ty::new(base, a.nullable || !a.seen),
        });
    }
    Ok(schema)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unify_types() {
        let i = Ty::non_null(Base::BIGINT);
        let f = Ty::new(Base::Float, true);
        assert_eq!(unify(i, f), Some(Ty::new(Base::Float, true)));
        assert_eq!(unify(i, Ty::non_null(Base::Text)), None);
        assert_eq!(
            unify(Ty::new(Base::Null, true), Ty::non_null(Base::Text)),
            Some(Ty::new(Base::Text, true))
        );
    }

    #[test]
    fn header_annotations() {
        assert_eq!(
            parse_header_cell("column2:10:<int>"),
            ("column2".to_string(), Some(Base::INTEGER))
        );
        assert_eq!(parse_header_cell("plain"), ("plain".to_string(), None));
    }

    #[test]
    fn decimal_types() {
        assert_eq!(
            parse_decimal_type("decimal(10,2)"),
            Some(Base::Decimal(10, 2))
        );
        assert_eq!(parse_decimal_type("NUMERIC"), Some(Base::Decimal(18, 3)));
        assert_eq!(parse_decimal_type("decimal(39,2)"), None);
        let d = |w, s| Ty::non_null(Base::Decimal(w, s));
        assert_eq!(unify(d(3, 2), d(5, 1)), Some(d(6, 2)));
        assert_eq!(unify(d(3, 2), Ty::non_null(Base::BIGINT)), Some(d(21, 2)));
        let w = |w| Ty::non_null(Base::Int(w));
        assert_eq!(unify(w(IntW::U8), w(IntW::I8)), Some(w(IntW::I16)));
        assert_eq!(IntW::arith(IntW::U8, IntW::I8), IntW::I64);
        assert_eq!(unify(w(IntW::U8), w(IntW::I16)), Some(w(IntW::I16)));
        assert_eq!(unify(w(IntW::U64), w(IntW::I64)), Some(w(IntW::I128)));
        assert_eq!(
            parse_header_cell("price:<decimal(10,2)>"),
            ("price".to_string(), Some(Base::Decimal(10, 2)))
        );
    }

    #[test]
    fn schema_encoding_round_trips() {
        let bases = [
            Base::TINYINT,
            Base::SMALLINT,
            Base::INTEGER,
            Base::BIGINT,
            Base::HUGEINT,
            Base::Int(IntW::U8),
            Base::Int(IntW::U16),
            Base::Int(IntW::U32),
            Base::Int(IntW::U64),
            Base::Float,
            Base::Text,
            Base::Bool,
            Base::Date,
            Base::Timestamp,
            Base::Time,
            Base::Interval,
            Base::Decimal(10, 2),
            Base::Decimal(38, 0),
        ];
        let s = Schema {
            cols: bases
                .iter()
                .enumerate()
                .map(|(i, b)| Col {
                    name: format!("c{i}\twith\\odd\nname"),
                    ty: Ty::new(*b, i % 2 == 0),
                })
                .collect(),
            order: vec![
                OrderCol {
                    col: 3,
                    desc: true,
                    nulls_first: false,
                },
                OrderCol {
                    col: 0,
                    desc: false,
                    nulls_first: true,
                },
            ],
        };
        let back = Schema::decode(&s.encode()).unwrap();
        assert_eq!(back.order, s.order);
        assert_eq!(back.cols.len(), s.cols.len());
        for (a, b) in s.cols.iter().zip(&back.cols) {
            assert_eq!(a.name, b.name);
            assert_eq!(a.ty, b.ty);
        }
    }

    #[test]
    fn schema_cache_invalidates() {
        let dir = std::env::temp_dir().join(format!("sqlc-cache-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("t.csv");
        let cache = dir.join("schemas");
        std::fs::write(&p, "a\n1\n").unwrap();
        let s = crate::source::infer_schema(&p, crate::source::Format::Csv, &cache).unwrap();
        assert_eq!(s.cols[0].ty.base, Base::BIGINT);
        // Served from the cache.
        assert_eq!(std::fs::read_dir(&cache).unwrap().count(), 1);
        let s = crate::source::infer_schema(&p, crate::source::Format::Csv, &cache).unwrap();
        assert_eq!(s.cols[0].ty.base, Base::BIGINT);
        // A changed file (other size) is inferred again.
        std::fs::write(&p, "a\nx1\n").unwrap();
        let s = crate::source::infer_schema(&p, crate::source::Format::Csv, &cache).unwrap();
        assert_eq!(s.cols[0].ty.base, Base::Text);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn infer_temporal() {
        let dir = std::env::temp_dir().join(format!("sqlc-infer-t-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("t.csv");
        std::fs::write(
            &p,
            "d,ts,mixed,bad,tz\n2024-01-01,2024-01-01 10:00:00,2024-01-01,2024-13-01,2024-01-01 10:00:00+01\n2024-02-29,2024-02-29T00:00,2024-01-01 10:00,x,2024-06-01 10:00:00Z\n",
        )
        .unwrap();
        let s = infer_csv_schema(&p).unwrap();
        let tys: Vec<_> = s.cols.iter().map(|c| c.ty.base).collect();
        assert_eq!(
            tys,
            vec![
                Base::Date,
                Base::Timestamp,
                Base::Timestamp,
                Base::Text,
                Base::TimestampTz
            ]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn infer() {
        let dir = std::env::temp_dir().join(format!("sqlc-infer-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("t.csv");
        std::fs::write(&p, "a,b,c,d,e\n1,1.5,x,true,\n2,2,\"y,z\",false,\n").unwrap();
        let s = infer_csv_schema(&p).unwrap();
        let tys: Vec<_> = s.cols.iter().map(|c| (c.ty.base, c.ty.nullable)).collect();
        assert_eq!(
            tys,
            vec![
                (Base::BIGINT, false),
                (Base::Float, false),
                (Base::Text, false),
                (Base::Bool, false),
                (Base::Text, true)
            ]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
