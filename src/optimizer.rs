//! Logical plan rewrites.
//!
//! 1. CTEs referenced once are inlined, so the rewrites below work across
//!    them; the others are materialized once.
//! 2. Constant folding and boolean simplification of every expression.
//! 3. Filter pushdown: predicates move as far down as possible, through
//!    projections, sorts, DISTINCT, grouped aggregates (predicates on keys)
//!    and UNION ALL, and into joins. Predicates over both sides of an inner
//!    join become join conditions, so `FROM a, b WHERE a.x = b.y` is
//!    executed as a hash join. A LEFT JOIN whose NULL-extended rows are
//!    rejected by a predicate above it becomes an inner join.
//! 4. Column pruning: only columns needed downstream are computed, CSV
//!    scans only parse the columns that are actually used, and materialized
//!    CTEs only keep the columns some reference reads.

use crate::ir::*;
use crate::types::{Base, Ty};
use std::collections::{BTreeSet, HashMap};

pub fn optimize(mut p: Program) -> Program {
    let empty = || Plan::Values {
        rows: vec![],
        cols: vec![],
    };
    let mut root = std::mem::replace(&mut p.root, empty());
    let mut ctes: Vec<Option<Plan>> = std::mem::take(&mut p.ctes).into_iter().map(Some).collect();

    // 1. Inline CTEs with a single reference.
    let mut refs = vec![0usize; ctes.len()];
    let mut count = |q: &mut Plan| {
        if let Plan::CteRef { cte, .. } = q {
            refs[*cte] += 1;
        }
    };
    walk_mut(&mut root, &mut count);
    for c in ctes.iter_mut().flatten() {
        walk_mut(c, &mut count);
    }
    let single: Vec<bool> = refs.iter().map(|n| *n == 1).collect();
    root = inline(root, &mut ctes, &single, &p.cols);
    for i in 0..ctes.len() {
        if !single[i] {
            if let Some(c) = ctes[i].take() {
                ctes[i] = Some(inline(c, &mut ctes, &single, &p.cols));
            }
        }
    }

    // 2. + 3.
    let root = push(fold_plan(root), vec![], &p.cols);
    let mut ctes: Vec<Option<Plan>> = ctes
        .into_iter()
        .map(|c| c.map(|c| push(fold_plan(c), vec![], &p.cols)))
        .collect();

    // 4. Prune the root, then each CTE (a CTE only references earlier ones)
    //    to the columns its references read.
    let mut used: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); ctes.len()];
    let req: BTreeSet<ColId> = root.output().into_iter().collect();
    let mut root = prune(root, &req, &mut used);
    let mut kept: Vec<Vec<bool>> = vec![vec![]; ctes.len()];
    for i in (0..ctes.len()).rev() {
        if let Some(c) = ctes[i].take() {
            let out = c.output();
            if matches!(c, Plan::Recursive { .. }) {
                // The step reads the CTE's rows positionally: keep them whole.
                used[i].extend(0..out.len());
            }
            let req: BTreeSet<ColId> = used[i].iter().map(|k| out[*k]).collect();
            let c = prune(c, &req, &mut used);
            let now: BTreeSet<ColId> = c.output().into_iter().collect();
            kept[i] = out.iter().map(|o| now.contains(o)).collect();
            ctes[i] = Some(c);
        }
    }
    let mut narrow = |q: &mut Plan| {
        if let Plan::CteRef { cte, cols } = q {
            let k = &kept[*cte];
            let mut i = 0;
            cols.retain(|_| {
                i += 1;
                k[i - 1]
            });
        }
    };
    walk_mut(&mut root, &mut narrow);
    for c in ctes.iter_mut().flatten() {
        walk_mut(c, &mut narrow);
    }
    let root = merge_projects(root, &p.cols);
    let ctes: Vec<Option<Plan>> = ctes
        .into_iter()
        .map(|c| c.map(|c| merge_projects(c, &p.cols)))
        .collect();
    p.root = root;
    p.ctes = ctes.into_iter().map(|c| c.unwrap_or_else(empty)).collect();

    // 5. Skip sorts whose input is known to be in order already.
    for i in 0..p.ctes.len() {
        let mut c = std::mem::replace(&mut p.ctes[i], empty());
        walk_mut(&mut c, &mut |q| skip_sort(q, &p));
        p.ctes[i] = c;
    }
    let mut root = std::mem::replace(&mut p.root, empty());
    walk_mut(&mut root, &mut |q| skip_sort(q, &p));
    p.root = root;
    p
}

/// Turns a Sort whose input already arrives in its order (a stable sort
/// would change nothing) into `Ordered`.
fn skip_sort(q: &mut Plan, p: &Program) {
    let Plan::Sort { input, keys } = q else {
        return;
    };
    let have = p.ordering(input);
    let sorted = keys.len() <= have.len()
        && keys.iter().zip(&have).all(|(k, h)| {
            k.col == h.col
                && k.desc == h.desc
                && (k.nulls_first == h.nulls_first || !p.ty(k.col).nullable)
        });
    if sorted {
        let empty = Plan::Values {
            rows: vec![],
            cols: vec![],
        };
        let input = std::mem::replace(input, Box::new(empty));
        *q = Plan::Ordered {
            input,
            keys: std::mem::take(keys),
        };
    }
}

