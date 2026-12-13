//! Typing rules for operators, scalar functions and aggregates (DuckDB
//! semantics). Every rule returns a fully typed `Expr`; code generation never
//! has to re-derive types.

use crate::ir::{AggCall, AggKind, Expr, ExprKind, Func, Lit, Part};
use crate::temporal;
use crate::types::{decimal, parse_decimal_type, unify, Base, IntW, Ty};

type R<T> = Result<T, String>;

pub fn type_err(what: &str, args: &[&Expr]) -> String {
    let tys: Vec<String> = args.iter().map(|a| a.ty.sql_name()).collect();
    format!("type error: {what} (got {})", tys.join(", "))
}

fn mk(f: Func, args: Vec<Expr>, mut ty: Ty) -> Expr {
    // A VARCHAR computed from collated VARCHARs keeps their collation (as
    // DuckDB's `upper(x COLLATE NOCASE)` or `||`).
    if ty.base == Base::Text && ty.coll == 0 {
        if let Some(a) = args
            .iter()
            .find(|a| a.ty.base == Base::Text && a.ty.coll != 0)
        {
            ty.coll = a.ty.coll;
        }
    }
    Expr {
        kind: ExprKind::Call(f, args),
        ty,
    }
}

fn any_nullable(args: &[Expr]) -> bool {
    args.iter().any(|a| a.ty.nullable)
}

/// Gives an untyped NULL literal a concrete type from its context.
fn fill_null(e: &mut Expr, base: Base) {
    if e.ty.base == Base::Null {
        e.ty = Ty::new(base, true);
    }
}

fn is_null_lit(e: &Expr) -> bool {
    e.ty.base == Base::Null
}

/// The DECIMAL type of a numeric operand.
fn dec_of(e: &Expr) -> Option<(u32, u32)> {
    e.ty.base.as_decimal().map(|(w, s)| (w as u32, s as u32))
}

/// An integer literal takes the type of a narrower integer operand if its
/// value fits (`tinyint_col + 1` is a TINYINT).
pub fn adapt_lit(mut e: Expr, other: &Expr) -> Expr {
    if let (ExprKind::Lit(Lit::Int(v)), Base::Int(w), Base::Int(o)) =
        (&e.kind, e.ty.base, other.ty.base)
    {
        // Only literals that still have their default type (not `5::INTEGER`).
        if w == IntW::of_literal(*v) && o.fits(*v) && !is_default_lit(other) {
            e.ty.base = Base::Int(o);
        }
    }
    e
}

/// An integer literal with its default type (it adapts to other operands).
fn is_default_lit(e: &Expr) -> bool {
    matches!((&e.kind, e.ty.base), (ExprKind::Lit(Lit::Int(v)), Base::Int(w)) if w == IntW::of_literal(*v))
}

/// Integer literals among `es` adapt to the common type of the others.
fn adapt_all(es: &mut [&mut Expr]) {
    let mut ty: Option<Ty> = None;
    for e in es
        .iter()
        .filter(|e| !is_default_lit(e) && e.ty.base != Base::Null)
    {
        ty = match ty {
            None => Some(e.ty),
            Some(t) => unify(t, e.ty),
        };
    }
    if let Some(t) = ty {
        let proto = Expr::lit(Lit::Null, t);
        for e in es.iter_mut() {
            **e = adapt_lit(e.clone(), &proto);
        }
    }
}

/// The name error messages use for an integer type.
pub fn int_label(w: IntW) -> String {
    let bits = w.bits();
    if w.signed() {
        format!("INT{bits}")
    } else {
        format!("UINT{bits}")
    }
}

/// A string literal compared with a typed value is cast to that type at
/// compile time (`date_col >= '2024-01-01'`, `id = '2'`).
fn implicit_text(e: Expr, other: &Expr) -> R<Expr> {
    let target = other.ty.base;
    match (&e.kind, target) {
        // Not constants in Rust: converted when the program runs.
        (ExprKind::Lit(Lit::Text(_)), Base::Blob | Base::TimeTz) => Ok(cast(e, target)),
        (ExprKind::Lit(Lit::Text(t)), b) if !matches!(b, Base::Text | Base::Null) => {
            const_cast(&Lit::Text(t.clone()), Base::Text, b)
                .map(|l| Expr::lit(l, Ty::non_null(b)))
                .ok_or_else(|| {
                    let name = match b {
                        Base::Int(w) => int_label(w),
                        b => b.sql_name(),
                    };
                    format!("Conversion Error: Could not convert string '{t}' to {name}")
                })
        }
        _ => Ok(e),
    }
}

/// JSON and ENUMs used as VARCHAR (comparisons, `||`, LIKE, ...).
fn json_as_text(mut x: Expr) -> Expr {
    if x.ty.base == Base::Json {
        x.ty.base = Base::Text;
    }
    if matches!(x.ty.base, Base::Enum(_)) {
        return cast(x, Base::Text);
    }
    x
}

/// Arguments of functions that keep an ENUM as it is (others read it as
/// VARCHAR).
fn enum_kept(name: &str) -> bool {
    matches!(
        name,
        "typeof"
            | "coalesce"
            | "ifnull"
            | "nullif"
            | "hash"
            | "to_json"
            | "list_value"
            | "array_value"
            | "struct_pack"
            | "row"
            | "greatest"
            | "least"
            | "list_pack"
    ) || name.starts_with("enum_")
}

fn enum_as_text(args: Vec<Expr>) -> Vec<Expr> {
    args.into_iter()
        .map(|a| {
            if matches!(a.ty.base, Base::Enum(_)) {
                cast(a, Base::Text)
            } else {
                a
            }
        })
        .collect()
}

pub fn binary(op: Func, l: Expr, r: Expr) -> R<Expr> {
    use Func::*;
    // Values of one ENUM compare by position; otherwise as text.
    if matches!(l.ty.base, Base::Enum(_))
        && l.ty.base == r.ty.base
        && matches!(op, Eq | Ne | Lt | Le | Gt | Ge)
    {
        let n = l.ty.nullable || r.ty.nullable;
        return Ok(mk(op, vec![l, r], Ty::new(Base::Bool, n)));
    }
    let (mut l, mut r) = (json_as_text(l), json_as_text(r));
    if matches!(op, Eq | Ne | Lt | Le | Gt | Ge) {
        l = implicit_text(l, &r)?;
        r = implicit_text(r, &l)?;
    }
    // NULL takes the type of the other side (or a default for NULL op NULL).
    let default = match op {
        And | Or => Base::Bool,
        Concat => Base::Text,
        _ => Base::INTEGER,
    };
    let pick = |other: &Expr| {
        if op == Concat || is_null_lit(other) {
            default
        } else {
            other.ty.base
        }
    };
    let (lb, rb) = (pick(&r), pick(&l));
    fill_null(&mut l, lb);
    fill_null(&mut r, rb);
    l = adapt_lit(l, &r);
    r = adapt_lit(r, &l);
    let nullable = l.ty.nullable || r.ty.nullable;
    let (lt, rt) = (l.ty.base, r.ty.base);
    // BLOB || BLOB is bytes; with text, the BLOB is shown as text.
    if op == Concat && (lt == Base::Blob || rt == Base::Blob) {
        if lt == rt {
            return Ok(mk(op, vec![l, r], Ty::new(Base::Blob, nullable)));
        }
        let text = |e: Expr| {
            if e.ty.base == Base::Blob {
                cast(e, Base::Text)
            } else {
                e
            }
        };
        return binary(op, text(l), text(r));
    }
    let base = match op {
        Add | Sub | Mul | IntDiv | Mod | Div if !l.ty.is_numeric() || !r.ty.is_numeric() => {
            return temporal_arith(op, l, r);
        }
        Add | Sub | Mul | IntDiv | Mod | Div
            if matches!(lt, Base::Decimal(..)) || matches!(rt, Base::Decimal(..)) =>
        {
            return decimal_arith(op, l, r);
        }
        Add | Sub | Mul | IntDiv | Mod if lt.is_int() && rt.is_int() => {
            // Integer arithmetic happens in the common type (checked for overflow).
            let (Base::Int(a), Base::Int(b)) = (lt, rt) else {
                unreachable!()
            };
            let t = Base::Int(IntW::arith(a, b));
            return Ok(mk(op, vec![cast(l, t), cast(r, t)], Ty::new(t, nullable)));
        }
        Add | Sub | Mul | IntDiv | Mod | Div => Base::Float,
        Concat => Base::Text,
        Eq | Ne | Lt | Le | Gt | Ge => {
            let int_float = |a: Base, b: Base| a.is_int() && b == Base::Float;
            if lt != rt && !int_float(lt, rt) && !int_float(rt, lt) {
                // Compare in the common type (DECIMAL scales, DATE vs TIMESTAMP).
                let Some(t) = unify(l.ty, r.ty) else {
                    return Err(type_err(
                        &format!("cannot compare with {}", op_sym(op)),
                        &[&l, &r],
                    ));
                };
                l = cast(l, t.base);
                r = cast(r, t.base);
            }
            Base::Bool
        }
        And | Or => {
            if lt != Base::Bool || rt != Base::Bool {
                return Err(type_err(
                    &format!("{} needs boolean operands", op_sym(op)),
                    &[&l, &r],
                ));
            }
            Base::Bool
        }
        other => {
            return Err(format!(
                "internal error: {other:?} is not a binary operator"
            ))
        }
    };
    Ok(mk(op, vec![l, r], Ty::new(base, nullable)))
}

/// DECIMAL arithmetic: `+ -` align scales and add a digit,
/// `*` adds widths and scales, `%` aligns scales, `/` and `//` are DOUBLE, and
/// anything with a DOUBLE is DOUBLE.
fn decimal_arith(op: Func, l: Expr, r: Expr) -> R<Expr> {
    use Func::*;
    let nullable = l.ty.nullable || r.ty.nullable;
    if matches!(op, Div | IntDiv) || l.ty.base == Base::Float || r.ty.base == Base::Float {
        let (l, r) = (cast(l, Base::Float), cast(r, Base::Float));
        let f = if op == IntDiv { Div } else { op };
        return Ok(mk(f, vec![l, r], Ty::new(Base::Float, nullable)));
    }
    let ((w1, s1), (w2, s2)) = (dec_of(&l).unwrap(), dec_of(&r).unwrap());
    if op == Mul {
        if s1 + s2 > 38 {
            return Err(type_err(
                "DECIMAL multiplication exceeds scale 38",
                &[&l, &r],
            ));
        }
        let (l, r) = (cast(l, decimal(w1 - s1, s1)), cast(r, decimal(w2 - s2, s2)));
        let base = decimal(w1 + w2 - s1 - s2, s1 + s2);
        return Ok(mk(Mul, vec![l, r], Ty::new(base, nullable)));
    }
    let s = s1.max(s2);
    let int = (w1 - s1).max(w2 - s2);
    let (l, r) = (cast(l, decimal(w1 - s1, s)), cast(r, decimal(w2 - s2, s)));
    let base = decimal(if op == Mod { int } else { int + 1 }, s);
    Ok(mk(op, vec![l, r], Ty::new(base, nullable)))
}

