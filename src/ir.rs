//! Logical plan IR: a relational-algebra tree over typed expressions.
//!
//! After binding, names are gone: every column is a `ColId` that indexes into
//! `Program::cols`, so plans can be rewritten without worrying about scoping.

use crate::types::{Base, Schema, Ty};
use std::collections::{BTreeSet, HashMap};
use std::fmt::Write;

pub type ColId = usize;

#[derive(Clone, Debug)]
pub struct ColInfo {
    pub name: String,
    pub ty: Ty,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Lit {
    Int(i128),
    Float(f64),
    Text(String),
    Bool(bool),
    /// Days since 1970-01-01.
    Date(i32),
    /// Microseconds since 1970-01-01.
    Timestamp(i64),
    /// Microseconds since midnight.
    Time(i64),
    /// (months, days, microseconds)
    Interval(i32, i32, i64),
    /// Unscaled value; the scale is in the expression's type.
    Decimal(i128),
    Null,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Expr {
    pub kind: ExprKind,
    pub ty: Ty,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ExprKind {
    Col(ColId),
    Lit(Lit),
    Call(Func, Vec<Expr>),
    /// CASE WHEN c THEN r ... ELSE e END (a CASE operand is desugared to `=`).
    Case(Vec<(Expr, Expr)>, Option<Box<Expr>>),
    /// An aggregate call. Exists only while binding; afterwards aggregates
    /// are computed by `Plan::Aggregate` and referenced through a `Col`.
    Agg(Box<AggCall>),
}

/// Every operator and scalar function, with resolved semantics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Func {
    Add,
    Sub,
    Mul,
    /// `/`: always floating-point division.
    Div,
    /// `//`: integer division.
    IntDiv,
    Mod,
    Neg,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
    Not,
    IsNull,
    IsNotNull,
    /// `IS DISTINCT FROM`: like `<>`, but NULL is a value (never NULL).
    IsDistinct,
    /// `IS NOT DISTINCT FROM`
    IsNotDistinct,
    Concat,
    Like,
    ILike,
    Cast(Base),
    /// TRY_CAST: NULL where the cast fails.
    TryCast(Base),
    Upper,
    Lower,
    Length,
    /// 0 = both sides, 1 = leading, 2 = trailing
    Trim(u8),
    Replace,
    Substr,
    Abs,
    Round,
    Floor,
    Ceil,
    Sqrt,
    Power,
    Coalesce,
    NullIf,
    ConcatAll,
    /// `date_part(part, x)` / `extract(part FROM x)`
    DatePart(Part),
    /// `date_trunc(part, x)`: always a TIMESTAMP
    DateTrunc(Part),
    /// `date_diff(part, a, b)`: crossed `part` boundaries from a to b
    DateDiff(Part),
    /// `strftime(x, format)`
    Strftime,
    LastDay,
    MakeDate,
    MonthName,
    DayName,
    /// Internal: the value of a nullable expression known not to be NULL.
    Unwrap,
    /// A runtime functor `castql::{name}_f`, NULL if any argument is NULL.
    Rt(&'static str),
    /// A runtime functor that keeps a per-call-site regex cache.
    Regex(&'static str),
    /// A variadic runtime template `castql::{name}<R>(args...)` that decides
    /// NULL handling itself (`greatest`, `least`, `concat_ws`).
    RtVar(&'static str),
    /// TRUNC of a DECIMAL.
    TruncDec,
    /// A STRUCT's field (by position).
    Field(usize),
    /// `list_transform(l, lambda x[, i]: body)` & co: args are (list, body
    /// [, initial]); the parameters are columns that only the body sees
    /// (NO_COL if absent): (x, index) or, for reduce, (acc, x, index).
    Lambda(LambdaKind, [ColId; 3]),
}

pub const NO_COL: ColId = usize::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LambdaKind {
    Transform,
    Filter,
    Reduce,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AggKind {
    CountStar,
    Count,
    Sum,
    Avg,
    Min,
    Max,
    /// `string_agg(x, sep [ORDER BY ...])`
    StringAgg,
    /// A runtime aggregate state `castql::{name}_agg<R, A...>` (see the
    /// runtime's "aggregate states").
    Rt(&'static str),
}

/// A date/time field, as in `date_part`, `date_trunc` and `extract`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    Millennium,
    Century,
    Decade,
    Year,
    IsoYear,
    Quarter,
    Month,
    Week,
    Day,
    DayOfWeek,
    IsoDayOfWeek,
    DayOfYear,
    Hour,
    Minute,
    Second,
    Millisecond,
    Microsecond,
    Epoch,
}

impl Part {
    pub fn parse(s: &str) -> Option<Part> {
        use Part::*;
        Some(match s.to_ascii_lowercase().as_str() {
            "millennium" | "millennia" | "mil" | "mils" | "millenium" => Millennium,
            "century" | "centuries" | "cent" | "c" => Century,
            "decade" | "decades" | "dec" | "decs" => Decade,
            "year" | "years" | "y" | "yr" | "yrs" | "yyyy" => Year,
            "isoyear" => IsoYear,
            "quarter" | "quarters" => Quarter,
            "month" | "months" | "mon" | "mons" => Month,
            "week" | "weeks" | "w" | "weekofyear" => Week,
            "day" | "days" | "d" | "dayofmonth" => Day,
            "dow" | "dayofweek" | "weekday" => DayOfWeek,
            "isodow" => IsoDayOfWeek,
            "doy" | "dayofyear" => DayOfYear,
            "hour" | "hours" | "h" | "hr" | "hrs" => Hour,
            "minute" | "minutes" | "min" | "mins" | "m" => Minute,
            "second" | "seconds" | "sec" | "secs" | "s" => Second,
            "millisecond" | "milliseconds" | "ms" | "msec" | "msecs" => Millisecond,
            "microsecond" | "microseconds" | "us" | "usec" | "usecs" => Microsecond,
            "epoch" => Epoch,
            _ => return None,
        })
    }

    /// The runtime's `castql::part` enumerator.
    pub fn cpp(&self) -> String {
        format!("castql::part::{}", format!("{self:?}").to_lowercase())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct AggCall {
    pub kind: AggKind,
    pub distinct: bool,
    pub arg: Option<Expr>,
    /// Further per-row arguments (`arg_max(arg, val)`, `corr(y, x)`).
    pub extra: Vec<Expr>,
    /// Constant arguments of a runtime aggregate's state (its constructor).
    pub params: Vec<Lit>,
    /// `FILTER (WHERE ...)`: only rows where this is true are aggregated.
    pub filter: Option<Expr>,
    /// string_agg: the separator and ORDER BY keys (expr, desc, nulls_first)
    pub sep: String,
    pub order: Vec<(Expr, bool, bool)>,
    pub ty: Ty,
}

impl AggCall {
    pub fn new(kind: AggKind, arg: Option<Expr>, ty: Ty) -> AggCall {
        AggCall {
            kind,
            distinct: false,
            arg,
            extra: vec![],
            params: vec![],
            filter: None,
            sep: String::new(),
            order: vec![],
            ty,
        }
    }

    /// The per-row arguments.
    pub fn args(&self) -> impl Iterator<Item = &Expr> {
        self.arg.iter().chain(self.extra.iter())
    }

    /// Every expression the aggregate evaluates per input row.
    pub fn exprs(&self) -> impl Iterator<Item = &Expr> {
        self.args()
            .chain(self.filter.iter())
            .chain(self.order.iter().map(|o| &o.0))
    }

    pub fn map_exprs(mut self, mut f: impl FnMut(Expr) -> Expr) -> AggCall {
        self.arg = self.arg.map(&mut f);
        self.extra = self.extra.into_iter().map(&mut f).collect();
        self.filter = self.filter.map(&mut f);
        self.order = self
            .order
            .into_iter()
            .map(|(e, d, n)| (f(e), d, n))
            .collect();
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WinKind {
    RowNumber,
    Rank,
    DenseRank,
    PercentRank,
    CumeDist,
    /// `param` buckets
    Ntile,
    /// `param` rows back; args: value [, default]
    Lag,
    Lead,
    FirstValue,
    LastValue,
    /// the `param`-th row of the frame
    NthValue,
    Agg(AggKind),
}

/// A frame bound. Offsets count rows (ROWS) or peer groups (GROUPS); a
/// RANGE offset is a value, kept in `Frame::range_off`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bound {
    UnboundedPreceding,
    Preceding(u64),
    CurrentRow,
    Following(u64),
    UnboundedFollowing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Units {
    Rows,
    /// CURRENT ROW includes all peers; offsets are values of the single
    /// ORDER BY key.
    Range,
    /// Offsets count peer groups.
    Groups,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Frame {
    pub units: Units,
    pub start: Bound,
    pub end: Bound,
    /// RANGE offsets of `start` and `end` (non-negative constants: the
    /// key's type, or INTERVAL for dates and timestamps).
    pub range_off: [Option<Lit>; 2],
    /// EXCLUDE: rows of the frame left out (for aggregates and
    /// first/last/nth_value).
    pub exclude: Exclude,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exclude {
    NoOthers,
    CurrentRow,
    /// The current row and its peers.
    Group,
    /// The current row's peers, but not itself.
    Ties,
}

/// SQL's default frame: RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW
/// (the whole partition without ORDER BY, since all rows are peers).
pub const DEFAULT_FRAME: Frame = Frame {
    units: Units::Range,
    start: Bound::UnboundedPreceding,
    end: Bound::CurrentRow,
    range_off: [None, None],
    exclude: Exclude::NoOthers,
};

#[derive(Clone, Debug, PartialEq)]
pub struct WinFunc {
    pub kind: WinKind,
    /// Columns of the window's input.
    pub args: Vec<ColId>,
    pub param: i64,
    /// Constant arguments of a runtime aggregate's state.
    pub params: Vec<Lit>,
    pub frame: Frame,
    pub ty: Ty,
    /// FILTER (WHERE ...) of an aggregate: a BOOLEAN input column.
    pub filter: Option<ColId>,
    /// DISTINCT aggregate.
    pub distinct: bool,
    /// IGNORE NULLS (first/last/nth_value, lag, lead).
    pub ignore_nulls: bool,
    /// An aggregate's own ORDER BY (`string_agg(x, ',' ORDER BY y)`):
    /// input columns, desc, nulls first.
    pub arg_order: Vec<(ColId, bool, bool)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoinKind {
    Inner,
    Left,
    Right,
    Full,
    /// Left rows with at least one match (EXISTS, IN in WHERE).
    Semi,
    /// Left rows without a match (NOT EXISTS).
    Anti,
    /// Every left row plus a non-null BOOLEAN column: whether it has a match.
    Mark(ColId),
    /// LEFT join where a left row may match at most one right row (scalar
    /// subqueries); a second match is a runtime error.
    Single,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetOpKind {
    Intersect,
    Except,
}

#[derive(Clone, Debug)]
pub struct SortKey {
    pub col: ColId,
    pub desc: bool,
    pub nulls_first: bool,
}

#[derive(Clone, Debug)]
pub enum Plan {
    /// Reads a CSV source; `cols` maps source column index -> ColId.
    Scan {
        source: usize,
        cols: Vec<(usize, ColId)>,
    },
    /// Constant rows (`SELECT` without `FROM` is one empty row).
    Values {
        rows: Vec<Vec<Expr>>,
        cols: Vec<ColId>,
    },
    /// `range(start, stop, step)` / `generate_series` (`inclusive`): BIGINT,
    /// or TIMESTAMP with an INTERVAL step. The arguments are constant.
    Range {
        col: ColId,
        args: [Expr; 3],
        inclusive: bool,
    },
    Filter {
        input: Box<Plan>,
        pred: Expr,
    },
    Project {
        input: Box<Plan>,
        exprs: Vec<(ColId, Expr)>,
    },
    /// GROUPING SETS: every input row once per entry of `sets`, as the
    /// input's columns plus `cols`, valued by that entry's expressions.
    Expand {
        input: Box<Plan>,
        cols: Vec<ColId>,
        sets: Vec<Vec<Expr>>,
    },
    /// UNNEST: every input row once per element of the longest of `lists`
    /// (none for NULL or empty lists), as the input's columns plus `cols`:
    /// column i is element k of list i, or NULL past its end.
    Unnest {
        input: Box<Plan>,
        cols: Vec<ColId>,
        lists: Vec<Expr>,
    },
    /// Output: left columns, then right columns. Columns of a side that
    /// can be NULL-extended by an outer join (the right side of LEFT, the
    /// left side of RIGHT, both for FULL) are re-exposed under new, nullable
    /// ids: `remap` holds (new id, original id). `on` refers to original ids.
    Join {
        kind: JoinKind,
        left: Box<Plan>,
        right: Box<Plan>,
        on: Option<Expr>,
        remap: Vec<(ColId, ColId)>,
    },
    /// Output: keys, then aggregates. No keys means one global group.
    Aggregate {
        input: Box<Plan>,
        keys: Vec<(ColId, Expr)>,
        aggs: Vec<(ColId, AggCall)>,
    },
    Sort {
        input: Box<Plan>,
        keys: Vec<SortKey>,
    },
    /// A sort found unnecessary: the input is known to arrive in `keys`
    /// order (e.g. it reads a query ending in ORDER BY). The rows stream
    /// through, and are checked to be in that order.
    Ordered {
        input: Box<Plan>,
        keys: Vec<SortKey>,
    },
    Limit {
        input: Box<Plan>,
        limit: Option<u64>,
        offset: u64,
    },
    Distinct {
        input: Box<Plan>,
    },
    /// UNION ALL; inputs are matched to `cols` by position.
    Union {
        inputs: Vec<Plan>,
        cols: Vec<ColId>,
    },
    /// INTERSECT / EXCEPT [ALL]; both inputs match `cols` by position, and
    /// rows are compared with NULLs equal. Without ALL the output is distinct.
    SetOp {
        op: SetOpKind,
        all: bool,
        left: Box<Plan>,
        right: Box<Plan>,
        cols: Vec<ColId>,
    },
    /// Window functions over one PARTITION BY / ORDER BY specification.
    /// Output: the input columns, then one column per function.
    Window {
        input: Box<Plan>,
        partition: Vec<ColId>,
        order: Vec<SortKey>,
        funcs: Vec<(ColId, WinFunc)>,
    },
    /// Body of WITH RECURSIVE: `base`, then `step` repeatedly until it adds
    /// no rows; inside `step`, references to the CTE read the rows added by
    /// the previous iteration. `distinct` (UNION) drops rows seen before.
    Recursive {
        base: Box<Plan>,
        step: Box<Plan>,
        distinct: bool,
        cols: Vec<ColId>,
    },
    /// Reads common table expression `cte`; `cols` map positionally to its output.
    CteRef {
        cte: usize,
        cols: Vec<ColId>,
    },
}

impl Plan {
    pub fn output(&self) -> Vec<ColId> {
        match self {
            Plan::Scan { cols, .. } => cols.iter().map(|c| c.1).collect(),
            Plan::Values { cols, .. }
            | Plan::Union { cols, .. }
            | Plan::SetOp { cols, .. }
            | Plan::Recursive { cols, .. }
            | Plan::CteRef { cols, .. } => cols.clone(),
            Plan::Window { input, funcs, .. } => {
                let mut o = input.output();
                o.extend(funcs.iter().map(|f| f.0));
                o
            }
            Plan::Filter { input, .. }
            | Plan::Sort { input, .. }
            | Plan::Ordered { input, .. }
            | Plan::Limit { input, .. }
            | Plan::Distinct { input } => input.output(),
            Plan::Project { exprs, .. } => exprs.iter().map(|e| e.0).collect(),
            Plan::Range { col, .. } => vec![*col],
            Plan::Expand { input, cols, .. } | Plan::Unnest { input, cols, .. } => {
                let mut o = input.output();
                o.extend(cols.iter().copied());
                o
            }
            Plan::Join {
                kind: JoinKind::Semi | JoinKind::Anti,
                left,
                ..
            } => left.output(),
            Plan::Join {
                kind: JoinKind::Mark(m),
                left,
                ..
            } => {
                let mut o = left.output();
                o.push(*m);
                o
            }
            Plan::Join {
                left, right, remap, ..
            } => left
                .output()
                .into_iter()
                .chain(right.output())
                .map(|c| remap.iter().find(|m| m.1 == c).map_or(c, |m| m.0))
                .collect(),
            Plan::Aggregate { keys, aggs, .. } => keys
                .iter()
                .map(|k| k.0)
                .chain(aggs.iter().map(|a| a.0))
                .collect(),
        }
    }
}

impl Expr {
    pub fn col(id: ColId, ty: Ty) -> Expr {
        Expr {
            kind: ExprKind::Col(id),
            ty,
        }
    }

    pub fn lit(l: Lit, ty: Ty) -> Expr {
        Expr {
            kind: ExprKind::Lit(l),
            ty,
        }
    }

    /// Collects the columns this expression reads.
    pub fn cols(&self, out: &mut BTreeSet<ColId>) {
        match &self.kind {
            ExprKind::Col(c) => {
                out.insert(*c);
            }
            ExprKind::Lit(_) => {}
            ExprKind::Call(Func::Lambda(_, ps), args) => {
                // The parameters are bound inside the call.
                let mut inner = BTreeSet::new();
                args.iter().for_each(|a| a.cols(&mut inner));
                out.extend(inner.into_iter().filter(|c| !ps.contains(c)));
            }
            ExprKind::Call(_, args) => args.iter().for_each(|a| a.cols(out)),
            ExprKind::Case(whens, els) => {
                for (c, r) in whens {
                    c.cols(out);
                    r.cols(out);
                }
                if let Some(e) = els {
                    e.cols(out);
                }
            }
            ExprKind::Agg(a) => a.exprs().for_each(|e| e.cols(out)),
        }
    }

    pub fn col_set(&self) -> BTreeSet<ColId> {
        let mut s = BTreeSet::new();
        self.cols(&mut s);
        s
    }
}

/// Splits a predicate at AND. Valid where NULL counts as false (ON, WHERE).
pub fn conjuncts(e: Expr, out: &mut Vec<Expr>) {
    match e.kind {
        ExprKind::Call(Func::And, args) => {
            for a in args {
                conjuncts(a, out);
            }
        }
        _ => out.push(e),
    }
}

pub fn conjunction(mut preds: Vec<Expr>) -> Option<Expr> {
    let mut acc = preds.pop()?;
    while let Some(p) = preds.pop() {
        let nullable = p.ty.nullable || acc.ty.nullable;
        acc = Expr {
            kind: ExprKind::Call(Func::And, vec![p, acc]),
            ty: Ty::new(Base::Bool, nullable),
        };
    }
    Some(acc)
}

/// Replaces columns by expressions. Callers make sure every replacement
/// `fits` the column it replaces.
pub fn subst(e: Expr, map: &HashMap<ColId, Expr>) -> Expr {
    let ty = e.ty;
    let kind = match e.kind {
        ExprKind::Col(c) => return map.get(&c).cloned().unwrap_or(Expr { kind: e.kind, ty }),
        ExprKind::Call(f, args) => {
            ExprKind::Call(f, args.into_iter().map(|a| subst(a, map)).collect())
        }
        ExprKind::Case(w, els) => ExprKind::Case(
            w.into_iter()
                .map(|(c, r)| (subst(c, map), subst(r, map)))
                .collect(),
            els.map(|x| Box::new(subst(*x, map))),
        ),
        k => k,
    };
    Expr { kind, ty }
}

/// Calls `f` on every node of a plan tree (not inside CTEs).
pub fn visit_plans(p: &Plan, f: &mut dyn FnMut(&Plan)) {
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
        | Plan::Distinct { input } => visit_plans(input, f),
        Plan::Join { left, right, .. }
        | Plan::SetOp { left, right, .. }
        | Plan::Recursive {
            base: left,
            step: right,
            ..
        } => {
            visit_plans(left, f);
            visit_plans(right, f);
        }
        Plan::Union { inputs, .. } => inputs.iter().for_each(|i| visit_plans(i, f)),
    }
}

/// Calls `f` on every expression in a plan tree (not inside CTEs).
pub fn visit_exprs(p: &Plan, f: &mut dyn FnMut(&Expr)) {
    match p {
        Plan::Scan { .. } | Plan::CteRef { .. } => {}
        Plan::Values { rows, .. } => rows.iter().flatten().for_each(|e| f(e)),
        Plan::Filter { input, pred } => {
            f(pred);
            visit_exprs(input, f);
        }
        Plan::Project { input, exprs } => {
            exprs.iter().for_each(|e| f(&e.1));
            visit_exprs(input, f);
        }
        Plan::Join {
            left, right, on, ..
        } => {
            if let Some(e) = on {
                f(e);
            }
            visit_exprs(left, f);
            visit_exprs(right, f);
        }
        Plan::Aggregate { input, keys, aggs } => {
            keys.iter().for_each(|k| f(&k.1));
            aggs.iter().flat_map(|a| a.1.exprs()).for_each(|e| f(e));
            visit_exprs(input, f);
        }
        Plan::Expand { input, sets, .. } => {
            sets.iter().flatten().for_each(|e| f(e));
            visit_exprs(input, f);
        }
        Plan::Unnest { input, lists, .. } => {
            lists.iter().for_each(|e| f(e));
            visit_exprs(input, f);
        }
        Plan::Range { args, .. } => args.iter().for_each(|e| f(e)),
        Plan::Sort { input, .. }
        | Plan::Ordered { input, .. }
        | Plan::Limit { input, .. }
        | Plan::Window { input, .. }
        | Plan::Distinct { input } => visit_exprs(input, f),
        Plan::Union { inputs, .. } => inputs.iter().for_each(|i| visit_exprs(i, f)),
        Plan::SetOp { left, right, .. }
        | Plan::Recursive {
            base: left,
            step: right,
            ..
        } => {
            visit_exprs(left, f);
            visit_exprs(right, f);
        }
    }
}

/// Whether any expression in the plan reads one of `cols`.
pub fn reads_any(p: &Plan, cols: &BTreeSet<ColId>) -> bool {
    let mut hit = false;
    visit_exprs(p, &mut |e| hit |= !e.col_set().is_disjoint(cols));
    hit
}

pub struct Source {
    /// The files or glob patterns (relative to the project root); the
    /// patterns are expanded when the program runs.
    pub files: Vec<String>,
    pub format: crate::source::Format,
    /// The columns read (with the `filename` column, if any).
    pub schema: Schema,
    /// Per column of `schema`: how the reader finds it.
    pub lookup: Vec<ColLookup>,
    pub csv: crate::source::CsvOpts,
    /// Columns missing from a file are NULL (`union_by_name`).
    pub union_by_name: bool,
    /// The table, for a database.
    pub table: String,
    /// What to read of an Excel workbook.
    pub xlsx: Option<crate::xlsx::Layout>,
    pub json: Option<crate::json::Layout>,
    /// "auto" (by extension), "none", "gzip" or "zstd".
    pub compression: String,
    /// What to read of a PostgreSQL or MySQL database (`files[0]` is the
    /// connection string).
    pub db: Option<crate::postgres::Layout>,
    /// A table its query's script writes (see dml.rs): the file is the one
    /// the script's table `slot` holds when the program reads it.
    pub slot: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ColLookup {
    /// By the file's column name.
    Name(String),
    /// By position (CSV without a header, or with `columns=`).
    Index(usize),
    /// The file's path (`filename=true`).
    FileName,
    /// A Hive partition value: `key=value` in the file's path.
    Hive(String),
}

impl Source {
    /// A display name.
    pub fn path(&self) -> String {
        self.files.join(", ")
    }

    /// Whether the files are only known when the program runs.
    pub fn multi(&self) -> bool {
        if matches!(
            self.format,
            crate::source::Format::Postgres
                | crate::source::Format::Mysql
                | crate::source::Format::DuckDb
        ) {
            return false;
        }
        self.files.len() > 1
            || self
                .files
                .iter()
                .any(|f| crate::source::has_glob(f) || crate::source::has_remote_glob(f))
    }
}

/// A bound and planned query.
pub struct Program {
    pub cols: Vec<ColInfo>,
    pub sources: Vec<Source>,
    pub ctes: Vec<Plan>,
    pub root: Plan,
    /// Output column names; types and ids are `root.output()`.
    pub names: Vec<String>,
    /// The program writes a table of a script (see dml.rs).
    pub write: Option<WriteOut>,
}

/// How a script's statement writes its table: the output's last column is a
/// BOOLEAN flag, not written, that marks the rows the statement affected.
#[derive(Clone, Debug)]
pub struct WriteOut {
    /// DELETE: flagged rows are left out (the others are kept).
    pub skip_flagged: bool,
    /// Per written column: whether it may hold NULL (no NOT NULL constraint).
    pub nullable: Vec<bool>,
}

impl Program {
    pub fn ty(&self, c: ColId) -> Ty {
        self.cols[c].ty
    }

    pub fn schema(&self) -> Schema {
        let out = self.root.output();
        let order = self
            .ordering(&self.root)
            .iter()
            .map_while(|k| {
                Some(crate::types::OrderCol {
                    col: out.iter().position(|c| *c == k.col)?,
                    desc: k.desc,
                    nulls_first: k.nulls_first,
                })
            })
            .collect();
        Schema {
            cols: self
                .names
                .iter()
                .zip(out)
                .map(|(n, c)| crate::types::Col {
                    name: n.clone(),
                    ty: self.ty(c),
                })
                .collect(),
            order,
        }
    }

    /// For a window over `input`: the input's known order if it is already
    /// sorted by `partition` (ascending, NULLs last: the order partitions
    /// are laid out in anyway) and then by `order`: the prefix of that order
    /// covering both. Then no partitioning or sorting is needed.
    pub fn window_presorted(
        &self,
        input: &Plan,
        partition: &[ColId],
        order: &[SortKey],
    ) -> Option<Vec<SortKey>> {
        let have = self.ordering(input);
        let (np, n) = (partition.len(), partition.len() + order.len());
        if n == 0 || have.len() < n {
            return None;
        }
        let ok = partition
            .iter()
            .zip(&have[..np])
            .all(|(c, h)| *c == h.col && !h.desc && (!h.nulls_first || !self.ty(*c).nullable))
            && order.iter().zip(&have[np..n]).all(|(k, h)| {
                k.col == h.col
                    && k.desc == h.desc
                    && (k.nulls_first == h.nulls_first || !self.ty(k.col).nullable)
            });
        ok.then(|| have[..n].to_vec())
    }

    /// The order a plan's rows are known to come out in, most significant
    /// key first (empty if unknown). Every operator here emits its rows in
    /// input order, also when it runs in parallel (parts are merged in
    /// order), and hash joins stream their left (probe) side.
    pub fn ordering(&self, p: &Plan) -> Vec<SortKey> {
        match p {
            Plan::Scan { source, cols } => self.sources[*source]
                .schema
                .order
                .iter()
                .map_while(|o| {
                    let c = cols.iter().find(|(i, _)| *i == o.col)?.1;
                    Some(SortKey {
                        col: c,
                        desc: o.desc,
                        nulls_first: o.nulls_first,
                    })
                })
                .collect(),
            Plan::CteRef { cte, cols } => {
                let Some(c) = self.ctes.get(*cte) else {
                    return vec![];
                };
                let out = c.output();
                self.ordering(c)
                    .into_iter()
                    .map_while(|k| {
                        let i = out.iter().position(|o| *o == k.col)?;
                        Some(SortKey {
                            col: *cols.get(i)?,
                            ..k
                        })
                    })
                    .collect()
            }
            Plan::Sort { keys, .. } | Plan::Ordered { keys, .. } => keys.clone(),
            Plan::Filter { input, .. } | Plan::Limit { input, .. } | Plan::Distinct { input } => {
                self.ordering(input)
            }
            Plan::Project { input, exprs } => self
                .ordering(input)
                .into_iter()
                .map_while(|k| {
                    let (c, _) = exprs
                        .iter()
                        .find(|(_, e)| matches!(e.kind, ExprKind::Col(x) if x == k.col))?;
                    Some(SortKey { col: *c, ..k })
                })
                .collect(),
            Plan::Join {
                kind:
                    JoinKind::Inner
                    | JoinKind::Left
                    | JoinKind::Semi
                    | JoinKind::Anti
                    | JoinKind::Mark(_)
                    | JoinKind::Single,
                left,
                ..
            } => self.ordering(left),
            // Groups come out in the order first seen: input order on the
            // longest prefix of keys that are all grouping columns.
            Plan::Aggregate { input, keys, .. } if !keys.is_empty() => self
                .ordering(input)
                .into_iter()
                .map_while(|k| {
                    let (c, _) = keys
                        .iter()
                        .find(|(_, e)| matches!(e.kind, ExprKind::Col(x) if x == k.col))?;
                    Some(SortKey { col: *c, ..k })
                })
                .collect(),
            _ => vec![],
        }
    }

    // ----------------------------------------------------------- EXPLAIN

    pub fn explain(&self) -> String {
        let mut s = String::new();
        // CTEs that were inlined are no longer referenced.
        let mut live = BTreeSet::new();
        visit_plans(&self.root, &mut |p| {
            if let Plan::CteRef { cte, .. } = p {
                live.insert(*cte);
            }
        });
        for c in &self.ctes {
            visit_plans(c, &mut |p| {
                if let Plan::CteRef { cte, .. } = p {
                    live.insert(*cte);
                }
            });
        }
        for (i, c) in self.ctes.iter().enumerate() {
            if !live.contains(&i) {
                continue;
            }
            let _ = writeln!(s, "CTE {i}:");
            self.explain_plan(c, 1, &mut s);
        }
        self.explain_plan(&self.root, 0, &mut s);
        s
    }

    fn c(&self, id: ColId) -> String {
        format!("{}#{id}", self.cols[id].name)
    }

    pub fn show_expr(&self, e: &Expr) -> String {
        match &e.kind {
            ExprKind::Col(c) => self.c(*c),
            ExprKind::Lit(Lit::Text(t)) => format!("'{t}'"),
            ExprKind::Lit(l) => match l {
                Lit::Int(i) => i.to_string(),
                Lit::Float(f) => format!("{f:?}"),
                Lit::Bool(b) => b.to_string(),
                Lit::Date(d) => format!("DATE {d}"),
                Lit::Timestamp(t) => format!("TIMESTAMP {t}"),
                Lit::Time(t) => format!("TIME {t}"),
                Lit::Interval(m, d, u) => format!("INTERVAL ({m}, {d}, {u})"),
                Lit::Decimal(v) => format!("{v}::{}", e.ty.base.sql_name()),
                _ => "NULL".into(),
            },
            ExprKind::Call(f, args) => {
                let a: Vec<String> = args.iter().map(|a| self.show_expr(a)).collect();
                format!("{f:?}({})", a.join(", "))
            }
            ExprKind::Case(w, e) => {
                let mut s = "CASE".to_string();
                for (c, r) in w {
                    s += &format!(" WHEN {} THEN {}", self.show_expr(c), self.show_expr(r));
                }
                if let Some(e) = e {
                    s += &format!(" ELSE {}", self.show_expr(e));
                }
                s + " END"
            }
            ExprKind::Agg(a) => self.show_agg(a),
        }
    }

    fn show_agg(&self, a: &AggCall) -> String {
        let args: Vec<String> = a.args().map(|e| self.show_expr(e)).collect();
        let arg = if args.is_empty() {
            "*".into()
        } else {
            args.join(", ")
        };
        let kind = match a.kind {
            AggKind::Rt(n) => n.to_string(),
            k => format!("{k:?}"),
        };
        let filter = a.filter.as_ref().map_or(String::new(), |f| {
            format!(" FILTER ({})", self.show_expr(f))
        });
        format!(
            "{kind}({}{arg}){filter}",
            if a.distinct { "DISTINCT " } else { "" }
        )
    }

    fn explain_plan(&self, p: &Plan, depth: usize, s: &mut String) {
        let pad = "  ".repeat(depth);
        let cols = |ids: &[ColId]| {
            ids.iter()
                .map(|c| self.c(*c))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let line = match p {
            Plan::Scan { source, cols: c } => format!(
                "Scan {} [{}]",
                self.sources[*source].path(),
                cols(&c.iter().map(|x| x.1).collect::<Vec<_>>())
            ),
            Plan::Values { rows, cols: c } => format!("Values {} row(s) [{}]", rows.len(), cols(c)),
            Plan::Filter { pred, .. } => format!("Filter {}", self.show_expr(pred)),
            Plan::Project { exprs, .. } => format!(
                "Project {}",
                exprs
                    .iter()
                    .map(|(c, e)| format!("{} := {}", self.c(*c), self.show_expr(e)))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Plan::Join { kind, on, .. } => format!(
                "Join {kind:?}{}",
                on.as_ref()
                    .map_or(String::new(), |e| format!(" ON {}", self.show_expr(e)))
            ),
            Plan::Range {
                col,
                args,
                inclusive,
            } => format!(
                "{} {} := ({})",
                if *inclusive {
                    "GenerateSeries"
                } else {
                    "Range"
                },
                self.c(*col),
                args.iter()
                    .map(|e| self.show_expr(e))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Plan::Unnest { cols, lists, .. } => format!(
                "Unnest [{}] lists=[{}]",
                cols.iter()
                    .map(|c| self.c(*c))
                    .collect::<Vec<_>>()
                    .join(", "),
                lists
                    .iter()
                    .map(|e| self.show_expr(e))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Plan::Expand { cols, sets, .. } => format!(
                "Expand [{}] sets=[{}]",
                cols.iter()
                    .map(|c| self.c(*c))
                    .collect::<Vec<_>>()
                    .join(", "),
                sets.iter()
                    .map(|s| format!(
                        "({})",
                        s.iter()
                            .map(|e| self.show_expr(e))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Plan::Aggregate { keys, aggs, .. } => format!(
                "Aggregate keys=[{}] aggs=[{}]",
                keys.iter()
                    .map(|(c, e)| format!("{} := {}", self.c(*c), self.show_expr(e)))
                    .collect::<Vec<_>>()
                    .join(", "),
                aggs.iter()
                    .map(|(c, a)| format!("{} := {}", self.c(*c), self.show_agg(a)))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Plan::Ordered { keys, .. } => format!(
                "Ordered (sort skipped) {}",
                keys.iter()
                    .map(|k| format!(
                        "{}{}{}",
                        self.c(k.col),
                        if k.desc { " DESC" } else { "" },
                        if k.nulls_first { " NULLS FIRST" } else { "" }
                    ))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Plan::Sort { keys, .. } => format!(
                "Sort {}",
                keys.iter()
                    .map(|k| format!(
                        "{}{}{}",
                        self.c(k.col),
                        if k.desc { " DESC" } else { "" },
                        if k.nulls_first { " NULLS FIRST" } else { "" }
                    ))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Plan::Limit { limit, offset, .. } => format!("Limit {limit:?} offset {offset}"),
            Plan::Distinct { .. } => "Distinct".into(),
            Plan::Union { cols: c, .. } => format!("UnionAll [{}]", cols(c)),
            Plan::SetOp {
                op, all, cols: c, ..
            } => format!("{op:?}{} [{}]", if *all { "All" } else { "" }, cols(c)),
            Plan::CteRef { cte, cols: c } => format!("CteRef {cte} [{}]", cols(c)),
            Plan::Window {
                input,
                partition,
                order,
                funcs,
            } => format!(
                "Window{} partition=[{}] order=[{}] [{}]",
                if self.window_presorted(input, partition, order).is_some() {
                    " (input presorted)"
                } else {
                    ""
                },
                cols(partition),
                order
                    .iter()
                    .map(|k| format!("{}{}", self.c(k.col), if k.desc { " DESC" } else { "" }))
                    .collect::<Vec<_>>()
                    .join(", "),
                funcs
                    .iter()
                    .map(|(c, f)| format!(
                        "{} := {:?}({}){}",
                        self.c(*c),
                        f.kind,
                        cols(&f.args),
                        if matches!(
                            f.kind,
                            WinKind::Agg(_)
                                | WinKind::FirstValue
                                | WinKind::LastValue
                                | WinKind::NthValue
                        ) {
                            format!(
                                " {:?} {:?}..{:?}{}{}{}",
                                f.frame.units,
                                f.frame.start,
                                f.frame.end,
                                match &f.frame.range_off {
                                    [None, None] => String::new(),
                                    o => format!(" offsets={o:?}"),
                                },
                                if f.distinct { " DISTINCT" } else { "" },
                                if f.ignore_nulls { " IGNORE NULLS" } else { "" },
                            )
                        } else {
                            String::new()
                        }
                    ))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Plan::Recursive {
                distinct, cols: c, ..
            } => {
                format!(
                    "Recursive{} [{}]",
                    if *distinct { " distinct" } else { "" },
                    cols(c)
                )
            }
        };
        let _ = writeln!(s, "{pad}{line}");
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
            | Plan::Distinct { input } => self.explain_plan(input, depth + 1, s),
            Plan::Join { left, right, .. }
            | Plan::SetOp { left, right, .. }
            | Plan::Recursive {
                base: left,
                step: right,
                ..
            } => {
                self.explain_plan(left, depth + 1, s);
                self.explain_plan(right, depth + 1, s);
            }
            Plan::Union { inputs, .. } => inputs
                .iter()
                .for_each(|i| self.explain_plan(i, depth + 1, s)),
        }
    }
}