/// Calls `f` on every node of a plan tree, parents first.
fn walk_mut(p: &mut Plan, f: &mut dyn FnMut(&mut Plan)) {
    f(p);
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
        | Plan::Distinct { input } => walk_mut(input, f),
        Plan::Join { left, right, .. }
        | Plan::SetOp { left, right, .. }
        | Plan::Recursive {
            base: left,
            step: right,
            ..
        } => {
            walk_mut(left, f);
            walk_mut(right, f);
        }
        Plan::Union { inputs, .. } => inputs.iter_mut().for_each(|i| walk_mut(i, f)),
    }
}

/// Replaces references to single-use CTEs by their (inlined) plans.
fn inline(mut p: Plan, ctes: &mut [Option<Plan>], single: &[bool], cols: &[ColInfo]) -> Plan {
    walk_mut(&mut p, &mut |q| {
        if let Plan::CteRef { cte, cols: refcols } = q {
            if single[*cte] {
                if let Some(body) = ctes[*cte].take() {
                    let body = inline(body, ctes, single, cols);
                    let exprs = refcols
                        .iter()
                        .zip(body.output())
                        .map(|(r, o)| (*r, Expr::col(o, cols[o].ty)))
                        .collect();
                    *q = Plan::Project {
                        input: Box::new(body),
                        exprs,
                    };
                }
            }
        }
    });
    p
}

// ------------------------------------------------------- constant folding

fn bool_lit(b: bool) -> Expr {
    Expr::lit(Lit::Bool(b), Ty::non_null(Base::Bool))
}

fn as_bool(e: &Expr) -> Option<Option<bool>> {
    match &e.kind {
        ExprKind::Lit(Lit::Bool(b)) => Some(Some(*b)),
        ExprKind::Lit(Lit::Null) => Some(None),
        _ => None,
    }
}

fn is_null_lit(e: &Expr) -> bool {
    matches!(e.kind, ExprKind::Lit(Lit::Null))
}

/// `x` may replace an expression of type `ty` if codegen treats it alike:
/// same base type, and not nullable where `ty` is not.
fn fits(x: &Expr, ty: Ty) -> bool {
    x.ty.base == ty.base && (ty.nullable || !x.ty.nullable)
}

/// Numeric literal as f64 (for mixed INT/DOUBLE arithmetic and comparison).
fn num(l: &Lit) -> Option<f64> {
    match l {
        Lit::Int(i) => Some(*i as f64),
        Lit::Float(f) => Some(*f),
        _ => None,
    }
}

fn compare(f: Func, a: &Lit, b: &Lit) -> Option<bool> {
    use std::cmp::Ordering;
    let ord = match (a, b) {
        (Lit::Int(x), Lit::Int(y)) => x.cmp(y),
        (Lit::Text(x), Lit::Text(y)) => x.as_bytes().cmp(y.as_bytes()),
        (Lit::Bool(x), Lit::Bool(y)) => x.cmp(y),
        _ => {
            let (x, y) = (num(a)?, num(b)?);
            if x.is_nan() || y.is_nan() {
                return None; // NaN orders above everything; leave it to the runtime
            }
            x.partial_cmp(&y)?
        }
    };
    Some(match f {
        Func::Eq => ord == Ordering::Equal,
        Func::Ne => ord != Ordering::Equal,
        Func::Lt => ord == Ordering::Less,
        Func::Le => ord != Ordering::Greater,
        Func::Gt => ord == Ordering::Greater,
        _ => ord != Ordering::Less,
    })
}

fn arith(f: Func, a: &Lit, b: &Lit, base: Base) -> Option<Lit> {
    match (a, b, base) {
        (Lit::Int(x), Lit::Int(y), Base::Int(w)) => match f {
            // Overflow is a runtime error, so it is not folded.
            Func::Add => x.checked_add(*y),
            Func::Sub => x.checked_sub(*y),
            _ => x.checked_mul(*y),
        }
        .filter(|v| w.fits(*v))
        .map(Lit::Int),
        (_, _, Base::Float) => {
            let (x, y) = (num(a)?, num(b)?);
            Some(Lit::Float(match f {
                Func::Add => x + y,
                Func::Sub => x - y,
                _ => x * y,
            }))
        }
        _ => None,
    }
}

