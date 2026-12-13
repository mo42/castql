//! General decorrelation of subqueries (after Neumann and Kemper,
//! "Unnesting Arbitrary Queries"), for what `decorrelate` cannot pull up:
//! outer references under LIMIT, DISTINCT, set operations, outer joins,
//! window functions, or in non-equality conditions under aggregates.
//!
//! The subquery is evaluated once per distinct value of the outer columns it
//! reads, the *domain*: every operator also carries the domain columns
//! (GROUP BY, PARTITION BY, DISTINCT and set operations include them; LIMIT
//! becomes a row_number per domain value), and subtrees that do not read
//! outer columns are crossed with the domain. The result joins the outer
//! query on the domain columns (NULLs equal).
//!
//! While binding, the domain is a placeholder leaf (a `CteRef` with an index
//! from `DOMAIN_BASE`); `apply_pending` replaces it with the distinct outer
//! values, computed from a copy of the outer plan.

use super::*;

pub(super) const DOMAIN_BASE: usize = usize::MAX / 2;

type Dep = (Plan, Vec<ColId>);

impl Binder<'_> {
    /// `decorrelate`'s fallback: (plan, join conditions with the outer
    /// query, no global-aggregate fixups needed).
    pub(super) fn unnest(
        &mut self,
        p: Plan,
        f: &BTreeSet<ColId>,
    ) -> R<(Plan, Vec<Expr>, Option<Vec<(ColId, bool)>>)> {
        let fv: Vec<ColId> = f
            .iter()
            .copied()
            .filter(|c| reads_any(&p, &BTreeSet::from([*c])))
            .collect();
        let first = self.domain_insts.len();
        let (plan, ds) = self.dep(p, &fv)?;
        let made: Vec<usize> = (first..self.domain_insts.len()).collect();
        for k in made {
            self.domain_insts[k] = ds.clone();
        }
        let conds = self.domain_eq(
            &ds,
            &fv.iter().map(|c| self.col_expr(*c)).collect::<Vec<_>>(),
        )?;
        Ok((plan, conds, None))
    }

    /// Conditions matching domain columns `ds` with `xs`, NULLs equal: a
    /// hash (a join key) and the exact comparison.
    fn domain_eq(&self, ds: &[ColId], xs: &[Expr]) -> R<Vec<Expr>> {
        let dcols: Vec<Expr> = ds.iter().map(|d| self.col_expr(*d)).collect();
        let mut out = vec![fns::binary(
            Func::Eq,
            fns::scalar("hash", dcols.clone())?,
            fns::scalar("hash", xs.to_vec())?,
        )?];
        for (d, x) in dcols.into_iter().zip(xs) {
            out.push(Expr {
                kind: ExprKind::Call(Func::IsNotDistinct, vec![d, x.clone()]),
                ty: Ty::non_null(Base::Bool),
            });
        }
        Ok(out)
    }

    /// A placeholder for the domain; its columns are fresh.
    fn domain_leaf(&mut self, fv: &[ColId]) -> Dep {
        let cols: Vec<ColId> = fv
            .iter()
            .map(|c| {
                let info = self.cols[*c].clone();
                self.new_col(&info.name, info.ty)
            })
            .collect();
        self.domain_insts.push(vec![]);
        let cte = DOMAIN_BASE + self.domain_insts.len() - 1;
        (
            Plan::CteRef {
                cte,
                cols: cols.clone(),
            },
            cols,
        )
    }

    fn outer_map(&self, fv: &[ColId], ds: &[ColId]) -> HashMap<ColId, Expr> {
        fv.iter()
            .zip(ds)
            .map(|(c, d)| (*c, self.col_expr(*d)))
            .collect()
    }

    /// Identity projection of `cols`, then `ds`, under fresh domain ids.
    fn reorder(&mut self, p: Plan, cols: &[ColId], ds: &[ColId]) -> Dep {
        let mut exprs: Vec<(ColId, Expr)> = cols.iter().map(|c| (*c, self.col_expr(*c))).collect();
        let mut nd = vec![];
        for d in ds {
            let info = self.cols[*d].clone();
            let n = self.new_col(&info.name, info.ty);
            exprs.push((n, self.col_expr(*d)));
            nd.push(n);
        }
        (
            Plan::Project {
                input: Box::new(p),
                exprs,
            },
            nd,
        )
    }

    /// `p` for every domain value: its output plus the domain columns
    /// (returned; any further output columns equal them).
    fn dep(&mut self, p: Plan, fv: &[ColId]) -> R<Dep> {
        let fset: BTreeSet<ColId> = fv.iter().copied().collect();
        if !reads_any(&p, &fset) {
            let (leaf, ds) = self.domain_leaf(fv);
            return Ok((
                Plan::Join {
                    kind: JoinKind::Inner,
                    left: Box::new(p),
                    right: Box::new(leaf),
                    on: None,
                    remap: vec![],
                },
                ds,
            ));
        }
        let unsupported = |what: &str| {
            Err(format!(
                "this correlated subquery is not supported yet ({what})"
            ))
        };
        Ok(match p {
            Plan::Filter { input, pred } => {
                let (i, ds) = self.dep(*input, fv)?;
                let m = self.outer_map(fv, &ds);
                (
                    Plan::Filter {
                        input: Box::new(i),
                        pred: subst(pred, &m),
                    },
                    ds,
                )
            }
            Plan::Project { input, exprs } => {
                let (i, ds) = self.dep(*input, fv)?;
                let m = self.outer_map(fv, &ds);
                let mut exprs: Vec<(ColId, Expr)> =
                    exprs.into_iter().map(|(c, e)| (c, subst(e, &m))).collect();
                for d in &ds {
                    exprs.push((*d, self.col_expr(*d)));
                }
                (
                    Plan::Project {
                        input: Box::new(i),
                        exprs,
                    },
                    ds,
                )
            }
            Plan::Expand { input, cols, sets } => {
                let (i, ds) = self.dep(*input, fv)?;
                let m = self.outer_map(fv, &ds);
                let sets = sets
                    .into_iter()
                    .map(|s| s.into_iter().map(|e| subst(e, &m)).collect())
                    .collect();
                (
                    Plan::Expand {
                        input: Box::new(i),
                        cols,
                        sets,
                    },
                    ds,
                )
            }
            Plan::Unnest { input, cols, lists } => {
                let (i, ds) = self.dep(*input, fv)?;
                let m = self.outer_map(fv, &ds);
                let lists = lists.into_iter().map(|e| subst(e, &m)).collect();
                (
                    Plan::Unnest {
                        input: Box::new(i),
                        cols,
                        lists,
                    },
                    ds,
                )
            }
            Plan::Aggregate { input, keys, aggs } => self.dep_aggregate(*input, keys, aggs, fv)?,
            Plan::Sort { input, keys } => {
                let (i, ds) = self.dep(*input, fv)?;
                (
                    Plan::Sort {
                        input: Box::new(i),
                        keys,
                    },
                    ds,
                )
            }
            Plan::Ordered { input, keys } => {
                let (i, ds) = self.dep(*input, fv)?;
                (
                    Plan::Ordered {
                        input: Box::new(i),
                        keys,
                    },
                    ds,
                )
            }
            Plan::Distinct { input } => {
                let out = input.output();
                let (i, ds) = self.dep(*input, fv)?;
                let (i, ds) = self.reorder(i, &out, &ds);
                (Plan::Distinct { input: Box::new(i) }, ds)
            }
            Plan::Limit {
                input,
                limit,
                offset,
            } => {
                let out = input.output();
                let (i, ds, rn) = self.dep_numbered(*input, fv)?;
                let int = |v: u64| Expr::lit(Lit::Int(v as i128), Ty::non_null(Base::BIGINT));
                let mut pred = fns::binary(Func::Gt, self.col_expr(rn), int(offset))?;
                if let Some(l) = limit {
                    let le =
                        fns::binary(Func::Le, self.col_expr(rn), int(offset.saturating_add(l)))?;
                    pred = fns::binary(Func::And, pred, le)?;
                }
                let f = Plan::Filter {
                    input: Box::new(i),
                    pred,
                };
                self.reorder(f, &out, &ds)
            }
            Plan::Union { inputs, cols } => {
                let mut ins = vec![];
                let mut first: Option<Vec<ColId>> = None;
                for input in inputs {
                    let out = input.output();
                    let (i, ds) = self.dep(input, fv)?;
                    let (i, ds) = self.reorder(i, &out, &ds);
                    first.get_or_insert(ds);
                    ins.push(i);
                }
                let (cols, ds) = self.with_domain_cols(cols, &first.unwrap());
                (Plan::Union { inputs: ins, cols }, ds)
            }
            Plan::SetOp {
                op,
                all,
                left,
                right,
                cols,
            } => {
                let (lo, ro) = (left.output(), right.output());
                let (l, dl) = self.dep(*left, fv)?;
                let (l, dl) = self.reorder(l, &lo, &dl);
                let (r, dr) = self.dep(*right, fv)?;
                let (r, _) = self.reorder(r, &ro, &dr);
                let (cols, ds) = self.with_domain_cols(cols, &dl);
                (
                    Plan::SetOp {
                        op,
                        all,
                        left: Box::new(l),
                        right: Box::new(r),
                        cols,
                    },
                    ds,
                )
            }
            Plan::Window {
                input,
                partition,
                order,
                funcs,
            } => {
                let (i, ds) = self.dep(*input, fv)?;
                let mut part = ds.clone();
                part.extend(partition);
                (
                    Plan::Window {
                        input: Box::new(i),
                        partition: part,
                        order,
                        funcs,
                    },
                    ds,
                )
            }
            Plan::Join {
                kind,
                left,
                right,
                on,
                remap,
            } => self.dep_join(kind, *left, *right, on, remap, fv)?,
            Plan::Recursive { .. } => return unsupported("a recursive CTE"),
            Plan::Scan { .. } | Plan::Values { .. } | Plan::Range { .. } | Plan::CteRef { .. } => {
                unreachable!("leaves read no outer columns")
            }
        })
    }

    /// Output columns `cols` of a union / set operation plus fresh domain
    /// columns typed like `like`.
    fn with_domain_cols(
        &mut self,
        mut cols: Vec<ColId>,
        like: &[ColId],
    ) -> (Vec<ColId>, Vec<ColId>) {
        let ds: Vec<ColId> = like
            .iter()
            .map(|d| {
                let info = self.cols[*d].clone();
                self.new_col(&info.name, info.ty)
            })
            .collect();
        cols.extend(&ds);
        (cols, ds)
    }

    /// `dep` plus a row number per domain value, in the order of the sort
    /// `p` ends in (found below projections), for LIMIT.
    fn dep_numbered(&mut self, p: Plan, fv: &[ColId]) -> R<(Plan, Vec<ColId>, ColId)> {
        let number = |b: &mut Self, i: Plan, ds: &[ColId], order: Vec<SortKey>| {
            let rn = b.new_col("row_number", Ty::non_null(Base::BIGINT));
            let w = Plan::Window {
                input: Box::new(i),
                partition: ds.to_vec(),
                order,
                funcs: vec![(
                    rn,
                    WinFunc {
                        kind: WinKind::RowNumber,
                        args: vec![],
                        param: 0,
                        params: vec![],
                        frame: DEFAULT_FRAME,
                        ty: Ty::non_null(Base::BIGINT),
                        filter: None,
                        distinct: false,
                        ignore_nulls: false,
                        arg_order: vec![],
                    },
                )],
            };
            (w, rn)
        };
        Ok(match p {
            Plan::Sort { input, keys } | Plan::Ordered { input, keys } => {
                let (i, ds) = self.dep(*input, fv)?;
                let (w, rn) = number(self, i, &ds, keys);
                (w, ds, rn)
            }
            Plan::Project { input, exprs } => {
                let (i, ds, rn) = self.dep_numbered(*input, fv)?;
                let m = self.outer_map(fv, &ds);
                let mut exprs: Vec<(ColId, Expr)> =
                    exprs.into_iter().map(|(c, e)| (c, subst(e, &m))).collect();
                for d in ds.iter().chain([&rn]) {
                    exprs.push((*d, self.col_expr(*d)));
                }
                (
                    Plan::Project {
                        input: Box::new(i),
                        exprs,
                    },
                    ds,
                    rn,
                )
            }
            other => {
                let (i, ds) = self.dep(other, fv)?;
                let (w, rn) = number(self, i, &ds, vec![]);
                (w, ds, rn)
            }
        })
    }

    fn dep_aggregate(
        &mut self,
        input: Plan,
        keys: Vec<(ColId, Expr)>,
        aggs: Vec<(ColId, AggCall)>,
        fv: &[ColId],
    ) -> R<Dep> {
        let (i, ds) = self.dep(input, fv)?;
        let m = self.outer_map(fv, &ds);
        let global = keys.is_empty();
        let mut keys: Vec<(ColId, Expr)> =
            keys.into_iter().map(|(c, e)| (c, subst(e, &m))).collect();
        let nk: Vec<ColId> = ds
            .iter()
            .map(|d| {
                let info = self.cols[*d].clone();
                self.new_col(&info.name, info.ty)
            })
            .collect();
        keys.extend(nk.iter().map(|k| {
            (
                *k,
                self.col_expr(ds[nk.iter().position(|x| x == k).unwrap()]),
            )
        }));
        let aggs: Vec<(ColId, AggCall)> = aggs
            .into_iter()
            .map(|(c, a)| (c, a.map_exprs(|e| subst(e, &m))))
            .collect();
        if !global {
            return Ok((
                Plan::Aggregate {
                    input: Box::new(i),
                    keys,
                    aggs,
                },
                nk,
            ));
        }
        // A global aggregate has a row for every domain value, also one
        // without input rows: LEFT JOIN the domain, COUNT 0 where empty.
        let inner: Vec<(ColId, ColId, AggCall)> = aggs
            .into_iter()
            .map(|(c, a)| {
                let info = self.cols[c].clone();
                (c, self.new_col(&info.name, info.ty), a)
            })
            .collect();
        let agg = Plan::Aggregate {
            input: Box::new(i),
            keys,
            aggs: inner.iter().map(|(_, n, a)| (*n, a.clone())).collect(),
        };
        let (leaf, dl) = self.domain_leaf(fv);
        let mut remap = vec![];
        let mut map = HashMap::new();
        for c in agg.output() {
            let info = self.cols[c].clone();
            let n = self.new_col(&info.name, Ty::new(info.ty.base, true));
            remap.push((n, c));
            map.insert(c, n);
        }
        let on = conjunction(self.domain_eq(
            &dl,
            &nk.iter().map(|k| self.col_expr(*k)).collect::<Vec<_>>(),
        )?);
        let join = Plan::Join {
            kind: JoinKind::Left,
            left: Box::new(leaf),
            right: Box::new(agg),
            on,
            remap,
        };
        let mut exprs = vec![];
        for (orig, n, a) in &inner {
            let x = self.col_expr(map[n]);
            let ty = self.cols[*orig].ty;
            let e = if !ty.nullable {
                if !matches!(a.kind, AggKind::Count | AggKind::CountStar) {
                    return Err("this correlated subquery is not supported yet (aggregate)".into());
                }
                let zero = Expr::lit(Lit::Int(0), Ty::non_null(Base::BIGINT));
                fns::case(
                    vec![(fns::is_null(x.clone(), false), zero)],
                    Some(Expr {
                        kind: ExprKind::Call(Func::Unwrap, vec![x]),
                        ty,
                    }),
                )?
            } else {
                x
            };
            exprs.push((*orig, e));
        }
        for d in &dl {
            exprs.push((*d, self.col_expr(*d)));
        }
        Ok((
            Plan::Project {
                input: Box::new(join),
                exprs,
            },
            dl,
        ))
    }

    fn dep_join(
        &mut self,
        kind: JoinKind,
        left: Plan,
        right: Plan,
        on: Option<Expr>,
        mut remap: Vec<(ColId, ColId)>,
        fv: &[ColId],
    ) -> R<Dep> {
        let fset: BTreeSet<ColId> = fv.iter().copied().collect();
        let (lr, rr) = (reads_any(&left, &fset), reads_any(&right, &fset));
        // The side whose rows the join keeps carries the domain.
        let (keep_left, other_reads) = match kind {
            JoinKind::Inner => (lr || !rr, if lr { rr } else { false }),
            JoinKind::Right => (false, lr),
            JoinKind::Full => return self.dep_full_join(left, right, on, remap, fv),
            _ => (true, rr),
        };
        let (left, right, ds, other) = if keep_left {
            let (l, ds) = self.dep(left, fv)?;
            let (r, dr) = if other_reads {
                let (r, dr) = self.dep(right, fv)?;
                (r, Some(dr))
            } else {
                (right, None)
            };
            (l, r, ds, dr)
        } else {
            let (r, ds) = self.dep(right, fv)?;
            let (l, dl) = if other_reads {
                let (l, dl) = self.dep(left, fv)?;
                (l, Some(dl))
            } else {
                (left, None)
            };
            (l, r, ds, dl)
        };
        let m = self.outer_map(fv, &ds);
        let mut conds = vec![];
        if let Some(on) = on {
            conds.push(subst(on, &m));
        }
        if let Some(o) = &other {
            conds.extend(
                self.domain_eq(o, &ds.iter().map(|d| self.col_expr(*d)).collect::<Vec<_>>())?,
            );
            // The NULL-extended side's columns are re-exposed.
            if matches!(kind, JoinKind::Left | JoinKind::Single | JoinKind::Right) {
                for c in o {
                    let info = self.cols[*c].clone();
                    let n = self.new_col(&info.name, Ty::new(info.ty.base, true));
                    remap.push((n, *c));
                }
            }
        }
        Ok((
            Plan::Join {
                kind,
                left: Box::new(left),
                right: Box::new(right),
                on: conjunction(conds),
                remap,
            },
            ds,
        ))
    }

    /// A FULL JOIN under the domain: both sides carry it, pairs must agree on
    /// it, and a row of one side alone takes that side's domain values.
    fn dep_full_join(
        &mut self,
        left: Plan,
        right: Plan,
        on: Option<Expr>,
        mut remap: Vec<(ColId, ColId)>,
        fv: &[ColId],
    ) -> R<Dep> {
        let (l, dl) = self.dep(left, fv)?;
        let (r, dr) = self.dep(right, fv)?;
        let m = self.outer_map(fv, &dl);
        let mut conds = vec![];
        if let Some(on) = on {
            conds.push(subst(on, &m));
        }
        conds.extend(self.domain_eq(
            &dr,
            &dl.iter().map(|d| self.col_expr(*d)).collect::<Vec<_>>(),
        )?);
        let mut ext = |b: &mut Self, ds: &[ColId]| -> Vec<ColId> {
            ds.iter()
                .map(|c| {
                    let info = b.cols[*c].clone();
                    let n = b.new_col(&info.name, Ty::new(info.ty.base, true));
                    remap.push((n, *c));
                    n
                })
                .collect()
        };
        let (nl, nr) = (ext(self, &dl), ext(self, &dr));
        let join = Plan::Join {
            kind: JoinKind::Full,
            left: Box::new(l),
            right: Box::new(r),
            on: conjunction(conds),
            remap,
        };
        let mut exprs: Vec<(ColId, Expr)> = join
            .output()
            .into_iter()
            .filter(|c| !nl.contains(c) && !nr.contains(c))
            .map(|c| (c, self.col_expr(c)))
            .collect();
        let mut ds = vec![];
        for (a, b) in nl.iter().zip(&nr) {
            let x = fns::scalar("coalesce", vec![self.col_expr(*a), self.col_expr(*b)])?;
            // Every row has one side at least: NULL only if the value is.
            let ty = Ty::new(x.ty.base, self.cols[dl[ds.len()]].ty.nullable);
            let x = if ty.nullable {
                x
            } else {
                Expr {
                    kind: ExprKind::Call(Func::Unwrap, vec![x]),
                    ty,
                }
            };
            let d = self.new_col("domain", ty);
            exprs.push((d, x));
            ds.push(d);
        }
        Ok((
            Plan::Project {
                input: Box::new(join),
                exprs,
            },
            ds,
        ))
    }

    /// Replaces the domain placeholders in `p.right` by the distinct values
    /// of the outer expressions `p.on` matches them with, over `outer`.
    pub(super) fn fill_domains(&mut self, p: &mut Pending, outer: &Plan) -> R<()> {
        let mut has = false;
        visit_plans(&p.right, &mut |n| {
            if matches!(n, Plan::CteRef { cte, .. } if *cte >= DOMAIN_BASE) {
                has = true;
            }
        });
        if !has {
            return Ok(());
        }
        // Domain column (of the subquery's result) -> outer expression.
        let mut by_dom: HashMap<ColId, Expr> = HashMap::new();
        let mut cs = vec![];
        if let Some(on) = &p.on {
            conjuncts(on.clone(), &mut cs);
        }
        for c in cs {
            if let ExprKind::Call(Func::IsNotDistinct, a) = c.kind {
                if let ExprKind::Col(d) = a[0].kind {
                    by_dom.insert(d, a[1].clone());
                }
            }
        }
        let out: BTreeSet<ColId> = outer.output().into_iter().collect();
        let right = std::mem::replace(
            &mut p.right,
            Plan::Values {
                rows: vec![],
                cols: vec![],
            },
        );
        p.right = self.replace_domains(right, outer, &out, &by_dom)?;
        Ok(())
    }

    fn replace_domains(
        &mut self,
        p: Plan,
        outer: &Plan,
        out: &BTreeSet<ColId>,
        by_dom: &HashMap<ColId, Expr>,
    ) -> R<Plan> {
        if let Plan::CteRef { cte, cols } = &p {
            if *cte < DOMAIN_BASE {
                return Ok(p);
            }
            let top = self.domain_insts[*cte - DOMAIN_BASE].clone();
            let mut xs = vec![];
            for d in &top {
                let x = by_dom
                    .get(d)
                    .cloned()
                    .filter(|x| x.col_set().is_subset(out))
                    .ok_or(
                        "this correlated subquery is not supported yet (nested outer reference)",
                    )?;
                xs.push(x);
            }
            let mut map = HashMap::new();
            let copy = self.fresh(outer, &mut map);
            let exprs = cols
                .iter()
                .zip(xs)
                .map(|(c, x)| (*c, subst(x, &map)))
                .collect();
            return Ok(Plan::Distinct {
                input: Box::new(Plan::Project {
                    input: Box::new(copy),
                    exprs,
                }),
            });
        }
        let go = |b: &mut Self, x: Box<Plan>| -> R<Box<Plan>> {
            Ok(Box::new(b.replace_domains(*x, outer, out, by_dom)?))
        };
        Ok(match p {
            Plan::Filter { input, pred } => Plan::Filter {
                input: go(self, input)?,
                pred,
            },
            Plan::Project { input, exprs } => Plan::Project {
                input: go(self, input)?,
                exprs,
            },
            Plan::Expand { input, cols, sets } => Plan::Expand {
                input: go(self, input)?,
                cols,
                sets,
            },
            Plan::Unnest { input, cols, lists } => Plan::Unnest {
                input: go(self, input)?,
                cols,
                lists,
            },
            Plan::Aggregate { input, keys, aggs } => Plan::Aggregate {
                input: go(self, input)?,
                keys,
                aggs,
            },
            Plan::Sort { input, keys } => Plan::Sort {
                input: go(self, input)?,
                keys,
            },
            Plan::Ordered { input, keys } => Plan::Ordered {
                input: go(self, input)?,
                keys,
            },
            Plan::Limit {
                input,
                limit,
                offset,
            } => Plan::Limit {
                input: go(self, input)?,
                limit,
                offset,
            },
            Plan::Distinct { input } => Plan::Distinct {
                input: go(self, input)?,
            },
            Plan::Window {
                input,
                partition,
                order,
                funcs,
            } => Plan::Window {
                input: go(self, input)?,
                partition,
                order,
                funcs,
            },
            Plan::Join {
                kind,
                left,
                right,
                on,
                remap,
            } => Plan::Join {
                kind,
                left: go(self, left)?,
                right: go(self, right)?,
                on,
                remap,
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
                left: go(self, left)?,
                right: go(self, right)?,
                cols,
            },
            Plan::Recursive {
                base,
                step,
                distinct,
                cols,
            } => Plan::Recursive {
                base: go(self, base)?,
                step: go(self, step)?,
                distinct,
                cols,
            },
            Plan::Union { inputs, cols } => Plan::Union {
                inputs: inputs
                    .into_iter()
                    .map(|i| self.replace_domains(i, outer, out, by_dom))
                    .collect::<R<_>>()?,
                cols,
            },
            leaf => leaf,
        })
    }

    /// A copy of `p` defining fresh column ids; `map` takes each old id to
    /// its copy's.
    fn fresh(&mut self, p: &Plan, map: &mut HashMap<ColId, Expr>) -> Plan {
        let def = |b: &mut Self, map: &mut HashMap<ColId, Expr>, c: ColId| -> ColId {
            let info = b.cols[c].clone();
            let n = b.new_col(&info.name, info.ty);
            map.insert(c, b.col_expr(n));
            n
        };
        let id = |map: &HashMap<ColId, Expr>, c: ColId| match map.get(&c).map(|e| &e.kind) {
            Some(ExprKind::Col(n)) => *n,
            _ => c,
        };
        let keys = |map: &HashMap<ColId, Expr>, ks: &[SortKey]| -> Vec<SortKey> {
            ks.iter()
                .map(|k| SortKey {
                    col: id(map, k.col),
                    ..*k
                })
                .collect()
        };
        match p {
            Plan::Scan { source, cols } => Plan::Scan {
                source: *source,
                cols: cols.iter().map(|(i, c)| (*i, def(self, map, *c))).collect(),
            },
            Plan::Values { rows, cols } => Plan::Values {
                rows: rows.clone(),
                cols: cols.iter().map(|c| def(self, map, *c)).collect(),
            },
            Plan::Range {
                col,
                args,
                inclusive,
            } => Plan::Range {
                col: def(self, map, *col),
                args: args.clone(),
                inclusive: *inclusive,
            },
            Plan::CteRef { cte, cols } => Plan::CteRef {
                cte: *cte,
                cols: cols.iter().map(|c| def(self, map, *c)).collect(),
            },
            Plan::Filter { input, pred } => {
                let input = Box::new(self.fresh(input, map));
                Plan::Filter {
                    input,
                    pred: subst(pred.clone(), map),
                }
            }
            Plan::Project { input, exprs } => {
                let input = Box::new(self.fresh(input, map));
                let exprs = exprs
                    .iter()
                    .map(|(c, e)| {
                        let e = subst(e.clone(), map);
                        (def(self, map, *c), e)
                    })
                    .collect();
                Plan::Project { input, exprs }
            }
            Plan::Expand { input, cols, sets } => {
                let input = Box::new(self.fresh(input, map));
                let sets = sets
                    .iter()
                    .map(|s| s.iter().map(|e| subst(e.clone(), map)).collect())
                    .collect();
                Plan::Expand {
                    input,
                    cols: cols.iter().map(|c| def(self, map, *c)).collect(),
                    sets,
                }
            }
            Plan::Unnest { input, cols, lists } => {
                let input = Box::new(self.fresh(input, map));
                let lists = lists.iter().map(|e| subst(e.clone(), map)).collect();
                Plan::Unnest {
                    input,
                    cols: cols.iter().map(|c| def(self, map, *c)).collect(),
                    lists,
                }
            }
            Plan::Join {
                kind,
                left,
                right,
                on,
                remap,
            } => {
                let left = Box::new(self.fresh(left, map));
                let right = Box::new(self.fresh(right, map));
                let on = on.clone().map(|e| subst(e, map));
                let kind = match kind {
                    JoinKind::Mark(m) => JoinKind::Mark(def(self, map, *m)),
                    k => *k,
                };
                let remap = remap
                    .iter()
                    .map(|(n, o)| {
                        let o = id(map, *o);
                        (def(self, map, *n), o)
                    })
                    .collect();
                Plan::Join {
                    kind,
                    left,
                    right,
                    on,
                    remap,
                }
            }
            Plan::Aggregate {
                input,
                keys: ks,
                aggs,
            } => {
                let input = Box::new(self.fresh(input, map));
                let ks = ks
                    .iter()
                    .map(|(c, e)| {
                        let e = subst(e.clone(), map);
                        (def(self, map, *c), e)
                    })
                    .collect();
                let aggs = aggs
                    .iter()
                    .map(|(c, a)| {
                        let a = a.clone().map_exprs(|e| subst(e, map));
                        (def(self, map, *c), a)
                    })
                    .collect();
                Plan::Aggregate {
                    input,
                    keys: ks,
                    aggs,
                }
            }
            Plan::Sort { input, keys: ks } => {
                let input = Box::new(self.fresh(input, map));
                Plan::Sort {
                    input,
                    keys: keys(map, ks),
                }
            }
            Plan::Ordered { input, keys: ks } => {
                let input = Box::new(self.fresh(input, map));
                Plan::Ordered {
                    input,
                    keys: keys(map, ks),
                }
            }
            Plan::Limit {
                input,
                limit,
                offset,
            } => Plan::Limit {
                input: Box::new(self.fresh(input, map)),
                limit: *limit,
                offset: *offset,
            },
            Plan::Distinct { input } => Plan::Distinct {
                input: Box::new(self.fresh(input, map)),
            },
            Plan::Union { inputs, cols } => {
                let inputs = inputs.iter().map(|i| self.fresh(i, map)).collect();
                Plan::Union {
                    inputs,
                    cols: cols.iter().map(|c| def(self, map, *c)).collect(),
                }
            }
            Plan::SetOp {
                op,
                all,
                left,
                right,
                cols,
            } => {
                let left = Box::new(self.fresh(left, map));
                let right = Box::new(self.fresh(right, map));
                Plan::SetOp {
                    op: *op,
                    all: *all,
                    left,
                    right,
                    cols: cols.iter().map(|c| def(self, map, *c)).collect(),
                }
            }
            Plan::Window {
                input,
                partition,
                order,
                funcs,
            } => {
                let input = Box::new(self.fresh(input, map));
                let partition = partition.iter().map(|c| id(map, *c)).collect();
                let order = keys(map, order);
                let funcs = funcs
                    .iter()
                    .map(|(c, w)| {
                        let mut w = w.clone();
                        w.args = w.args.iter().map(|a| id(map, *a)).collect();
                        w.filter = w.filter.map(|a| id(map, a));
                        w.arg_order = w
                            .arg_order
                            .iter()
                            .map(|(a, d, n)| (id(map, *a), *d, *n))
                            .collect();
                        (def(self, map, *c), w)
                    })
                    .collect();
                Plan::Window {
                    input,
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
            } => {
                let base = Box::new(self.fresh(base, map));
                let step = Box::new(self.fresh(step, map));
                Plan::Recursive {
                    base,
                    step,
                    distinct: *distinct,
                    cols: cols.iter().map(|c| def(self, map, *c)).collect(),
                }
            }
        }
    }
}
