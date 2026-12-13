//! Typing rules for LIST, STRUCT and MAP values: literals, subscripts and
//! the list / map / struct functions. The runtime side
//! is in castql_runtime.hpp ("nested types", "nested functions").

use crate::functions::{cast, type_err};
use crate::ir::{Expr, ExprKind, Func, Lit};
use crate::types::{unify, Base, IntW, Ty};

type R<T> = Result<T, String>;

fn call(f: Func, args: Vec<Expr>, ty: Ty) -> Expr {
    Expr {
        kind: ExprKind::Call(f, args),
        ty,
    }
}

/// NULL-propagating runtime functor `castql::{name}_f`.
fn rt(name: &'static str, args: Vec<Expr>, base: Base) -> Expr {
    let n = args.iter().any(|a| a.ty.nullable);
    call(Func::Rt(name), args, Ty::new(base, n))
}

/// Converts `x` to the member type `t` (implicitly).
fn to_member(x: Expr, t: Ty, what: &str) -> R<Expr> {
    if x.ty.base == t.base || x.ty.base == Base::Null {
        return Ok(cast(x, t.base));
    }
    match unify(x.ty, t) {
        Some(u) if u.base == t.base => Ok(cast(x, t.base)),
        _ => Err(format!(
            "Binder Error: {what}: cannot convert {} to {}",
            x.ty.base.sql_name(),
            t.base.sql_name()
        )),
    }
}

/// The common type of some expressions (NULL if there are none).
fn common(es: &[Expr], what: &str) -> R<Ty> {
    let mut t = Ty::new(Base::Null, true);
    for e in es {
        t = unify(t, e.ty)
            .ok_or_else(|| type_err(&format!("{what} have incompatible types"), &[e]))?;
    }
    Ok(t)
}

fn bigint(x: Expr) -> R<Expr> {
    if !x.ty.base.is_int() && x.ty.base != Base::Null {
        return Err(type_err("an index must be an integer", &[&x]));
    }
    Ok(cast(x, Base::BIGINT))
}

/// `[a, b, ...]`, `list_value(...)`
pub fn list_value(elems: Vec<Expr>) -> R<Expr> {
    let t = common(&elems, "list elements")?;
    let elems = elems
        .into_iter()
        .map(|e| to_member(e, t, "list element"))
        .collect::<R<Vec<_>>>()?;
    Ok(call(
        Func::RtVar("list_value"),
        elems,
        Ty::non_null(Base::list(t)),
    ))
}

/// `{'a': x, ...}`, `struct_pack(a := x, ...)`
pub fn struct_pack(fields: Vec<(String, Expr)>) -> R<Expr> {
    for (i, (n, _)) in fields.iter().enumerate() {
        if fields[..i].iter().any(|(m, _)| m.eq_ignore_ascii_case(n)) {
            return Err(format!("Binder Error: Duplicate struct entry name \"{n}\""));
        }
    }
    let base = Base::struct_of(fields.iter().map(|(n, e)| (n.clone(), e.ty)).collect());
    let ftys = base.fields().unwrap();
    let args = fields
        .into_iter()
        .zip(ftys)
        .map(|((_, e), (_, t))| to_member(e, *t, "struct field"))
        .collect::<R<Vec<_>>>()?;
    Ok(call(Func::RtVar("struct_pack"), args, Ty::non_null(base)))
}

/// `MAP {k: v, ...}`
pub fn map_value(pairs: Vec<(Expr, Expr)>) -> R<Expr> {
    let (ks, vs): (Vec<Expr>, Vec<Expr>) = pairs.into_iter().unzip();
    let kt = common(&ks, "map keys")?;
    let vt = common(&vs, "map values")?;
    let base = Base::map_of(kt, vt);
    let (kt, vt) = base.map_kv().unwrap();
    let mut args = vec![];
    for (k, v) in ks.into_iter().zip(vs) {
        args.push(to_member(k, kt, "map key")?);
        args.push(to_member(v, vt, "map value")?);
    }
    Ok(call(Func::RtVar("map_value"), args, Ty::non_null(base)))
}