/// Folds constant subexpressions and simplifies boolean logic. The result
/// has the same base type as `e` and is never nullable where `e` is not.
pub fn fold(e: Expr) -> Expr {
    let ty = e.ty;
    match e.kind {
        ExprKind::Call(f, args) => {
            let args: Vec<Expr> = args.into_iter().map(fold).collect();
            fold_call(f, args, ty)
        }
        ExprKind::Case(whens, els) => {
            let mut out = vec![];
            for (c, r) in whens {
                let (c, r) = (fold(c), fold(r));
                match as_bool(&c) {
                    Some(Some(true)) if out.is_empty() && fits(&r, ty) => return r,
                    Some(Some(true)) => {
                        // Later branches are unreachable.
                        return Expr {
                            kind: ExprKind::Case(out, Some(Box::new(r))),
                            ty,
                        };
                    }
                    Some(_) => {} // never taken
                    None => out.push((c, r)),
                }
            }
            let els = els.map(|x| fold(*x));
            if out.is_empty() {
                return match els {
                    Some(x) if fits(&x, ty) => x,
                    None => Expr::lit(Lit::Null, ty),
                    Some(x) => Expr {
                        kind: ExprKind::Case(out, Some(Box::new(x))),
                        ty,
                    },
                };
            }
            Expr {
                kind: ExprKind::Case(out, els.map(Box::new)),
                ty,
            }
        }
        kind => Expr { kind, ty },
    }
}

fn fold_call(f: Func, mut args: Vec<Expr>, ty: Ty) -> Expr {
    use Func::*;
    let lits: Option<Vec<&Lit>> = args
        .iter()
        .map(|a| match &a.kind {
            ExprKind::Lit(l) => Some(l),
            _ => None,
        })
        .collect();
    let null = || Expr::lit(Lit::Null, ty);
    let strict_null = args.iter().any(is_null_lit) && ty.nullable;
    match f {
        And | Or => {
            let (absorb, neutral) = (f == Or, f == And);
            let (a, b) = (as_bool(&args[0]), as_bool(&args[1]));
            if a == Some(Some(absorb)) || b == Some(Some(absorb)) {
                return bool_lit(absorb);
            }
            if a == Some(Some(neutral)) {
                return args.swap_remove(1);
            }
            if b == Some(Some(neutral)) {
                return args.swap_remove(0);
            }
            if a == Some(None) && b == Some(None) {
                return null();
            }
        }
        Not => match as_bool(&args[0]) {
            Some(Some(b)) => return bool_lit(!b),
            Some(None) => return null(),
            None => {}
        },
        IsNull | IsNotNull => {
            let a = &args[0];
            if !a.ty.nullable {
                return bool_lit(f == IsNotNull);
            }
            if is_null_lit(a) {
                return bool_lit(f == IsNull);
            }
        }
        Eq | Ne | Lt | Le | Gt | Ge => {
            if strict_null {
                return null();
            }
            if let Some(b) = lits.and_then(|l| compare(f, l[0], l[1])) {
                return bool_lit(b);
            }
        }
        Add | Sub | Mul => {
            if strict_null {
                return null();
            }
            if let Some(l) = lits.and_then(|l| arith(f, l[0], l[1], ty.base)) {
                return Expr::lit(l, Ty::non_null(ty.base));
            }
        }
        Rt(_) | Regex(_) | TruncDec | TryCast(_) if strict_null => return null(),
        Concat => {
            if strict_null {
                return null();
            }
            if let Some([Lit::Text(a), Lit::Text(b)]) = lits.as_deref() {
                return Expr::lit(Lit::Text(format!("{a}{b}")), Ty::non_null(Base::Text));
            }
        }
        Coalesce => {
            args.retain(|a| !is_null_lit(a));
            if let Some(i) = args.iter().position(|a| !a.ty.nullable) {
                args.truncate(i + 1); // the rest is never reached
            }
            if args.is_empty() {
                return null();
            }
            if args.len() == 1 && fits(&args[0], ty) {
                return args.pop().unwrap();
            }
        }
        _ => {}
    }
    Expr {
        kind: ExprKind::Call(f, args),
        ty,
    }
}

