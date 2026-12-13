//! Static types and schemas. Every column of every relation has a type known
//! at compile time, which lets the generated C++ use plain structs instead of
//! dynamically typed values.

use crate::temporal;
use std::path::Path;

/// Integer widths (TINYINT .. HUGEINT, UTINYINT .. UBIGINT).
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

    /// Digits of the DECIMAL type holding every value.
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
    /// else the signed type twice as wide as the unsigned one.
    pub fn unify(a: IntW, b: IntW) -> IntW {
        Self::common(a, b, false)
    }

    /// The type integer arithmetic is done in: like `unify`, but mixed
    /// signedness gives BIGINT (HUGEINT for UBIGINT).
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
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
    /// TIME WITH TIME ZONE: a time of day and its UTC offset.
    TimeTz,
    /// (months, days, microseconds).
    Interval,
    /// DECIMAL(width, scale): a 128-bit integer scaled by 10^scale.
    Decimal(u8, u8),
    /// Type of the bare `NULL` literal; unifies with every other type.
    Null,
    /// `T[]`: a list of (nullable) elements; see `Nested`.
    List(NestId),
    /// `STRUCT(a T, ...)`: named (nullable) fields.
    Struct(NestId),
    /// `MAP(K, V)`: entries in insertion order, keys never NULL.
    Map(NestId),
    /// JSON: JSON text, held as a string (and used as VARCHAR
    /// where one is expected).
    Json,
    /// BLOB: bytes, held as a string; shown with `\xHH` escapes.
    Blob,
    /// `ENUM('a', ...)`: one of the values, held as its position (and
    /// ordered by it).
    Enum(NestId),
}

/// A nested type's id: types are interned, so `Base` stays `Copy` and two
/// nested types are equal iff their ids are.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct NestId(u32);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Nested {
    List(Ty),
    Struct(Vec<(String, Ty)>),
    Map(Ty, Ty),
    Enum(Vec<String>),
}

type Interner = (Vec<&'static Nested>, std::collections::HashMap<Nested, u32>);

fn interner() -> &'static std::sync::Mutex<Interner> {
    static I: std::sync::OnceLock<std::sync::Mutex<Interner>> = std::sync::OnceLock::new();
    I.get_or_init(Default::default)
}

fn intern(n: Nested) -> NestId {
    let mut g = interner().lock().unwrap();
    if let Some(&i) = g.1.get(&n) {
        return NestId(i);
    }
    let i = g.0.len() as u32;
    g.0.push(Box::leak(Box::new(n.clone())));
    g.1.insert(n, i);
    NestId(i)
}

/// Element and field types are always nullable, without a
/// collation.
fn member(t: Ty) -> Ty {
    Ty::new(t.storable_member(), true)
}

impl NestId {
    pub fn get(self) -> &'static Nested {
        interner().lock().unwrap().0[self.0 as usize]
    }
}

impl Base {
    /// A list type; `[]` and `[NULL]` keep a NULL element type (DuckDB's
    /// `"NULL"[]`), which unifies with any other list.
    pub fn list(elem: Ty) -> Base {
        Base::List(intern(Nested::List(Ty::new(elem.base, true))))
    }

    pub fn struct_of(fields: Vec<(String, Ty)>) -> Base {
        Base::Struct(intern(Nested::Struct(
            fields.into_iter().map(|(n, t)| (n, member(t))).collect(),
        )))
    }

    pub fn map_of(k: Ty, v: Ty) -> Base {
        Base::Map(intern(Nested::Map(
            Ty::non_null(k.storable_member()),
            member(v),
        )))
    }

    pub fn enum_of(values: Vec<String>) -> Base {
        Base::Enum(intern(Nested::Enum(values)))
    }