/// `s.name` / `struct_extract(s, 'name')`
pub fn field(x: Expr, name: &str) -> R<Expr> {
    let Some(fields) = x.ty.base.fields() else {
        return Err(type_err(
            &format!("cannot extract field `{name}` from a non-STRUCT"),
            &[&x],
        ));
    };
    let i = fields
        .iter()
        .position(|(n, _)| n == name)
        .or_else(|| {
            fields
                .iter()
                .position(|(n, _)| n.eq_ignore_ascii_case(name))
        })
        .ok_or_else(|| {
            let names: Vec<&str> = fields.iter().map(|(n, _)| n.as_str()).collect();
            format!(
                "Binder Error: Could not find key \"{name}\" in struct (candidates: {})",
                names.join(", ")
            )
        })?;
    let t = fields[i].1;
    Ok(call(Func::Field(i), vec![x], Ty::new(t.base, true)))
}

/// `x[i]`: a list element, a map value, a struct field or a character.
pub fn index(x: Expr, i: Expr) -> R<Expr> {
    match x.ty.base {
        Base::List(_) => {
            let t = x.ty.base.elem().unwrap();
            Ok(call(
                Func::Rt("list_extract"),
                vec![x, bigint(i)?],
                Ty::new(t.base, true),
            ))
        }
        Base::Map(_) => {
            let (kt, vt) = x.ty.base.map_kv().unwrap();
            let k = to_member(i, kt, "map key")?;
            Ok(call(
                Func::Rt("map_get"),
                vec![x, k],
                Ty::new(vt.base, true),
            ))
        }
        Base::Struct(_) => match &i.kind {
            ExprKind::Lit(Lit::Text(n)) => field(x, n),
            ExprKind::Lit(Lit::Int(n)) => {
                let f = x.ty.base.fields().unwrap();
                let k = usize::try_from(*n - 1)
                    .ok()
                    .filter(|k| *k < f.len())
                    .ok_or_else(|| format!("Binder Error: struct index {n} out of range"))?;
                Ok(call(Func::Field(k), vec![x], Ty::new(f[k].1.base, true)))
            }
            _ => Err("Binder Error: a struct is indexed by a constant name".into()),
        },
        Base::Text | Base::Null => {
            let x = cast(x, Base::Text);
            Ok(call(
                Func::Rt("list_extract"),
                vec![x, bigint(i)?],
                Ty::new(Base::Text, true),
            ))
        }
        _ => Err(type_err("cannot subscript this value", &[&x])),
    }
}

/// `x[b:e]` (bounds may be omitted).
pub fn slice(x: Expr, b: Option<Expr>, e: Option<Expr>) -> R<Expr> {
    let lit = |v: i128| Expr::lit(Lit::Int(v), Ty::non_null(Base::BIGINT));
    let b = b.map(bigint).transpose()?.unwrap_or_else(|| lit(1));
    let e = e
        .map(bigint)
        .transpose()?
        .unwrap_or_else(|| lit(i64::MAX as i128));
    match x.ty.base {
        Base::List(_) => {
            let base = x.ty.base;
            Ok(rt("list_slice", vec![x, b, e], base))
        }
        Base::Text | Base::Null => Ok(rt(
            "list_slice",
            vec![cast(x, Base::Text), b, e],
            Base::Text,
        )),
        _ => Err(type_err("cannot slice this value", &[&x])),
    }
}

fn is_list(e: &Expr) -> bool {
    matches!(e.ty.base, Base::List(_))
}

/// A list argument (NULL becomes a NULL list of `fallback` elements).
fn list_arg(name: &str, mut e: Expr) -> R<(Expr, Ty)> {
    if e.ty.base == Base::Null {
        e = cast(e, Base::list(Ty::new(Base::INTEGER, true)));
    }
    match e.ty.base.elem() {
        Some(t) => Ok((e, t)),
        None => Err(type_err(&format!("{name}() needs a LIST argument"), &[&e])),
    }
}

/// A constant string argument.
fn const_text(name: &str, e: &Expr) -> R<String> {
    match &e.kind {
        ExprKind::Lit(Lit::Text(t)) => Ok(t.clone()),
        _ => Err(format!("{name}() needs a constant string here")),
    }
}