fn fold_plan(p: Plan) -> Plan {
    let b = |x: Box<Plan>| Box::new(fold_plan(*x));
    match p {
        Plan::Scan { .. } | Plan::CteRef { .. } => p,
        Plan::Range {
            col,
            args,
            inclusive,
        } => Plan::Range {
            col,
            args: args.map(fold),
            inclusive,
        },
        Plan::Values { rows, cols } => Plan::Values {
            rows: rows
                .into_iter()
                .map(|r| r.into_iter().map(fold).collect())
                .collect(),
            cols,
        },
        Plan::Filter { input, pred } => Plan::Filter {
            input: b(input),
            pred: fold(pred),
        },
        Plan::Project { input, exprs } => Plan::Project {
            input: b(input),
            exprs: exprs.into_iter().map(|(c, e)| (c, fold(e))).collect(),
        },
        Plan::Join {
            kind,
            left,
            right,
            on,
            remap,
        } => Plan::Join {
            kind,
            left: b(left),
            right: b(right),
            on: on.map(fold),
            remap,
        },
        Plan::Aggregate { input, keys, aggs } => Plan::Aggregate {
            input: b(input),
            keys: keys.into_iter().map(|(c, e)| (c, fold(e))).collect(),
            aggs: aggs
                .into_iter()
                .map(|(c, a)| (c, a.map_exprs(fold)))
                .collect(),
        },
        Plan::Sort { input, keys } => Plan::Sort {
            input: b(input),
            keys,
        },
        Plan::Ordered { input, keys } => Plan::Ordered {
            input: b(input),
            keys,
        },
        Plan::Limit {
            input,
            limit,
            offset,
        } => Plan::Limit {
            input: b(input),
            limit,
            offset,
        },
        Plan::Distinct { input } => Plan::Distinct { input: b(input) },
        Plan::Expand { input, cols, sets } => Plan::Expand {
            input: b(input),
            cols,
            sets: sets
                .into_iter()
                .map(|s| s.into_iter().map(fold).collect())
                .collect(),
        },
        Plan::Unnest { input, cols, lists } => Plan::Unnest {
            input: b(input),
            cols,
            lists: lists.into_iter().map(fold).collect(),
        },
        Plan::Window {
            input,
            partition,
            order,
            funcs,
        } => Plan::Window {
            input: b(input),
            partition,
            order,
            funcs,
        },
        Plan::Recursive {
            base,
            step,
            distinct,
            cols,
        } => Plan::Recursive {
            base: b(base),
            step: b(step),
            distinct,
            cols,
        },
        Plan::Union { inputs, cols } => Plan::Union {
            inputs: inputs.into_iter().map(fold_plan).collect(),
            cols,
        },
        Plan::SetOp {
            op,
            all,
            left,
            right,
            cols,
        } => Plan::SetOp {
            op,
            all,
            left: b(left),
            right: b(right),
            cols,
        },
    }
}

// ------------------------------------------------------- filter pushdown

/// Whether every column of `e` can be replaced through `map`.
fn substitutable(e: &Expr, map: &HashMap<ColId, Expr>, cols: &[ColInfo]) -> bool {
    e.col_set()
        .iter()
        .all(|c| map.get(c).is_some_and(|x| fits(x, cols[*c].ty)))
}

/// Puts the remaining predicates on top of `p`.
fn wrap(p: Plan, preds: Vec<Expr>) -> Plan {
    let Some(pred) = conjunction(preds).map(fold) else {
        return p;
    };
    match as_bool(&pred) {
        Some(Some(true)) => p,
        Some(_) => Plan::Values {
            rows: vec![],
            cols: p.output(),
        },
        None => Plan::Filter {
            input: Box::new(p),
            pred,
        },
    }
}

/// Is `e` NULL whenever all columns in `s` are NULL?
fn null_if(e: &Expr, s: &BTreeSet<ColId>) -> bool {
    use Func::*;
    match &e.kind {
        ExprKind::Col(c) => s.contains(c),
        ExprKind::Call(f, args) => match f {
            And | Or | IsNull | IsNotNull | IsDistinct | IsNotDistinct | Coalesce | NullIf
            | ConcatAll | RtVar(_) => false,
            _ => args.iter().any(|a| null_if(a, s)),
        },
        _ => false,
    }
}

/// Is the filter `e` false or NULL whenever all columns in `s` are NULL?
fn rejects_nulls(e: &Expr, s: &BTreeSet<ColId>) -> bool {
    match &e.kind {
        ExprKind::Call(Func::And, a) => rejects_nulls(&a[0], s) || rejects_nulls(&a[1], s),
        ExprKind::Call(Func::Or, a) => rejects_nulls(&a[0], s) && rejects_nulls(&a[1], s),
        ExprKind::Call(Func::IsNotNull, a) => null_if(&a[0], s),
        ExprKind::Call(Func::Not, a) => match &a[0].kind {
            ExprKind::Call(Func::IsNull, b) => null_if(&b[0], s),
            _ => null_if(e, s),
        },
        _ => null_if(e, s),
    }
}

fn col_expr(c: ColId, cols: &[ColInfo]) -> Expr {
    Expr::col(c, cols[c].ty)
}

