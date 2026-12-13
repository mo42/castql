//! COLLATE, applied after binding: a collated VARCHAR (`Ty::coll`) keeps
//! its value, but comparisons, sorting, grouping, DISTINCT and window
//! partitions use its collation key (`lower()` for NOCASE, accents stripped
//! for NOACCENT). A group or DISTINCT row shows the first
//! value seen of its key.

use crate::ir::*;
use crate::types::{icu_locale, Base, Ty, COLL_NFC, COLL_NOACCENT, COLL_NOCASE};

type R<T> = Result<T, String>;

pub fn apply(p: &mut Program) -> R<()> {
    let mut cx = Cx {
        cols: &mut p.cols,
        err: None,
    };
    walk(&mut p.root, &mut cx);
    for c in p.ctes.iter_mut() {
        walk(c, &mut cx);
    }
    match cx.err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

struct Cx<'a> {
    cols: &'a mut Vec<ColInfo>,
    err: Option<String>,
}

impl Cx<'_> {
    fn new_col(&mut self, name: &str, ty: Ty) -> ColId {
        self.cols.push(ColInfo {
            name: name.into(),
            ty,
        });
        self.cols.len() - 1
    }

    fn coll(&self, c: ColId) -> u16 {
        let t = self.cols[c].ty;
        if t.base == Base::Text {
            t.coll
        } else {
            0
        }
    }

    fn col(&self, c: ColId) -> Expr {
        Expr::col(c, self.cols[c].ty)
    }
}

/// The comparison key of `e` under collation `coll`: NOCASE and NOACCENT
/// first, then an ICU collation's sort key (bytes in the collation's order).
fn key(e: Expr, coll: u16) -> Expr {
    let ty = Ty::new(Base::Text, e.ty.nullable);
    let e = if coll & COLL_NFC != 0 {
        Expr {
            kind: ExprKind::Call(Func::Rt("coll_nfc"), vec![e]),
            ty,
        }
    } else {
        e
    };
    let f = match coll & (COLL_NOCASE | COLL_NOACCENT) {
        0 => None,
        COLL_NOCASE => Some("coll_nocase"),
        COLL_NOACCENT => Some("coll_noaccent"),
        _ => Some("coll_both"),
    };
    let e = match f {
        Some(f) => Expr {
            kind: ExprKind::Call(Func::Rt(f), vec![e]),
            ty,
        },
        None => e,
    };
    match icu_locale(coll) {
        Some(loc) => Expr {
            kind: ExprKind::Call(
                Func::Rt("coll_icu"),
                vec![
                    e,
                    Expr::lit(Lit::Text(loc.into()), Ty::non_null(Base::Text)),
                ],
            ),
            ty,
        },
        None => e,
    }
}

fn coll_of(e: &Expr) -> u16 {
    if e.ty.base == Base::Text {
        e.ty.coll
    } else {
        0
    }
}

/// Comparisons of collated values compare their keys.
fn expr(e: &mut Expr, err: &mut Option<String>) {
    match &mut e.kind {
        ExprKind::Call(_, args) => args.iter_mut().for_each(|a| expr(a, err)),
        ExprKind::Case(whens, els) => {
            for (c, r) in whens.iter_mut() {
                expr(c, err);
                expr(r, err);
            }
            if let Some(x) = els {
                expr(x, err);
            }
        }
        ExprKind::Agg(_) | ExprKind::Col(_) | ExprKind::Lit(_) => {}
    }
    let ExprKind::Call(f, args) = &mut e.kind else {
        return;
    };
    let compares = matches!(
        f,
        Func::Eq
            | Func::Ne
            | Func::Lt
            | Func::Le
            | Func::Gt
            | Func::Ge
            | Func::IsDistinct
            | Func::IsNotDistinct
            | Func::Like
            | Func::ILike
    );
    let mut coll = 0;
    for a in args.iter() {
        let c = coll_of(a);
        if c != 0 && coll != 0 && c != coll {
            *err = Some("Binder Error: Cannot combine types with different collation!".into());
            return;
        }
        coll |= c;
    }
    if coll == 0 {
        return;
    }
    if compares {
        for a in args.iter_mut() {
            if a.ty.base == Base::Text {
                *a = key(std::mem::replace(a, Expr::lit(Lit::Null, a.ty)), coll);
            }
        }
    } else if matches!(f, Func::RtVar("greatest" | "least")) {
        *err = Some("greatest() / least() of collated values are not supported".into());
    }
}