/// Arithmetic with DATE, TIMESTAMP and INTERVAL operands.
fn temporal_arith(op: Func, l: Expr, r: Expr) -> R<Expr> {
    use Base::*;
    use Func::*;
    let nullable = l.ty.nullable || r.ty.nullable;
    let (lt, rt) = (l.ty.base, r.ty.base);
    let res = |b: Base, l: Expr, r: Expr| Ok(mk(op, vec![l, r], Ty::new(b, nullable)));
    match (op, lt, rt) {
        (Add, Date, Int(_)) | (Add, Int(_), Date) | (Sub, Date, Int(_)) => res(Date, l, r),
        (Sub, Date, Date) => res(Base::BIGINT, l, r),
        (Add, Date | Timestamp, Interval) | (Add, Interval, Date | Timestamp) => {
            res(Timestamp, l, r)
        }
        (Sub, Date | Timestamp, Interval) => res(Timestamp, l, r),
        (Add | Sub, TimestampTz, Interval) | (Add, Interval, TimestampTz) => res(TimestampTz, l, r),
        (Sub, TimestampTz, TimestampTz | Timestamp | Date)
        | (Sub, Timestamp | Date, TimestampTz) => {
            res(Interval, cast(l, TimestampTz), cast(r, TimestampTz))
        }
        (Add | Sub, Time, Interval) | (Add, Interval, Time) => res(Time, l, r),
        (Add | Sub, TimeTz, Interval) | (Add, Interval, TimeTz) => res(TimeTz, l, r),
        (Add, Date, TimeTz) | (Add, TimeTz, Date) => res(TimestampTz, l, r),
        (Add, Date, Time) | (Add, Time, Date) => res(Timestamp, l, r),
        (Sub, Timestamp, Timestamp) | (Sub, Timestamp, Date) | (Sub, Date, Timestamp) => {
            res(Interval, cast(l, Timestamp), cast(r, Timestamp))
        }
        (Add | Sub, Interval, Interval) => res(Interval, l, r),
        (Mul, Interval, Int(_)) | (Mul, Int(_), Interval) => res(Interval, l, r),
        (Div, Interval, Int(_)) => res(Interval, l, r),
        _ if [lt, rt]
            .iter()
            .all(|b| !matches!(b, Date | Timestamp | TimestampTz | Time | TimeTz | Interval)) =>
        {
            Err(type_err(
                &format!("operator {} needs numeric operands", op_sym(op)),
                &[&l, &r],
            ))
        }
        _ => Err(type_err(
            &format!(
                "operator {} is not defined for these operand types",
                op_sym(op)
            ),
            &[&l, &r],
        )),
    }
}

/// Casts a literal at compile time; `None` if it must be left to the runtime
/// (or cannot be converted).
pub fn const_cast(l: &Lit, from: Base, to: Base) -> Option<Lit> {
    use Base::*;
    Some(match (l, to) {
        (Lit::Null, _) => Lit::Null,
        (Lit::Text(t), Int(w)) => {
            let v: i128 = t
                .trim()
                .strip_prefix('+')
                .unwrap_or(t.trim())
                .parse()
                .ok()?;
            w.fits(v).then_some(Lit::Int(v))?
        }
        (Lit::Text(t), Float) => Lit::Float(t.trim().parse().ok()?),
        (Lit::Text(t), Bool) => match t.trim().to_ascii_lowercase().as_str() {
            "true" => Lit::Bool(true),
            "false" => Lit::Bool(false),
            _ => return None,
        },
        (Lit::Text(t), Text) => Lit::Text(t.clone()),
        // A timestamp text casts to its date.
        (Lit::Text(t), Date) => Lit::Date(temporal::parse_date(t).or_else(|| {
            i32::try_from(temporal::parse_timestamp(t)?.div_euclid(temporal::MICROS_PER_DAY)).ok()
        })?),
        (Lit::Text(t), Timestamp) => Lit::Timestamp(temporal::parse_timestamp(t)?),
        (Lit::Text(t), Time) => Lit::Time(temporal::parse_time(t)?),
        (Lit::Timestamp(t), Time) => Lit::Time(t.rem_euclid(temporal::MICROS_PER_DAY)),
        (Lit::Text(t), Interval) => {
            let (m, d, u) = temporal::parse_interval(t)?;
            Lit::Interval(m, d, u)
        }
        (Lit::Text(t), Decimal(w, s)) => {
            let (v, _, sc) = temporal::parse_decimal(t)?;
            dec_fit(temporal::rescale(v, sc, s)?, w)?
        }
        (Lit::Int(i), Decimal(w, s)) => dec_fit(temporal::rescale(*i, 0, s)?, w)?,
        (Lit::Int(i), Float) => Lit::Float(*i as f64),
        (Lit::Int(i), Int(w)) => w.fits(*i).then_some(Lit::Int(*i))?,
        (Lit::Int(i), Text) => Lit::Text(i.to_string()),
        (Lit::Decimal(v), Decimal(w, s)) => {
            let Decimal(_, fs) = from else { return None };
            dec_fit(temporal::rescale(*v, fs, s)?, w)?
        }
        (Lit::Decimal(v), Int(w)) => {
            let Decimal(_, fs) = from else { return None };
            let v = temporal::rescale(*v, fs, 0)?;
            w.fits(v).then_some(Lit::Int(v))?
        }
        (Lit::Decimal(v), Float) => {
            let Decimal(_, fs) = from else { return None };
            Lit::Float(*v as f64 / 10f64.powi(fs as i32))
        }
        (Lit::Date(d), Timestamp) => Lit::Timestamp(*d as i64 * temporal::MICROS_PER_DAY),
        (l, b) if from == b => l.clone(),
        _ => return None,
    })
}

fn dec_fit(v: i128, w: u8) -> Option<Lit> {
    (v.unsigned_abs() < 10u128.pow(w as u32)).then_some(Lit::Decimal(v))
}

pub fn op_sym(f: Func) -> &'static str {
    use Func::*;
    match f {
        Add => "+",
        Sub => "-",
        Mul => "*",
        Div => "/",
        IntDiv => "//",
        Mod => "%",
        Eq => "=",
        Ne => "<>",
        Lt => "<",
        Le => "<=",
        Gt => ">",
        Ge => ">=",
        And => "AND",
        Or => "OR",
        Concat => "||",
        _ => "?",
    }
}

pub fn not(mut x: Expr) -> R<Expr> {
    fill_null(&mut x, Base::Bool);
    if x.ty.base != Base::Bool {
        return Err(type_err("NOT needs a boolean operand", &[&x]));
    }
    let ty = x.ty;
    Ok(mk(Func::Not, vec![x], ty))
}

pub fn neg(mut x: Expr) -> R<Expr> {
    fill_null(&mut x, Base::INTEGER);
    if let ExprKind::Lit(Lit::Decimal(v)) = &x.kind {
        return Ok(Expr::lit(Lit::Decimal(-v), x.ty));
    }
    if let ExprKind::Lit(Lit::Interval(m, d, u)) = &x.kind {
        return Ok(Expr::lit(Lit::Interval(-m, -d, -u), x.ty));
    }
    if !x.ty.is_numeric() && x.ty.base != Base::Interval {
        return Err(type_err("unary - needs a number", &[&x]));
    }
    if let (ExprKind::Lit(Lit::Int(i)), Base::Int(w)) = (&x.kind, x.ty.base) {
        if let Some(v) = i.checked_neg().filter(|v| w.fits(*v)) {
            return Ok(Expr::lit(Lit::Int(v), x.ty));
        }
    }
    if let ExprKind::Lit(Lit::Float(f)) = &x.kind {
        return Ok(Expr::lit(Lit::Float(-f), x.ty));
    }
    let ty = x.ty;
    Ok(mk(Func::Neg, vec![x], ty))
}

pub fn is_null(x: Expr, negated: bool) -> Expr {
    let f = if negated {
        Func::IsNotNull
    } else {
        Func::IsNull
    };
    mk(f, vec![x], Ty::non_null(Base::Bool))
}

/// `l IS [NOT] DISTINCT FROM r`: typed like `=`, but never NULL.
pub fn distinct(l: Expr, r: Expr, negated: bool) -> R<Expr> {
    let eq = binary(Func::Eq, l, r)?;
    let ExprKind::Call(_, args) = eq.kind else {
        unreachable!()
    };
    let f = if negated {
        Func::IsNotDistinct
    } else {
        Func::IsDistinct
    };
    Ok(mk(f, args, Ty::non_null(Base::Bool)))
}

/// Fails for unsupported casts (TIME is only convertible
/// from text and timestamps, and to text).
pub fn check_cast(from: Base, to: Base) -> R<()> {
    use Base::*;
    let ok = match (from, to) {
        (a, b) if a == b => true,
        (_, Json) | (Json, _) => true,
        (List(_), List(_)) => {
            return check_cast(from.elem().unwrap().base, to.elem().unwrap().base)
        }
        (Map(_), Map(_)) => {
            let ((k1, v1), (k2, v2)) = (from.map_kv().unwrap(), to.map_kv().unwrap());
            check_cast(k1.base, k2.base)?;
            return check_cast(v1.base, v2.base);
        }
        (Struct(_), Struct(_)) => {
            let (a, b) = (from.fields().unwrap(), to.fields().unwrap());
            if a.len() != b.len() {
                false
            } else {
                for ((_, x), (_, y)) in a.iter().zip(b) {
                    check_cast(x.base, y.base)?;
                }
                true
            }
        }
        (List(_) | Map(_) | Struct(_), Text) => true,
        (Null, _) => true,
        (_, List(_) | Map(_) | Struct(_)) | (List(_) | Map(_) | Struct(_), _) => false,
        (_, Text) | (Text, _) | (Enum(_), Enum(_)) => true,
        (Blob | Enum(_), _) | (_, Blob | Enum(_)) => false,
        (Time, TimeTz) | (TimeTz, Time) | (Timestamp | TimestampTz, TimeTz) => true,
        (TimeTz, _) | (_, TimeTz) => false,
        (Timestamp, Time) => true,
        (Time, _) | (_, Time) => false,
        (TimestampTz, Date | Timestamp) | (Date | Timestamp, TimestampTz) => true,
        (TimestampTz, _) | (_, TimestampTz) => false,
        _ => true,
    };
    if ok {
        Ok(())
    } else {
        Err(format!(
            "Conversion Error: Unimplemented type for cast ({} -> {})",
            from.sql_name(),
            to.sql_name()
        ))
    }
}

pub fn cast(mut x: Expr, base: Base) -> Expr {
    if x.ty.base == Base::Null {
        return Expr::lit(Lit::Null, Ty::new(base, true));
    }
    if x.ty.base == base {
        return x;
    }
    let ty = Ty::new(base, x.ty.nullable);
    // JSON is text: VARCHAR to JSON validates it, other values are written
    // as JSON, and JSON is read into other types.
    if base == Base::Json {
        if x.ty.base == Base::Text {
            return mk(Func::Rt("json_check"), vec![x], ty);
        }
        let nodes = Expr::lit(Lit::Text(x.ty.base.json_nodes()), Ty::non_null(Base::Text));
        return mk(Func::RtVar("to_json"), vec![x, nodes], ty);
    }
    if x.ty.base == Base::Json {
        if base == Base::Text {
            x.ty.base = Base::Text;
            return x;
        }
        let nodes = Expr::lit(Lit::Text(base.json_nodes()), Ty::non_null(Base::Text));
        return mk(Func::RtVar("from_json"), vec![x, nodes], ty);
    }
    // BLOB is bytes in a string: VARCHAR is read with \xHH escapes, and
    // BLOB shown with them.
    if base == Base::Blob && x.ty.base == Base::Text {
        return mk(Func::Rt("blob_parse"), vec![x], ty);
    }
    if x.ty.base == Base::Blob && base == Base::Text {
        return mk(Func::Rt("blob_text"), vec![x], ty);
    }
    if let ExprKind::Lit(l) = &x.kind {
        if let Some(l) = const_cast(l, x.ty.base, base) {
            return Expr::lit(l, Ty::non_null(base));
        }
    }
    mk(Func::Cast(base), vec![x], ty)
}