    /// An ENUM's values.
    pub fn enum_values(&self) -> Option<&'static [String]> {
        match self {
            Base::Enum(id) => match id.get() {
                Nested::Enum(v) => Some(v),
                _ => None,
            },
            _ => None,
        }
    }

    /// The element type of a list.
    pub fn elem(&self) -> Option<Ty> {
        match self {
            Base::List(id) => match id.get() {
                Nested::List(t) => Some(*t),
                _ => None,
            },
            _ => None,
        }
    }

    pub fn fields(&self) -> Option<&'static [(String, Ty)]> {
        match self {
            Base::Struct(id) => match id.get() {
                Nested::Struct(f) => Some(f),
                _ => None,
            },
            _ => None,
        }
    }

    pub fn map_kv(&self) -> Option<(Ty, Ty)> {
        match self {
            Base::Map(id) => match id.get() {
                Nested::Map(k, v) => Some((*k, *v)),
                _ => None,
            },
            _ => None,
        }
    }

    pub fn is_nested(&self) -> bool {
        matches!(self, Base::List(_) | Base::Struct(_) | Base::Map(_))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Ty {
    pub base: Base,
    pub nullable: bool,
    /// The collation of a VARCHAR (`COLL_*` bits, and above them an ICU
    /// collation (see `icu_locale`); 0 compares bytes). It
    /// travels with the value; comparisons, sorting,
    /// grouping and DISTINCT use the collated key (see `collate.rs`).
    pub coll: u16,
}

pub const COLL_NOCASE: u16 = 1;
pub const COLL_NOACCENT: u16 = 2;
/// Unicode NFC normalization (before NOCASE / NOACCENT).
pub const COLL_NFC: u16 = 4;
/// The bits below a collation's ICU collation (see `icu_coll`).
const ICU_SHIFT: u16 = 3;

/// DuckDB's ICU collations by locale (its `pragma_collations()` but nocase,
/// noaccent, nfc and icu_noaccent).
pub const ICU_LOCALES: [&str; 140] = [
    "aa", "af", "am", "ar", "ar_sa", "as", "az", "bal", "be", "bg", "blo", "bn", "bo", "br", "bs",
    "ca", "ceb", "chr", "cs", "cu", "cy", "da", "de", "de_at", "dsb", "dz", "ee", "el", "en",
    "en_us", "eo", "es", "et", "fa", "fa_af", "ff", "fi", "fil", "fo", "fr", "fr_ca", "fy", "ga",
    "gl", "gu", "ha", "haw", "he", "he_il", "hi", "hr", "hsb", "hu", "hy", "id", "id_id", "ig",
    "is", "it", "ja", "ka", "kk", "kl", "km", "kn", "ko", "kok", "ku", "ky", "lb", "lij", "lkt",
    "ln", "lo", "lt", "lv", "mk", "ml", "mn", "mr", "ms", "mt", "my", "nb", "nb_no", "ne", "nl",
    "nn", "no", "nso", "om", "or", "pa", "pa_in", "pl", "ps", "pt", "ro", "ru", "sa", "se", "sgs",
    "si", "sk", "sl", "smn", "sq", "sr", "sr_ba", "sr_me", "sr_rs", "ssy", "st", "sv", "sw", "ta",
    "te", "th", "tk", "tn", "to", "tr", "ug", "uk", "ur", "uz", "vi", "vo", "wae", "wo", "xh",
    "yi", "yo", "zh", "zh_cn", "zh_hk", "zh_mo", "zh_sg", "zh_tw", "zu",
];

/// The collation bits of ICU collation `name` (any case): a locale, or
/// `icu_noaccent` (accents ignored, case not).
pub fn icu_coll(name: &str) -> Option<u16> {
    let n = name.to_ascii_lowercase();
    let i = if n == "icu_noaccent" {
        Some(ICU_LOCALES.len())
    } else {
        ICU_LOCALES.iter().position(|l| *l == n)
    };
    i.map(|i| (i as u16 + 1) << ICU_SHIFT)
}

/// The ICU collation of collation bits, if any: a locale or `icu_noaccent`.
pub fn icu_locale(coll: u16) -> Option<&'static str> {
    (coll >> ICU_SHIFT).checked_sub(1).map(|i| {
        ICU_LOCALES
            .get(i as usize)
            .copied()
            .unwrap_or("icu_noaccent")
    })
}