/// Pushes `preds` (conjuncts that must hold for the output of `p`) down
/// into `p`, and pushes down the filters inside `p`.
fn push(p: Plan, mut preds: Vec<Expr>, cols: &[ColInfo]) -> Plan {
    match p {
        Plan::Filter { input, pred } => {
            conjuncts(pred, &mut preds);
            push(*input, preds, cols)
        }
        Plan::Project { input, exprs } => {
            let map: HashMap<ColId, Expr> = exprs.iter().cloned().collect();
            let (down, keep): (Vec<_>, Vec<_>) = preds
                .into_iter()
                .partition(|e| substitutable(e, &map, cols));
            let down = down.into_iter().map(|e| fold(subst(e, &map))).collect();
            wrap(
                Plan::Project {
                    input: Box::new(push(*input, down, cols)),
                    exprs,
                },
                keep,
            )
        }
        Plan::Sort { input, keys } => Plan::Sort {
            input: Box::new(push(*input, preds, cols)),
            keys,
        },
        Plan::Ordered { input, keys } => Plan::Ordered {
            input: Box::new(push(*input, preds, cols)),
            keys,
        },
        Plan::Distinct { input } => Plan::Distinct {
            input: Box::new(push(*input, preds, cols)),
        },
        Plan::Expand {
            input,
            cols: ecols,
            sets,
        } => {
            // Predicates on the input's columns hold for every copy of a row.
            let (keep, down): (Vec<_>, Vec<_>) = preds.into_iter().partition(|e| {
                let mut r = BTreeSet::new();
                e.cols(&mut r);
                ecols.iter().any(|c| r.contains(c))
            });
            wrap(
                Plan::Expand {
                    input: Box::new(push(*input, down, cols)),
                    cols: ecols,
                    sets,
                },
                keep,
            )
        }
        Plan::Unnest {
            input,
            cols: ucols,
            lists,
        } => {
            // Predicates on the input's columns hold for every element.
            let (keep, down): (Vec<_>, Vec<_>) = preds.into_iter().partition(|e| {
                let mut r = BTreeSet::new();
                e.cols(&mut r);
                ucols.iter().any(|c| r.contains(c))
            });
            wrap(
                Plan::Unnest {
                    input: Box::new(push(*input, down, cols)),
                    cols: ucols,
                    lists,
                },
                keep,
            )
        }
        Plan::Limit {
            input,
            limit,
            offset,
        } => wrap(
            Plan::Limit {
                input: Box::new(push(*input, vec![], cols)),
                limit,
                offset,
            },
            preds,
        ),
        Plan::Aggregate { input, keys, aggs } => {
            // Only predicates on grouping keys commute with grouping. Without
            // keys there is always one output row, even for empty input.
            let map: HashMap<ColId, Expr> = keys.iter().cloned().collect();
            let (down, keep): (Vec<_>, Vec<_>) = if keys.is_empty() {
                (vec![], preds)
            } else {
                preds
                    .into_iter()
                    .partition(|e| substitutable(e, &map, cols))
            };
            let down = down.into_iter().map(|e| fold(subst(e, &map))).collect();
            wrap(
                Plan::Aggregate {
                    input: Box::new(push(*input, down, cols)),
                    keys,
                    aggs,
                },
                keep,
            )
        }
        Plan::Union {
            inputs,
            cols: ucols,
        } => {
            let maps: Vec<HashMap<ColId, Expr>> = inputs
                .iter()
                .map(|i| {
                    ucols
                        .iter()
                        .zip(i.output())
                        .map(|(u, c)| (*u, col_expr(c, cols)))
                        .collect()
                })
                .collect();
            let (down, keep): (Vec<_>, Vec<_>) = preds
                .into_iter()
                .partition(|e| maps.iter().all(|m| substitutable(e, m, cols)));
            let inputs = inputs
                .into_iter()
                .zip(&maps)
                .map(|(i, m)| {
                    let d = down.iter().map(|e| fold(subst(e.clone(), m))).collect();
                    push(i, d, cols)
                })
                .collect();
            wrap(
                Plan::Union {
                    inputs,
                    cols: ucols,
                },
                keep,
            )
        }
        Plan::Join {
            kind: JoinKind::Inner,
            left,
            right,
            on,
            remap,
        } => {
            if let Some(on) = on {
                conjuncts(on, &mut preds);
            }
            let lo: BTreeSet<ColId> = left.output().into_iter().collect();
            let ro: BTreeSet<ColId> = right.output().into_iter().collect();
            let (mut l, mut r, mut both) = (vec![], vec![], vec![]);
            for e in preds {
                let s = e.col_set();
                if s.is_subset(&lo) {
                    l.push(e);
                } else if s.is_subset(&ro) {
                    r.push(e);
                } else {
                    both.push(e);
                }
            }
            Plan::Join {
                kind: JoinKind::Inner,
                left: Box::new(push(*left, l, cols)),
                right: Box::new(push(*right, r, cols)),
                on: conjunction(both),
                remap,
            }
        }
        Plan::Join {
            kind: JoinKind::Left,
            left,
            right,
            on,
            remap,
        } => {
            let new: BTreeSet<ColId> = remap.iter().map(|m| m.0).collect();
            let rout = right.output();
            let covered = rout.iter().all(|c| remap.iter().any(|m| m.1 == *c));
            if covered && preds.iter().any(|e| rejects_nulls(e, &new)) {
                // NULL-extended rows are filtered out anyway: an inner join
                // whose right side re-exposes its columns under the new ids.
                let to_new: HashMap<ColId, Expr> = remap
                    .iter()
                    .map(|(n, o)| (*o, col_expr(*n, cols)))
                    .collect();
                let inner = Plan::Join {
                    kind: JoinKind::Inner,
                    left,
                    right: Box::new(Plan::Project {
                        input: right,
                        exprs: remap
                            .iter()
                            .map(|(n, o)| (*n, col_expr(*o, cols)))
                            .collect(),
                    }),
                    on: on.map(|e| subst(e, &to_new)),
                    remap: vec![],
                };
                return push(inner, preds, cols);
            }
            let lo: BTreeSet<ColId> = left.output().into_iter().collect();
            let ro: BTreeSet<ColId> = rout.into_iter().collect();
            let (l, keep): (Vec<_>, Vec<_>) =
                preds.into_iter().partition(|e| e.col_set().is_subset(&lo));
            // ON conditions on the right side alone filter the build side.
            let mut on_conj = vec![];
            if let Some(on) = on {
                conjuncts(on, &mut on_conj);
            }
            let (r, on_rest): (Vec<_>, Vec<_>) = on_conj.into_iter().partition(|e| {
                let s = e.col_set();
                !s.is_empty() && s.is_subset(&ro)
            });
            wrap(
                Plan::Join {
                    kind: JoinKind::Left,
                    left: Box::new(push(*left, l, cols)),
                    right: Box::new(push(*right, r, cols)),
                    on: conjunction(on_rest),
                    remap,
                },
                keep,
            )
        }
        Plan::Join {
            kind: kind @ (JoinKind::Semi | JoinKind::Anti | JoinKind::Mark(_) | JoinKind::Single),
            left,
            right,
            on,
            remap,
        } => {
            // Every left row is kept or dropped as a whole: filters on the left
            // side alone commute; ON conditions on the right side alone filter
            // the build side.
            let lo: BTreeSet<ColId> = left.output().into_iter().collect();
            let ro: BTreeSet<ColId> = right.output().into_iter().collect();
            let (l, keep): (Vec<_>, Vec<_>) =
                preds.into_iter().partition(|e| e.col_set().is_subset(&lo));
            let mut on_conj = vec![];
            if let Some(on) = on {
                conjuncts(on, &mut on_conj);
            }
            let (r, on_rest): (Vec<_>, Vec<_>) = on_conj.into_iter().partition(|e| {
                let s = e.col_set();
                !s.is_empty() && s.is_subset(&ro)
            });
            wrap(
                Plan::Join {
                    kind,
                    left: Box::new(push(*left, l, cols)),
                    right: Box::new(push(*right, r, cols)),
                    on: conjunction(on_rest),
                    remap,
                },
                keep,
            )
        }
        Plan::Join {
            kind,
            left,
            right,
            on,
            remap,
        } => {
            // RIGHT / FULL: predicates on the non-extended right side of a
            // RIGHT join can filter it directly; everything else stays.
            let ro: BTreeSet<ColId> = right.output().into_iter().collect();
            let (r, keep): (Vec<_>, Vec<_>) = if kind == JoinKind::Right {
                preds.into_iter().partition(|e| e.col_set().is_subset(&ro))
            } else {
                (vec![], preds)
            };
            wrap(
                Plan::Join {
                    kind,
                    left: Box::new(push(*left, vec![], cols)),
                    right: Box::new(push(*right, r, cols)),
                    on,
                    remap,
                },
                keep,
            )
        }
        Plan::SetOp {
            op,
            all,
            left,
            right,
            cols: c,
        } => wrap(
            Plan::SetOp {
                op,
                all,
                left: Box::new(push(*left, vec![], cols)),
                right: Box::new(push(*right, vec![], cols)),
                cols: c,
            },
            preds,
        ),
        Plan::Window {
            input,
            partition,
            order,
            funcs,
        } => {
            // Filtering whole partitions does not change the other rows' results.
            let part: BTreeSet<ColId> = partition.iter().copied().collect();
            let (down, keep): (Vec<_>, Vec<_>) = preds.into_iter().partition(|e| {
                let s = e.col_set();
                !s.is_empty() && s.is_subset(&part)
            });
            wrap(
                Plan::Window {
                    input: Box::new(push(*input, down, cols)),
                    partition,
                    order,
                    funcs,
                },
                keep,
            )
        }
        Plan::Recursive {
            base,
            step,
            distinct,
            cols: c,
        } => wrap(
            Plan::Recursive {
                base: Box::new(push(*base, vec![], cols)),
                step: Box::new(push(*step, vec![], cols)),
                distinct,
                cols: c,
            },
            preds,
        ),
        Plan::Scan { .. } | Plan::Values { .. } | Plan::Range { .. } | Plan::CteRef { .. } => {
            wrap(p, preds)
        }
    }
}