/// TRY_CAST(x AS base): NULL instead of a conversion error.
pub fn try_cast(x: Expr, base: Base) -> Expr {
    if x.ty.base == Base::Null || x.ty.base == base || base == Base::Text {
        return cast(x, base);
    }
    if base == Base::Blob && x.ty.base == Base::Text {
        return mk(Func::Rt("try_blob_parse"), vec![x], Ty::new(base, true));
    }
    if let ExprKind::Lit(l) = &x.kind {
        if let Some(l) = const_cast(l, x.ty.base, base) {
            return Expr::lit(l, Ty::non_null(base));
        }
    }
    mk(Func::TryCast(base), vec![x], Ty::new(base, true))
}

pub fn like(x: Expr, p: Expr, ci: bool, negated: bool) -> R<Expr> {
    let mut x = json_as_text(x);
    let mut p = json_as_text(p);
    fill_null(&mut x, Base::Text);
    fill_null(&mut p, Base::Text);
    if x.ty.base != Base::Text || p.ty.base != Base::Text {
        return Err(type_err("LIKE needs text operands", &[&x, &p]));
    }
    let nullable = x.ty.nullable || p.ty.nullable;
    let e = mk(
        if ci { Func::ILike } else { Func::Like },
        vec![x, p],
        Ty::new(Base::Bool, nullable),
    );
    if negated {
        not(e)
    } else {
        Ok(e)
    }
}

pub fn case(whens: Vec<(Expr, Expr)>, els: Option<Expr>) -> R<Expr> {
    let mut whens = whens;
    for (c, _) in whens.iter_mut() {
        fill_null(c, Base::Bool);
        if c.ty.base != Base::Bool {
            return Err(type_err("WHEN condition must be boolean", &[c]));
        }
    }
    let mut els = els;
    {
        let mut rs: Vec<&mut Expr> = whens.iter_mut().map(|w| &mut w.1).collect();
        rs.extend(els.iter_mut());
        adapt_all(&mut rs);
    }
    let mut ty = whens[0].1.ty;
    for r in whens.iter().map(|w| &w.1).chain(els.iter()) {
        ty = unify(ty, r.ty)
            .ok_or_else(|| type_err("CASE branches have incompatible types", &[&whens[0].1, r]))?;
    }
    if els.is_none() {
        ty.nullable = true;
    }
    Ok(Expr {
        kind: ExprKind::Case(whens, els.map(Box::new)),
        ty: ty.storable(),
    })
}

/// enum_code, enum_first, enum_last, enum_range, enum_range_boundary.
fn enum_scalar(name: &str, args: &[Expr]) -> R<Option<Expr>> {
    if !name.starts_with("enum_") {
        return Ok(None);
    }
    let vals = |i: usize| -> R<&'static [String]> {
        args.get(i)
            .and_then(|a| a.ty.base.enum_values())
            .ok_or_else(|| format!("{name}() needs an ENUM argument"))
    };
    let text = |s: &str| Expr::lit(Lit::Text(s.to_string()), Ty::non_null(Base::Text));
    let list = |v: &[String]| crate::nested::list_value(v.iter().map(|s| text(s)).collect());
    Ok(Some(match name {
        "enum_first" | "enum_last" => {
            let v = vals(0)?;
            let s = if name == "enum_first" {
                v.first()
            } else {
                v.last()
            };
            text(s.map_or("", |s| s))
        }
        "enum_range" => list(vals(0)?)?,
        "enum_code" => {
            let v = vals(0)?;
            let w = match v.len() {
                ..=255 => IntW::U8,
                ..=65535 => IntW::U16,
                _ => IntW::U32,
            };
            let a = args[0].clone();
            let n = a.ty.nullable;
            mk(Func::Rt("enum_code"), vec![a], Ty::new(Base::Int(w), n))
        }
        _ => return Ok(None),
    }))
}