/// The name of an ICU collation's bits (to report a conflict).
pub fn has_icu(coll: u16) -> bool {
    coll >> ICU_SHIFT != 0
}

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

    pub fn with_coll(self, coll: u16) -> Self {
        Ty { coll, ..self }
    }

    pub fn is_numeric(&self) -> bool {
        matches!(self.base, Base::Int(_) | Base::Float | Base::Decimal(..))
    }

    pub fn is_temporal(&self) -> bool {
        matches!(self.base, Base::Date | Base::Timestamp)
    }

    /// A member type's base: `NULL` elements are INTEGER (`[NULL]`
    /// is `INTEGER[]` once stored).
    fn storable_member(self) -> Base {
        if self.base == Base::Null {
            Base::INTEGER
        } else {
            self.base
        }
    }

    /// Types stored in a relation never have the `Null` base.
    pub fn storable(self) -> Ty {
        if self.base == Base::Null {
            Ty::new(Base::Text, true)
        } else if self.base.elem().is_some_and(|e| e.base == Base::Null) {
            Ty::new(Base::list(Ty::new(Base::INTEGER, true)), self.nullable)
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
    /// VARCHAR, or JSON (text where a VARCHAR is expected).
    /// Held as a string (`std::string`).
    pub fn is_text(self) -> bool {
        matches!(self, Base::Text | Base::Json | Base::Blob)
    }

    /// Per node of the type (pre-order: a list, then its element; a map,
    /// its key and value; a struct, its fields), 'j' if it is JSON: how
    /// the runtime's JSON functions tell JSON text from VARCHAR.
    pub fn json_nodes(self) -> String {
        fn walk(b: Base, out: &mut String) {
            out.push(match b {
                Base::Json => 'j',
                Base::Blob => 'b',
                _ => '.',
            });
            match b {
                Base::List(_) => walk(b.elem().unwrap().base, out),
                Base::Map(_) => {
                    let (k, v) = b.map_kv().unwrap();
                    walk(k.base, out);
                    walk(v.base, out);
                }
                Base::Struct(_) => {
                    for (_, t) in b.fields().unwrap().iter() {
                        walk(t.base, out);
                    }
                }
                _ => {}
            }
        }
        let mut s = String::new();
        walk(self, &mut s);
        s
    }

    pub fn cpp(&self) -> String {
        match self {
            Base::Int(w) => w.cpp().into(),
            Base::Float => "double".into(),
            Base::Text | Base::Null | Base::Json => "std::string".into(),
            Base::Bool => "bool".into(),
            Base::Date => "castql::Date".into(),
            Base::Time => "castql::Time".into(),
            Base::TimeTz => "castql::TimeTz".into(),
            Base::Blob => "std::string".into(),
            Base::Timestamp => "castql::Timestamp".into(),
            Base::TimestampTz => "castql::TimestampTz".into(),
            Base::Interval => "castql::Interval".into(),
            Base::Decimal(_, s) => format!("castql::Dec<{s}>"),
            Base::List(_) => format!("castql::List<{}>", self.elem().unwrap().cpp()),
            Base::Struct(_) => {
                let f = self.fields().unwrap();
                let names: Vec<String> =
                    f.iter().map(|(n, _)| crate::codegen::cpp_str(n)).collect();
                let tys: Vec<String> = f.iter().map(|(_, t)| t.cpp()).collect();
                format!(
                    "castql::Struct<castql::Names<{}>{}{}>",
                    names.join(", "),
                    if tys.is_empty() { "" } else { ", " },
                    tys.join(", ")
                )
            }
            Base::Map(_) => {
                let (k, v) = self.map_kv().unwrap();
                format!("castql::Map<{}, {}>", k.cpp(), v.cpp())
            }
            Base::Enum(_) => {
                let names: Vec<String> = self
                    .enum_values()
                    .unwrap()
                    .iter()
                    .map(|n| crate::codegen::cpp_str(n))
                    .collect();
                format!("castql::Enum<castql::Names<{}>>", names.join(", "))
            }
        }
    }

    pub fn sql_name(&self) -> String {
        match self {
            Base::Int(w) => w.sql_name().into(),
            Base::Float => "DOUBLE".into(),
            Base::Text => "VARCHAR".into(),
            Base::Json => "JSON".into(),
            Base::Bool => "BOOLEAN".into(),
            Base::Date => "DATE".into(),
            Base::Time => "TIME".into(),
            Base::Timestamp => "TIMESTAMP".into(),
            Base::TimestampTz => "TIMESTAMP WITH TIME ZONE".into(),
            Base::TimeTz => "TIME WITH TIME ZONE".into(),
            Base::Blob => "BLOB".into(),
            Base::Interval => "INTERVAL".into(),
            Base::Decimal(w, s) => format!("DECIMAL({w},{s})"),
            Base::Null => "NULL".into(),
            Base::List(_) => match self.elem().unwrap().base {
                Base::Null => "\"NULL\"[]".into(),
                b => format!("{}[]", b.sql_name()),
            },
            Base::Struct(_) => {
                let f: Vec<String> = self
                    .fields()
                    .unwrap()
                    .iter()
                    .map(|(n, t)| format!("{} {}", sql_ident(n), t.base.sql_name()))
                    .collect();
                format!("STRUCT({})", f.join(", "))
            }
            Base::Map(_) => {
                let (k, v) = self.map_kv().unwrap();
                format!("MAP({}, {})", k.base.sql_name(), v.base.sql_name())
            }
            Base::Enum(_) => {
                let v: Vec<String> = self
                    .enum_values()
                    .unwrap()
                    .iter()
                    .map(|n| format!("'{}'", n.replace('\'', "''")))
                    .collect();
                format!("ENUM({})", v.join(", "))
            }
        }
    }

    /// The DECIMAL type that holds every value of a numeric type exactly
    /// (BIGINT is DECIMAL(19,0), INTEGER DECIMAL(10,0)).
    pub fn as_decimal(&self) -> Option<(u8, u8)> {
        match self {
            Base::Decimal(w, s) => Some((*w, *s)),
            Base::Int(w) => Some((w.digits(), 0)),
            _ => None,
        }
    }
}

/// DECIMAL(w, s) with the width capped at the maximum of 38.
pub fn decimal(int_digits: u32, scale: u32) -> Base {
    let s = scale.min(38);
    Base::Decimal((int_digits + s).clamp(1, 38) as u8, s as u8)
}

/// A field name as shown in a STRUCT type: quoted if needed.
fn sql_ident(n: &str) -> String {
    let plain = !n.is_empty()
        && n.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        && !n.starts_with(|c: char| c.is_ascii_digit());
    if plain {
        n.to_string()
    } else {
        format!("\"{}\"", n.replace('"', "\"\""))
    }
}

/// Least common type of two types, used for CASE, COALESCE, UNION, join keys.
pub fn unify(a: Ty, b: Ty) -> Option<Ty> {
    let nullable = a.nullable || b.nullable;
    let base = match (a.base, b.base) {
        (x, y) if x == y => x,
        (Base::Null, y) => y,
        (x, Base::Null) => x,
        (Base::List(_), Base::List(_)) => Base::list(unify(a.base.elem()?, b.base.elem()?)?),
        (Base::Struct(_), Base::Struct(_)) => {
            let (fa, fb) = (a.base.fields()?, b.base.fields()?);
            if fa.len() != fb.len() {
                return None;
            }
            let mut f = vec![];
            for ((na, ta), (nb, tb)) in fa.iter().zip(fb) {
                if !na.eq_ignore_ascii_case(nb) {
                    return None;
                }
                f.push((na.clone(), unify(*ta, *tb)?));
            }
            Base::struct_of(f)
        }
        (Base::Map(_), Base::Map(_)) => {
            let ((ka, va), (kb, vb)) = (a.base.map_kv()?, b.base.map_kv()?);
            Base::map_of(unify(ka, kb)?, unify(va, vb)?)
        }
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
        (Base::Json, Base::Text) | (Base::Text, Base::Json) => Base::Text,
        (Base::Date | Base::Timestamp, Base::TimestampTz)
        | (Base::TimestampTz, Base::Date | Base::Timestamp) => Base::TimestampTz,
        (Base::Time, Base::TimeTz) | (Base::TimeTz, Base::Time) => Base::TimeTz,
        (Base::Blob, Base::Text) | (Base::Text, Base::Blob) => Base::Blob,
        // Other ENUMs and VARCHAR: as text.
        (Base::Enum(_) | Base::Text, Base::Enum(_) | Base::Text) => Base::Text,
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
                "timetz" => Some(Base::TimeTz),
                "blob" => Some(Base::Blob),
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
/// the file's path, size and modification time, and by the castql binary
/// (so a new castql with other inference rules never reuses old entries).
pub fn infer_csv_schema(path: &Path, opts: &crate::source::CsvOpts) -> Result<Schema, String> {
    let err = |e: &dyn std::fmt::Display| format!("{}: {}", path.display(), e);
    let mut b = csv::ReaderBuilder::new();
    b.has_headers(opts.header)
        .delimiter(opts.delim.unwrap_or(b','))
        .quote(opts.quote)
        .comment(opts.comment);
    if opts.escape != opts.quote {
        b.escape(Some(opts.escape)).double_quote(false);
    }
    let mut data = std::fs::read(path).map_err(|e| err(&e))?;
    // Lines skipped before the header (comment lines do not count).
    let mut cut = 0;
    let mut left = opts.skip;
    while left > 0 && cut < data.len() {
        if opts.comment != Some(data[cut]) {
            left -= 1;
        }
        match data[cut..].iter().position(|&c| c == b'\n') {
            Some(i) => cut += i + 1,
            None => cut = data.len(),
        }
    }
    data.drain(..cut);
    let mut rdr = b.from_reader(std::io::Cursor::new(data));
    let headers = if opts.header {
        rdr.headers().map_err(|e| err(&e))?.clone()
    } else {
        // Names column0, column1, ... (as many as the first record).
        let mut first = csv::StringRecord::new();
        let mut peek = b.from_reader(std::io::Cursor::new(rdr.get_ref().get_ref().clone()));
        peek.read_record(&mut first).map_err(|e| err(&e))?;
        (0..first.len()).map(|i| format!("column{i}")).collect()
    };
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
            if v.is_empty() || opts.nullstr.iter().any(|n| n == v) {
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
        let dir = std::env::temp_dir().join(format!("castql-cache-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("t.csv");
        let cache = dir.join("schemas");
        std::fs::write(&p, "a\n1\n").unwrap();
        let s = crate::source::infer_schema(
            &p,
            crate::source::Format::Csv,
            &Default::default(),
            "",
            &cache,
        )
        .unwrap();
        assert_eq!(s.cols[0].ty.base, Base::BIGINT);
        // Served from the cache.
        assert_eq!(std::fs::read_dir(&cache).unwrap().count(), 1);
        let s = crate::source::infer_schema(
            &p,
            crate::source::Format::Csv,
            &Default::default(),
            "",
            &cache,
        )
        .unwrap();
        assert_eq!(s.cols[0].ty.base, Base::BIGINT);
        // A changed file (other size) is inferred again.
        std::fs::write(&p, "a\nx1\n").unwrap();
        let s = crate::source::infer_schema(
            &p,
            crate::source::Format::Csv,
            &Default::default(),
            "",
            &cache,
        )
        .unwrap();
        assert_eq!(s.cols[0].ty.base, Base::Text);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn infer_temporal() {
        let dir = std::env::temp_dir().join(format!("castql-infer-t-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("t.csv");
        std::fs::write(
            &p,
            "d,ts,mixed,bad,tz\n2024-01-01,2024-01-01 10:00:00,2024-01-01,2024-13-01,2024-01-01 10:00:00+01\n2024-02-29,2024-02-29T00:00,2024-01-01 10:00,x,2024-06-01 10:00:00Z\n",
        )
        .unwrap();
        let s = infer_csv_schema(&p, &Default::default()).unwrap();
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
        let dir = std::env::temp_dir().join(format!("castql-infer-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("t.csv");
        std::fs::write(&p, "a,b,c,d,e\n1,1.5,x,true,\n2,2,\"y,z\",false,\n").unwrap();
        let s = infer_csv_schema(&p, &Default::default()).unwrap();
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