fn exprs_of(p: &mut Plan, f: &mut dyn FnMut(&mut Expr)) {
    match p {
        Plan::Filter { pred, .. } => f(pred),
        Plan::Project { exprs, .. } => exprs.iter_mut().for_each(|e| f(&mut e.1)),
        Plan::Join { on: Some(on), .. } => f(on),
        Plan::Aggregate { keys, aggs, .. } => {
            keys.iter_mut().for_each(|k| f(&mut k.1));
            for (_, a) in aggs.iter_mut() {
                a.arg.iter_mut().for_each(&mut *f);
                a.extra.iter_mut().for_each(&mut *f);
                a.filter.iter_mut().for_each(&mut *f);
                a.order.iter_mut().for_each(|o| f(&mut o.0));
            }
        }
        Plan::Expand { sets, .. } => sets.iter_mut().flatten().for_each(f),
        Plan::Unnest { lists, .. } => lists.iter_mut().for_each(f),
        Plan::Values { rows, .. } => rows.iter_mut().flatten().for_each(f),
        _ => {}
    }
}

fn take(p: &mut Plan) -> Plan {
    std::mem::replace(
        p,
        Plan::Values {
            rows: vec![],
            cols: vec![],
        },
    )
}

/// `input` plus collation-key columns for the collated ones of `cols`:
/// returns the new plan and, per entry of `cols`, the column to compare.
fn add_keys(input: Plan, cols: &[ColId], cx: &mut Cx) -> (Plan, Vec<ColId>) {
    let mut exprs: Vec<(ColId, Expr)> = input.output().iter().map(|c| (*c, cx.col(*c))).collect();
    let mut out = vec![];
    for &c in cols {
        let coll = cx.coll(c);
        if coll == 0 {
            out.push(c);
            continue;
        }
        let k = key(cx.col(c), coll);
        let id = cx.new_col("collation_key", k.ty);
        exprs.push((id, k));
        out.push(id);
    }
    (
        Plan::Project {
            input: Box::new(input),
            exprs,
        },
        out,
    )
}

/// `p` with only the columns `cols` (dropping added keys).
fn keep(p: Plan, cols: &[ColId], cx: &Cx) -> Plan {
    Plan::Project {
        input: Box::new(p),
        exprs: cols.iter().map(|c| (*c, cx.col(*c))).collect(),
    }
}

fn first(e: Expr, ty: Ty) -> AggCall {
    AggCall::new(AggKind::Rt("first"), Some(e), ty)
}