/// Splits `a, b(c, d), e` at top-level commas.
fn split_top(s: &str) -> Vec<&str> {
    let (mut depth, mut start, mut out, mut q) = (0, 0, vec![], false);
    let mut sq = false;
    for (i, c) in s.char_indices() {
        match c {
            '\'' if !q => sq = !sq,
            _ if sq => {}
            '"' => q = !q,
            '(' | '[' if !q => depth += 1,
            ')' | ']' if !q => depth -= 1,
            ',' if depth == 0 && !q => {
                out.push(s[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(s[start..].trim());
    out
}

/// Maps a SQL type name to a base type.
pub fn type_base(name: &str) -> R<Base> {
    let t = name.trim();
    // LIST: `T[]`, `T[n]` (a fixed-size ARRAY, read as a list), `LIST(T)`.
    if t.ends_with(']') {
        if let Some(open) = t.rfind('[') {
            let elem = type_base(&t[..open])?;
            return Ok(Base::list(Ty::new(elem, true)));
        }
    }
    let upper = t.to_uppercase();
    let inner = |kw: &str| -> Option<&str> {
        let rest = t.get(kw.len()..)?.trim_start();
        (upper.starts_with(kw) && rest.starts_with('(') && rest.ends_with(')'))
            .then(|| &rest[1..rest.len() - 1])
    };
    if let Some(i) = inner("ENUM") {
        let mut vals = vec![];
        for p in split_top(i) {
            let v = p
                .strip_prefix('\'')
                .and_then(|p| p.strip_suffix('\''))
                .ok_or_else(|| format!("unsupported type `{name}` (ENUM values are strings)"))?;
            vals.push(v.replace("''", "'"));
        }
        return Ok(Base::enum_of(vals));
    }
    if let Some(i) = inner("LIST") {
        return Ok(Base::list(Ty::new(type_base(i)?, true)));
    }
    if let Some(i) = inner("MAP") {
        let p = split_top(i);
        if p.len() != 2 {
            return Err(format!("unsupported type `{name}`"));
        }
        return Ok(Base::map_of(
            Ty::non_null(type_base(p[0])?),
            Ty::new(type_base(p[1])?, true),
        ));
    }
    if let Some(i) = inner("STRUCT") {
        let mut fields = vec![];
        for f in split_top(i) {
            let (n, ty) = if let Some(rest) = f.strip_prefix('"') {
                let end = rest
                    .find('"')
                    .ok_or_else(|| format!("unsupported type `{name}`"))?;
                (rest[..end].to_string(), rest[end + 1..].trim())
            } else {
                let (n, ty) = f
                    .split_once(char::is_whitespace)
                    .ok_or_else(|| format!("unsupported type `{name}`"))?;
                (n.to_string(), ty.trim())
            };
            fields.push((n, Ty::new(type_base(ty)?, true)));
        }
        return Ok(Base::struct_of(fields));
    }
    let s = name.to_uppercase();
    let head = s.split(['(', ' ']).next().unwrap_or("");
    if s.starts_with("TIMESTAMP WITH TIME ZONE") || head == "TIMESTAMPTZ" {
        return Ok(Base::TimestampTz);
    }
    if s.starts_with("TIME WITH TIME ZONE") || head == "TIMETZ" {
        return Ok(Base::TimeTz);
    }
    Ok(match head {
        "TINYINT" | "INT1" => Base::TINYINT,
        "SMALLINT" | "INT2" | "INT16" | "SHORT" => Base::SMALLINT,
        "INT" | "INTEGER" | "INT4" | "INT32" | "SIGNED" => Base::INTEGER,
        "BIGINT" | "INT8" | "INT64" | "LONG" => Base::BIGINT,
        "HUGEINT" | "INT128" => Base::HUGEINT,
        "UTINYINT" => Base::Int(IntW::U8),
        "USMALLINT" => Base::Int(IntW::U16),
        "UINTEGER" => Base::Int(IntW::U32),
        "UBIGINT" => Base::Int(IntW::U64),
        "DOUBLE" | "FLOAT" | "FLOAT4" | "FLOAT8" | "FLOAT64" | "REAL" => Base::Float,
        "DECIMAL" | "NUMERIC" | "DEC" => parse_decimal_type(&s)
            .ok_or_else(|| format!("unsupported type `{name}` (DECIMAL widths are 1 to 38)"))?,
        "DATE" => Base::Date,
        "BLOB" | "BYTEA" | "BINARY" | "VARBINARY" => Base::Blob,
        "TIME" | "TIME WITHOUT TIME ZONE" => Base::Time,
        "TIMESTAMP" | "DATETIME" | "TIMESTAMP_US" => Base::Timestamp,
        "INTERVAL" => Base::Interval,
        "TEXT" | "VARCHAR" | "CHAR" | "CHARACTER" | "STRING" | "BPCHAR" | "NVARCHAR" | "NCHAR" => {
            Base::Text
        }
        "BOOL" | "BOOLEAN" | "LOGICAL" => Base::Bool,
        "JSON" => Base::Json,
        _ => return Err(format!("unsupported type `{name}`")),
    })
}

pub fn is_aggregate(name: &str) -> bool {
    matches!(
        name,
        "count"
            | "sum"
            | "avg"
            | "mean"
            | "min"
            | "max"
            | "string_agg"
            | "group_concat"
            | "listagg"
    ) || rt_agg_name(name).is_some()
}

/// Runtime aggregates: SQL name -> state name (`castql::{state}_agg`).
fn rt_agg_name(name: &str) -> Option<&'static str> {
    Some(match name {
        "count_if" | "countif" => "count_if",
        "bool_and" => "bool_and",
        "bool_or" => "bool_or",
        "arg_max" | "argmax" | "max_by" => "arg_max",
        "arg_min" | "argmin" | "min_by" => "arg_min",
        "median" | "quantile" | "quantile_cont" | "quantile_disc" => "quantile",
        "stddev" | "stddev_samp" | "stddev_pop" | "var_samp" | "variance" | "var_pop" => "var",
        "mode" => "mode",
        "first" | "arbitrary" => "first",
        "last" => "last",
        "any_value" => "any_value",
        "product" => "product",
        "geomean" | "geometric_mean" => "geomean",
        "fsum" | "sumkahan" | "kahan_sum" => "fsum",
        "corr" | "covar_pop" | "covar_samp" | "regr_slope" | "regr_intercept" | "regr_r2"
        | "regr_avgx" | "regr_avgy" | "regr_sxx" | "regr_syy" | "regr_sxy" | "regr_count" => "cov",
        "skewness" | "kurtosis" | "kurtosis_pop" => "moment",
        "entropy" => "entropy",
        "approx_count_distinct" => "approx_count_distinct",
        "bit_and" | "bit_or" | "bit_xor" => "bit",
        "list" | "array_agg" => "list",
        _ => return None,
    })
}

/// Does the aggregate's result depend on the order of its input?
pub fn agg_order_matters(a: &AggCall) -> bool {
    agg_order_matters_kind(a.kind)
}

pub fn agg_order_matters_kind(k: AggKind) -> bool {
    matches!(
        k,
        AggKind::StringAgg | AggKind::Rt("first" | "last" | "any_value" | "string_agg" | "list")
    )
}

/// A quantile fraction: a constant number in [-1, 1].
fn quantile_fraction(name: &str, e: &Expr) -> R<f64> {
    let q = match &e.kind {
        ExprKind::Lit(Lit::Int(n)) => *n as f64,
        ExprKind::Lit(Lit::Float(f)) => *f,
        ExprKind::Lit(Lit::Decimal(v)) => match e.ty.base {
            Base::Decimal(_, s) => *v as f64 / 10f64.powi(s as i32),
            _ => unreachable!(),
        },
        _ => return Err(format!("{name}() needs a constant quantile")),
    };
    if !(-1.0..=1.0).contains(&q) {
        return Err(format!(
            "{name}(): QUANTILE can only take parameters in the range [-1, 1]"
        ));
    }
    Ok(q)
}

/// Types a runtime aggregate call.
fn rt_aggregate(name: &str, state: &'static str, mut args: Vec<Expr>, global: bool) -> R<AggCall> {
    let want = |n: usize, args: &[Expr]| -> R<()> {
        if args.len() == n {
            Ok(())
        } else {
            Err(format!(
                "{name}() takes {n} argument(s), got {}",
                args.len()
            ))
        }
    };
    let numeric = |args: &[Expr]| -> R<()> {
        match args.iter().find(|a| !a.ty.is_numeric()) {
            Some(a) => Err(type_err(&format!("{name}() needs numeric arguments"), &[a])),
            None => Ok(()),
        }
    };
    let nullable = global || args.iter().any(|a| a.ty.nullable);
    let mut params = vec![];
    let ty = match state {
        "count_if" | "bool_and" | "bool_or" => {
            want(1, &args)?;
            fill_null(&mut args[0], Base::Bool);
            if args[0].ty.base != Base::Bool {
                return Err(type_err(
                    &format!("{name}() needs a BOOLEAN argument"),
                    &[&args[0]],
                ));
            }
            let b = if state == "count_if" {
                Base::HUGEINT
            } else {
                Base::Bool
            };
            Ty::new(b, nullable)
        }
        "arg_max" | "arg_min" => {
            want(2, &args)?;
            args.iter_mut().for_each(|a| fill_null(a, Base::INTEGER));
            Ty::new(args[0].ty.base, true)
        }
        "quantile" => {
            let (q, cont) = match name {
                "median" => {
                    want(1, &args)?;
                    (0.5, args[0].ty.is_numeric())
                }
                _ => {
                    want(2, &args)?;
                    let q = quantile_fraction(name, &args[1])?;
                    args.truncate(1);
                    (q, name == "quantile_cont")
                }
            };
            fill_null(&mut args[0], Base::INTEGER);
            if cont && !args[0].ty.is_numeric() {
                return Err(type_err(
                    &format!("{name}() needs a numeric argument"),
                    &[&args[0]],
                ));
            }
            params = vec![Lit::Float(q.abs()), Lit::Bool(cont), Lit::Bool(q < 0.0)];
            let b = match args[0].ty.base {
                b @ Base::Decimal(..) => b,
                b if cont => {
                    let _ = b;
                    Base::Float
                }
                b => b,
            };
            Ty::new(b, true)
        }
        "var" | "product" | "geomean" | "fsum" | "moment" | "entropy" => {
            want(1, &args)?;
            fill_null(&mut args[0], Base::Float);
            if state != "entropy" {
                numeric(&args)?;
            }
            let mode = match name {
                "var_samp" | "variance" | "skewness" => 0,
                "var_pop" | "kurtosis" => 1,
                "stddev" | "stddev_samp" | "kurtosis_pop" => 2,
                "stddev_pop" => 3,
                _ => -1,
            };
            if mode >= 0 {
                params = vec![Lit::Int(mode)];
            }
            Ty::new(Base::Float, state != "entropy")
        }
        "cov" => {
            want(2, &args)?;
            args.iter_mut().for_each(|a| fill_null(a, Base::Float));
            numeric(&args)?;
            let mode = [
                "covar_pop",
                "covar_samp",
                "corr",
                "regr_slope",
                "regr_intercept",
                "regr_r2",
                "regr_avgx",
                "regr_avgy",
                "regr_sxx",
                "regr_syy",
                "regr_sxy",
                "regr_count",
            ]
            .iter()
            .position(|n| *n == name)
            .unwrap();
            params = vec![Lit::Int(mode as i128)];
            if name == "regr_count" {
                Ty::non_null(Base::Int(IntW::U32))
            } else {
                Ty::new(Base::Float, true)
            }
        }
        "mode" | "first" | "last" | "any_value" => {
            want(1, &args)?;
            fill_null(&mut args[0], Base::INTEGER);
            let n = match state {
                "first" | "last" => args[0].ty.nullable || global,
                _ => nullable,
            };
            Ty::new(args[0].ty.base, n)
        }
        "list" => {
            want(1, &args)?;
            fill_null(&mut args[0], Base::INTEGER);
            Ty::new(Base::list(args[0].ty), true)
        }
        "approx_count_distinct" => {
            want(1, &args)?;
            fill_null(&mut args[0], Base::INTEGER);
            Ty::non_null(Base::BIGINT)
        }
        "bit" => {
            want(1, &args)?;
            fill_null(&mut args[0], Base::INTEGER);
            if !args[0].ty.base.is_int() {
                return Err(type_err(
                    &format!("{name}() needs an integer argument"),
                    &[&args[0]],
                ));
            }
            params = vec![Lit::Int(match name {
                "bit_and" => 0,
                "bit_or" => 1,
                _ => 2,
            })];
            Ty::new(args[0].ty.base, nullable)
        }
        _ => unreachable!("runtime aggregate {state}"),
    };
    let mut it = args.into_iter();
    let mut call = AggCall::new(AggKind::Rt(state), it.next(), ty);
    call.extra = it.collect();
    call.params = params;
    Ok(call)
}

/// Types an aggregate call. `global` means no GROUP BY, where aggregates over
/// an empty input yield NULL.
pub fn aggregate(
    name: &str,
    mut args: Vec<Expr>,
    star: bool,
    distinct: bool,
    global: bool,
) -> R<AggCall> {
    if rt_agg_name(name).is_some_and(|s| {
        !matches!(
            s,
            "arg_max"
                | "arg_min"
                | "mode"
                | "first"
                | "last"
                | "any_value"
                | "list"
                | "approx_count_distinct"
        )
    }) {
        args = enum_as_text(args);
    }
    if let Some(state) = rt_agg_name(name) {
        if star {
            return Err(format!("{name}(*) is not valid"));
        }
        let mut call = rt_aggregate(name, state, args, global)?;
        call.distinct = distinct;
        return Ok(call);
    }
    if !matches!(
        name,
        "min"
            | "max"
            | "count"
            | "arg_max"
            | "argmax"
            | "max_by"
            | "arg_min"
            | "argmin"
            | "min_by"
            | "mode"
            | "first"
            | "arbitrary"
            | "last"
            | "any_value"
            | "list"
            | "array_agg"
            | "approx_count_distinct"
    ) {
        args = enum_as_text(args);
    }
    let kind = match name {
        "count" if star || args.is_empty() => AggKind::CountStar,
        "count" => AggKind::Count,
        "sum" => AggKind::Sum,
        "avg" | "mean" => AggKind::Avg,
        "min" => AggKind::Min,
        "max" => AggKind::Max,
        "string_agg" | "group_concat" | "listagg" => AggKind::StringAgg,
        _ => return Err(format!("unknown aggregate function `{name}`")),
    };
    if kind == AggKind::CountStar {
        if distinct {
            return Err("COUNT(DISTINCT *) is not valid".into());
        }
        return Ok(AggCall::new(kind, None, Ty::non_null(Base::BIGINT)));
    }
    let mut sep = String::new();
    if kind == AggKind::StringAgg && args.len() == 2 && !star {
        sep = match &args[1].kind {
            ExprKind::Lit(Lit::Text(t)) => t.clone(),
            _ => return Err(format!("{name}() needs a constant VARCHAR separator")),
        };
        args.pop();
    } else if kind == AggKind::StringAgg && args.len() == 1 {
        sep = ",".into();
    }
    if args.len() != 1 || star {
        return Err(format!("{name}() takes exactly one argument"));
    }
    let mut arg = args.pop().unwrap();
    if kind == AggKind::StringAgg {
        arg = cast(arg, Base::Text);
    }
    fill_null(&mut arg, Base::INTEGER);
    let nullable = arg.ty.nullable || global;
    let ty = match kind {
        AggKind::Count => Ty::non_null(Base::BIGINT),
        AggKind::Sum | AggKind::Avg => {
            if !arg.ty.is_numeric() {
                return Err(type_err(
                    &format!("{name}() needs a numeric argument"),
                    &[&arg],
                ));
            }
            Ty::new(
                match arg.ty.base {
                    _ if kind == AggKind::Avg => Base::Float,
                    Base::Decimal(_, s) => Base::Decimal(38, s),
                    Base::Int(_) => Base::HUGEINT,
                    b => b,
                },
                nullable,
            )
        }
        AggKind::StringAgg => Ty::new(Base::Text, true),
        _ => Ty::new(arg.ty.base, nullable),
    };
    let mut call = AggCall::new(kind, Some(arg), ty);
    call.sep = sep;
    // DISTINCT doesn't change MIN/MAX; COUNT(DISTINCT) is built in; the
    // others run as runtime states behind a DISTINCT filter.
    match kind {
        AggKind::Count => call.distinct = distinct,
        AggKind::Sum | AggKind::Avg | AggKind::StringAgg if distinct => {
            call.distinct = true;
            call.kind = AggKind::Rt(match kind {
                AggKind::Sum => "sum",
                AggKind::Avg => "avg",
                _ => "string_agg",
            });
            if kind == AggKind::StringAgg {
                call.params = vec![Lit::Text(std::mem::take(&mut call.sep))];
            }
        }
        _ => {}
    }
    Ok(call)
}

pub fn scalar(name: &str, args: Vec<Expr>) -> R<Expr> {
    let arity = |lo: usize, hi: usize, args: &[Expr]| -> R<()> {
        if args.len() < lo || args.len() > hi {
            let n = if lo == hi {
                lo.to_string()
            } else {
                format!("{lo} to {hi}")
            };
            Err(format!(
                "{name}() takes {n} argument(s), got {}",
                args.len()
            ))
        } else {
            Ok(())
        }
    };
    let check = |args: &[Expr], ok: &dyn Fn(usize, &Ty) -> bool, what: &str| -> R<()> {
        if args.iter().enumerate().all(|(i, a)| ok(i, &a.ty)) {
            Ok(())
        } else {
            let refs: Vec<&Expr> = args.iter().collect();
            Err(type_err(&format!("{name}() needs {what}"), &refs))
        }
    };
    let text = |_: usize, t: &Ty| t.base == Base::Text;
    let num = |_: usize, t: &Ty| t.is_numeric();
    let lifted = |f: Func, args: Vec<Expr>, base: Base| {
        let n = any_nullable(&args);
        mk(f, args, Ty::new(base, n))
    };
    let fill = |args: &mut Vec<Expr>, base: Base| args.iter_mut().for_each(|a| fill_null(a, base));
    let args = match tstz_scalar(name, args)? {
        Ok(e) => return Ok(e),
        Err(args) => args,
    };
    let args = match crate::json::scalar(name, args)? {
        Ok(e) => return Ok(e),
        Err(args) => args,
    };
    let args = if enum_kept(name) {
        args
    } else {
        enum_as_text(args)
    };
    if let Some(e) = enum_scalar(name, &args)? {
        return Ok(e);
    }
    if name == "typeof" && args.len() == 1 {
        return Ok(Expr::lit(
            Lit::Text(args[0].ty.base.sql_name()),
            Ty::non_null(Base::Text),
        ));
    }
    // Other functions read JSON as VARCHAR.
    let args: Vec<Expr> = args
        .into_iter()
        .map(|mut a| {
            if a.ty.base == Base::Json {
                a.ty.base = Base::Text;
            }
            a
        })
        .collect();
    let mut args = match crate::nested::scalar(name, args)? {
        Ok(e) => return Ok(e),
        Err(args) => args,
    };
    Ok(match name {
        "upper" | "ucase" | "lower" | "lcase" => {
            arity(1, 1, &args)?;
            fill(&mut args, Base::Text);
            check(&args, &text, "a VARCHAR argument")?;
            let f = if name.starts_with('u') {
                Func::Upper
            } else {
                Func::Lower
            };
            lifted(f, args, Base::Text)
        }
        "length" | "len" | "char_length" | "character_length" => {
            arity(1, 1, &args)?;
            fill(&mut args, Base::Text);
            check(&args, &text, "a VARCHAR argument")?;
            lifted(Func::Length, args, Base::BIGINT)
        }
        "trim" | "ltrim" | "rtrim" if args.len() == 2 => {
            let rt = match name {
                "ltrim" => "ltrim_chars",
                "rtrim" => "rtrim_chars",
                _ => "trim_chars",
            };
            let args = sig(name, args, &[P::Text, P::Text], 0)?;
            lifted(Func::Rt(rt), args, Base::Text)
        }
        "trim" | "ltrim" | "rtrim" => {
            arity(1, 1, &args)?;
            fill(&mut args, Base::Text);
            check(&args, &text, "a VARCHAR argument")?;
            let mode = match name {
                "ltrim" => 1,
                "rtrim" => 2,
                _ => 0,
            };
            lifted(Func::Trim(mode), args, Base::Text)
        }
        "replace" => {
            arity(3, 3, &args)?;
            fill(&mut args, Base::Text);
            check(&args, &text, "VARCHAR arguments")?;
            lifted(Func::Replace, args, Base::Text)
        }
        "substr" | "substring" => {
            arity(2, 3, &args)?;
            fill_null(&mut args[0], Base::Text);
            args[1..]
                .iter_mut()
                .for_each(|a| fill_null(a, Base::BIGINT));
            check(
                &args,
                &|i, t| {
                    if i == 0 {
                        t.base == Base::Text
                    } else {
                        t.base.is_int()
                    }
                },
                "(VARCHAR, BIGINT [, BIGINT]) arguments",
            )?;
            let args = to_bigint(args, 1);
            lifted(Func::Substr, args, Base::Text)
        }
        "abs" | "floor" | "ceil" | "ceiling" => {
            arity(1, 1, &args)?;
            fill(&mut args, Base::INTEGER);
            check(&args, &num, "a numeric argument")?;
            let f = match name {
                "abs" => Func::Abs,
                "floor" => Func::Floor,
                _ => Func::Ceil,
            };
            let base = match args[0].ty.base {
                Base::Decimal(w, _) if f != Func::Abs => Base::Decimal(w, 0),
                b => b,
            };
            lifted(f, args, base)
        }
        "round" => {
            arity(1, 2, &args)?;
            fill(&mut args, Base::INTEGER);
            check(
                &args,
                &|i, t| {
                    if i == 0 {
                        t.is_numeric()
                    } else {
                        t.base.is_int()
                    }
                },
                "(numeric [, INTEGER]) arguments",
            )?;
            let mut args = to_bigint(args, 1);
            let base = args[0].ty.base;
            if let Base::Decimal(w, sc) = base {
                // The result scale depends on the digits, so they must be constant.
                let n = match args.get(1).map(|a| &a.kind) {
                    None => 0,
                    Some(ExprKind::Lit(Lit::Int(n))) => (*n).clamp(-38, 38) as i64,
                    Some(_) => {
                        args[0] = cast(args.remove(0), Base::Float);
                        return Ok(lifted(Func::Round, args, Base::Float));
                    }
                };
                let n = n.clamp(-38, 38);
                args.truncate(1);
                args.push(Expr::lit(Lit::Int(n as i128), Ty::non_null(Base::BIGINT)));
                let scale = if n >= sc as i64 { sc } else { n.max(0) as u8 };
                return Ok(lifted(Func::Round, args, Base::Decimal(w, scale)));
            }
            lifted(Func::Round, args, base)
        }
        "sqrt" => {
            arity(1, 1, &args)?;
            fill(&mut args, Base::Float);
            check(&args, &num, "a numeric argument")?;
            let args = args.into_iter().map(|a| cast(a, Base::Float)).collect();
            lifted(Func::Sqrt, args, Base::Float)
        }
        "power" | "pow" => {
            arity(2, 2, &args)?;
            fill(&mut args, Base::Float);
            check(&args, &num, "numeric arguments")?;
            let args = args.into_iter().map(|a| cast(a, Base::Float)).collect();
            lifted(Func::Power, args, Base::Float)
        }
        "date_part" | "datepart" | "date_trunc" | "datetrunc" | "date_diff" | "datediff" => {
            let diff = name.contains("diff");
            arity(if diff { 3 } else { 2 }, if diff { 3 } else { 2 }, &args)?;
            let part = match &args[0].kind {
                ExprKind::Lit(Lit::Text(t)) => {
                    Part::parse(t).ok_or_else(|| format!("unknown date part `{t}` in {name}()"))?
                }
                _ => return Err(format!("{name}() needs a constant date part")),
            };
            args.remove(0);
            if diff {
                return date_diff(part, args);
            }
            let x = args.pop().unwrap();
            if name.contains("trunc") {
                date_trunc(part, x)?
            } else {
                date_part(part, x)?
            }
        }
        "year" | "month" | "day" | "hour" | "minute" | "second" | "quarter" | "week"
        | "weekofyear" | "dayofweek" | "dayofmonth" | "dayofyear" | "isodow" | "isoyear"
        | "decade" | "century" | "millennium" | "millisecond" | "microsecond" | "weekday"
        | "epoch" => {
            arity(1, 1, &args)?;
            date_part(Part::parse(name).unwrap(), args.pop().unwrap())?
        }
        "yearweek" => {
            arity(1, 1, &args)?;
            let x = args.pop().unwrap();
            let y = date_part(Part::IsoYear, x.clone())?;
            let w = date_part(Part::Week, x)?;
            let hundred = Expr::lit(Lit::Int(100), Ty::non_null(Base::BIGINT));
            binary(Func::Add, binary(Func::Mul, y, hundred)?, w)?
        }
        "strftime" => {
            arity(2, 2, &args)?;
            let ok = |a: &Expr, b: &Expr| a.ty.is_temporal() && b.ty.base == Base::Text;
            if !ok(&args[0], &args[1]) && !ok(&args[1], &args[0]) {
                let refs: Vec<&Expr> = args.iter().collect();
                return Err(type_err(
                    "strftime() needs (TIMESTAMP, VARCHAR) arguments",
                    &refs,
                ));
            }
            lifted(Func::Strftime, args, Base::Text)
        }
        "last_day" | "monthname" | "dayname" => {
            arity(1, 1, &args)?;
            fill(&mut args, Base::Date);
            check(
                &args,
                &|_, t| t.is_temporal(),
                "a DATE or TIMESTAMP argument",
            )?;
            match name {
                "last_day" => lifted(Func::LastDay, args, Base::Date),
                "monthname" => lifted(Func::MonthName, args, Base::Text),
                _ => lifted(Func::DayName, args, Base::Text),
            }
        }
        "make_date" => {
            arity(3, 3, &args)?;
            fill(&mut args, Base::BIGINT);
            check(&args, &|_, t| t.base.is_int(), "BIGINT arguments")?;
            let args = to_bigint(args, 0);
            lifted(Func::MakeDate, args, Base::Date)
        }
        "date_add" => {
            arity(2, 2, &args)?;
            let b = args.pop().unwrap();
            binary(Func::Add, args.pop().unwrap(), b)?
        }
        "to_days" | "to_hours" | "to_minutes" | "to_seconds" | "to_months" | "to_years"
        | "to_weeks" => {
            arity(1, 1, &args)?;
            fill(&mut args, Base::BIGINT);
            check(&args, &|_, t| t.base.is_int(), "a BIGINT argument")?;
            let unit = match name {
                "to_years" => Lit::Interval(12, 0, 0),
                "to_months" => Lit::Interval(1, 0, 0),
                "to_weeks" => Lit::Interval(0, 7, 0),
                "to_days" => Lit::Interval(0, 1, 0),
                "to_hours" => Lit::Interval(0, 0, 3_600_000_000),
                "to_minutes" => Lit::Interval(0, 0, 60_000_000),
                _ => Lit::Interval(0, 0, 1_000_000),
            };
            binary(
                Func::Mul,
                args.pop().unwrap(),
                Expr::lit(unit, Ty::non_null(Base::Interval)),
            )?
        }
        "epoch_ms" if args.len() == 1 && args[0].ty.base.is_int() => {
            let args = sig(name, args, &[P::Big], 0)?;
            lifted(Func::Rt("epoch_ms"), args, Base::Timestamp)
        }
        "make_timestamp" if args.len() == 1 => {
            let args = sig(name, args, &[P::Big], 0)?;
            lifted(Func::Rt("make_ts_us"), args, Base::Timestamp)
        }
        "epoch_ms" | "epoch_us" | "epoch_ns" | "nanosecond" | "era" => {
            let args = sig(name, args, &[P::Ts], 0)?;
            lifted(
                Func::Rt(
                    find(
                        &["epoch_ms", "epoch_us", "epoch_ns", "nanosecond", "era"],
                        name,
                    )
                    .unwrap(),
                ),
                args,
                Base::BIGINT,
            )
        }
        "julian" => {
            // Dates count whole days; timestamps add the fraction of the day.
            let mut args = args;
            arity(1, 1, &args)?;
            fill(&mut args, Base::Date);
            check(
                &args,
                &|_, t| t.is_temporal(),
                "a DATE or TIMESTAMP argument",
            )?;
            lifted(Func::Rt("julian"), args, Base::Float)
        }
        "make_time" => {
            let args = sig(name, args, &[P::Big, P::Big, P::Dbl], 0)?;
            lifted(Func::Rt("make_time"), args, Base::Time)
        }
        "make_timestamp" => {
            let args = sig(
                name,
                args,
                &[P::Big, P::Big, P::Big, P::Big, P::Big, P::Dbl],
                0,
            )?;
            lifted(Func::Rt("make_ts"), args, Base::Timestamp)
        }
        "age" => {
            if args.len() == 1 {
                return Err(
                    "age() with one argument depends on the current time; pass two timestamps"
                        .into(),
                );
            }
            let args = sig(name, args, &[P::Ts, P::Ts], 0)?;
            lifted(Func::Rt("age"), args, Base::Interval)
        }
        "date_sub" | "datesub" => {
            arity(3, 3, &args)?;
            let part = match &args[0].kind {
                ExprKind::Lit(Lit::Text(t)) => {
                    Part::parse(t).ok_or_else(|| format!("unknown date part `{t}` in {name}()"))?
                }
                _ => return Err(format!("{name}() needs a constant date part")),
            };
            args.remove(0);
            let args = sig(name, args, &[P::Ts, P::Ts], 0)?;
            const DAY: i128 = 86_400_000_000;
            let (f, div) = match part {
                Part::Millennium => ("date_sub_months", 12_000),
                Part::Century => ("date_sub_months", 1200),
                Part::Decade => ("date_sub_months", 120),
                Part::Year | Part::IsoYear => ("date_sub_months", 12),
                Part::Quarter => ("date_sub_months", 3),
                Part::Month => ("date_sub_months", 1),
                Part::Week => ("date_sub_micros", 7 * DAY),
                Part::Day | Part::DayOfWeek | Part::IsoDayOfWeek | Part::DayOfYear => {
                    ("date_sub_micros", DAY)
                }
                Part::Hour => ("date_sub_micros", 3_600_000_000),
                Part::Minute => ("date_sub_micros", 60_000_000),
                Part::Second | Part::Epoch => ("date_sub_micros", 1_000_000),
                Part::Millisecond => ("date_sub_micros", 1000),
                Part::Microsecond => ("date_sub_micros", 1),
            };
            let mut all = vec![Expr::lit(Lit::Int(div), Ty::non_null(Base::BIGINT))];
            all.extend(args);
            lifted(Func::Rt(f), all, Base::BIGINT)
        }
        "time_bucket" => {
            arity(2, 3, &args)?;
            let date = args.get(1).is_some_and(|a| a.ty.base == Base::Date);
            let third = match args.get(2).map(|a| a.ty.base) {
                Some(Base::Interval) => Some(P::Iv),
                Some(_) => Some(P::Ts),
                None => None,
            };
            let mut ps = vec![P::Iv, P::Ts];
            ps.extend(third);
            let args = sig(name, args, &ps, 0)?;
            let r = lifted(Func::Rt("time_bucket"), args, Base::Timestamp);
            if date {
                cast(r, Base::Date)
            } else {
                r
            }
        }
        "strptime" | "try_strptime" => {
            let args = sig(name, args, &[P::Text, P::Text], 0)?;
            if let ExprKind::Lit(Lit::Text(f)) = &args[1].kind {
                if f.contains("%z") || f.contains("%Z") {
                    return Err(format!(
                        "{name}() with a time zone (%z, %Z) returns TIMESTAMP WITH TIME ZONE, which is not supported yet"
                    ));
                }
            } else {
                return Err(format!("{name}() needs a constant format"));
            }
            if name == "strptime" {
                lifted(Func::Rt("strptime"), args, Base::Timestamp)
            } else {
                mk(
                    Func::RtVar("try_strptime"),
                    args,
                    Ty::new(Base::Timestamp, true),
                )
            }
        }
        "current_date" | "today" => {
            arity(0, 0, &args)?;
            mk(Func::Rt("today"), args, Ty::non_null(Base::Date))
        }
        "to_milliseconds" | "to_microseconds" => {
            arity(1, 1, &args)?;
            fill(&mut args, Base::BIGINT);
            check(&args, &|_, t| t.base.is_int(), "a BIGINT argument")?;
            let unit = if name == "to_milliseconds" { 1000 } else { 1 };
            binary(
                Func::Mul,
                args.pop().unwrap(),
                Expr::lit(Lit::Interval(0, 0, unit), Ty::non_null(Base::Interval)),
            )?
        }
        "typeof" => {
            arity(1, 1, &args)?;
            Expr::lit(
                Lit::Text(args[0].ty.base.sql_name()),
                Ty::non_null(Base::Text),
            )
        }
        _ if let Some(n) = find(MATH1, name) => {
            let args = sig(name, args, &[P::Dbl], 0)?;
            lifted(Func::Rt(n), args, Base::Float)
        }
        "log" if args.len() == 1 => {
            let args = sig(name, args, &[P::Dbl], 0)?;
            lifted(Func::Rt("log10"), args, Base::Float)
        }
        "log" => {
            let args = sig(name, args, &[P::Dbl, P::Dbl], 0)?;
            lifted(Func::Rt("logb"), args, Base::Float)
        }
        "atan2" => {
            let args = sig(name, args, &[P::Dbl, P::Dbl], 0)?;
            lifted(Func::Rt("atan2"), args, Base::Float)
        }
        "isnan" | "isinf" | "isfinite" => {
            let n = find(&["isnan", "isinf", "isfinite"], name).unwrap();
            let args = sig(name, args, &[P::Dbl], 0)?;
            lifted(Func::Rt(n), args, Base::Bool)
        }
        "pi" => {
            arity(0, 0, &args)?;
            Expr::lit(Lit::Float(std::f64::consts::PI), Ty::non_null(Base::Float))
        }
        "sign" => {
            let args = sig(name, args, &[P::Num], 0)?;
            lifted(Func::Rt("sign"), args, Base::TINYINT)
        }
        "trunc" => {
            let args = sig(name, args, &[P::Num], 0)?;
            match args[0].ty.base {
                b if b.is_int() => args.into_iter().next().unwrap(),
                Base::Decimal(w, _) => lifted(Func::TruncDec, args, Base::Decimal(w, 0)),
                _ => {
                    let args = vec![cast(args.into_iter().next().unwrap(), Base::Float)];
                    lifted(Func::Rt("trunc"), args, Base::Float)
                }
            }
        }
        "gcd" | "greatest_common_divisor" | "lcm" | "least_common_multiple" => {
            let n = if name.starts_with('g') { "gcd" } else { "lcm" };
            let args = sig(name, args, &[P::Big, P::Big], 0)?;
            lifted(Func::Rt(n), args, Base::BIGINT)
        }
        "factorial" => {
            let args = sig(name, args, &[P::Big], 0)?;
            lifted(Func::Rt("factorial"), args, Base::HUGEINT)
        }
        "bit_count" => {
            let args = sig(name, args, &[P::Int], 0)?;
            lifted(Func::Rt("bit_count"), args, Base::TINYINT)
        }
        "~" => {
            let args = sig("~", args, &[P::Int], 0)?;
            let b = args[0].ty.base;
            lifted(Func::Rt("bnot"), args, b)
        }
        "&" | "|" | "xor" | "<<" | ">>" => {
            arity(2, 2, &args)?;
            let (l, r) = bitwise_operands(name, args)?;
            let b = l.ty.base;
            let f = match name {
                "&" => "band",
                "|" => "bor",
                "xor" => "bxor",
                "<<" => "shl",
                _ => "shr",
            };
            let r = if matches!(f, "shl" | "shr") {
                cast(r, Base::BIGINT)
            } else {
                r
            };
            lifted(Func::Rt(f), vec![l, r], b)
        }
        "hash" => {
            // Each argument's hash (by its storage type), then combined.
            arity(1, usize::MAX, &args)?;
            let u64t = Ty::non_null(Base::Int(IntW::U64));
            let hs = args
                .into_iter()
                .map(|a| {
                    let a = if is_null_lit(&a) {
                        Expr::lit(Lit::Null, Ty::new(Base::Text, true))
                    } else {
                        a
                    };
                    let f = match a.ty.base {
                        Base::Decimal(w, _) if w <= 4 => "hash_dec16",
                        Base::Decimal(w, _) if w <= 9 => "hash_dec32",
                        Base::Decimal(w, _) if w <= 18 => "hash_dec64",
                        Base::Decimal(..) => "hash_dec128",
                        _ => "hash_val",
                    };
                    mk(Func::RtVar(f), vec![a], u64t)
                })
                .collect::<Vec<_>>();
            if hs.len() == 1 {
                hs.into_iter().next().unwrap()
            } else {
                mk(Func::RtVar("hash_combine"), hs, u64t)
            }
        }
        "greatest" | "least" => {
            arity(1, usize::MAX, &args)?;
            adapt_all(&mut args.iter_mut().collect::<Vec<_>>());
            let mut ty = args[0].ty;
            for a in &args[1..] {
                ty = unify(ty, a.ty).ok_or_else(|| {
                    type_err(
                        &format!("{name}() arguments have incompatible types"),
                        &[&args[0], a],
                    )
                })?;
            }
            if ty.base == Base::Null {
                return Ok(Expr::lit(Lit::Null, Ty::new(Base::INTEGER, true)));
            }
            let ty = Ty::new(ty.base, args.iter().all(|a| a.ty.nullable));
            let args = args
                .into_iter()
                .filter(|a| !is_null_lit(a))
                .map(|a| cast(a, ty.base))
                .collect();
            let f = if name == "greatest" {
                "greatest"
            } else {
                "least"
            };
            mk(Func::RtVar(f), args, ty.storable())
        }
        "mod" => {
            arity(2, 2, &args)?;
            let b = args.pop().unwrap();
            binary(Func::Mod, args.pop().unwrap(), b)?
        }
        "if" => {
            arity(3, 3, &args)?;
            let els = args.pop().unwrap();
            let then = args.pop().unwrap();
            let mut c = args.pop().unwrap();
            fill_null(&mut c, Base::Bool);
            if c.ty.base != Base::Bool {
                return Err(type_err(
                    &format!("{name}() needs a BOOLEAN condition"),
                    &[&c],
                ));
            }
            case(vec![(c, then)], Some(els))?
        }
        // Strings.
        "strlen" | "bit_length" => {
            let n = if name == "bit_length" {
                "bit_length"
            } else {
                "strlen"
            };
            let args = sig(name, args, &[P::Text], 0)?;
            lifted(Func::Rt(n), args, Base::BIGINT)
        }
        "left" | "right" | "repeat" => {
            let n = find(&["left", "right", "repeat"], name).unwrap();
            let args = sig(name, args, &[P::Text, P::Big], 0)?;
            lifted(Func::Rt(n), args, Base::Text)
        }
        "lpad" | "rpad" => {
            let n = if name == "lpad" { "lpad" } else { "rpad" };
            let args = sig(name, args, &[P::Text, P::Big, P::Text], 0)?;
            lifted(Func::Rt(n), args, Base::Text)
        }
        "strip_accents" => {
            let args = sig(name, args, &[P::Text], 0)?;
            lifted(Func::Rt("strip_accents"), args, Base::Text)
        }
        "md5" | "sha1" | "sha256" if args.first().is_some_and(|a| a.ty.base == Base::Blob) => {
            let n = find(&["md5", "sha1", "sha256"], name).unwrap();
            arity(1, 1, &args)?;
            let n2 = args[0].ty.nullable;
            mk(Func::Rt(n), args, Ty::new(Base::Text, n2))
        }
        "octet_length" => {
            arity(1, 1, &args)?;
            fill(&mut args, Base::Blob);
            check(&args, &|_, t| t.base == Base::Blob, "a BLOB argument")?;
            lifted(Func::Rt("octet_length"), args, Base::BIGINT)
        }
        "encode" => {
            let args = sig(name, args, &[P::Text], 0)?;
            lifted(Func::Rt("blob_encode"), args, Base::Blob)
        }
        "decode" => {
            arity(1, 1, &args)?;
            fill(&mut args, Base::Blob);
            check(&args, &|_, t| t.base == Base::Blob, "a BLOB argument")?;
            lifted(Func::Rt("blob_decode"), args, Base::Text)
        }
        "hex" | "to_hex"
            if args
                .first()
                .is_some_and(|a| matches!(a.ty.base, Base::Blob | Base::Text | Base::Null)) =>
        {
            arity(1, 1, &args)?;
            fill(&mut args, Base::Text);
            lifted(Func::Rt("blob_hex"), args, Base::Text)
        }
        "unhex" | "from_hex" => {
            let args = sig(name, args, &[P::Text], 0)?;
            lifted(Func::Rt("unhex"), args, Base::Blob)
        }
        "to_base64" | "base64" => {
            arity(1, 1, &args)?;
            fill(&mut args, Base::Blob);
            check(&args, &|_, t| t.base == Base::Blob, "a BLOB argument")?;
            lifted(Func::Rt("to_base64"), args, Base::Text)
        }
        "from_base64" => {
            let args = sig(name, args, &[P::Text], 0)?;
            lifted(Func::Rt("from_base64"), args, Base::Blob)
        }
        "reverse" | "md5" | "sha1" | "sha256" => {
            let n = find(&["reverse", "md5", "sha1", "sha256"], name).unwrap();
            let args = sig(name, args, &[P::Text], 0)?;
            lifted(Func::Rt(n), args, Base::Text)
        }
        "starts_with" | "prefix" | "ends_with" | "suffix" | "contains" | "glob" => {
            let n = match name {
                "starts_with" | "prefix" => "starts_with",
                "ends_with" | "suffix" => "ends_with",
                "contains" => "contains",
                _ => "glob",
            };
            let args = sig(name, args, &[P::Text, P::Text], 0)?;
            lifted(Func::Rt(n), args, Base::Bool)
        }
        "like_escape" | "ilike_escape" => {
            let n = if name == "like_escape" {
                "like_escape"
            } else {
                "ilike_escape"
            };
            let args = sig(name, args, &[P::Text, P::Text, P::Text], 0)?;
            lifted(Func::Rt(n), args, Base::Bool)
        }
        "strpos" | "instr" => {
            let args = sig(name, args, &[P::Text, P::Text], 0)?;
            lifted(Func::Rt("strpos"), args, Base::BIGINT)
        }
        "split_part" => {
            let args = sig(name, args, &[P::Text, P::Text, P::Big], 0)?;
            lifted(Func::Rt("split_part"), args, Base::Text)
        }
        "ascii" | "unicode" | "ord" => {
            let args = sig(name, args, &[P::Text], 0)?;
            lifted(Func::Rt("ascii"), args, Base::INTEGER)
        }
        "chr" => {
            let args = sig(name, args, &[P::Int32], 0)?;
            lifted(Func::Rt("chr"), args, Base::Text)
        }
        "translate" => {
            let args = sig(name, args, &[P::Text, P::Text, P::Text], 0)?;
            lifted(Func::Rt("translate"), args, Base::Text)
        }
        "levenshtein" | "editdist3" | "damerau_levenshtein" | "hamming" | "mismatches" => {
            let n = match name {
                "levenshtein" | "editdist3" => "levenshtein",
                "damerau_levenshtein" => "damerau_levenshtein",
                _ => "hamming",
            };
            let args = sig(name, args, &[P::Text, P::Text], 0)?;
            lifted(Func::Rt(n), args, Base::BIGINT)
        }
        "jaccard" | "jaro_similarity" | "jaro_winkler_similarity" => {
            let n = find(
                &["jaccard", "jaro_similarity", "jaro_winkler_similarity"],
                name,
            )
            .unwrap();
            let args = sig(name, args, &[P::Text, P::Text], 0)?;
            lifted(Func::Rt(n), args, Base::Float)
        }
        "concat_ws" => {
            arity(2, usize::MAX, &args)?;
            fill_null(&mut args[0], Base::Text);
            if args[0].ty.base != Base::Text {
                return Err(type_err(
                    "concat_ws() needs a VARCHAR separator",
                    &[&args[0]],
                ));
            }
            let n = args[0].ty.nullable;
            args.retain(|a| !is_null_lit(a));
            mk(Func::RtVar("concat_ws"), args, Ty::new(Base::Text, n))
        }
        "format" | "printf" => {
            arity(1, usize::MAX, &args)?;
            fill_null(&mut args[0], Base::Text);
            if args[0].ty.base != Base::Text {
                return Err(type_err(
                    &format!("{name}() needs a VARCHAR format"),
                    &[&args[0]],
                ));
            }
            if args.iter().any(is_null_lit) {
                return Ok(Expr::lit(Lit::Null, Ty::new(Base::Text, true)));
            }
            let n = if name == "format" { "format" } else { "printf" };
            lifted(Func::Rt(n), args, Base::Text)
        }
        // Regular expressions.
        "regexp_matches" | "regexp_full_match" => {
            let n = if name == "regexp_matches" {
                "regexp_matches"
            } else {
                "regexp_full_match"
            };
            let args = sig(name, args, &[P::Text, P::Text, P::Text], 1)?;
            regex(n, args, Base::Bool)
        }
        "regexp_replace" => {
            let args = sig(name, args, &[P::Text, P::Text, P::Text, P::Text], 1)?;
            regex("regexp_replace", args, Base::Text)
        }
        "regexp_extract" => {
            let args = sig(name, args, &[P::Text, P::Text, P::Big], 1)?;
            regex("regexp_extract", args, Base::Text)
        }
        "coalesce" | "ifnull" => {
            arity(1, usize::MAX, &args)?;
            adapt_all(&mut args.iter_mut().collect::<Vec<_>>());
            // NULL literals contribute nothing.
            let mut ty = args[0].ty;
            for a in &args[1..] {
                ty = unify(ty, a.ty).ok_or_else(|| {
                    type_err(
                        "coalesce() arguments have incompatible types",
                        &[&args[0], a],
                    )
                })?;
            }
            let ty = Ty::new(ty.base, args.iter().all(|a| a.ty.nullable)).storable();
            args.retain(|a| !is_null_lit(a));
            if args.is_empty() {
                return Ok(Expr::lit(Lit::Null, ty));
            }
            mk(Func::Coalesce, args, ty)
        }
        "nullif" => {
            arity(2, 2, &args)?;
            let (a, b) = (args[0].clone(), args[1].clone());
            let t = binary(Func::Eq, a, b)?; // type check only
            let ExprKind::Call(_, typed) = t.kind else {
                unreachable!()
            };
            let ty = Ty::new(typed[0].ty.base, true);
            mk(Func::NullIf, typed, ty)
        }
        "concat" => {
            args.retain(|a| !is_null_lit(a));
            if args.is_empty() {
                return Ok(Expr::lit(
                    Lit::Text(String::new()),
                    Ty::non_null(Base::Text),
                ));
            }
            mk(Func::ConcatAll, args, Ty::non_null(Base::Text))
        }
        other => return Err(format!("unknown function `{other}`")),
    })
}

/// The parts a TIME has.
fn time_part(part: Part) -> bool {
    matches!(
        part,
        Part::Hour
            | Part::Minute
            | Part::Second
            | Part::Millisecond
            | Part::Microsecond
            | Part::Epoch
    )
}

fn date_part(part: Part, mut x: Expr) -> R<Expr> {
    fill_null(&mut x, Base::Timestamp);
    if matches!(x.ty.base, Base::Time | Base::TimeTz) && !time_part(part) {
        return Err(type_err(
            &format!("{part:?} is not a part of a TIME"),
            &[&x],
        ));
    }
    if !x.ty.is_temporal() && !matches!(x.ty.base, Base::Interval | Base::Time | Base::TimeTz) {
        return Err(type_err(
            "date_part() needs a DATE, TIMESTAMP or INTERVAL",
            &[&x],
        ));
    }
    let base = if part == Part::Epoch {
        Base::Float
    } else {
        Base::BIGINT
    };
    let n = x.ty.nullable;
    Ok(mk(Func::DatePart(part), vec![x], Ty::new(base, n)))
}

fn date_trunc(part: Part, mut x: Expr) -> R<Expr> {
    fill_null(&mut x, Base::Timestamp);
    if !x.ty.is_temporal() {
        return Err(type_err("date_trunc() needs a DATE or TIMESTAMP", &[&x]));
    }
    if matches!(
        part,
        Part::DayOfWeek | Part::IsoDayOfWeek | Part::DayOfYear | Part::Epoch | Part::Microsecond
    ) {
        return Err(format!("date_trunc() does not support {part:?}"));
    }
    let n = x.ty.nullable;
    Ok(mk(
        Func::DateTrunc(part),
        vec![x],
        Ty::new(Base::Timestamp, n),
    ))
}

fn date_diff(part: Part, mut args: Vec<Expr>) -> R<Expr> {
    let mut b = args.pop().unwrap();
    let mut a = args.pop().unwrap();
    a = implicit_text(a, &b)?;
    b = implicit_text(b, &a)?;
    fill_null(&mut a, Base::Timestamp);
    fill_null(&mut b, Base::Timestamp);
    if a.ty.base == Base::Time && b.ty.base == Base::Time {
        if !time_part(part) || part == Part::Epoch {
            return Err(type_err(
                &format!("date_diff() of TIMEs in {part:?}"),
                &[&a, &b],
            ));
        }
        let n = a.ty.nullable || b.ty.nullable;
        return Ok(mk(
            Func::DateDiff(part),
            vec![a, b],
            Ty::new(Base::BIGINT, n),
        ));
    }
    if !a.ty.is_temporal() || !b.ty.is_temporal() {
        return Err(type_err(
            "date_diff() needs DATE or TIMESTAMP arguments",
            &[&a, &b],
        ));
    }
    if a.ty.base != b.ty.base {
        a = cast(a, Base::Timestamp);
        b = cast(b, Base::Timestamp);
    }
    let n = a.ty.nullable || b.ty.nullable;
    Ok(mk(
        Func::DateDiff(part),
        vec![a, b],
        Ty::new(Base::BIGINT, n),
    ))
}

/// Casts the integer arguments from position `from` on to BIGINT.
/// One-argument DOUBLE -> DOUBLE functions, named as in the runtime.
const MATH1: &[&str] = &[
    "ln", "log10", "log2", "exp", "sin", "cos", "tan", "asin", "acos", "atan", "cot", "cbrt",
    "degrees", "radians", "gamma", "lgamma", "even",
];

/// `name` as the `'static` entry of `list`.
fn find(list: &[&'static str], name: &str) -> Option<&'static str> {
    list.iter().copied().find(|n| *n == name)
}

/// A parameter of a runtime function, as `sig` checks and converts it.
#[derive(Clone, Copy, PartialEq)]
enum P {
    Text,
    /// Any integer, passed as BIGINT.
    Big,
    /// Any integer, passed as INTEGER.
    Int32,
    /// Any integer, passed as is.
    Int,
    /// Any number, passed as DOUBLE.
    Dbl,
    /// Any number, passed as is.
    Num,
    /// DATE or TIMESTAMP, passed as TIMESTAMP.
    Ts,
    /// INTERVAL.
    Iv,
}

impl P {
    fn name(self) -> &'static str {
        match self {
            P::Text => "VARCHAR",
            P::Big => "BIGINT",
            P::Int32 => "INTEGER",
            P::Int => "INTEGER",
            P::Dbl => "DOUBLE",
            P::Num => "numeric",
            P::Ts => "TIMESTAMP",
            P::Iv => "INTERVAL",
        }
    }
}

/// Checks `args` against the parameters `ps` (of which the last `opt` are
/// optional), fills in NULL literals, and converts the arguments.
fn sig(name: &str, mut args: Vec<Expr>, ps: &[P], opt: usize) -> R<Vec<Expr>> {
    if args.len() > ps.len() || args.len() < ps.len() - opt {
        let n = if opt == 0 {
            ps.len().to_string()
        } else {
            format!("{} to {}", ps.len() - opt, ps.len())
        };
        return Err(format!(
            "{name}() takes {n} argument(s), got {}",
            args.len()
        ));
    }
    for (a, p) in args.iter_mut().zip(ps) {
        let base = match p {
            P::Text => Base::Text,
            P::Big => Base::BIGINT,
            P::Int32 | P::Int | P::Num => Base::INTEGER,
            P::Dbl => Base::Float,
            P::Ts => Base::Timestamp,
            P::Iv => Base::Interval,
        };
        fill_null(a, base);
        // String literals convert to the temporal type.
        if matches!(p, P::Ts | P::Iv) && matches!(a.kind, ExprKind::Lit(Lit::Text(_))) {
            let target = Expr::lit(Lit::Null, Ty::new(base, true));
            *a = implicit_text(a.clone(), &target)?;
        }
        let ok = match p {
            P::Text => a.ty.base == Base::Text,
            P::Big | P::Int32 | P::Int => a.ty.base.is_int(),
            P::Dbl | P::Num => a.ty.is_numeric(),
            P::Ts => a.ty.is_temporal(),
            P::Iv => a.ty.base == Base::Interval,
        };
        if !ok {
            let want: Vec<&str> = ps.iter().map(|p| p.name()).collect();
            let refs: Vec<&Expr> = args.iter().collect();
            return Err(type_err(
                &format!("{name}() needs ({}) arguments", want.join(", ")),
                &refs,
            ));
        }
    }
    Ok(args
        .into_iter()
        .zip(ps)
        .map(|(a, p)| match p {
            P::Big if a.ty.base != Base::BIGINT => cast(a, Base::BIGINT),
            P::Int32 if a.ty.base != Base::INTEGER => cast(a, Base::INTEGER),
            P::Dbl if a.ty.base != Base::Float => cast(a, Base::Float),
            P::Ts if a.ty.base != Base::Timestamp => cast(a, Base::Timestamp),
            _ => a,
        })
        .collect())
}

/// Functions of TIMESTAMP WITH TIME ZONE (DuckDB's ICU semantics): most
/// take the value apart in the session time zone, i.e. work on its
/// wall-clock TIMESTAMP; the epoch functions and time_bucket work in UTC.
/// Returns the arguments back for other calls.
fn tstz_scalar(name: &str, mut args: Vec<Expr>) -> R<Result<Expr, Vec<Expr>>> {
    use Base::TimestampTz as Tz;
    let lifted = |f: Func, args: Vec<Expr>, base: Base| {
        let n = any_nullable(&args);
        mk(f, args, Ty::new(base, n))
    };
    let utc = |a: Expr| {
        if a.ty.base == Tz {
            lifted(Func::Rt("tstz_utc"), vec![a], Base::Timestamp)
        } else {
            a
        }
    };
    let local = |a: Expr| {
        if a.ty.base == Tz {
            cast(a, Base::Timestamp)
        } else {
            a
        }
    };
    let has = args.iter().any(|a| a.ty.base == Tz);
    let part = args.first().and_then(|a| match &a.kind {
        ExprKind::Lit(Lit::Text(t)) => Some(t.to_ascii_lowercase()),
        _ => None,
    });
    // TIME WITH TIME ZONE: its offset, and moving it to another zone.
    if args.iter().any(|a| a.ty.base == Base::TimeTz) {
        return Ok(Ok(match name {
            "date_part" | "datepart"
                if matches!(
                    part.as_deref(),
                    Some("timezone" | "timezone_hour" | "timezone_minute")
                ) =>
            {
                let which = match part.as_deref() {
                    Some("timezone") => 0,
                    Some("timezone_hour") => 1,
                    _ => 2,
                };
                let x = args.pop().unwrap();
                lifted(
                    Func::Rt("tz_part"),
                    vec![Expr::lit(Lit::Int(which), Ty::non_null(Base::BIGINT)), x],
                    Base::BIGINT,
                )
            }
            "timezone" if args.len() == 2 => {
                let x = args.pop().unwrap();
                let z = sig(name, args, &[P::Text], 0)?.pop().unwrap();
                lifted(Func::Rt("at_zone"), vec![z, x], Base::TimeTz)
            }
            _ => return Ok(Err(args)),
        }));
    }
    Ok(Ok(match name {
        "now" | "current_timestamp" | "get_current_timestamp" | "transaction_timestamp" => {
            if !args.is_empty() {
                return Err(format!("{name}() takes no arguments"));
            }
            mk(Func::Rt("now"), args, Ty::non_null(Tz))
        }
        "to_timestamp" => {
            let args = sig(name, args, &[P::Dbl], 0)?;
            lifted(Func::Rt("to_timestamp"), args, Tz)
        }
        "current_time" | "get_current_time" => {
            if !args.is_empty() {
                return Err(format!("{name}() takes no arguments"));
            }
            mk(Func::Rt("current_time"), args, Ty::non_null(Base::TimeTz))
        }
        "time_bucket" if args.get(2).is_some_and(|a| a.ty.base == Base::Text) => {
            // In the zone's wall-clock time.
            if args.len() != 3 || args[1].ty.base != Tz {
                return Err("time_bucket() with a time zone needs (INTERVAL, TIMESTAMP WITH TIME ZONE, VARCHAR)".into());
            }
            let z = sig(name, vec![args.pop().unwrap()], &[P::Text], 0)?.pop().unwrap();
            let x = args.pop().unwrap();
            let w = sig(name, args, &[P::Iv], 0)?.pop().unwrap();
            lifted(Func::Rt("time_bucket_zone"), vec![w, x, z], Tz)
        }
        "make_timestamptz" => {
            if args.len() == 7 {
                let zone = args.pop().unwrap();
                let ts = scalar("make_timestamp", args)?;
                let args = sig(name, vec![zone, ts], &[P::Text, P::Ts], 0)?;
                lifted(Func::Rt("at_zone"), args, Tz)
            } else {
                cast(scalar("make_timestamp", args)?, Tz)
            }
        }
        "timezone" => {
            if args.len() != 2 {
                return Err(format!("{name}() takes 2 arguments, got {}", args.len()));
            }
            let x = args.pop().unwrap();
            let to = if x.ty.base == Tz { Base::Timestamp } else { Tz };
            let x = if x.ty.base == Tz { x } else { sig(name, vec![x], &[P::Ts], 0)?.pop().unwrap() };
            let z = sig(name, args, &[P::Text], 0)?.pop().unwrap();
            lifted(Func::Rt("at_zone"), vec![z, x], to)
        }
        "strptime" | "try_strptime"
            if args.get(1).is_some_and(|f| {
                matches!(&f.kind, ExprKind::Lit(Lit::Text(t)) if t.contains("%z") || t.contains("%Z"))
            }) =>
        {
            let args = sig(name, args, &[P::Text, P::Text], 0)?;
            if name == "strptime" {
                lifted(Func::Rt("strptime_tz"), args, Tz)
            } else {
                mk(Func::RtVar("try_strptime_tz"), args, Ty::new(Tz, true))
            }
        }
        _ if !has => return Ok(Err(args)),
        "epoch" | "epoch_ms" | "epoch_us" | "epoch_ns" => {
            scalar(name, args.into_iter().map(utc).collect())?
        }
        "date_part" | "datepart"
            if matches!(part.as_deref(), Some("timezone" | "timezone_hour" | "timezone_minute")) =>
        {
            if args.len() != 2 {
                return Err(format!("{name}() takes 2 arguments, got {}", args.len()));
            }
            let which = match part.as_deref() {
                Some("timezone") => 0,
                Some("timezone_hour") => 1,
                _ => 2,
            };
            let x = args.pop().unwrap();
            lifted(
                Func::Rt("tz_part"),
                vec![Expr::lit(Lit::Int(which), Ty::non_null(Base::BIGINT)), x],
                Base::BIGINT,
            )
        }
        "date_part" | "datepart" if part.as_deref() == Some("epoch") => {
            scalar(name, args.into_iter().map(utc).collect())?
        }
        "time_bucket" => {
            let r = scalar(name, args.into_iter().map(utc).collect())?;
            lifted(Func::Rt("utc_tstz"), vec![r], Tz)
        }
        "strftime" => {
            if args.len() != 2 {
                return Err(format!("{name}() takes 2 arguments, got {}", args.len()));
            }
            let (t, f) = if args[0].ty.base == Tz { (0, 1) } else { (1, 0) };
            let mut f = args[f].clone();
            fill_null(&mut f, Base::Text);
            if f.ty.base != Base::Text {
                let refs: Vec<&Expr> = args.iter().collect();
                return Err(type_err("strftime() needs a timestamp and a VARCHAR format", &refs));
            }
            lifted(Func::Strftime, vec![args[t].clone(), f], Base::Text)
        }
        "date_trunc" | "datetrunc" => {
            let r = scalar(name, args.into_iter().map(local).collect())?;
            if r.ty.base == Base::Timestamp {
                cast(r, Tz)
            } else {
                r
            }
        }
        // Differences below a day are elapsed time.
        "date_diff" | "datediff" | "date_sub" | "datesub"
            if matches!(
                part.as_deref(),
                Some(
                    "hour" | "hours" | "h" | "hr" | "hrs" | "minute" | "minutes" | "m" | "min"
                        | "mins" | "second" | "seconds" | "s" | "sec" | "secs" | "millisecond"
                        | "milliseconds" | "ms" | "msec" | "msecs" | "microsecond"
                        | "microseconds" | "us" | "usec" | "usecs" | "epoch"
                )
            ) =>
        {
            scalar(name, args.into_iter().map(utc).collect())?
        }
        "date_part" | "datepart" | "year" | "month" | "day" | "hour" | "minute" | "second"
        | "quarter" | "week" | "weekofyear" | "dayofweek" | "dayofmonth" | "dayofyear" | "isodow"
        | "isoyear" | "decade" | "century" | "millennium" | "millisecond" | "microsecond"
        | "weekday" | "yearweek" | "nanosecond" | "era" | "last_day" | "dayname" | "monthname"
        | "age" | "date_diff" | "datediff" | "date_sub" | "datesub" | "julian" => {
            scalar(name, args.into_iter().map(local).collect())?
        }
        _ => return Ok(Err(args)),
    }))
}

fn regex(name: &'static str, args: Vec<Expr>, base: Base) -> Expr {
    let n = any_nullable(&args);
    mk(Func::Regex(name), args, Ty::new(base, n))
}

/// The operands of a bitwise operator, cast to their common integer type.
fn bitwise_operands(name: &str, args: Vec<Expr>) -> R<(Expr, Expr)> {
    let mut it = args.into_iter();
    let (mut l, mut r) = (it.next().unwrap(), it.next().unwrap());
    fill_null(&mut l, Base::INTEGER);
    fill_null(&mut r, Base::INTEGER);
    adapt_all(&mut [&mut l, &mut r]);
    if !l.ty.base.is_int() || !r.ty.base.is_int() {
        return Err(type_err(
            &format!("{name} needs integer operands"),
            &[&l, &r],
        ));
    }
    let b = unify(l.ty, r.ty).map(|t| t.base).unwrap_or(Base::BIGINT);
    Ok((cast(l, b), cast(r, b)))
}

fn to_bigint(args: Vec<Expr>, from: usize) -> Vec<Expr> {
    args.into_iter()
        .enumerate()
        .map(|(i, a)| {
            if i >= from && a.ty.base.is_int() {
                cast(a, Base::BIGINT)
            } else {
                a
            }
        })
        .collect()
}