/// Merges a projection into a projection below it that only renames
/// columns (left over by inlined CTEs and derived tables).
fn merge_projects(mut p: Plan, cols: &[ColInfo]) -> Plan {
    walk_mut(&mut p, &mut |q| {
        while let Plan::Project { input, exprs } = q {
            let Plan::Project {
                input: inner,
                exprs: renames,
            } = input.as_mut()
            else {
                break;
            };
            let map: HashMap<ColId, Expr> = renames.iter().cloned().collect();
            let ok = renames
                .iter()
                .all(|(c, e)| matches!(e.kind, ExprKind::Col(_)) && fits(e, cols[*c].ty));
            if !ok {
                break;
            }
            let merged: Vec<(ColId, Expr)> =
                exprs.drain(..).map(|(c, e)| (c, subst(e, &map))).collect();
            let inner = std::mem::replace(
                inner.as_mut(),
                Plan::Values {
                    rows: vec![],
                    cols: vec![],
                },
            );
            *q = Plan::Project {
                input: Box::new(inner),
                exprs: merged,
            };
        }
    });
    p
}

// --------------------------------------------------------- column pruning

fn with_expr_cols(req: &BTreeSet<ColId>, exprs: &[&Expr]) -> BTreeSet<ColId> {
    let mut r = req.clone();
    for e in exprs {
        e.cols(&mut r);
    }
    r
}