fn node(p: &mut Plan, cx: &mut Cx) {
    let err = &mut cx.err;
    exprs_of(p, &mut |e| expr(e, err));
    // An aggregate's ORDER BY sorts by collation keys.
    if let Plan::Aggregate { aggs, .. } = p {
        for (_, a) in aggs.iter_mut() {
            for o in a.order.iter_mut() {
                let coll = coll_of(&o.0);
                if coll != 0 {
                    let ty = o.0.ty;
                    o.0 = key(std::mem::replace(&mut o.0, Expr::lit(Lit::Null, ty)), coll);
                }
            }
        }
    }
    match p {
        Plan::Sort { keys, .. } if keys.iter().any(|k| cx.coll(k.col) != 0) => {
            let Plan::Sort { input, mut keys } = take(p) else {
                unreachable!()
            };
            let out = input.output();
            let cols: Vec<ColId> = keys.iter().map(|k| k.col).collect();
            let (input, ks) = add_keys(*input, &cols, cx);
            for (k, c) in keys.iter_mut().zip(ks) {
                k.col = c;
            }
            let sort = Plan::Sort {
                input: Box::new(input),
                keys,
            };
            *p = keep(sort, &out, cx);
        }
        Plan::Window {
            partition, order, ..
        } if partition
            .iter()
            .chain(order.iter().map(|k| &k.col))
            .any(|c| cx.coll(*c) != 0) =>
        {
            let Plan::Window {
                input,
                partition,
                mut order,
                funcs,
            } = take(p)
            else {
                unreachable!()
            };
            let mut out = input.output();
            out.extend(funcs.iter().map(|f| f.0));
            let mut cols = partition.clone();
            cols.extend(order.iter().map(|k| k.col));
            let (input, ks) = add_keys(*input, &cols, cx);
            let partition = ks[..partition.len()].to_vec();
            for (k, c) in order.iter_mut().zip(&ks[partition.len()..]) {
                k.col = *c;
            }
            let win = Plan::Window {
                input: Box::new(input),
                partition,
                order,
                funcs,
            };
            *p = keep(win, &out, cx);
        }
        Plan::Aggregate { keys, aggs, .. }
            if keys.iter().any(|k| coll_of(&k.1) != 0)
                || aggs
                    .iter()
                    .any(|a| a.1.arg.as_ref().is_some_and(|x| coll_of(x) != 0)) =>
        {
            let Plan::Aggregate {
                input,
                keys,
                mut aggs,
            } = take(p)
            else {
                unreachable!()
            };
            let out: Vec<ColId> = keys
                .iter()
                .map(|k| k.0)
                .chain(aggs.iter().map(|a| a.0))
                .collect();
            // min / max compare keys; count(DISTINCT) counts keys.
            for (_, a) in aggs.iter_mut() {
                let Some(x) = &a.arg else { continue };
                let coll = coll_of(x);
                if coll == 0 {
                    continue;
                }
                match a.kind {
                    AggKind::Min | AggKind::Max => {
                        let x = a.arg.take().unwrap();
                        a.kind = AggKind::Rt(if a.kind == AggKind::Min {
                            "arg_min"
                        } else {
                            "arg_max"
                        });
                        a.extra = vec![key(x.clone(), coll)];
                        a.arg = Some(x);
                    }
                    AggKind::Count if a.distinct => {
                        let x = a.arg.take().unwrap();
                        a.arg = Some(key(x, coll));
                    }
                    _ => {}
                }
            }
            // Collated keys group by their collation key; the key column
            // becomes the first value of the group.
            let mut new_keys = vec![];
            for (id, e) in keys {
                let coll = coll_of(&e);
                if coll == 0 {
                    new_keys.push((id, e));
                    continue;
                }
                let k = key(e.clone(), coll);
                let kid = cx.new_col("collation_key", k.ty);
                new_keys.push((kid, k));
                aggs.push((id, first(e, cx.cols[id].ty)));
            }
            let agg = Plan::Aggregate {
                input,
                keys: new_keys,
                aggs,
            };
            *p = keep(agg, &out, cx);
        }
        Plan::Distinct { input } if input.output().iter().any(|c| cx.coll(*c) != 0) => {
            let Plan::Distinct { input } = take(p) else {
                unreachable!()
            };
            let out = input.output();
            let mut keys = vec![];
            let mut aggs = vec![];
            let mut proj = vec![];
            for &c in &out {
                let coll = cx.coll(c);
                let k = if coll == 0 {
                    cx.col(c)
                } else {
                    key(cx.col(c), coll)
                };
                let kid = cx.new_col("distinct_key", k.ty);
                keys.push((kid, k));
                if coll == 0 {
                    proj.push((c, cx.col(kid)));
                } else {
                    let fid = cx.new_col("distinct_value", cx.cols[c].ty);
                    aggs.push((fid, first(cx.col(c), cx.cols[c].ty)));
                    proj.push((c, cx.col(fid)));
                }
            }
            *p = Plan::Project {
                input: Box::new(Plan::Aggregate { input, keys, aggs }),
                exprs: proj,
            };
        }
        Plan::SetOp { cols, .. } if cols.iter().any(|c| cx.coll(*c) != 0) => {
            cx.err = Some("INTERSECT / EXCEPT of collated values is not supported".into());
        }
        _ => {}
    }
}

/// Post-order: children first, then the node.
fn walk(p: &mut Plan, cx: &mut Cx) {
    match p {
        Plan::Scan { .. } | Plan::Values { .. } | Plan::Range { .. } | Plan::CteRef { .. } => {}
        Plan::Filter { input, .. }
        | Plan::Project { input, .. }
        | Plan::Expand { input, .. }
        | Plan::Unnest { input, .. }
        | Plan::Aggregate { input, .. }
        | Plan::Sort { input, .. }
        | Plan::Ordered { input, .. }
        | Plan::Limit { input, .. }
        | Plan::Window { input, .. }
        | Plan::Distinct { input } => walk(input, cx),
        Plan::Join { left, right, .. }
        | Plan::SetOp { left, right, .. }
        | Plan::Recursive {
            base: left,
            step: right,
            ..
        } => {
            walk(left, cx);
            walk(right, cx);
        }
        Plan::Union { inputs, .. } => inputs.iter_mut().for_each(|i| walk(i, cx)),
    }
    node(p, cx);
}