/// The list functions: Ok(expr), or Err(args) back if `name` is not one of
/// them (or not for these argument types).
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
    let first_nested = args
        .first()
        .is_some_and(|a| matches!(a.ty.base, Base::List(_) | Base::Map(_) | Base::Struct(_)));
    // list_x and array_x are the same function.
    let stem = name
        .strip_prefix("list_")
        .or_else(|| name.strip_prefix("array_"));
    let e = match (name, stem) {
        ("list_value" | "list_pack", _) => list_value(args)?,
        ("len" | "length" | "array_length" | "cardinality", _) if first_nested => {
            arity(1, 2, &args)?;
            if name != "cardinality" && args[0].ty.base.elem().is_none() {
                return Err(type_err(&format!("{name}() needs a LIST"), &[&args[0]]));
            }
            args.truncate(1);
            let b = if name == "cardinality" {
                Base::Int(IntW::U64)
            } else {
                Base::BIGINT
            };
            rt("list_len", args, b)
        }
        (_, Some("extract" | "element")) if args.len() == 2 => {
            let i = args.pop().unwrap();
            index(args.pop().unwrap(), i)?
        }
        (_, Some("slice")) => {
            arity(3, 3, &args)?;
            let e = args.pop().unwrap();
            let b = args.pop().unwrap();
            if b.ty.base == Base::Null || e.ty.base == Base::Null {
                let x = args.pop().unwrap();
                let base = x.ty.base;
                return Ok(Ok(Expr::lit(Lit::Null, Ty::new(base, true))));
            }
            slice(args.pop().unwrap(), Some(b), Some(e))?
        }
        (_, Some("contains" | "has")) | ("contains", _) if first_nested || stem.is_some() => {
            arity(2, 2, &args)?;
            let x = args.pop().unwrap();
            let (l, t) = list_arg(name, args.pop().unwrap())?;
            let x = to_member(x, t, name)?;
            rt("list_contains", vec![l, x], Base::Bool)
        }
        (_, Some("position" | "indexof")) => {
            arity(2, 2, &args)?;
            let x = args.pop().unwrap();
            let (l, t) = list_arg(name, args.pop().unwrap())?;
            let x = to_member(x, t, name)?;
            call(
                Func::RtVar("list_position"),
                vec![l, x],
                Ty::new(Base::INTEGER, true),
            )
        }
        (_, Some("concat" | "cat")) => {
            arity(2, 2, &args)?;
            let t = common(&args, "list_concat arguments")?;
            let t = if t.base == Base::Null {
                Ty::new(Base::list(Ty::new(Base::INTEGER, true)), true)
            } else {
                t
            };
            if t.base.elem().is_none() {
                return Err(type_err(
                    &format!("{name}() needs LIST arguments"),
                    &args.iter().collect::<Vec<_>>(),
                ));
            }
            // NULL counts as an empty list (even both: []).
            let args = args.into_iter().map(|a| cast(a, t.base)).collect();
            call(Func::RtVar("list_concat"), args, Ty::non_null(t.base))
        }
        (_, Some("append" | "push_back")) => {
            arity(2, 2, &args)?;
            let x = args.pop().unwrap();
            let (l, t) = list_arg(name, args.pop().unwrap())?;
            let base = l.ty.base;
            let x = to_member(x, t, name)?;
            call(Func::RtVar("list_append"), vec![l, x], Ty::non_null(base))
        }
        (_, Some("prepend" | "push_front")) => {
            arity(2, 2, &args)?;
            let (l, t) = list_arg(name, args.pop().unwrap())?;
            let base = l.ty.base;
            let x = to_member(args.pop().unwrap(), t, name)?;
            call(Func::RtVar("list_prepend"), vec![x, l], Ty::non_null(base))
        }
        (_, Some("reverse")) if args.first().is_some_and(is_list) => {
            arity(1, 1, &args)?;
            let base = args[0].ty.base;
            rt("list_reverse", args, base)
        }
        (_, Some("sort" | "reverse_sort")) => {
            arity(1, 3, &args)?;
            let mut desc = stem == Some("reverse_sort");
            let mut nulls_first = false;
            for a in &args[1..] {
                match const_text(name, a)?.to_ascii_uppercase().as_str() {
                    "ASC" => desc = stem == Some("reverse_sort"),
                    "DESC" => desc = stem != Some("reverse_sort"),
                    "NULLS FIRST" => nulls_first = true,
                    "NULLS LAST" => nulls_first = false,
                    o => return Err(format!("{name}(): unknown sort order `{o}`")),
                }
            }
            args.truncate(1);
            let (l, _) = list_arg(name, args.pop().unwrap())?;
            let base = l.ty.base;
            let f = match (desc, nulls_first) {
                (false, false) => "list_sort",
                (true, false) => "list_sort_desc",
                (false, true) => "list_sort_nf",
                (true, true) => "list_sort_desc_nf",
            };
            rt(f, vec![l], base)
        }
        (_, Some("distinct")) => {
            arity(1, 1, &args)?;
            let (l, _) = list_arg(name, args.pop().unwrap())?;
            let base = l.ty.base;
            rt("list_distinct", vec![l], base)
        }
        (_, Some("unique")) => {
            arity(1, 1, &args)?;
            let (l, _) = list_arg(name, args.pop().unwrap())?;
            rt("list_unique", vec![l], Base::Int(IntW::U64))
        }
        (_, Some("aggregate" | "aggr")) | ("aggregate", _) => {
            if args.len() < 2 {
                return Err(format!("{name}() needs a list and an aggregate name"));
            }
            let f = const_text(name, &args[1])?.to_ascii_lowercase();
            args.remove(1);
            let f = match f.as_str() {
                "sum" | "min" | "max" | "avg" | "count" | "first" | "last" | "string_agg" => f,
                "mean" => "avg".into(),
                "array_agg" | "list" => return Ok(Ok(args.remove(0))),
                _ => {
                    return Err(format!(
                        "{name}(): aggregate `{f}` is not supported on lists"
                    ))
                }
            };
            let fname: &'static str = match f.as_str() {
                "sum" => "list_sum",
                "min" => "list_min",
                "max" => "list_max",
                "avg" => "list_avg",
                "count" => "list_count",
                "first" => "list_first",
                "last" => "list_last",
                _ => "list_string_agg",
            };
            return scalar(fname, args);
        }
        (_, Some(agg @ ("sum" | "min" | "max" | "avg" | "first" | "last"))) => {
            arity(1, 1, &args)?;
            let (l, t) = list_arg(name, args.pop().unwrap())?;
            let b = match agg {
                "avg" => Base::Float,
                "sum" => match t.base {
                    Base::Int(_) => Base::HUGEINT,
                    Base::Decimal(_, s) => Base::Decimal(38, s),
                    Base::Float => Base::Float,
                    _ => return Err(type_err(&format!("{name}() needs a numeric list"), &[&l])),
                },
                _ => t.base,
            };
            if agg == "avg" && !t.is_numeric() {
                return Err(type_err(&format!("{name}() needs a numeric list"), &[&l]));
            }
            let f: &'static str = match agg {
                "sum" => "list_sum",
                "min" => "list_min",
                "max" => "list_max",
                "avg" => "list_avg",
                "first" => "list_first",
                _ => "list_last",
            };
            call(Func::RtVar(f), vec![l], Ty::new(b, true))
        }
        (_, Some("count")) => {
            arity(1, 1, &args)?;
            let (l, _) = list_arg(name, args.pop().unwrap())?;
            rt("list_count", vec![l], Base::BIGINT)
        }
        ("array_to_string" | "list_string_agg" | "array_string_agg" | "list_to_string", _) => {
            arity(1, 2, &args)?;
            let sep = if args.len() == 2 {
                cast(args.pop().unwrap(), Base::Text)
            } else {
                Expr::lit(Lit::Text(",".into()), Ty::non_null(Base::Text))
            };
            let (l, _) = list_arg(name, args.pop().unwrap())?;
            rt("list_join", vec![l, sep], Base::Text)
        }
        ("flatten", _) => {
            arity(1, 1, &args)?;
            let (l, t) = list_arg(name, args.pop().unwrap())?;
            if t.base.elem().is_none() {
                return Err(type_err("flatten() needs a list of lists", &[&l]));
            }
            rt("flatten", vec![l], t.base)
        }
        (_, Some("has_any" | "has_all")) => {
            arity(2, 2, &args)?;
            let t = common(&args, name)?;
            if t.base.elem().is_none() {
                return Err(format!("{name}() needs LIST arguments"));
            }
            let args = args.into_iter().map(|a| cast(a, t.base)).collect();
            let f = if stem == Some("has_any") {
                "list_has_any"
            } else {
                "list_has_all"
            };
            rt(f, args, Base::Bool)
        }
        ("range" | "generate_series", _)
            if args
                .iter()
                .all(|a| a.ty.base.is_int() || a.ty.base == Base::Null) =>
        {
            arity(1, 3, &args)?;
            let lit = |v| Expr::lit(Lit::Int(v), Ty::non_null(Base::BIGINT));
            let mut a: Vec<Expr> = args.into_iter().map(|x| cast(x, Base::BIGINT)).collect();
            if a.len() == 1 {
                a.insert(0, lit(if name == "range" { 0 } else { 0 }));
            }
            if a.len() == 2 {
                a.push(lit(1));
            }
            let f = if name == "range" {
                "range_list"
            } else {
                "series_list"
            };
            rt(f, a, Base::list(Ty::new(Base::BIGINT, true)))
        }
        ("string_split" | "str_split" | "string_to_array" | "split", _) => {
            arity(2, 2, &args)?;
            let args = args.into_iter().map(|a| cast(a, Base::Text)).collect();
            rt("string_split", args, Base::list(Ty::new(Base::Text, true)))
        }
        ("regexp_split_to_array" | "string_split_regex" | "str_split_regex", _) => {
            arity(2, 3, &args)?;
            let args: Vec<Expr> = args.into_iter().map(|a| cast(a, Base::Text)).collect();
            let n = args.iter().any(|a| a.ty.nullable);
            call(
                Func::Regex("regexp_split"),
                args,
                Ty::new(Base::list(Ty::new(Base::Text, true)), n),
            )
        }
        ("map", _) if args.is_empty() => map_value(vec![])?,
        ("map", _) => {
            arity(2, 2, &args)?;
            let (v, vt) = list_arg(name, args.pop().unwrap())?;
            let (k, kt) = list_arg(name, args.pop().unwrap())?;
            rt("map_lists", vec![k, v], Base::map_of(kt, vt))
        }
        ("map_keys" | "map_values", _) => {
            arity(1, 1, &args)?;
            let Some((kt, vt)) = args[0].ty.base.map_kv() else {
                return Err(type_err(
                    &format!("{name}() needs a MAP argument"),
                    &[&args[0]],
                ));
            };
            let (f, t) = if name == "map_keys" {
                ("map_keys", kt)
            } else {
                ("map_values", vt)
            };
            rt(f, args, Base::list(t))
        }
        ("map_extract" | "element_at", _) => {
            arity(2, 2, &args)?;
            let k = args.pop().unwrap();
            let m = args.pop().unwrap();
            let Some((kt, vt)) = m.ty.base.map_kv() else {
                return Err(type_err(&format!("{name}() needs a MAP argument"), &[&m]));
            };
            let k = to_member(k, kt, "map key")?;
            rt("map_extract", vec![m, k], Base::list(vt))
        }
        ("map_contains" | "map_contains_key", _) => {
            arity(2, 2, &args)?;
            let k = args.pop().unwrap();
            let m = args.pop().unwrap();
            let Some((kt, _)) = m.ty.base.map_kv() else {
                return Err(type_err(&format!("{name}() needs a MAP argument"), &[&m]));
            };
            let k = to_member(k, kt, "map key")?;
            let keys = rt("map_keys", vec![m], Base::list(kt));
            rt("list_contains", vec![keys, k], Base::Bool)
        }
        ("struct_extract" | "struct_extract_at", _) => {
            arity(2, 2, &args)?;
            let i = args.pop().unwrap();
            index(args.pop().unwrap(), i)?
        }
        _ => return Ok(Err(args)),
    };
    Ok(Ok(e))
}