/// Removes everything not contributing to the columns in `req`.
fn prune(p: Plan, req: &BTreeSet<ColId>, used: &mut [BTreeSet<usize>]) -> Plan {
    match p {
        Plan::Scan { source, cols } => Plan::Scan {
            source,
            cols: cols.into_iter().filter(|c| req.contains(&c.1)).collect(),
        },
        Plan::Values { .. } | Plan::Range { .. } => p,
        Plan::CteRef { cte, ref cols } => {
            // Narrowed to the CTE's pruned output afterwards.
            for (k, c) in cols.iter().enumerate() {
                if req.contains(c) {
                    used[cte].insert(k);
                }
            }
            p
        }
        Plan::Filter { input, pred } => {
            let r = with_expr_cols(req, &[&pred]);
            Plan::Filter {
                input: Box::new(prune(*input, &r, used)),
                pred,
            }
        }
        Plan::Project { input, exprs } => {
            let exprs: Vec<(ColId, Expr)> =
                exprs.into_iter().filter(|(c, _)| req.contains(c)).collect();

            let r = with_expr_cols(
                &BTreeSet::new(),
                &exprs.iter().map(|e| &e.1).collect::<Vec<_>>(),
            );
            Plan::Project {
                input: Box::new(prune(*input, &r, used)),
                exprs,
            }
        }
        Plan::Join {
            kind,
            left,
            right,
            on,
            remap,
        } => {
            let mut r = req.clone();
            r.extend(remap.iter().filter(|(n, _)| req.contains(n)).map(|m| m.1));
            if let Some(e) = &on {
                e.cols(&mut r);
            }
            let lo: BTreeSet<ColId> = left.output().into_iter().collect();
            let ro: BTreeSet<ColId> = right.output().into_iter().collect();
            let left = prune(*left, &r.intersection(&lo).copied().collect(), used);
            let right = prune(*right, &r.intersection(&ro).copied().collect(), used);
            // A NULL-extended column kept for the condition alone is still
            // re-exposed under its nullable id (never as the original).
            let kept: BTreeSet<ColId> = left.output().into_iter().chain(right.output()).collect();
            let remap: Vec<(ColId, ColId)> = remap
                .into_iter()
                .filter(|(n, o)| req.contains(n) || kept.contains(o))
                .collect();
            Plan::Join {
                kind,
                left: Box::new(left),
                right: Box::new(right),
                on,
                remap,
            }
        }
        Plan::Aggregate { input, keys, aggs } => {
            // Keys define the groups and must stay even if unused.
            let aggs: Vec<(ColId, AggCall)> =
                aggs.into_iter().filter(|(c, _)| req.contains(c)).collect();
            let mut r = BTreeSet::new();
            for (_, k) in &keys {
                k.cols(&mut r);
            }
            for (_, a) in &aggs {
                a.exprs().for_each(|e| e.cols(&mut r));
            }
            Plan::Aggregate {
                input: Box::new(prune(*input, &r, used)),
                keys,
                aggs,
            }
        }
        Plan::Sort { input, keys } => {
            let mut r = req.clone();
            r.extend(keys.iter().map(|k| k.col));
            Plan::Sort {
                input: Box::new(prune(*input, &r, used)),
                keys,
            }
        }
        Plan::Ordered { input, keys } => {
            let mut r = req.clone();
            r.extend(keys.iter().map(|k| k.col));
            Plan::Ordered {
                input: Box::new(prune(*input, &r, used)),
                keys,
            }
        }
        Plan::Limit {
            input,
            limit,
            offset,
        } => Plan::Limit {
            input: Box::new(prune(*input, req, used)),
            limit,
            offset,
        },
        Plan::Expand { input, cols, sets } => {
            let mut r: BTreeSet<ColId> =
                req.iter().filter(|c| !cols.contains(c)).copied().collect();
            for e in sets.iter().flatten() {
                e.cols(&mut r);
            }
            Plan::Expand {
                input: Box::new(prune(*input, &r, used)),
                cols,
                sets,
            }
        }
        Plan::Unnest { input, cols, lists } => {
            // Rows count even if no column is used: all lists stay.
            let mut r: BTreeSet<ColId> =
                req.iter().filter(|c| !cols.contains(c)).copied().collect();
            for e in &lists {
                e.cols(&mut r);
            }
            Plan::Unnest {
                input: Box::new(prune(*input, &r, used)),
                cols,
                lists,
            }
        }
        Plan::Distinct { input } => {
            // Every column takes part in duplicate elimination.
            let r = input.output().into_iter().collect();
            Plan::Distinct {
                input: Box::new(prune(*input, &r, used)),
            }
        }
        Plan::Union { inputs, cols } => Plan::Union {
            inputs: inputs.into_iter().map(|i| prune_full(i, used)).collect(),
            cols,
        },
        Plan::SetOp {
            op,
            all,
            left,
            right,
            cols,
        } => Plan::SetOp {
            op,
            all,
            left: Box::new(prune_full(*left, used)),
            right: Box::new(prune_full(*right, used)),
            cols,
        },
        Plan::Window {
            input,
            partition,
            order,
            funcs,
        } => {
            let funcs: Vec<(ColId, WinFunc)> =
                funcs.into_iter().filter(|(c, _)| req.contains(c)).collect();
            if funcs.is_empty() {
                return prune(*input, req, used);
            }
            let mut r: BTreeSet<ColId> = req.clone();
            r.extend(partition.iter().copied());
            r.extend(order.iter().map(|k| k.col));
            for (_, f) in &funcs {
                r.extend(f.args.iter().copied());
                r.extend(f.filter);
                r.extend(f.arg_order.iter().map(|o| o.0));
            }
            let io: BTreeSet<ColId> = input.output().into_iter().collect();
            Plan::Window {
                input: Box::new(prune(*input, &r.intersection(&io).copied().collect(), used)),
                partition,
                order,
                funcs,
            }
        }
        Plan::Recursive {
            base,
            step,
            distinct,
            cols,
        } => Plan::Recursive {
            base: Box::new(prune_full(*base, used)),
            step: Box::new(prune_full(*step, used)),
            distinct,
            cols,
        },
    }
}

/// Prunes inside `p` but keeps all of its output columns.

fn prune_full(p: Plan, used: &mut [BTreeSet<usize>]) -> Plan {
    let r = p.output().into_iter().collect();
    prune(p, &r, used)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn int(i: i64) -> Expr {
        Expr::lit(Lit::Int(i as i128), Ty::non_null(Base::BIGINT))
    }

    fn call(f: Func, args: Vec<Expr>, ty: Ty) -> Expr {
        Expr {
            kind: ExprKind::Call(f, args),
            ty,
        }
    }

    #[test]
    fn folds_constants() {
        let b = Ty::non_null(Base::Bool);
        let x = Expr::col(0, Ty::new(Base::BIGINT, true));
        let cmp = call(Func::Gt, vec![x.clone(), int(1)], Ty::new(Base::Bool, true));
        let one_eq_one = call(Func::Eq, vec![int(1), int(1)], b);
        let e = fold(call(
            Func::And,
            vec![one_eq_one, cmp.clone()],
            Ty::new(Base::Bool, true),
        ));
        assert_eq!(e, cmp);
        let sum = fold(call(
            Func::Add,
            vec![int(2), int(3)],
            Ty::non_null(Base::BIGINT),
        ));
        assert_eq!(sum, int(5));
        // Overflow stays a runtime error.
        let ovf = call(
            Func::Add,
            vec![int(i64::MAX), int(1)],
            Ty::non_null(Base::BIGINT),
        );
        assert_eq!(fold(ovf.clone()), ovf);
        let isnull = fold(call(Func::IsNull, vec![int(1)], b));
        assert_eq!(isnull, bool_lit(false));
    }

    #[test]
    fn null_rejection() {
        let s: BTreeSet<ColId> = [7].into();
        let c = Expr::col(7, Ty::new(Base::BIGINT, true));
        let b = Ty::new(Base::Bool, true);
        let gt = call(Func::Gt, vec![c.clone(), int(1)], b);
        assert!(rejects_nulls(&gt, &s));
        let isnull = call(Func::IsNull, vec![c.clone()], Ty::non_null(Base::Bool));
        assert!(!rejects_nulls(&isnull, &s));
        let coalesce = call(Func::Coalesce, vec![c, int(0)], Ty::non_null(Base::BIGINT));
        let eq = call(Func::Eq, vec![coalesce, int(0)], Ty::non_null(Base::Bool));
        assert!(!rejects_nulls(&eq, &s));
    }
}
