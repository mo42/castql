//! Binder: resolves names and types in the sqlparser AST and builds the
//! logical plan.

use crate::functions::{self as fns, type_err};
use crate::ir::*;
use crate::project::{lookup, table_ref, TableRef};
use crate::source::{CsvOpts, Format, Location, ReadSpec, SourceRef};
use crate::types::*;
use sqlparser::ast::{
    self, BinaryOperator, CastKind, DuplicateTreatment, FunctionArg, FunctionArgExpr,
    FunctionArguments, GroupByExpr, JoinConstraint, JoinOperator, ObjectName, OrderByExpr, Query,
    Select, SelectItem, SetExpr, SetOperator, SetQuantifier, TableFactor, TableWithJoins,
    UnaryOperator, Value, WildcardAdditionalOptions,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

type R<T> = Result<T, String>;

/// What a query can reference besides its own CTEs.
pub struct Catalog<'a> {
    pub root: &'a Path,
    /// Output schemas of already compiled queries.
    pub models: &'a BTreeMap<String, Schema>,
    /// Seed name -> CSV path relative to the root.
    pub seeds: &'a BTreeMap<String, PathBuf>,
    /// Directory (relative to the root) where query outputs are materialized.
    pub out_dir: &'a str,
    /// Queries whose output is not `out_dir/<name>.parquet` (external
    /// locations; an incremental model's previous output): path and format.
    pub model_files: &'a BTreeMap<String, (String, Format)>,
    /// Queries inlined into their readers (views and ephemeral models):
    /// bound in place, as if a subquery.
    pub inline: &'a BTreeMap<String, Box<sqlparser::ast::Query>>,
    /// Databases the query attaches (`ATTACH … AS name`).
    pub attach: &'a [crate::source::Attach],
    /// Tables that scripts write (see dml.rs), by `project::table_key`.
    pub tables: &'a BTreeMap<String, TableInfo>,
}

/// A table a script writes: its file, format and columns.
#[derive(Clone, Debug)]
pub struct TableInfo {
    /// The name in messages: as written in the SQL.
    pub name: String,
    pub path: String,
    pub format: Format,
    /// Columns; a NOT NULL constraint makes a column non-nullable.
    pub schema: Schema,
    /// Constant DEFAULT expressions per column (only while the script that
    /// creates the table runs: files keep no defaults).
    pub defaults: Vec<Option<ast::Expr>>,
    /// In the writing query's own script: the script's table slot (the file
    /// is chosen when the program runs).
    pub slot: Option<usize>,
}

pub fn bind(query: &Query, cat: &Catalog) -> R<Program> {
    let mut b = Binder::new(cat);
    let mut rel = b.query(query)?;
    rel.names = dedup_names(rel.names);
    Ok(Program {
        cols: b.cols,
        sources: b.sources,
        ctes: b.ctes.into_iter().map(|c| c.0).collect(),
        root: rel.plan,
        names: rel.names,
        write: None,
    })
}

/// As in CREATE TABLE / VIEW: duplicate names get a suffix.
fn dedup_names(names: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for n in names {
        let taken = |c: &str| out.iter().any(|m| m.eq_ignore_ascii_case(c));
        let mut name = n.clone();
        let mut k = 1;
        while taken(&name) {
            name = format!("{n}_{k}");
            k += 1;
        }
        out.push(name);
    }
    out
}

impl<'a> Binder<'a> {
    fn new(cat: &'a Catalog<'a>) -> Self {
        Binder {
            cat,
            cols: vec![],
            sources: vec![],
            ctes: vec![],
            cte_scope: vec![],
            inlining: vec![],
            schema_cache: HashMap::new(),
            fetched: HashMap::new(),
            lambda_params: vec![],
            untyped: HashSet::new(),
            outer: vec![],
            free: vec![],
            pending: vec![],
            subq_cols: HashSet::new(),
            pre_agg: vec![],
            pre_agg_cols: HashSet::new(),
            windows: vec![],
            win_ok: false,
            named_windows: vec![],
            grouping: None,
            domain_insts: vec![],
        }
    }
}

/// A bound relation: a plan plus the names of its output columns.
struct Rel {
    plan: Plan,
    names: Vec<String>,
}

#[derive(Clone)]
struct Entry {
    alias: String,
    cols: Vec<(String, ColId)>,
    /// Columns merged away by `JOIN ... USING`.
    hidden: BTreeSet<ColId>,
}

#[derive(Clone, Default)]
struct Scope {
    entries: Vec<Entry>,
}

#[derive(Clone, Copy)]
enum AggMode {
    Forbidden(&'static str),
    Allowed { global: bool },
}

/// Context for binding an expression.
#[derive(Clone, Copy)]
struct Cx<'s> {
    scope: &'s Scope,
    agg: AggMode,
    /// SELECT-list aliases usable as a fallback (allowed in
    /// WHERE, GROUP BY and HAVING).
    aliases: &'s [(String, &'s ast::Expr)],
}

enum Item<'q> {
    /// Borrowed from the query, or built (`COLUMNS(...)`, `* REPLACE`).
    Expr(std::borrow::Cow<'q, ast::Expr>),
    Col(ColId),
}

struct Binder<'a> {
    cat: &'a Catalog<'a>,
    cols: Vec<ColInfo>,
    sources: Vec<Source>,
    ctes: Vec<(Plan, Vec<String>)>,
    cte_scope: Vec<Vec<(String, usize)>>,
    /// The inlined models being bound (see `Catalog::inline`).
    inlining: Vec<String>,
    schema_cache: HashMap<(PathBuf, Format, CsvOpts, String), Schema>,
    /// Remote files downloaded for schema inference.
    fetched: HashMap<String, PathBuf>,
    /// Parameters of the lambdas being bound (innermost last).
    lambda_params: Vec<(String, ColId)>,
    /// Columns holding an untyped NULL (`SELECT NULL AS v`). They are stored
    /// as nullable VARCHAR, but UNION gives them the other side's type.
    untyped: HashSet<ColId>,
    /// Scopes of the queries enclosing the subquery being bound.
    outer: Vec<Scope>,
    /// Outer columns referenced by each subquery level (parallel to `outer`).
    free: Vec<BTreeSet<ColId>>,
    /// Joins that subqueries in the expressions being bound add to the plan.
    pending: Vec<Pending>,
    /// Columns produced by those joins; valid after aggregation too.
    subq_cols: HashSet<ColId>,
    /// Joins for subqueries in aggregate arguments, and their columns.
    pre_agg: Vec<Pending>,
    pre_agg_cols: HashSet<ColId>,
    /// Window functions in the expressions being bound.
    windows: Vec<PendingWin>,
    /// Whether window functions are allowed in the current clause.
    win_ok: bool,
    /// `WINDOW name AS (...)` definitions of the current SELECT.
    named_windows: Vec<(String, ast::WindowSpec)>,
    /// The grouping of the current SELECT, for `grouping()`.
    grouping: Option<Grouping>,
    /// Per domain placeholder (see `unnest`): the domain columns of the
    /// subquery result it belongs to.
    domain_insts: Vec<Vec<ColId>>,
}

mod unnest;

/// The GROUP BY of a SELECT: its key expressions and grouping sets.
#[derive(Clone)]
struct Grouping {
    keys: Vec<Expr>,
    /// The keys (indices) of each grouping set.
    sets: Vec<BTreeSet<usize>>,
    /// The number of the grouping set of a row.
    gid: Expr,
    /// For grouping sets: the keys, NULL where a set leaves them out.
    expanded: Vec<Expr>,
}

/// A window function call, before its arguments are projected to columns.
struct PendingWin {
    result: ColId,
    kind: WinKind,
    args: Vec<Expr>,
    param: i64,
    params: Vec<Lit>,
    frame: Frame,
    filter: Option<Expr>,
    distinct: bool,
    ignore_nulls: bool,
    partition: Vec<Expr>,
    order: Vec<(Expr, bool, bool)>,
    arg_order: Vec<(Expr, bool, bool)>,
}

/// A join a subquery expression adds to the enclosing query's plan.
struct Pending {
    kind: JoinKind,
    right: Plan,
    on: Option<Expr>,
    remap: Vec<(ColId, ColId)>,
}

impl Pending {
    /// Columns the join adds to the left side's output.
    fn right_cols(&self) -> Vec<ColId> {
        match self.kind {
            JoinKind::Mark(m) => vec![m],
            JoinKind::Semi | JoinKind::Anti => vec![],
            _ => self.remap.iter().map(|r| r.0).collect(),
        }
    }
}

/// Whether text reads as a BLOB: ASCII, with `\xHH` escapes.
fn blob_syntax(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            0x80.. => return false,
            b'\\' => {
                if b.get(i + 1) != Some(&b'x')
                    || !b.get(i + 2).is_some_and(|c| c.is_ascii_hexdigit())
                    || !b.get(i + 3).is_some_and(|c| c.is_ascii_hexdigit())
                {
                    return false;
                }
                i += 4;
            }
            _ => i += 1,
        }
    }
    true
}

/// Whether text reads as TIME WITH TIME ZONE: `[date ]time[ ]offset`, with
/// the offset `Z` or `±HH[[:]MM[[:]SS]]` (at most 15:59:59), or none.
fn timetz_syntax(s: &str) -> bool {
    let mut s = s.trim();
    let b = s.as_bytes();
    if b.len() > 10 && b[4] == b'-' && b[7] == b'-' && (b[10] == b' ' || b[10] == b'T') {
        s = s[11..].trim();
    }
    let i = s
        .find(|c: char| !(c.is_ascii_digit() || c == ':' || c == '.'))
        .unwrap_or(s.len());
    let t = Expr::lit(Lit::Text(s[..i].to_string()), Ty::non_null(Base::Text));
    if !matches!(fns::cast(t, Base::Time).kind, ExprKind::Lit(_)) {
        return false;
    }
    let z = s[i..].trim();
    if z.is_empty() || z.eq_ignore_ascii_case("z") {
        return true;
    }
    let Some(rest) = z.strip_prefix(['+', '-']) else {
        return false;
    };
    let mut parts = vec![];
    let mut r = rest;
    while !r.is_empty() && parts.len() < 3 {
        if !parts.is_empty() {
            r = r.strip_prefix(':').unwrap_or(r);
        }
        let d = r.get(..2).filter(|d| d.bytes().all(|c| c.is_ascii_digit()));
        let Some(d) = d else { return false };
        parts.push(d.parse::<u32>().unwrap());
        r = &r[2..];
    }
    r.is_empty()
        && !parts.is_empty()
        && parts[0] <= 15
        && parts.get(1).is_none_or(|m| *m <= 59)
        && parts.get(2).is_none_or(|s| *s <= 59)
}

/// A non-NULL value of a type (a placeholder), if it has a simple one.
fn zero_lit(b: Base) -> Option<Expr> {
    let l = match b {
        Base::Int(_) => Lit::Int(0),
        Base::Decimal(..) => Lit::Decimal(0),
        Base::Float => Lit::Float(0.0),
        Base::Text | Base::Json | Base::Blob => Lit::Text(String::new()),
        Base::Bool => Lit::Bool(false),
        Base::Date => Lit::Date(0),
        Base::Timestamp | Base::TimestampTz => Lit::Timestamp(0),
        Base::Time => Lit::Time(0),
        Base::Interval => Lit::Interval(0, 0, 0),
        _ => return None,
    };
    Some(Expr::lit(l, Ty::non_null(b)))
}

/// `plan` with a row number (any order) in column `id`.
fn number_rows(plan: Plan, id: ColId) -> Plan {
    Plan::Window {
        input: Box::new(plan),
        partition: vec![],
        order: vec![],
        funcs: vec![(
            id,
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
    }
}

fn bool_lit(b: bool) -> Expr {
    Expr::lit(Lit::Bool(b), Ty::non_null(Base::Bool))
}

/// Strips what does not affect a subquery's result as an expression (ORDER
/// BY, and DISTINCT for EXISTS / IN) and splits off its select list, whose
/// expressions may reference outer columns. Returns the remaining relation
/// and the select-list expressions over it (None if it cannot be split, e.g.
/// under LIMIT).
fn peel(plan: Plan, keep_distinct: bool) -> (Plan, Option<Vec<Expr>>) {
    let mut p = plan;
    let core = loop {
        p = match p {
            // Re-projection that drops hidden sort keys.
            Plan::Project { input, exprs }
                if exprs.iter().all(|(c, e)| e.kind == ExprKind::Col(*c)) =>
            {
                *input
            }
            Plan::Sort { input, .. } => *input,
            Plan::Distinct { input } if !keep_distinct => *input,
            other => break other,
        };
    };
    match core {
        Plan::Project { input, exprs } => (*input, Some(exprs.into_iter().map(|e| e.1).collect())),
        other => (other, None),
    }
}

fn split_and<'e>(e: &'e ast::Expr, out: &mut Vec<&'e ast::Expr>) {
    match e {
        ast::Expr::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } => {
            split_and(left, out);
            split_and(right, out);
        }
        ast::Expr::Nested(x) => split_and(x, out),
        _ => out.push(e),
    }
}

/// A constant option value of a table function.
#[derive(Debug)]
enum OptVal {
    Str(String),
    Bool(bool),
    Int(i64),
    List(Vec<OptVal>),
    Dict(Vec<(String, OptVal)>),
}

fn opt_val(e: &ast::Expr) -> R<OptVal> {
    Ok(match e {
        ast::Expr::Value(v) => match &v.value {
            Value::SingleQuotedString(s) | Value::DoubleQuotedString(s) => OptVal::Str(s.clone()),
            Value::Boolean(b) => OptVal::Bool(*b),
            Value::Number(n, _) => OptVal::Int(
                n.parse()
                    .map_err(|_| format!("expected an integer, got {n}"))?,
            ),
            other => return Err(format!("unsupported option value {other}")),
        },
        ast::Expr::Array(a) => OptVal::List(a.elem.iter().map(opt_val).collect::<R<_>>()?),
        ast::Expr::Dictionary(fields) => OptVal::Dict(
            fields
                .iter()
                .map(|f| Ok((f.key.value.clone(), opt_val(&f.value)?)))
                .collect::<R<_>>()?,
        ),
        ast::Expr::Nested(x) => opt_val(x)?,
        other => return Err(format!("option values must be constants, got {other}")),
    })
}

/// The arguments of `read_csv(...)` / `read_parquet(...)`: a path, glob or
/// list of them, and named options.
fn read_args(fname: &str, format: Format, args: &[FunctionArg]) -> R<ReadSpec> {
    let mut spec = ReadSpec {
        format: Some(format),
        ..Default::default()
    };
    let strs = |v: OptVal, what: &str| -> R<Vec<String>> {
        match v {
            OptVal::Str(s) => Ok(vec![s]),
            OptVal::List(l) => l
                .into_iter()
                .map(|x| match x {
                    OptVal::Str(s) => Ok(s),
                    _ => Err(format!("{what} must be strings")),
                })
                .collect(),
            _ => Err(format!("{what} must be a string or a list of strings")),
        }
    };
    let byte = |v: OptVal, what: &str| -> R<Option<u8>> {
        match v {
            OptVal::Str(s) if s.is_empty() => Ok(None),
            OptVal::Str(s) if s == "\\t" => Ok(Some(b'\t')),
            OptVal::Str(s) if s.len() == 1 => Ok(Some(s.as_bytes()[0])),
            _ => Err(format!("{what} must be one character")),
        }
    };
    let boolean = |v: OptVal, what: &str| -> R<bool> {
        match v {
            OptVal::Bool(b) => Ok(b),
            OptVal::Int(i) => Ok(i != 0),
            _ => Err(format!("{what} must be true or false")),
        }
    };
    let ty = |v: OptVal| -> R<Base> {
        match v {
            OptVal::Str(s) => fns::type_base(&s),
            _ => Err("types must be type names".into()),
        }
    };
    let mut first = true;
    for a in args {
        let (name, e) = match a {
            FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) if first => {
                first = false;
                spec.patterns = strs(opt_val(e)?, "the file")?;
                continue;
            }
            FunctionArg::Unnamed(FunctionArgExpr::Expr(e))
                if format == Format::Sqlite && spec.table.is_empty() =>
            {
                spec.table = match opt_val(e)? {
                    OptVal::Str(s) => s,
                    _ => return Err("the table must be a string".into()),
                };
                continue;
            }
            FunctionArg::Named {
                name,
                arg: FunctionArgExpr::Expr(e),
                ..
            } => (name.value.to_ascii_lowercase(), e),
            FunctionArg::ExprNamed {
                name: ast::Expr::Identifier(name),
                arg: FunctionArgExpr::Expr(e),
                ..
            } => (name.value.to_ascii_lowercase(), e),
            _ => return Err(format!("{fname} takes a file and named options")),
        };
        let v = opt_val(e)?;
        let csv_only = |n: &str| -> R<()> {
            if format == Format::Csv {
                Ok(())
            } else {
                Err(format!("option `{n}` is for read_csv"))
            }
        };
        match name.as_str() {
            "filename" => {
                spec.filename = match v {
                    OptVal::Str(s) => Some(s),
                    v => boolean(v, "filename")?.then(|| "filename".to_string()),
                }
            }
            "union_by_name" => spec.union_by_name = boolean(v, &name)?,
            "sheet" | "range" if format == Format::Xlsx => {
                let OptVal::Str(s) = v else {
                    return Err(format!("{name} must be a string"));
                };
                if name == "sheet" {
                    spec.xlsx.sheet = Some(s);
                } else {
                    spec.xlsx.range = Some(s);
                }
            }
            "header" if format == Format::Xlsx => spec.xlsx.header = Some(boolean(v, &name)?),
            "stop_at_empty" if format == Format::Xlsx => {
                spec.xlsx.stop_at_empty = Some(boolean(v, &name)?)
            }
            "all_varchar" if format == Format::Xlsx => spec.all_varchar = boolean(v, &name)?,
            "hive_partitioning" => spec.hive = Some(boolean(v, &name)?),
            "hive_types_autocast" => spec.hive_no_autocast = !boolean(v, &name)?,
            "hive_types" => {
                let OptVal::Dict(d) = v else {
                    return Err("hive_types must be a struct {'key': 'TYPE', ...}".into());
                };
                spec.hive_types = d
                    .into_iter()
                    .map(|(k, t)| Ok((k, ty(t)?)))
                    .collect::<R<_>>()?;
            }
            "auto_detect" | "binary_as_string" | "normalize_names" | "ignore_errors"
            | "parallel" => {
                let on = boolean(v, &name)?;
                let default_on = matches!(
                    name.as_str(),
                    "auto_detect" | "binary_as_string" | "parallel"
                );
                if on != default_on {
                    return Err(format!("option `{name}={on}` is not supported yet"));
                }
            }
            "sample_size" | "new_line" | "max_line_size" | "buffer_size" => {}
            "compression" => match v {
                OptVal::Str(s) => {
                    let s = s.to_ascii_lowercase();
                    spec.compression = match s.as_str() {
                        "auto" | "none" | "gzip" | "zstd" => s,
                        "uncompressed" => "none".into(),
                        _ => {
                            return Err(format!(
                                "unsupported compression '{s}' (auto, none, gzip, zstd)"
                            ))
                        }
                    };
                }
                _ => return Err("compression must be a string".into()),
            },
            "delim" | "sep" | "delimiter" => {
                csv_only(&name)?;
                spec.csv.delim = byte(v, &name)?;
            }
            "quote" => {
                csv_only(&name)?;
                spec.csv.quote = byte(v, &name)?.unwrap_or(0);
            }
            "escape" => {
                csv_only(&name)?;
                spec.csv.escape = byte(v, &name)?.unwrap_or(0);
            }
            "comment" => {
                csv_only(&name)?;
                spec.csv.comment = byte(v, &name)?;
            }
            "header" => {
                csv_only(&name)?;
                spec.csv.header = boolean(v, &name)?;
            }
            "skip" => {
                csv_only(&name)?;
                spec.csv.skip = match v {
                    OptVal::Int(i) if i >= 0 => i as usize,
                    _ => return Err("skip must be a non-negative integer".into()),
                };
            }
            "nullstr" | "null" => {
                csv_only(&name)?;
                spec.csv.nullstr = strs(v, &name)?;
            }
            "names" | "column_names" => {
                csv_only(&name)?;
                spec.names = strs(v, &name)?;
            }
            "all_varchar" => {
                csv_only(&name)?;
                spec.all_varchar = boolean(v, &name)?;
            }
            "types" | "dtypes" | "column_types" => {
                csv_only(&name)?;
                spec.types = match v {
                    OptVal::Dict(d) => d
                        .into_iter()
                        .map(|(k, t)| Ok((Some(k), ty(t)?)))
                        .collect::<R<_>>()?,
                    OptVal::List(l) => l
                        .into_iter()
                        .map(|t| Ok((None, ty(t)?)))
                        .collect::<R<_>>()?,
                    _ => return Err(format!("{name} must be a struct or a list of types")),
                };
            }
            "format" if format == Format::Json => {
                spec.json.array = match v {
                    OptVal::Str(s) => match s.to_ascii_lowercase().as_str() {
                        "auto" => None,
                        "array" => Some(true),
                        "newline_delimited" | "nd" | "unstructured" => Some(false),
                        _ => return Err(format!("unknown JSON format '{s}' (auto, array, newline_delimited, unstructured)")),
                    },
                    _ => return Err("format must be a string".into()),
                };
            }
            "records" if format == Format::Json => {
                spec.json.records = match v {
                    OptVal::Str(s) if s.eq_ignore_ascii_case("auto") => None,
                    OptVal::Str(s) if s.eq_ignore_ascii_case("true") => Some(true),
                    OptVal::Str(s) if s.eq_ignore_ascii_case("false") => Some(false),
                    v => Some(boolean(v, &name)?),
                };
            }
            "dateformat" | "date_format" | "timestampformat" | "timestamp_format"
                if format == Format::Json =>
            {
                let OptVal::Str(s) = v else {
                    return Err(format!("{name} must be a string"));
                };
                if name.starts_with("date") {
                    spec.json.dateformat = Some(s);
                } else {
                    spec.json.timestampformat = Some(s);
                }
            }
            "maximum_depth"
            | "field_appearance_threshold"
            | "maximum_object_size"
            | "map_inference_threshold"
            | "maximum_sample_files"
                if format == Format::Json => {}
            "columns" => {
                if format != Format::Json {
                    csv_only(&name)?;
                }
                let OptVal::Dict(d) = v else {
                    return Err("columns must be a struct {'name': 'TYPE', ...}".into());
                };
                spec.columns = Some(
                    d.into_iter()
                        .map(|(k, t)| Ok((k, ty(t)?)))
                        .collect::<R<_>>()?,
                );
            }
            _ => return Err(format!("unsupported option `{name}` of {fname}")),
        }
    }
    if spec.patterns.is_empty() {
        return Err(format!("{fname} needs a file path"));
    }
    if fname.starts_with("read_ndjson") && spec.json.array.is_none() {
        spec.json.array = Some(false);
    }
    if format == Format::Sqlite && spec.table.is_empty() {
        return Err(format!("{fname} needs a database file and a table name"));
    }
    Ok(spec)
}

fn lambda_kind(name: &str) -> Option<LambdaKind> {
    Some(match name {
        "list_transform" | "array_transform" | "apply" | "list_apply" | "array_apply" => {
            LambdaKind::Transform
        }
        "list_filter" | "array_filter" | "filter" => LambdaKind::Filter,
        "list_reduce" | "array_reduce" | "reduce" => LambdaKind::Reduce,
        _ => return None,
    })
}

/// `FROM unnest(l1, ...) [AS t(c1, ...)]` as `LATERAL (SELECT unnest(l1)
/// AS c1, ...) AS t` (lateral if it follows other FROM items).
fn rewrite_unnest(f: &TableFactor, lateral: bool) -> R<Option<TableFactor>> {
    let (exprs, alias): (Vec<&ast::Expr>, &Option<ast::TableAlias>) = match f {
        TableFactor::UNNEST {
            alias,
            array_exprs,
            with_offset,
            with_ordinality,
            ..
        } => {
            if *with_offset || *with_ordinality {
                return Err(format!("unsupported: {f}"));
            }
            (array_exprs.iter().collect(), alias)
        }
        TableFactor::Table {
            name,
            args: Some(args),
            alias,
            ..
        } if name.to_string().eq_ignore_ascii_case("unnest") => {
            let mut v = vec![];
            for a in &args.args {
                match a {
                    FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => v.push(e),
                    _ => return Err(format!("unsupported unnest() argument: {a}")),
                }
            }
            (v, alias)
        }
        _ => return Ok(None),
    };
    let names: Vec<String> = match alias {
        Some(a) if !a.columns.is_empty() => {
            a.columns.iter().map(|c| c.name.value.clone()).collect()
        }
        Some(a) if exprs.len() == 1 => vec![a.name.value.clone()],
        _ => (0..exprs.len())
            .map(|i| {
                if i == 0 {
                    "unnest".into()
                } else {
                    format!("unnest_{i}")
                }
            })
            .collect(),
    };
    let quote = |n: &str| format!("\"{}\"", n.replace('"', "\"\""));
    let sel: Vec<String> = exprs
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let n = names
                .get(i)
                .cloned()
                .unwrap_or_else(|| format!("unnest_{i}"));
            format!("unnest({e}) AS {}", quote(&n))
        })
        .collect();
    let t = alias
        .as_ref()
        .map(|a| a.name.value.as_str())
        .unwrap_or("unnest");
    let sql = format!(
        "SELECT * FROM {}(SELECT {}) AS {}",
        if lateral { "LATERAL " } else { "" },
        sel.join(", "),
        quote(t)
    );
    let stmts = sqlparser::parser::Parser::parse_sql(&crate::dialect::CastqlDialect, &sql)
        .map_err(|e| format!("internal: {e}: {sql}"))?;
    let Some(ast::Statement::Query(q)) = stmts.into_iter().next() else {
        return Err(format!("internal: {sql}"));
    };
    let ast::SetExpr::Select(s) = *q.body else {
        return Err(format!("internal: {sql}"));
    };
    Ok(Some(s.from[0].relation.clone()))
}

fn rewrite_unnest_twj(twj: &TableWithJoins, lateral: bool) -> R<Option<TableWithJoins>> {
    let rel = rewrite_unnest(&twj.relation, lateral)?;
    let mut joins = vec![];
    let mut changed = rel.is_some();
    for j in &twj.joins {
        let mut j2 = j.clone();
        if let Some(r) = rewrite_unnest(&j.relation, true)? {
            j2.relation = r;
            changed = true;
        }
        joins.push(j2);
    }
    Ok(changed.then(|| TableWithJoins {
        relation: rel.unwrap_or_else(|| twj.relation.clone()),
        joins,
    }))
}

/// The `Value` of a literal expression.
fn value(e: &ast::Expr) -> Option<&Value> {
    match e {
        ast::Expr::Value(v) => Some(&v.value),
        _ => None,
    }
}

/// ORDER BY direction and NULLS FIRST of an ordering term.
fn desc(o: &OrderByExpr) -> bool {
    matches!(o.options.sort, Some(ast::OrderBySort::Desc))
}

fn nulls_first(o: &OrderByExpr) -> bool {
    o.options.nulls_first.unwrap_or(false)
}

/// The ordering terms of an ORDER BY clause (`ORDER BY ALL` as the term `all`).
fn order_terms(o: &ast::OrderBy) -> Vec<OrderByExpr> {
    match &o.kind {
        ast::OrderByKind::Expressions(v) => v.clone(),
        ast::OrderByKind::All(opts) => vec![OrderByExpr {
            expr: ast::Expr::Identifier(ast::Ident::new("all")),
            options: opts.clone(),
            with_fill: None,
        }],
    }
}

fn const_u64(e: &ast::Expr, what: &str) -> R<u64> {
    if let Some(Value::Number(n, _)) = value(e) {
        if let Ok(v) = n.parse::<u64>() {
            return Ok(v);
        }
    }
    Err(format!(
        "{what} must be a non-negative integer literal, got `{e}`"
    ))
}

fn position(e: &ast::Expr) -> Option<R<usize>> {
    match e {
        ast::Expr::Value(v) if matches!(v.value, Value::Number(..)) => {
            Some(const_u64(e, "position").map(|v| v as usize))
        }
        ast::Expr::Identifier(id) => hash_ref(id).map(Ok),
        _ => None,
    }
}

/// `#n` (as the dialect parses it): a positional column reference.
fn hash_ref(id: &ast::Ident) -> Option<usize> {
    let n = id.value.strip_prefix('#')?;
    if id.quote_style.is_some() || n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    n.parse().ok()
}

fn is_all(e: &ast::Expr) -> bool {
    matches!(e, ast::Expr::Identifier(i) if i.quote_style.is_none() && i.value.eq_ignore_ascii_case("all"))
}

fn expr_name(e: &ast::Expr) -> String {
    match e {
        ast::Expr::Identifier(i) => i.value.clone(),
        ast::Expr::CompoundIdentifier(ids) => ids.last().unwrap().value.clone(),
        ast::Expr::Nested(e) => expr_name(e),
        ast::Expr::Cast { expr, .. } => expr_name(expr),
        other => other.to_string(),
    }
}

fn func_name(f: &ast::Function) -> String {
    f.name.to_string().to_lowercase()
}

/// Positional arguments of a call, whether it is `f(*)`, and DISTINCT.
fn func_args(f: &ast::Function) -> R<(Vec<&ast::Expr>, bool, bool)> {
    if !matches!(f.parameters, FunctionArguments::None) {
        return Err(format!("unsupported function syntax: {f}"));
    }
    match &f.args {
        FunctionArguments::None => Ok((vec![], false, false)),
        FunctionArguments::Subquery(_) => Err(format!("subqueries are not supported yet: {f}")),
        FunctionArguments::List(l) => {
            if l.clauses.iter().any(|c| {
                !matches!(
                    c,
                    ast::FunctionArgumentClause::OrderBy(_)
                        | ast::FunctionArgumentClause::IgnoreOrRespectNulls(_)
                )
            }) {
                return Err(format!("unsupported function arguments: {f}"));
            }
            let mut args = vec![];
            let mut star = false;
            for a in &l.args {
                match a {
                    FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => args.push(e),
                    FunctionArg::Unnamed(FunctionArgExpr::Wildcard) => star = true,
                    _ => return Err(format!("unsupported function argument `{a}` in {f}")),
                }
            }
            Ok((
                args,
                star,
                matches!(l.duplicate_treatment, Some(DuplicateTreatment::Distinct)),
            ))
        }
    }
}

/// `IGNORE NULLS` after the last argument (rejected after the
/// parentheses).
fn ignore_nulls(f: &ast::Function) -> R<bool> {
    if let Some(n) = &f.null_treatment {
        return Err(format!(
            "syntax error at or near \"{n}\": write it inside the parentheses"
        ));
    }
    let ig = |n: &ast::NullTreatment| matches!(n, ast::NullTreatment::IgnoreNulls);
    Ok(
        matches!(&f.args, FunctionArguments::List(l) if l.clauses.iter().any(|c| matches!(c, ast::FunctionArgumentClause::IgnoreOrRespectNulls(n) if ig(n)))),
    )
}

/// `ORDER BY` inside an aggregate call: `string_agg(x, ',' ORDER BY y)`.
fn func_order_by(f: &ast::Function) -> &[ast::OrderByExpr] {
    if let FunctionArguments::List(l) = &f.args {
        for c in &l.clauses {
            if let ast::FunctionArgumentClause::OrderBy(o) = c {
                return o;
            }
        }
    }
    &[]
}

fn is_agg_call(f: &ast::Function) -> bool {
    f.over.is_none() && fns::is_aggregate(&func_name(f))
}

/// Whether an AST expression contains an aggregate call (outside subqueries).
fn contains_agg(e: &ast::Expr) -> bool {
    use ast::Expr::*;
    let any = |es: &[ast::Expr]| es.iter().any(contains_agg);
    let opt = |e: &Option<Box<ast::Expr>>| e.as_deref().map_or(false, contains_agg);
    match e {
        Function(f) => {
            let over = match &f.over {
                Some(ast::WindowType::WindowSpec(w)) => {
                    any(&w.partition_by) || w.order_by.iter().any(|o| contains_agg(&o.expr))
                }
                _ => false,
            };
            is_agg_call(f)
                || over
                || func_args(f).map_or(false, |(a, _, _)| a.into_iter().any(contains_agg))
        }
        BinaryOp { left, right, .. } => contains_agg(left) || contains_agg(right),
        UnaryOp { expr, .. }
        | Nested(expr)
        | IsNull(expr)
        | IsNotNull(expr)
        | IsTrue(expr)
        | IsNotTrue(expr)
        | IsFalse(expr)
        | IsNotFalse(expr)
        | Cast { expr, .. } => contains_agg(expr),
        IsDistinctFrom(a, b) | IsNotDistinctFrom(a, b) => contains_agg(a) || contains_agg(b),
        Trim { expr, .. } => contains_agg(expr),
        In {
            expr,
            target: ast::InTarget::List(list),
            ..
        } => contains_agg(expr) || any(list),
        In { expr, .. } => contains_agg(expr),
        Between {
            expr, low, high, ..
        } => contains_agg(expr) || contains_agg(low) || contains_agg(high),
        Like { expr, pattern, .. } | ILike { expr, pattern, .. } => {
            contains_agg(expr) || contains_agg(pattern)
        }
        Case {
            operand,
            conditions,
            else_result,
            ..
        } => {
            opt(operand)
                || conditions
                    .iter()
                    .any(|w| contains_agg(&w.condition) || contains_agg(&w.result))
                || opt(else_result)
        }
        Substring {
            expr,
            substring_from,
            substring_for,
            ..
        } => contains_agg(expr) || opt(substring_from) || opt(substring_for),
        Array(a) => any(&a.elem),
        Dictionary(fs) => fs.iter().any(|f| contains_agg(&f.value)),
        Map(m) => m
            .entries
            .iter()
            .any(|e| contains_agg(&e.key) || contains_agg(&e.value)),
        CompoundFieldAccess { root, access_chain } => {
            contains_agg(root)
                || access_chain.iter().any(|a| match a {
                    ast::AccessExpr::Dot(e) => contains_agg(e),
                    ast::AccessExpr::Subscript(ast::Subscript::Index { index }) => {
                        contains_agg(index)
                    }
                    ast::AccessExpr::Subscript(ast::Subscript::Slice {
                        lower_bound,
                        upper_bound,
                        stride,
                    }) => [lower_bound, upper_bound, stride]
                        .iter()
                        .any(|b| b.as_ref().map_or(false, contains_agg)),
                })
        }
        _ => false,
    }
}

fn binop_func(op: &BinaryOperator) -> R<Func> {
    use BinaryOperator as B;
    Ok(match op {
        B::Plus => Func::Add,
        B::Minus => Func::Sub,
        B::Multiply => Func::Mul,
        B::Divide => Func::Div,
        B::DuckIntegerDivide | B::MyIntegerDivide => Func::IntDiv,
        B::Modulo => Func::Mod,
        B::Eq => Func::Eq,
        B::NotEq => Func::Ne,
        B::Lt => Func::Lt,
        B::LtEq => Func::Le,
        B::Gt => Func::Gt,
        B::GtEq => Func::Ge,
        B::And => Func::And,
        B::Or => Func::Or,
        B::StringConcat => Func::Concat,
        other => return Err(format!("unsupported operator {other}")),
    })
}

fn require_bool(e: &Expr, what: &str) -> R<()> {
    if e.ty.base != Base::Bool && e.ty.base != Base::Null {
        return Err(type_err(
            &format!("{what} must be a boolean expression"),
            &[e],
        ));
    }
    Ok(())
}

fn and_all(es: Vec<Expr>) -> R<Option<Expr>> {
    let mut acc: Option<Expr> = None;
    for e in es {
        acc = Some(match acc {
            None => e,
            Some(a) => fns::binary(Func::And, a, e)?,
        });
    }
    Ok(acc)
}

impl<'a> Binder<'a> {
    fn new_col(&mut self, name: &str, ty: Ty) -> ColId {
        self.cols.push(ColInfo {
            name: name.to_string(),
            ty: ty.storable(),
        });
        let id = self.cols.len() - 1;
        if ty.base == Base::Null {
            self.untyped.insert(id);
        }
        id
    }

    /// The type a column has for unification (UNION, VALUES).
    fn unify_ty(&self, c: ColId) -> Ty {
        if self.untyped.contains(&c) {
            Ty::new(Base::Null, true)
        } else {
            self.cols[c].ty
        }
    }

    /// `unnest(s)` of a STRUCT in the SELECT list: a column per field.
    /// `unnest(l, recursive := true)` (or `max_depth := n`): nested lists
    /// flattened, then a STRUCT element expanded. Returns false for other
    /// items.
    fn unnest_items(
        &mut self,
        e: &ast::Expr,
        alias: Option<&str>,
        scope: &Scope,
        items: &mut Vec<(String, Item)>,
    ) -> R<bool> {
        let ast::Expr::Function(f) = e else {
            return Ok(false);
        };
        if func_name(f) != "unnest" || f.over.is_some() {
            return Ok(false);
        }
        let FunctionArguments::List(l) = &f.args else {
            return Ok(false);
        };
        let mut arg = None;
        let mut recursive = false;
        let mut depth: Option<i64> = None;
        for a in &l.args {
            let (name, v) = match a {
                FunctionArg::Unnamed(FunctionArgExpr::Expr(x)) if arg.is_none() => {
                    arg = Some(x);
                    continue;
                }
                FunctionArg::Named {
                    name,
                    arg: FunctionArgExpr::Expr(v),
                    ..
                } => (name.value.to_ascii_lowercase(), v),
                FunctionArg::ExprNamed {
                    name: ast::Expr::Identifier(name),
                    arg: FunctionArgExpr::Expr(v),
                    ..
                } => (name.value.to_ascii_lowercase(), v),
                _ => return Err(format!("unsupported unnest() argument `{a}`")),
            };
            match (name.as_str(), opt_val(v)?) {
                ("recursive", OptVal::Bool(b)) => recursive = b,
                ("max_depth", OptVal::Int(n)) if n >= 1 => depth = Some(n),
                _ => return Err(format!("unsupported unnest() option `{name} := {v}`")),
            }
        }
        let Some(arg) = arg else {
            return Ok(false);
        };
        if contains_agg(arg) && !recursive && depth.is_none() {
            return Ok(false);
        }
        // The argument's type (a trial binding, without its side effects).
        let mark = self.pending.len();
        let cx = Cx {
            scope,
            agg: AggMode::Forbidden("unnest"),
            aliases: &[],
        };
        let bound = self.expr(arg, cx);
        self.pending.truncate(mark);
        let mut ty = match bound {
            Ok(x) => x.ty.base,
            Err(_) if !recursive && depth.is_none() => return Ok(false),
            Err(err) => return Err(err),
        };
        let str_lit =
            |s: &str| ast::Expr::Value(ast::Value::SingleQuotedString(s.to_string()).into());
        let mut inner = arg.clone();
        if ty.elem().is_some() {
            // Lists of lists: flattened `max_depth - 1` times, or all.
            let mut left = depth
                .map(|d| d - 1)
                .unwrap_or(if recursive { i64::MAX } else { 0 });
            while left > 0 && ty.elem().is_some_and(|t| t.base.elem().is_some()) {
                inner = crate::dialect::call("flatten", vec![inner]);
                ty = ty.elem().unwrap().base;
                left -= 1;
            }
            inner = crate::dialect::call("unnest", vec![inner]);
            ty = ty.elem().unwrap().base;
            if !recursive {
                items.push((
                    alias.map_or_else(|| expr_name(e), str::to_string),
                    Item::Expr(std::borrow::Cow::Owned(inner)),
                ));
                return Ok(true);
            }
        }
        let Some(fields) = ty.fields() else {
            if recursive || depth.is_some() {
                items.push((
                    alias.map_or_else(|| expr_name(e), str::to_string),
                    Item::Expr(std::borrow::Cow::Owned(inner)),
                ));
                return Ok(true);
            }
            return Ok(false);
        };
        for (n, _) in fields {
            let x = crate::dialect::call("struct_extract", vec![inner.clone(), str_lit(n)]);
            items.push((n.clone(), Item::Expr(std::borrow::Cow::Owned(x))));
        }
        Ok(true)
    }

    /// `list_transform(l, lambda x: ...)`, `list_filter`, `list_reduce`.
    fn lambda_call(&mut self, f: &ast::Function, name: &str, kind: LambdaKind, cx: Cx) -> R<Expr> {
        let (raw, _, _) = func_args(f)?;
        let max = if kind == LambdaKind::Reduce { 3 } else { 2 };
        if raw.len() < 2 || raw.len() > max {
            return Err(format!("{name}() takes a list and a lambda: {f}"));
        }
        let mut l = self.expr(raw[0], cx)?;
        if l.ty.base == Base::Null {
            l = fns::cast(l, Base::list(Ty::new(Base::INTEGER, true)));
        }
        let Some(et) = l.ty.base.elem() else {
            return Err(type_err(&format!("{name}() needs a LIST"), &[&l]));
        };
        let arrow = match raw[1] {
            ast::Expr::Lambda(lf) => lf.syntax == ast::LambdaSyntax::Arrow,
            ast::Expr::BinaryOp {
                left,
                op: BinaryOperator::Arrow,
                ..
            } => {
                matches!(**left, ast::Expr::Identifier(_))
            }
            _ => false,
        };
        if arrow {
            return Err("Binder Error: Deprecated lambda arrow (->) detected. Please transition to the new lambda syntax, i.e.., lambda x, i: x + i".into());
        }
        let ast::Expr::Lambda(lf) = raw[1] else {
            return Err(format!(
                "{name}() needs a lambda (lambda x: ...) as its second argument: {f}"
            ));
        };
        let names: Vec<String> = match &lf.params {
            ast::OneOrManyWithParens::One(p) => vec![p.name.value.clone()],
            ast::OneOrManyWithParens::Many(ps) => ps.iter().map(|p| p.name.value.clone()).collect(),
        };
        let init = raw.get(2).map(|e| self.expr(e, cx)).transpose()?;
        let (want, acc_ty) = match kind {
            LambdaKind::Reduce => {
                let t = match &init {
                    Some(i) => unify(et, i.ty)
                        .ok_or_else(|| type_err("list_reduce initial value", &[i]))?,
                    None => et,
                };
                (2, Some(Ty::new(t.base, true)))
            }
            _ => (1, None),
        };
        if names.len() < want || names.len() > want + 1 {
            return Err(format!(
                "{name}(): the lambda takes {want} or {} parameters: {f}",
                want + 1
            ));
        }
        let mut ps = [NO_COL; 3];
        let mut tys = vec![];
        if let Some(t) = acc_ty {
            tys.push(t);
        }
        tys.push(et);
        tys.push(Ty::non_null(Base::BIGINT));
        let mark = self.lambda_params.len();
        for (k, n) in names.iter().enumerate() {
            let c = self.new_col(n, tys[k]);
            ps[k] = c;
            self.lambda_params.push((n.clone(), c));
        }
        let body = self.expr(&lf.body, cx);
        self.lambda_params.truncate(mark);
        let body = body?;
        let nullable = l.ty.nullable;
        let (body, ty) = match kind {
            LambdaKind::Transform => {
                let t = body.ty.storable();
                (body, Ty::new(Base::list(t), nullable))
            }
            LambdaKind::Filter => {
                let mut b = body;
                if b.ty.base == Base::Null {
                    b = fns::cast(b, Base::Bool);
                }
                require_bool(&b, "a list_filter lambda")?;
                (b, Ty::new(l.ty.base, nullable))
            }
            LambdaKind::Reduce => {
                let t = acc_ty.unwrap();
                let b = if body.ty.base == t.base {
                    body
                } else {
                    fns::check_cast(body.ty.base, t.base)?;
                    fns::cast(body, t.base)
                };
                (b, Ty::new(t.base, true))
            }
        };
        let mut args = vec![l, body];
        if let Some(i) = init {
            args.push(fns::cast(i, acc_ty.unwrap().base));
        }
        Ok(Expr {
            kind: ExprKind::Call(Func::Lambda(kind, ps), args),
            ty,
        })
    }

    /// Replaces unnest() placeholders in `e` by new columns, collecting
    /// (column, list).
    fn take_unnests(&mut self, e: &mut Expr, out: &mut Vec<(ColId, Expr)>) -> R<()> {
        match &mut e.kind {
            ExprKind::Call(Func::Rt("__unnest"), args) => {
                let mut l = args.pop().unwrap();
                let mut inner = vec![];
                self.take_unnests(&mut l, &mut inner)?;
                if !inner.is_empty() {
                    return Err("nested unnest() is not supported yet".into());
                }
                let c = self.new_col("unnest", e.ty);
                out.push((c, l));
                *e = self.col_expr(c);
            }
            ExprKind::Call(_, args) => {
                for a in args {
                    self.take_unnests(a, out)?;
                }
            }
            ExprKind::Case(whens, els) => {
                for (c, r) in whens {
                    self.take_unnests(c, out)?;
                    self.take_unnests(r, out)?;
                }
                if let Some(x) = els {
                    self.take_unnests(x, out)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn col_expr(&self, id: ColId) -> Expr {
        Expr::col(id, self.cols[id].ty)
    }

    // ------------------------------------------------------------- queries

    fn query(&mut self, q: &Query) -> R<Rel> {
        if matches!(&q.limit_clause, Some(ast::LimitClause::LimitOffset { limit_by, .. }) if !limit_by.is_empty())
            || q.fetch.is_some()
            || !q.pipe_operators.is_empty()
            || !q.locks.is_empty()
            || q.for_clause.is_some()
            || q.settings.is_some()
            || q.format_clause.is_some()
        {
            return Err(format!("unsupported query clause in: {q}"));
        }
        let pushed = q.with.is_some();
        if let Some(with) = &q.with {
            self.cte_scope.push(vec![]);
            for cte in &with.cte_tables {
                if with.recursive {
                    match self.recursive_cte(cte) {
                        Ok(true) => continue,
                        Ok(false) => {} // no self-reference: an ordinary CTE
                        Err(e) => {
                            self.cte_scope.pop();
                            return Err(format!("in CTE `{}`: {e}", cte.alias.name.value));
                        }
                    }
                }
                let res = self.query(&cte.query).and_then(|rel| {
                    rename(rel.names, &alias_names(&cte.alias.columns)).map(|n| (rel.plan, n))
                });
                match res {
                    Ok((plan, names)) => {
                        self.ctes.push((plan, names));
                        let idx = self.ctes.len() - 1;
                        self.cte_scope
                            .last_mut()
                            .unwrap()
                            .push((cte.alias.name.value.clone(), idx));
                    }
                    Err(e) => {
                        self.cte_scope.pop();
                        return Err(format!("in CTE `{}`: {e}", cte.alias.name.value));
                    }
                }
            }
        }
        let res = (|| {
            let order: Vec<OrderByExpr> = match &q.order_by {
                Some(o) if o.interpolate.is_some() => {
                    return Err("INTERPOLATE is not supported".into())
                }
                Some(o) => order_terms(o),
                None => vec![],
            };
            let order = &order[..];
            let (limit, offset) = match &q.limit_clause {
                None => (None, 0),
                Some(ast::LimitClause::LimitOffset { limit, offset, .. }) => (
                    limit.as_ref().map(|e| const_u64(e, "LIMIT")).transpose()?,
                    match offset {
                        Some(o) => const_u64(&o.value, "OFFSET")?,
                        None => 0,
                    },
                ),
                Some(ast::LimitClause::OffsetCommaLimit { offset, limit }) => (
                    Some(const_u64(limit, "LIMIT")?),
                    const_u64(offset, "OFFSET")?,
                ),
            };
            match q.body.as_ref() {
                SetExpr::Select(s) => self.select(s, order, limit, offset),
                other => {
                    let rel = self.set_expr(other)?;
                    self.order_limit_output(rel, order, limit, offset)
                }
            }
        })();
        if pushed {
            self.cte_scope.pop();
        }
        res
    }

    fn set_expr(&mut self, body: &SetExpr) -> R<Rel> {
        match body {
            SetExpr::Select(s) => self.select(s, &[], None, 0),
            SetExpr::Query(q) => self.query(q),
            SetExpr::Values(v) => {
                let rows: Vec<Vec<ast::Expr>> = v.rows.iter().map(|r| r.content.clone()).collect();
                self.values(&rows)
            }
            SetExpr::SetOperation {
                op,
                set_quantifier,
                left,
                right,
            } => {
                let (distinct, by_name) = match set_quantifier {
                    SetQuantifier::All => (false, false),
                    SetQuantifier::Distinct | SetQuantifier::None => (true, false),
                    SetQuantifier::AllByName => (false, true),
                    SetQuantifier::ByName | SetQuantifier::DistinctByName => (true, true),
                };
                if by_name && !matches!(op, SetOperator::Union) {
                    return Err(format!(
                        "{op} BY NAME is not supported (only UNION BY NAME)"
                    ));
                }
                let mut l = self.set_expr(left)?;
                let mut r = self.set_expr(right)?;
                if by_name {
                    // Columns matched by name; a side without one gives NULL.
                    let mut names: Vec<String> = l.names.clone();
                    for n in &r.names {
                        if !names.iter().any(|m| m.eq_ignore_ascii_case(n)) {
                            names.push(n.clone());
                        }
                    }
                    for side in [&mut l, &mut r] {
                        let out = side.plan.output();
                        let mut exprs = vec![];
                        for n in &names {
                            let e = match side.names.iter().position(|m| m.eq_ignore_ascii_case(n))
                            {
                                Some(i) => self.col_expr(out[i]),
                                None => Expr::lit(Lit::Null, Ty::new(Base::Null, true)),
                            };
                            let id = self.new_col(n, e.ty);
                            exprs.push((id, e));
                        }
                        side.plan = Plan::Project {
                            input: Box::new(std::mem::replace(
                                &mut side.plan,
                                Plan::Values {
                                    rows: vec![],
                                    cols: vec![],
                                },
                            )),
                            exprs,
                        };
                        side.names = names.clone();
                    }
                }
                let (lo, ro) = (l.plan.output(), r.plan.output());
                if lo.len() != ro.len() {
                    return Err(format!(
                        "{op} sides have different column counts ({} vs {})",
                        lo.len(),
                        ro.len()
                    ));
                }
                let mut cols = vec![];
                for (i, (a, b)) in lo.iter().zip(&ro).enumerate() {
                    let (ta, tb) = (self.unify_ty(*a), self.unify_ty(*b));
                    let ty = unify(ta, tb).ok_or_else(|| {
                        format!(
                            "{op} column `{}` has incompatible types {} and {}",
                            l.names[i],
                            ta.sql_name(),
                            tb.sql_name()
                        )
                    })?;
                    // An untyped NULL side takes the unified type.
                    for side in [*a, *b] {
                        if self.untyped.remove(&side) {
                            self.cols[side].ty = ty.storable();
                        }
                    }
                    cols.push(self.new_col(&l.names[i], ty));
                }
                let setop = match op {
                    SetOperator::Union => None,
                    SetOperator::Intersect => Some(SetOpKind::Intersect),
                    SetOperator::Except => Some(SetOpKind::Except),
                    #[allow(unreachable_patterns)]
                    other => return Err(format!("{other} is not supported")),
                };
                if let Some(op) = setop {
                    return Ok(Rel {
                        plan: Plan::SetOp {
                            op,
                            all: !distinct,
                            left: Box::new(l.plan),
                            right: Box::new(r.plan),
                            cols,
                        },
                        names: l.names,
                    });
                }
                let plan = Plan::Union {
                    inputs: vec![l.plan, r.plan],
                    cols,
                };
                let plan = if distinct {
                    Plan::Distinct {
                        input: Box::new(plan),
                    }
                } else {
                    plan
                };
                Ok(Rel {
                    plan,
                    names: l.names,
                })
            }
            other => Err(format!("unsupported query body: {other}")),
        }
    }

    fn values(&mut self, rows: &[Vec<ast::Expr>]) -> R<Rel> {
        let scope = Scope::default();
        let cx = Cx {
            scope: &scope,
            agg: AggMode::Forbidden("VALUES"),
            aliases: &[],
        };
        let mut bound: Vec<Vec<Expr>> = vec![];
        for row in rows {
            let mut r = vec![];
            for e in row {
                r.push(self.expr(e, cx)?);
            }
            self.no_pending("VALUES")?;
            if !bound.is_empty() && bound[0].len() != r.len() {
                return Err("VALUES rows have different lengths".into());
            }
            bound.push(r);
        }
        let width = bound.first().map_or(0, |r| r.len());
        let mut cols = vec![];
        let mut names = vec![];
        for i in 0..width {
            let mut ty = bound[0][i].ty;
            for r in &bound[1..] {
                ty = unify(ty, r[i].ty).ok_or_else(|| {
                    type_err(
                        "VALUES column has incompatible types",
                        &[&bound[0][i], &r[i]],
                    )
                })?;
            }
            names.push(format!("col{i}"));
            cols.push(self.new_col(&names[i], ty));
        }
        Ok(Rel {
            plan: Plan::Values { rows: bound, cols },
            names,
        })
    }

    /// ORDER BY / LIMIT applied to the output of a set operation or VALUES.
    fn order_limit_output(
        &mut self,
        rel: Rel,
        order: &[OrderByExpr],
        limit: Option<u64>,
        offset: u64,
    ) -> R<Rel> {
        let out = rel.plan.output();
        let scope = Scope {
            entries: vec![Entry {
                alias: String::new(),
                cols: rel.names.iter().cloned().zip(out.iter().copied()).collect(),
                hidden: BTreeSet::new(),
            }],
        };
        let cx = Cx {
            scope: &scope,
            agg: AggMode::Forbidden("ORDER BY"),
            aliases: &[],
        };
        let mut keys = vec![];
        let mut hidden: Vec<(ColId, Expr)> = vec![];
        for o in order {
            let (desc, nulls_first) = (desc(o), nulls_first(o));
            let targets: Vec<ColId> = if is_all(&o.expr) {
                out.clone()
            } else if let Some(p) = position(&o.expr) {
                let k = p?;
                vec![*out
                    .get(k.wrapping_sub(1))
                    .ok_or(format!("ORDER BY position {k} is out of range"))?]
            } else {
                let e = self.expr(&o.expr, cx)?;
                match e.kind {
                    ExprKind::Col(c) => vec![c],
                    _ => {
                        let id = self.new_col("sort_key", e.ty);
                        hidden.push((id, e));
                        vec![id]
                    }
                }
            };
            keys.extend(targets.into_iter().map(|col| SortKey {
                col,
                desc,
                nulls_first,
            }));
        }
        let mut plan = self.apply_pending(rel.plan)?;
        if !hidden.is_empty() {
            let mut exprs: Vec<(ColId, Expr)> =
                out.iter().map(|c| (*c, self.col_expr(*c))).collect();
            exprs.extend(hidden);
            plan = Plan::Project {
                input: Box::new(plan),
                exprs,
            };
        }
        plan = self.sort_limit(plan, keys, limit, offset);
        if plan.output().len() != out.len() {
            plan = Plan::Project {
                input: Box::new(plan),
                exprs: out.iter().map(|c| (*c, self.col_expr(*c))).collect(),
            };
        }
        Ok(Rel {
            plan,
            names: rel.names,
        })
    }

    fn sort_limit(
        &self,
        mut plan: Plan,
        keys: Vec<SortKey>,
        limit: Option<u64>,
        offset: u64,
    ) -> Plan {
        if !keys.is_empty() {
            plan = Plan::Sort {
                input: Box::new(plan),
                keys,
            };
        }
        if limit.is_some() || offset > 0 {
            plan = Plan::Limit {
                input: Box::new(plan),
                limit,
                offset,
            };
        }
        plan
    }

    // ---------------------------------------------------------------- FROM

    /// Reads a file source: its schema, inferred once per file.
    fn read_source(&mut self, src: &SourceRef, alias: String) -> R<(Plan, Entry)> {
        let (Location::File(p) | Location::Remote(p)) = &src.location;
        let spec = ReadSpec {
            patterns: vec![p.clone()],
            format: Some(src.format),
            ..Default::default()
        };
        self.read_spec(&spec, alias)
    }

    /// The schema of one file (cached per file and options).
    fn file_schema(
        &mut self,
        rel: &str,
        comp: &str,
        format: Format,
        csv: &CsvOpts,
        table: &str,
    ) -> R<Schema> {
        let full = self.local_plain(rel, comp)?;
        let key = (full.clone(), format, csv.clone(), table.to_string());
        if let Some(s) = self.schema_cache.get(&key) {
            return Ok(s.clone());
        }
        if !full.is_file() {
            return Err(format!(
                "{} file `{rel}` not found (paths are relative to the project root)",
                format.name()
            ));
        }
        let s = crate::source::infer_schema(
            &full,
            format,
            csv,
            table,
            &self.cat.root.join("target").join("schemas"),
        )?;
        self.schema_cache.insert(key, s.clone());
        Ok(s)
    }

    /// A local file to read: a path under the project root, or a remote
    /// file's downloaded copy (fetched once per compilation).
    fn local_copy(&mut self, f: &str) -> R<PathBuf> {
        if !crate::source::is_url(f) {
            return Ok(self.cat.root.join(f));
        }
        if let Some(p) = self.fetched.get(f) {
            return Ok(p.clone());
        }
        let p = crate::source::fetch(f, &self.cat.root.join("target").join("remote"))?;
        self.fetched.insert(f.to_string(), p.clone());
        Ok(p)
    }

    /// A local, uncompressed copy of a file (see `local_copy`), decompressed
    /// as `comp` says ("auto": by its extension).
    fn local_plain(&mut self, f: &str, comp: &str) -> R<PathBuf> {
        let p = self.local_copy(f)?;
        let kind = match comp {
            "" | "auto" => crate::source::compression_of(f),
            "none" => "",
            k => k,
        };
        if kind.is_empty() {
            return Ok(p);
        }
        crate::source::decompress(&p, kind, &self.cat.root.join("target").join("decompressed"))
    }

    /// Reads files, glob patterns and options of `read_csv(...)` & co.
    fn read_spec(&mut self, spec: &ReadSpec, alias: String) -> R<(Plan, Entry)> {
        let format = spec.format.unwrap_or(Format::Csv);
        let mut files = vec![];
        for p in &spec.patterns {
            if crate::source::has_remote_glob(p) {
                let found = crate::source::remote_glob(p)?;
                if found.is_empty() {
                    return Err(format!(
                        "IO Error: No files found that match the pattern \"{p}\""
                    ));
                }
                files.extend(found);
                continue;
            }
            if crate::source::is_url(p) {
                crate::source::remote_request(p)?;
                files.push(p.clone());
                continue;
            }
            let rel = SourceRef::parse(p, Some(format)).local_path()?.to_string();
            let found = crate::source::expand_glob(&self.cat.root, &rel);
            if crate::source::has_glob(&rel) && found.is_empty() {
                return Err(format!(
                    "IO Error: No files found that match the pattern \"{rel}\""
                ));
            }
            files.extend(found);
        }
        if files.is_empty() {
            return Err("no files to read".into());
        }
        let mut csv = spec.csv.clone();
        if format == Format::Csv && csv.delim.is_none() {
            let first = self.local_plain(&files[0], &spec.compression)?;
            csv.delim = Some(crate::source::sniff_delim(&first, &csv));
        }
        let positional = format == Format::Csv && (spec.columns.is_some() || !csv.header);
        let mut cols: Vec<(String, Ty, ColLookup)> = vec![];
        let mut layout = None;
        let mut json = None;
        if format == Format::Json {
            match &spec.columns {
                Some(given) => {
                    for (n, b) in given {
                        cols.push((n.clone(), Ty::new(*b, true), ColLookup::Name(n.clone())));
                    }
                    // DATE and TIMESTAMP columns read with the formats given.
                    let fmt = |b: &Base| match b {
                        Base::Date => spec.json.dateformat.clone().unwrap_or_default(),
                        Base::Timestamp | Base::TimestampTz => {
                            spec.json.timestampformat.clone().unwrap_or_default()
                        }
                        _ => String::new(),
                    };
                    let formats: Vec<String> = given.iter().map(|(_, b)| fmt(b)).collect();
                    json = Some(crate::json::Layout {
                        array: spec.json.array,
                        records: spec.json.records.unwrap_or(true),
                        json_nodes: formats
                            .iter()
                            .map(|f| {
                                if f.is_empty() {
                                    String::new()
                                } else {
                                    "0".into()
                                }
                            })
                            .collect(),
                        formats,
                    });
                }
                None => {
                    let mut paths = vec![];
                    for f in &files {
                        paths.push(self.local_plain(f, &spec.compression)?);
                    }
                    let refs: Vec<&Path> = paths.iter().map(|p| p.as_path()).collect();
                    let (cs, l) = crate::json::infer(&refs, &spec.json)?;
                    for (n, t) in cs {
                        cols.push((n.clone(), t, ColLookup::Name(n)));
                    }
                    json = Some(l);
                }
            }
        } else if format == Format::Xlsx {
            // The first workbook fixes the layout; the others must match it.
            let first = self.local_copy(&files[0])?;
            let (sch, l) = crate::xlsx::infer(&first, &spec.xlsx)?;
            for (i, c) in sch.cols.into_iter().enumerate() {
                cols.push((c.name, c.ty, ColLookup::Index(i)));
            }
            layout = Some(l);
        } else if let Some(given) = &spec.columns {
            for (i, (n, b)) in given.iter().enumerate() {
                cols.push((n.clone(), Ty::new(*b, true), ColLookup::Index(i)));
            }
        } else {
            let mut seen = vec![];
            for (fi, f) in files.iter().enumerate() {
                let sch = self.file_schema(f, &spec.compression, format, &csv, &spec.table)?;
                let mut here = vec![false; cols.len()];
                for (ci, c) in sch.cols.iter().enumerate() {
                    let at = cols.iter().position(|x| x.0.eq_ignore_ascii_case(&c.name));
                    match at {
                        Some(i) => {
                            here[i] = true;
                            let t = &mut cols[i].1;
                            *t = unify(*t, c.ty)
                                .unwrap_or(Ty::new(Base::Text, t.nullable || c.ty.nullable));
                        }
                        None if fi == 0 || spec.union_by_name => {
                            let l = if positional {
                                ColLookup::Index(ci)
                            } else {
                                ColLookup::Name(c.name.clone())
                            };
                            cols.push((
                                c.name.clone(),
                                Ty::new(c.ty.base, c.ty.nullable || fi > 0),
                                l,
                            ));
                            here.push(true);
                        }
                        None => {}
                    }
                }
                for (i, h) in here.iter().enumerate() {
                    if !h {
                        if !spec.union_by_name {
                            return Err(format!(
                                "{f}: column `{}` is missing (union_by_name=true reads it as NULL)",
                                cols[i].0
                            ));
                        }
                        cols[i].1.nullable = true;
                    }
                }
                seen.push(sch);
            }
        }
        for (i, n) in spec.names.iter().enumerate() {
            match cols.get_mut(i) {
                Some(c) => c.0 = n.clone(),
                None => return Err(format!("more names than columns: `{n}`")),
            }
        }
        for (i, (name, b)) in spec.types.iter().enumerate() {
            let c = match name {
                Some(n) => cols
                    .iter_mut()
                    .find(|c| c.0.eq_ignore_ascii_case(n))
                    .ok_or_else(|| format!("types: no column `{n}`"))?,
                None => cols
                    .get_mut(i)
                    .ok_or_else(|| format!("types: more types than columns"))?,
            };
            c.1.base = *b;
        }
        if spec.all_varchar {
            for c in &mut cols {
                c.1.base = Base::Text;
            }
        }
        if let Some(n) = &spec.filename {
            cols.push((n.clone(), Ty::non_null(Base::Text), ColLookup::FileName));
        }
        // Hive partitions: detected when every file has `key=value`
        // directories with the same keys.
        let parts: Vec<Vec<(String, Option<String>)>> =
            files.iter().map(|f| crate::source::hive_parts(f)).collect();
        let keys = |p: &Vec<(String, Option<String>)>| -> BTreeSet<String> {
            p.iter().map(|(k, _)| k.clone()).collect()
        };
        let hive = spec.hive.unwrap_or_else(|| {
            !parts[0].is_empty() && parts.iter().all(|p| keys(p) == keys(&parts[0]))
        });
        if hive {
            let all: BTreeSet<String> = parts.iter().flat_map(keys).collect();
            for k in all {
                let vals: Vec<&str> = parts
                    .iter()
                    .flat_map(|p| {
                        p.iter()
                            .filter(|(pk, _)| *pk == k)
                            .filter_map(|(_, v)| v.as_deref())
                    })
                    .collect();
                let given = spec
                    .hive_types
                    .iter()
                    .find(|(n, _)| n.eq_ignore_ascii_case(&k))
                    .map(|(_, b)| *b);
                let b = given.unwrap_or_else(|| {
                    if spec.hive_no_autocast || vals.is_empty() {
                        Base::Text
                    } else if vals
                        .iter()
                        .all(|v| crate::temporal::parse_date(v).is_some())
                    {
                        Base::Date
                    } else if vals
                        .iter()
                        .all(|v| crate::temporal::parse_timestamp(v).is_some())
                    {
                        Base::Timestamp
                    } else if vals.iter().all(|v| v.parse::<i64>().is_ok()) {
                        Base::BIGINT
                    } else if vals
                        .iter()
                        .all(|v| v.parse::<f64>().is_ok_and(|f| f.is_finite()))
                    {
                        Base::Float
                    } else {
                        Base::Text
                    }
                });
                let c = (k.clone(), Ty::new(b, true), ColLookup::Hive(k.clone()));
                // A partition key that is also a file column replaces it.
                match cols
                    .iter_mut()
                    .find(|x| x.0.eq_ignore_ascii_case(&k) && x.2 != ColLookup::FileName)
                {
                    Some(x) => *x = (x.0.clone(), c.1, c.2),
                    None => cols.push(c),
                }
            }
        }
        let schema = Schema {
            cols: cols
                .iter()
                .map(|(n, t, _)| crate::types::Col {
                    name: n.clone(),
                    ty: *t,
                })
                .collect(),
            order: vec![],
        };
        let src = Source {
            files: spec.patterns.clone(),
            format,
            schema,
            lookup: cols.into_iter().map(|c| c.2).collect(),
            csv,
            union_by_name: spec.union_by_name,
            table: spec.table.clone(),
            xlsx: layout,
            json,
            compression: spec.compression.clone(),
            db: None,
            slot: None,
        };
        Ok(self.scan_source(src, alias))
    }

    /// Reads a table written by a script.
    fn scan_table(&mut self, t: &TableInfo, alias: String) -> (Plan, Entry) {
        let (plan, entry) = self.scan(t.path.clone(), t.format, t.schema.clone(), alias);
        // (`scan` adds the source last.)
        self.sources.last_mut().expect("a source").slot = t.slot;
        (plan, entry)
    }

    fn scan(
        &mut self,
        path: String,
        format: Format,
        schema: Schema,
        alias: String,
    ) -> (Plan, Entry) {
        let lookup = schema
            .cols
            .iter()
            .map(|c| ColLookup::Name(c.name.clone()))
            .collect();
        let src = Source {
            files: vec![path],
            format,
            schema,
            lookup,
            csv: CsvOpts {
                delim: Some(b','),
                ..Default::default()
            },
            union_by_name: false,
            table: String::new(),
            xlsx: None,
            json: None,
            compression: "auto".into(),
            db: None,
            slot: None,
        };
        self.scan_source(src, alias)
    }

    fn scan_source(&mut self, src: Source, alias: String) -> (Plan, Entry) {
        let schema = &src.schema;
        let cols: Vec<(usize, ColId)> = schema
            .cols
            .iter()
            .enumerate()
            .map(|(i, c)| (i, self.new_col(&c.name, c.ty)))
            .collect();
        let entry = Entry {
            alias,
            cols: schema
                .cols
                .iter()
                .zip(&cols)
                .map(|(c, (_, id))| (c.name.clone(), *id))
                .collect(),
            hidden: BTreeSet::new(),
        };
        self.sources.push(src);
        let source = self.sources.len() - 1;
        (Plan::Scan { source, cols }, entry)
    }

    /// `db.table` or `db.schema.table` of a database attached by ATTACH.
    fn attached_table(&mut self, name: &ObjectName, alias: &str) -> Option<R<(Plan, Entry)>> {
        let parts: Vec<String> = name
            .0
            .iter()
            .map(|p| p.as_ident().map_or(p.to_string(), |i| i.value.clone()))
            .collect();
        if !(2..=3).contains(&parts.len()) {
            return None;
        }
        let a = self
            .cat
            .attach
            .iter()
            .find(|a| a.alias.eq_ignore_ascii_case(&parts[0]))?;
        let table = parts.last().unwrap().clone();
        Some(match a.kind {
            crate::source::AttachKind::Postgres => {
                let schema = if parts.len() == 3 {
                    parts[1].as_str()
                } else {
                    "public"
                };
                crate::postgres::table_schema(&a.target, schema, &table).map(|(s, l)| {
                    self.scan_db(Format::Postgres, &a.target, s, l, alias.to_string())
                })
            }
            crate::source::AttachKind::Mysql => {
                // The schema is a database (by default the connection's).
                let db = (parts.len() == 3).then(|| parts[1].as_str());
                crate::mysql::table_schema(&a.target, db, &table)
                    .map(|(s, l)| self.scan_db(Format::Mysql, &a.target, s, l, alias.to_string()))
            }
            crate::source::AttachKind::Duckdb
                if crate::duckdb::is_duckdb_file(&self.cat.root.join(&a.target))
                    || !self.cat.root.join(&a.target).is_file() =>
            {
                let schema = if parts.len() == 3 {
                    parts[1].as_str()
                } else {
                    "main"
                };
                let target = a.target.clone();
                crate::duckdb::table_schema(&self.cat.root, &target, schema, &table)
                    .map(|(s, l)| self.scan_db(Format::DuckDb, &target, s, l, alias.to_string()))
            }
            // Untyped: a SQLite file (by its header), as DuckDB finds it.
            crate::source::AttachKind::Sqlite | crate::source::AttachKind::Duckdb => {
                if parts.len() == 3 && !parts[1].eq_ignore_ascii_case("main") {
                    return Some(Err(format!(
                        "Catalog Error: Table with name {} does not exist!",
                        name
                    )));
                }
                let spec = ReadSpec {
                    patterns: vec![a.target.clone()],
                    table,
                    format: Some(Format::Sqlite),
                    ..Default::default()
                };
                self.read_spec(&spec, alias.to_string())
            }
        })
    }

    /// An outer join of numbered sides (`lid`, `rid`), joined on the
    /// conjuncts without subqueries reading both sides, becomes the outer
    /// join on all of `cond`: pairs for which `cond` holds, then each left
    /// (LEFT, FULL) and right (RIGHT, FULL) row without such a pair, once,
    /// NULL-extended. The sides' columns get new ids (in `entries` and
    /// `rentries`).
    #[allow(clippy::too_many_arguments)]
    fn outer_match(
        &mut self,
        plan: Plan,
        kind: JoinKind,
        cond: Expr,
        lid: ColId,
        rid: ColId,
        entries: &mut [Entry],
        rentries: &mut [Entry],
    ) -> R<Plan> {
        let b = Ty::non_null(Base::Bool);
        let big = Ty::non_null(Base::BIGINT);
        let not_null = |e: Expr| Expr {
            kind: ExprKind::Call(Func::IsNotNull, vec![e]),
            ty: b,
        };
        let int = |i: i128| Expr::lit(Lit::Int(i), big);
        // A matching pair: both sides present and the condition true.
        let m = fns::scalar("coalesce", vec![cond, bool_lit(false)])?;
        let m = fns::binary(Func::And, m, not_null(self.col_expr(lid)))?;
        let m = fns::binary(Func::And, m, not_null(self.col_expr(rid)))?;
        let mcol = self.new_col("match", b);
        let mut exprs: Vec<(ColId, Expr)> = plan
            .output()
            .into_iter()
            .map(|c| (c, self.col_expr(c)))
            .collect();
        exprs.push((mcol, m));
        let mut plan = Plan::Project {
            input: Box::new(plan),
            exprs,
        };
        // Per row of a side: its matching pairs, and its first pair.
        let unmatched = |b: &mut Self, plan: Plan, id: ColId| -> R<(Plan, Expr)> {
            let n = b.new_col("matches", big);
            let rn = b.new_col("pair", big);
            let f = |kind, filter| WinFunc {
                kind,
                args: vec![],
                param: 0,
                params: vec![],
                frame: DEFAULT_FRAME,
                ty: big,
                filter,
                distinct: false,
                ignore_nulls: false,
                arg_order: vec![],
            };
            let plan = Plan::Window {
                input: Box::new(plan),
                partition: vec![id],
                order: vec![],
                funcs: vec![
                    (n, f(WinKind::Agg(AggKind::CountStar), Some(mcol))),
                    (rn, f(WinKind::RowNumber, None)),
                ],
            };
            let p = fns::binary(Func::Eq, b.col_expr(n), int(0))?;
            let p = fns::binary(Func::And, p, fns::binary(Func::Eq, b.col_expr(rn), int(1))?)?;
            let p = fns::binary(Func::And, p, not_null(b.col_expr(id)))?;
            Ok((plan, p))
        };
        let mut keep_left = None;
        let mut keep_right = None;
        if matches!(kind, JoinKind::Left | JoinKind::Full) {
            let (p, c) = unmatched(self, plan, lid)?;
            plan = p;
            keep_left = Some(c);
        }
        if matches!(kind, JoinKind::Right | JoinKind::Full) {
            let (p, c) = unmatched(self, plan, rid)?;
            plan = p;
            keep_right = Some(c);
        }
        // Each joined row as up to three rows: the pair, its left side
        // alone, its right side alone; `k` tells which.
        let ids = |es: &[Entry]| {
            let mut v: Vec<ColId> = vec![];
            for e in es {
                for c in &e.cols {
                    if !v.contains(&c.1) {
                        v.push(c.1);
                    }
                }
            }
            v
        };
        let (lids, rids) = (ids(entries), ids(rentries));
        let k = self.new_col("variant", big);
        let mut cols = vec![k];
        let mut map: HashMap<ColId, ColId> = HashMap::new();
        for c in lids.iter().chain(&rids) {
            let info = self.cols[*c].clone();
            let n = self.new_col(&info.name, Ty::new(info.ty.base, true));
            map.insert(*c, n);
            cols.push(n);
        }
        let null = |b: &Self, c: ColId| Expr::lit(Lit::Null, Ty::new(b.cols[c].ty.base, true));
        let set = |b: &Self, v: i128, l: bool, r: bool| {
            let mut s = vec![int(v)];
            s.extend(
                lids.iter()
                    .map(|c| if l { b.col_expr(*c) } else { null(b, *c) }),
            );
            s.extend(
                rids.iter()
                    .map(|c| if r { b.col_expr(*c) } else { null(b, *c) }),
            );
            s
        };
        let kis = |b: &Self, v: i128| fns::binary(Func::Eq, b.col_expr(k), int(v));
        let mut sets = vec![set(self, 0, true, true)];
        let mut pred = fns::binary(Func::And, kis(self, 0)?, self.col_expr(mcol))?;
        if let Some(c) = keep_left {
            sets.push(set(self, 1, true, false));
            pred = fns::binary(Func::Or, pred, fns::binary(Func::And, kis(self, 1)?, c)?)?;
        }
        if let Some(c) = keep_right {
            sets.push(set(self, 2, false, true));
            pred = fns::binary(Func::Or, pred, fns::binary(Func::And, kis(self, 2)?, c)?)?;
        }
        let plan = Plan::Filter {
            input: Box::new(Plan::Expand {
                input: Box::new(plan),
                cols,
                sets,
            }),
            pred,
        };
        for e in entries.iter_mut().chain(rentries.iter_mut()) {
            for c in e.cols.iter_mut() {
                c.1 = map[&c.1];
            }
            e.hidden = e.hidden.iter().map(|h| map[h]).collect();
        }
        Ok(plan)
    }

    /// `postgres_query('db', 'SELECT …')` / `mysql_query(…)`: a query run
    /// by the database.
    fn db_query(&mut self, fname: &str, args: &[FunctionArg], alias: String) -> R<(Plan, Entry)> {
        let kind = if fname == "mysql_query" {
            crate::source::AttachKind::Mysql
        } else {
            crate::source::AttachKind::Postgres
        };
        let strs: Vec<String> = args
            .iter()
            .map(|a| match a {
                FunctionArg::Unnamed(FunctionArgExpr::Expr(ast::Expr::Value(v))) => {
                    match &v.value {
                        Value::SingleQuotedString(s) => Ok(s.clone()),
                        _ => Err(()),
                    }
                }
                _ => Err(()),
            })
            .collect::<Result<_, _>>()
            .map_err(|_| format!("{fname} needs two strings: the attached database and a query"))?;
        let [db, sql] = strs.as_slice() else {
            return Err(format!(
                "{fname} needs two strings: the attached database and a query"
            ));
        };
        let Some(a) = self
            .cat
            .attach
            .iter()
            .find(|a| a.alias.eq_ignore_ascii_case(db) && a.kind == kind)
        else {
            return Err(format!(
                "Binder Error: Failed to find attached database \"{db}\" referenced in {fname}"
            ));
        };
        let target = a.target.clone();
        if kind == crate::source::AttachKind::Mysql {
            let (s, l) = crate::mysql::query_schema(&target, sql)?;
            return Ok(self.scan_db(Format::Mysql, &target, s, l, alias));
        }
        let (s, l) = crate::postgres::query_schema(&target, sql)?;
        Ok(self.scan_db(Format::Postgres, &target, s, l, alias))
    }

    fn scan_db(
        &mut self,
        format: Format,
        conninfo: &str,
        schema: Schema,
        layout: crate::postgres::Layout,
        alias: String,
    ) -> (Plan, Entry) {
        let lookup = schema
            .cols
            .iter()
            .map(|c| ColLookup::Name(c.name.clone()))
            .collect();
        let src = Source {
            files: vec![conninfo.to_string()],
            format,
            schema,
            lookup,
            csv: CsvOpts::default(),
            union_by_name: false,
            table: String::new(),
            xlsx: None,
            json: None,
            compression: "none".into(),
            db: Some(layout),
            slot: None,
        };
        self.scan_source(src, alias)
    }

    fn table(&mut self, name: &ObjectName, alias: String) -> R<(Plan, Entry)> {
        if let Some(r) = self.attached_table(name, &alias) {
            return r;
        }
        match table_ref(name) {
            TableRef::Name(n) => {
                let cte = self.cte_scope.iter().rev().find_map(|f| {
                    f.iter()
                        .rev()
                        .find(|(k, _)| k.eq_ignore_ascii_case(&n))
                        .map(|x| x.1)
                });
                if let Some(idx) = cte {
                    let out = self.ctes[idx].0.output();
                    let names = self.ctes[idx].1.clone();
                    let cols: Vec<ColId> = out
                        .iter()
                        .zip(&names)
                        .map(|(c, name)| {
                            let ty = self.cols[*c].ty;
                            self.new_col(name, ty)
                        })
                        .collect();
                    let entry = Entry {
                        alias,
                        cols: names.into_iter().zip(cols.iter().copied()).collect(),
                        hidden: BTreeSet::new(),
                    };
                    return Ok((Plan::CteRef { cte: idx, cols }, entry));
                }
                if let Some(t) = self.cat.tables.get(&crate::project::name_key(&n)) {
                    let t = t.clone();
                    return Ok(self.scan_table(&t, alias));
                }
                // A view or ephemeral model: its query, bound on its own (the
                // reader's CTEs and outer columns are not visible in it).
                if let Some((k, q)) = lookup(self.cat.inline, &n) {
                    if self.inlining.iter().any(|x| x == k) {
                        return Err(format!("`{k}` reads itself"));
                    }
                    self.inlining.push(k.clone());
                    let ctes = std::mem::take(&mut self.cte_scope);
                    let outer = std::mem::take(&mut self.outer);
                    let free = std::mem::take(&mut self.free);
                    let rel = self.query(&q.clone());
                    self.cte_scope = ctes;
                    self.outer = outer;
                    self.free = free;
                    self.inlining.pop();
                    let rel = rel.map_err(|e| format!("in `{k}` (inlined): {e}"))?;
                    let out = rel.plan.output();
                    let entry = Entry {
                        alias,
                        cols: rel.names.into_iter().zip(out).collect(),
                        hidden: BTreeSet::new(),
                    };
                    return Ok((rel.plan, entry));
                }
                // A query read by another query is materialized as Parquet.
                if let Some((k, schema)) = lookup(self.cat.models, &n) {
                    let (path, format) = match self.cat.model_files.get(k) {
                        Some((p, f)) => (p.clone(), *f),
                        None => (
                            format!("{}/{}.parquet", self.cat.out_dir, k),
                            Format::Parquet,
                        ),
                    };
                    return Ok(self.scan(path, format, schema.clone(), alias));
                }
                if let Some((_, p)) = lookup(self.cat.seeds, &n) {
                    let p = p.to_string_lossy().replace('\\', "/");
                    return self.read_source(&SourceRef::parse(&p, None), alias);
                }
                Err(format!("unknown table `{n}` (not a CTE, query or seed)"))
            }
            TableRef::Path(p) => {
                if let Some(t) = self.cat.tables.get(&crate::project::path_key(&p)) {
                    let t = t.clone();
                    return Ok(self.scan_table(&t, alias));
                }
                self.read_source(&SourceRef::parse(&p, None), alias)
            }
        }
    }

    fn factor(&mut self, f: &TableFactor) -> R<(Plan, Vec<Entry>)> {
        let (plan, mut entries, alias) = match f {
            TableFactor::Table {
                name, alias, args, ..
            } => {
                let default = match table_ref(name) {
                    TableRef::Name(n) => n.rsplit('.').next().unwrap().to_string(),
                    TableRef::Path(p) => SourceRef::parse(&p, None).default_alias(),
                };
                let fname = name.to_string().to_lowercase();
                let (plan, entry) =
                    if let (Some(args), "range" | "generate_series") = (args, fname.as_str()) {
                        self.range(&fname, &args.args)?
                    } else if let (Some(args), "postgres_query" | "mysql_query") =
                        (args, fname.as_str())
                    {
                        self.db_query(&fname, &args.args, fname.clone())?
                    } else if let Some(args) = args {
                        let Some(format) = Format::of_function(&fname) else {
                            return Err(format!("unsupported table function: {f}"));
                        };
                        let spec = read_args(&fname, format, &args.args)
                            .map_err(|e| format!("{e}: {f}"))?;
                        let d = SourceRef::parse(&spec.patterns[0], Some(format)).default_alias();
                        self.read_spec(&spec, d)?
                    } else {
                        self.table(name, default)?
                    };
                (plan, vec![entry], alias)
            }
            TableFactor::Derived {
                lateral,
                subquery,
                alias,
                sample,
            } => {
                if sample.is_some() {
                    return Err(format!("sampling is not supported: {f}"));
                }
                if *lateral {
                    return Err("LATERAL subqueries are not supported yet".into());
                }
                let rel = self.query(subquery)?;
                let out = rel.plan.output();
                let entry = Entry {
                    alias: String::new(),
                    cols: rel.names.into_iter().zip(out).collect(),
                    hidden: BTreeSet::new(),
                };
                (rel.plan, vec![entry], alias)
            }
            TableFactor::NestedJoin {
                table_with_joins,
                alias,
            } => {
                let (plan, entries) = self.twj(table_with_joins)?;
                (plan, entries, alias)
            }
            other => return Err(format!("unsupported FROM item: {other}")),
        };
        if let Some(a) = alias {
            // An alias merges everything into one entry and may rename columns.
            let mut cols: Vec<(String, ColId)> = vec![];
            let mut hidden = BTreeSet::new();
            for e in entries.drain(..) {
                cols.extend(e.cols);
                hidden.extend(e.hidden);
            }
            if a.columns.len() > cols.len() {
                return Err(format!(
                    "{} column aliases given for `{}` but it has only {} columns",
                    a.columns.len(),
                    a.name.value,
                    cols.len()
                ));
            }
            for (c, n) in cols.iter_mut().zip(&a.columns) {
                c.0 = n.name.value.clone();
            }
            entries.push(Entry {
                alias: a.name.value.clone(),
                cols,
                hidden,
            });
        }
        Ok((plan, entries))
    }

    fn twj(&mut self, twj: &TableWithJoins) -> R<(Plan, Vec<Entry>)> {
        let (mut plan, mut entries) = self.factor(&twj.relation)?;
        for j in &twj.joins {
            if j.global {
                return Err("GLOBAL JOIN is not supported".into());
            }
            if let TableFactor::Derived {
                lateral: true,
                subquery,
                alias,
                sample: None,
            } = &j.relation
            {
                let (left_join, on) = match &j.join_operator {
                    JoinOperator::CrossJoin(_) => (false, None),
                    JoinOperator::Inner(JoinConstraint::On(e))
                    | JoinOperator::Join(JoinConstraint::On(e)) => (false, Some(e)),
                    JoinOperator::LeftOuter(JoinConstraint::On(e))
                    | JoinOperator::Left(JoinConstraint::On(e)) => (true, Some(e)),
                    other => return Err(format!("unsupported LATERAL join: {other:?}")),
                };
                (plan, entries) = self.lateral(plan, entries, subquery, alias, left_join, on)?;
                continue;
            }
            let (mut rplan, mut rentries) = self.factor(&j.relation)?;
            let mut post_filter: Option<(Vec<Pending>, Expr)> = None;
            let (kind, constraint) = match &j.join_operator {
                JoinOperator::Inner(c) | JoinOperator::Join(c) => (JoinKind::Inner, Some(c)),
                JoinOperator::LeftOuter(c) | JoinOperator::Left(c) => (JoinKind::Left, Some(c)),
                JoinOperator::RightOuter(c) | JoinOperator::Right(c) => (JoinKind::Right, Some(c)),
                JoinOperator::FullOuter(c) => (JoinKind::Full, Some(c)),
                JoinOperator::CrossJoin(c) => (JoinKind::Inner, Some(c)),
                JoinOperator::Semi(c) | JoinOperator::LeftSemi(c) => (JoinKind::Semi, Some(c)),
                JoinOperator::Anti(c) | JoinOperator::LeftAnti(c) => (JoinKind::Anti, Some(c)),
                other => {
                    return Err(format!(
                        "unsupported join type {other:?}; supported so far: [INNER], LEFT, RIGHT, FULL [OUTER], SEMI, ANTI and CROSS JOIN"
                    ))
                }
            };
            let cross = matches!(j.join_operator, JoinOperator::CrossJoin(_));
            if !cross && matches!(constraint, Some(JoinConstraint::None)) {
                return Err(format!(
                    "JOIN needs an ON or USING condition (or use CROSS JOIN): {}",
                    j.relation
                ));
            }
            if cross && !matches!(constraint, Some(JoinConstraint::None)) {
                return Err("CROSS JOIN takes no join condition".into());
            }
            let mut both = Scope {
                entries: entries.clone(),
            };
            both.entries.extend(rentries.iter().cloned());
            // USING / NATURAL column pairs (left id, right id, name).
            let mut using: Vec<(ColId, ColId, String)> = vec![];
            let using_names: Option<Vec<String>> = match constraint {
                Some(JoinConstraint::Using(cols)) => {
                    Some(cols.iter().map(object_name_last).collect())
                }
                Some(JoinConstraint::Natural) => {
                    let visible = |es: &[Entry]| -> Vec<String> {
                        es.iter()
                            .flat_map(|e| {
                                e.cols
                                    .iter()
                                    .filter(|c| !e.hidden.contains(&c.1))
                                    .map(|c| c.0.clone())
                            })
                            .collect()
                    };
                    let r = visible(&rentries);
                    let mut common: Vec<String> = vec![];
                    for n in visible(&entries) {
                        if r.iter().any(|m| m.eq_ignore_ascii_case(&n))
                            && !common.iter().any(|c| c.eq_ignore_ascii_case(&n))
                        {
                            common.push(n);
                        }
                    }
                    if common.is_empty() {
                        return Err("no columns found to join on in NATURAL JOIN".into());
                    }
                    Some(common)
                }
                _ => None,
            };
            let on = match (constraint, &using_names) {
                (_, Some(names)) => {
                    let left = Scope {
                        entries: entries.clone(),
                    };
                    let mut conds = vec![];
                    for name in names {
                        let l = self.lookup(&left, None, name)?.ok_or_else(|| {
                            format!("USING column `{name}` not found on the left side")
                        })?;
                        let r = rentries
                            .iter()
                            .flat_map(|e| e.cols.iter().filter(|c| !e.hidden.contains(&c.1)))
                            .find(|(n, _)| n.eq_ignore_ascii_case(name))
                            .map(|x| x.1)
                            .ok_or_else(|| {
                                format!("USING column `{name}` not found on the right side")
                            })?;
                        conds.push(fns::binary(Func::Eq, self.col_expr(l), self.col_expr(r))?);
                        using.push((l, r, name.clone()));
                    }
                    and_all(conds)?
                }
                (None | Some(JoinConstraint::None), _) => None,
                (Some(JoinConstraint::On(e)), _) => {
                    let cx = Cx {
                        scope: &both,
                        agg: AggMode::Forbidden("JOIN conditions"),
                        aliases: &[],
                    };
                    let e = self
                        .expr(e, cx)
                        .map_err(|err| format!("in JOIN condition: {err}"))?;
                    require_bool(&e, "JOIN condition")?;
                    // Subqueries join the side whose columns they read (an
                    // inner join's condition may read both: it then becomes
                    // a filter over the join).
                    let lcols: BTreeSet<ColId> = plan.output().into_iter().collect();
                    let mut post = vec![];
                    for p in std::mem::take(&mut self.pending) {
                        let own: BTreeSet<ColId> = p.right.output().into_iter().collect();
                        let refs: BTreeSet<ColId> =
                            p.on.as_ref()
                                .map(|o| o.col_set().difference(&own).copied().collect())
                                .unwrap_or_default();
                        let rcols: BTreeSet<ColId> = rplan.output().into_iter().collect();
                        let side = |b: &mut Self, side: Plan, p: Pending| {
                            b.pending = vec![p];
                            b.apply_pending(side)
                        };
                        let to_right = match kind {
                            JoinKind::Left => refs.is_subset(&rcols),
                            _ => refs.is_subset(&rcols) && !refs.is_subset(&lcols),
                        };
                        if to_right {
                            rplan = side(self, rplan, p)?;
                        } else if refs.is_subset(&lcols) {
                            plan = side(self, plan, p)?;
                        } else if matches!(
                            kind,
                            JoinKind::Inner | JoinKind::Left | JoinKind::Right | JoinKind::Full
                        ) {
                            // Inner: a filter over the join; outer: see
                            // `outer_match`.
                            post.push(p);
                        } else {
                            return Err(
                                "a subquery that reads both sides of a semi or anti join's condition is not supported yet"
                                    .into(),
                            );
                        }
                    }
                    if !post.is_empty() {
                        let added: BTreeSet<ColId> =
                            post.iter().flat_map(|p| p.right_cols()).collect();
                        let mut parts = vec![];
                        crate::ir::conjuncts(e, &mut parts);
                        let (later, now): (Vec<Expr>, Vec<Expr>) = parts
                            .into_iter()
                            .partition(|c| !c.col_set().is_disjoint(&added));
                        post_filter = Some((post, and_all(later)?.unwrap()));
                        and_all(now)?
                    } else {
                        Some(e)
                    }
                }
                (Some(_), None) => unreachable!(),
            };
            // An outer join whose condition has subqueries reading both
            // sides: each side's rows are numbered (see `outer_match`).
            let numbered = if post_filter.is_some() && kind != JoinKind::Inner {
                let lid = self.new_col("left_row", Ty::non_null(Base::BIGINT));
                let rid = self.new_col("right_row", Ty::non_null(Base::BIGINT));
                plan = number_rows(plan, lid);
                rplan = number_rows(rplan, rid);
                Some((lid, rid))
            } else {
                None
            };
            // NULL-extended sides get new, nullable column ids.
            let mut remap = vec![];
            let mut map: HashMap<ColId, ColId> = HashMap::new();
            let mut extend = |b: &mut Self, out: Vec<ColId>, es: &mut Vec<Entry>| {
                for c in out {
                    let info = b.cols[c].clone();
                    let n = b.new_col(&info.name, Ty::new(info.ty.base, true));
                    map.insert(c, n);
                    remap.push((n, c));
                }
                for e in es.iter_mut() {
                    for c in e.cols.iter_mut() {
                        c.1 = map[&c.1];
                    }
                    e.hidden = e.hidden.iter().map(|h| map[h]).collect();
                }
            };
            if matches!(kind, JoinKind::Right | JoinKind::Full) {
                extend(self, plan.output(), &mut entries);
            }
            if matches!(kind, JoinKind::Left | JoinKind::Full) {
                extend(self, rplan.output(), &mut rentries);
            }
            let new = |c: ColId| map.get(&c).copied().unwrap_or(c);
            plan = Plan::Join {
                kind,
                left: Box::new(plan),
                right: Box::new(rplan),
                on,
                remap,
            };
            if let Some((mut post, cond)) = post_filter {
                if let Some((lid, rid)) = numbered {
                    // The condition reads the NULL-extended sides' new ids.
                    // The subqueries keep their non-null types: a missing
                    // side reads as a placeholder value (such rows never
                    // match).
                    let sub: HashMap<ColId, Expr> =
                        map.iter().map(|(o, n)| (*o, self.col_expr(*n))).collect();
                    let mut placeholder: HashMap<ColId, Expr> = HashMap::new();
                    for (o, n) in &map {
                        let ty = self.cols[*o].ty;
                        let x = self.col_expr(*n);
                        placeholder.insert(
                            *o,
                            if ty.nullable {
                                x
                            } else {
                                let z = zero_lit(ty.base).ok_or_else(|| {
                                    format!(
                                        "a subquery in an outer join's condition that reads a {} column of both sides is not supported yet",
                                        ty.base.sql_name()
                                    )
                                })?;
                                Expr {
                                    kind: ExprKind::Call(Func::Coalesce, vec![x, z]),
                                    ty,
                                }
                            },
                        );
                    }
                    for p in post.iter_mut() {
                        p.on = p.on.take().map(|on| crate::ir::subst(on, &placeholder));
                    }
                    let cond = crate::ir::subst(cond, &sub);
                    self.pending = post;
                    plan = self.apply_pending(plan)?;
                    plan = self.outer_match(
                        plan,
                        kind,
                        cond,
                        new(lid),
                        new(rid),
                        &mut entries,
                        &mut rentries,
                    )?;
                } else {
                    self.pending = post;
                    plan = self.apply_pending(plan)?;
                    plan = Plan::Filter {
                        input: Box::new(plan),
                        pred: cond,
                    };
                }
            }
            // The unqualified USING column is the left one (INNER, LEFT), the
            // right one (RIGHT) or COALESCE of both (FULL); qualified names
            // still reach each side.
            let mut merged: Vec<(String, ColId)> = vec![];
            let mut coalesced: Vec<(ColId, Expr)> = vec![];
            for (l, r, name) in &using {
                let (l, r) = (new(*l), new(*r));
                for e in rentries.iter_mut() {
                    e.hidden.insert(r);
                }
                match kind {
                    JoinKind::Right => {
                        for e in entries.iter_mut() {
                            e.hidden.insert(l);
                        }
                        merged.push((name.clone(), r));
                    }
                    JoinKind::Full => {
                        for e in entries.iter_mut() {
                            e.hidden.insert(l);
                        }
                        let x = fns::scalar("coalesce", vec![self.col_expr(l), self.col_expr(r)])?;
                        let id = self.new_col(name, x.ty);
                        coalesced.push((id, x));
                        merged.push((name.clone(), id));
                    }
                    _ => {} // INNER, LEFT, SEMI, ANTI
                }
            }
            if matches!(kind, JoinKind::Semi | JoinKind::Anti) {
                // Only the left side's columns remain.
                continue;
            }
            if !coalesced.is_empty() {
                let mut exprs: Vec<(ColId, Expr)> = plan
                    .output()
                    .into_iter()
                    .map(|c| (c, self.col_expr(c)))
                    .collect();
                exprs.extend(coalesced);
                plan = Plan::Project {
                    input: Box::new(plan),
                    exprs,
                };
            }
            if !merged.is_empty() {
                // Placed where the left side's column was, as for INNER joins.
                let first_left = using.first().map(|u| new(u.0)).unwrap();
                let at = entries
                    .iter()
                    .position(|e| e.cols.iter().any(|c| c.1 == first_left))
                    .unwrap_or(0);
                entries.insert(
                    at,
                    Entry {
                        alias: String::new(),
                        cols: merged,
                        hidden: BTreeSet::new(),
                    },
                );
            }
            entries.extend(rentries);
        }
        Ok((plan, entries))
    }

    fn from(&mut self, from: &[TableWithJoins]) -> R<(Plan, Scope)> {
        if from.is_empty() {
            return Ok((
                Plan::Values {
                    rows: vec![vec![]],
                    cols: vec![],
                },
                Scope::default(),
            ));
        }
        let mut acc: Option<(Plan, Vec<Entry>)> = None;
        for twj in from {
            let fixed = rewrite_unnest_twj(twj, acc.is_some())?;
            let twj = fixed.as_ref().unwrap_or(twj);
            if let (
                Some((lp, le)),
                TableFactor::Derived {
                    lateral: true,
                    subquery,
                    alias,
                    sample: None,
                },
            ) = (&acc, &twj.relation)
            {
                if twj.joins.is_empty() {
                    let _ = (lp, le);
                    let (lp, le) = acc.take().unwrap();
                    acc = Some(self.lateral(lp, le, subquery, alias, false, None)?);
                    continue;
                }
            }
            let (p, e) = self.twj(twj)?;
            acc = Some(match acc {
                None => (p, e),
                Some((lp, mut le)) => {
                    le.extend(e);
                    (
                        Plan::Join {
                            kind: JoinKind::Inner,
                            left: Box::new(lp),
                            right: Box::new(p),
                            on: None,
                            remap: vec![],
                        },
                        le,
                    )
                }
            });
        }
        let (plan, entries) = acc.unwrap();
        for (i, e) in entries.iter().enumerate() {
            if !e.alias.is_empty()
                && entries[..i]
                    .iter()
                    .any(|o| o.alias.eq_ignore_ascii_case(&e.alias))
            {
                return Err(format!(
                    "table name `{}` specified more than once; use an alias",
                    e.alias
                ));
            }
        }
        Ok((plan, Scope { entries }))
    }

    /// Resolves a column; Ok(None) if it doesn't exist.
    fn lookup(&self, scope: &Scope, qual: Option<&str>, name: &str) -> R<Option<ColId>> {
        let mut hits: Vec<(ColId, bool, &str)> = vec![];
        let mut alias_found = false;
        for e in &scope.entries {
            if let Some(q) = qual {
                if !e.alias.eq_ignore_ascii_case(q) {
                    continue;
                }
                alias_found = true;
            }
            let found = e
                .cols
                .iter()
                .find(|(n, _)| n == name)
                .or_else(|| e.cols.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)));
            if let Some((_, id)) = found {
                hits.push((*id, e.hidden.contains(id), &e.alias));
            }
        }
        if let Some(q) = qual {
            if !alias_found {
                let aliases: Vec<&str> = scope.entries.iter().map(|e| e.alias.as_str()).collect();
                return Err(format!(
                    "unknown table `{q}` in `{q}.{name}` (tables in scope: {})",
                    aliases.join(", ")
                ));
            }
        }
        if hits.len() > 1 {
            let visible: Vec<_> = hits.iter().filter(|h| !h.1).collect();
            if visible.len() == 1 {
                return Ok(Some(visible[0].0));
            }
            let tables: Vec<&str> = hits.iter().map(|h| h.2).collect();
            return Err(format!(
                "column `{name}` is ambiguous (found in {}); qualify it",
                tables.join(", ")
            ));
        }
        Ok(hits.first().map(|h| h.0))
    }

    fn unknown_column(&self, scope: &Scope, shown: &str) -> String {
        let avail: Vec<String> = scope
            .entries
            .iter()
            .flat_map(|e| {
                e.cols.iter().map(move |(n, _)| {
                    if e.alias.is_empty() {
                        n.clone()
                    } else {
                        format!("{}.{n}", e.alias)
                    }
                })
            })
            .collect();
        format!(
            "unknown column `{shown}` (available: {})",
            if avail.is_empty() {
                "none".into()
            } else {
                avail.join(", ")
            }
        )
    }

    // -------------------------------------------------------------- SELECT

    fn select(
        &mut self,
        s: &Select,
        order: &[OrderByExpr],
        limit: Option<u64>,
        offset: u64,
    ) -> R<Rel> {
        let mut named: Vec<(String, ast::WindowSpec)> = vec![];
        for ast::NamedWindowDefinition(name, def) in &s.named_window {
            let spec = match def {
                ast::NamedWindowExpr::WindowSpec(w) => w.clone(),
                ast::NamedWindowExpr::NamedWindow(other) => named
                    .iter()
                    .find(|(n, _)| n.eq_ignore_ascii_case(&other.value))
                    .map(|x| x.1.clone())
                    .ok_or_else(|| format!("unknown window `{other}`"))?,
            };
            named.push((name.value.clone(), spec));
        }
        let saved_named = std::mem::replace(&mut self.named_windows, named);
        let saved_ok = std::mem::replace(&mut self.win_ok, false);
        let saved_grouping = self.grouping.take();
        let r = self.select_inner(s, order, limit, offset);
        self.named_windows = saved_named;
        self.win_ok = saved_ok;
        self.grouping = saved_grouping;
        if r.is_err() {
            self.windows.clear();
        }
        r
    }

    fn select_inner(
        &mut self,
        s: &Select,
        order: &[OrderByExpr],
        limit: Option<u64>,
        offset: u64,
    ) -> R<Rel> {
        if s.top.is_some()
            || s.into.is_some()
            || !s.lateral_views.is_empty()
            || s.prewhere.is_some()
            || !s.cluster_by.is_empty()
            || !s.distribute_by.is_empty()
            || !s.sort_by.is_empty()
            || !s.connect_by.is_empty()
            || s.exclude.is_some()
            || !s.optimizer_hints.is_empty()
            || s.value_table_mode.is_some()
        {
            return Err(format!("unsupported SELECT clause in: {s}"));
        }
        let (distinct, distinct_on) = match &s.distinct {
            None | Some(ast::Distinct::All) => (false, None),
            Some(ast::Distinct::Distinct) => (true, None),
            Some(ast::Distinct::On(on)) => (false, Some(on)),
        };
        let (mut plan, scope) = self.from(&s.from)?;

        // SELECT list, with wildcards expanded.
        let mut items: Vec<(String, Item)> = vec![];
        for p in &s.projection {
            match p {
                SelectItem::UnnamedExpr(e) if has_columns_expr(e) => {
                    self.columns_items(e, None, &scope, &mut items)?
                }
                SelectItem::ExprWithAlias { expr, alias } if has_columns_expr(expr) => {
                    self.columns_items(expr, Some(&alias.value), &scope, &mut items)?
                }
                SelectItem::UnnamedExpr(e) if self.unnest_items(e, None, &scope, &mut items)? => {}
                SelectItem::ExprWithAlias { expr, alias }
                    if self.unnest_items(expr, Some(&alias.value), &scope, &mut items)? => {}
                SelectItem::UnnamedExpr(e) => {
                    items.push((expr_name(e), Item::Expr(std::borrow::Cow::Borrowed(e))))
                }
                SelectItem::ExprWithAlias { expr, alias } => items.push((
                    alias.value.clone(),
                    Item::Expr(std::borrow::Cow::Borrowed(expr)),
                )),
                SelectItem::Wildcard(opts) => {
                    if scope.entries.is_empty() {
                        return Err("SELECT * without FROM".into());
                    }
                    let cols: Vec<(String, ColId)> = scope
                        .entries
                        .iter()
                        .flat_map(|e| e.cols.iter().filter(|c| !e.hidden.contains(&c.1)).cloned())
                        .collect();
                    self.wildcard(cols, opts, &mut items)?;
                }
                SelectItem::ExprWithAliases { .. } => {
                    return Err(format!("unsupported select item: {p}"));
                }
                SelectItem::QualifiedWildcard(kind, opts) => {
                    let ast::SelectItemQualifiedWildcardKind::ObjectName(name) = kind else {
                        return Err(format!("unsupported wildcard: {p}"));
                    };
                    let q = object_name_last(name);
                    let e = scope
                        .entries
                        .iter()
                        .find(|e| e.alias.eq_ignore_ascii_case(&q))
                        .ok_or_else(|| format!("unknown table `{q}` in `{q}.*`"))?;
                    self.wildcard(e.cols.clone(), opts, &mut items)?;
                }
            }
        }
        let aliases: Vec<(String, &ast::Expr)> = items
            .iter()
            .filter_map(|(n, it)| match it {
                Item::Expr(e) => Some((n.clone(), &**e)),
                Item::Col(_) => None,
            })
            .collect();
        let cx = |agg: AggMode| Cx {
            scope: &scope,
            agg,
            aliases: &aliases,
        };

        // WHERE
        if let Some(w) = &s.selection {
            let wcx = cx(AggMode::Forbidden("WHERE"));
            let mut parts = vec![];
            split_and(w, &mut parts);
            let mut preds = vec![];
            for p in parts {
                let e = match p {
                    ast::Expr::Exists { subquery, negated } => {
                        self.exists(subquery, *negated, wcx, true)
                    }
                    ast::Expr::In {
                        expr,
                        target: ast::InTarget::Subquery(subquery),
                        negated,
                        ..
                    } => self.in_subquery(expr, subquery, Func::Eq, *negated, wcx, true),
                    ast::Expr::AnyOp {
                        left,
                        compare_op,
                        right,
                        ..
                    } if matches!(right.as_ref(), ast::Expr::Subquery(_)) => {
                        let ast::Expr::Subquery(q) = right.as_ref() else {
                            unreachable!()
                        };
                        binop_func(compare_op)
                            .and_then(|op| self.in_subquery(left, q, op, false, wcx, true))
                    }
                    // COLUMNS(...) in WHERE: the conjunction over the columns.
                    _ if has_columns_expr(p) => (|| {
                        let mut tmp = vec![];
                        self.columns_items(p, None, &scope, &mut tmp)?;
                        let mut acc: Option<Expr> = None;
                        for (_, it) in tmp {
                            let e = match it {
                                Item::Col(c) => self.col_expr(c),
                                Item::Expr(x) => self.expr(&x, wcx)?,
                            };
                            acc = Some(match acc {
                                None => e,
                                Some(a) => fns::binary(Func::And, a, e)?,
                            });
                        }
                        Ok(acc.unwrap())
                    })(),
                    _ => self.expr(p, wcx),
                }
                .map_err(|e| format!("in WHERE: {e}"))?;
                require_bool(&e, "WHERE")?;
                preds.push(e);
            }
            plan = self.apply_pending(plan)?;
            if let Some(pred) = and_all(preds)? {
                plan = Plan::Filter {
                    input: Box::new(plan),
                    pred,
                };
            }
        }

        // Aggregation?
        let (group_all, group_items): (bool, Vec<&ast::Expr>) = match &s.group_by {
            GroupByExpr::All(m) if m.is_empty() => (true, vec![]),
            GroupByExpr::Expressions(v, m) if m.is_empty() => (false, v.iter().collect()),
            other => return Err(format!("unsupported GROUP BY form: {other}")),
        };
        // GROUPING SETS / ROLLUP / CUBE: the distinct grouping expressions,
        // and the sets as indices into them (None: a plain GROUP BY).
        let (group_exprs, group_sets) = grouping_sets(&group_items)?;
        let item_has_agg = |it: &Item| matches!(it, Item::Expr(e) if contains_agg(e));
        let has_agg = items.iter().any(|(_, it)| item_has_agg(it))
            || s.having.is_some()
            || order.iter().any(|o| contains_agg(&o.expr));
        let agg_mode = group_all || !group_exprs.is_empty() || has_agg;
        let global = if group_all {
            items.iter().all(|(_, it)| item_has_agg(it))
        } else {
            group_exprs.is_empty()
        };
        let sel_mode = if agg_mode {
            AggMode::Allowed { global }
        } else {
            AggMode::Forbidden("SELECT")
        };

        let mut keys: Vec<(ColId, Expr)> = vec![];
        if agg_mode {
            let mut key_exprs: Vec<(String, Expr)> = vec![];
            let key_cx = cx(AggMode::Forbidden("GROUP BY"));
            if group_all {
                for (name, it) in &items {
                    match it {
                        Item::Col(c) => key_exprs.push((name.clone(), self.col_expr(*c))),
                        Item::Expr(e) if !contains_agg(e) => {
                            key_exprs.push((name.clone(), self.expr(e, key_cx)?))
                        }
                        _ => {}
                    }
                }
            }
            for ge in &group_exprs {
                let (name, e) = if let Some(p) = position(ge) {
                    let k = p?;
                    let (name, it) = items
                        .get(k.wrapping_sub(1))
                        .ok_or(format!("GROUP BY position {k} is out of range"))?;
                    match it {
                        Item::Col(c) => (name.clone(), self.col_expr(*c)),
                        Item::Expr(e) => (name.clone(), self.expr(e, key_cx)?),
                    }
                } else {
                    (
                        expr_name(ge),
                        self.expr(ge, key_cx)
                            .map_err(|e| format!("in GROUP BY: {e}"))?,
                    )
                };
                key_exprs.push((name, e));
            }
            // Grouping-set indices refer to group_exprs, which follow the
            // GROUP BY ALL keys in key_exprs.
            let first = key_exprs.len() - group_exprs.len();
            let mut key_of = vec![];
            for (name, e) in key_exprs {
                match keys.iter().position(|(_, k)| *k == e) {
                    Some(i) => key_of.push(i),
                    None => {
                        let id = self.new_col(&name, e.ty);
                        key_of.push(keys.len());
                        keys.push((id, e));
                    }
                }
            }
            plan = self.apply_pending(plan)?;
            if let Some(sets) = &group_sets {
                // Key indices per set; keys missing from a set become NULL.
                let sets: Vec<BTreeSet<usize>> = sets
                    .iter()
                    .map(|s| s.iter().map(|g| key_of[first + g]).collect())
                    .collect();
                let mut cols = vec![];
                for (i, (id, e)) in keys.iter().enumerate() {
                    let nullable = e.ty.nullable || sets.iter().any(|s| !s.contains(&i));
                    let ty = Ty::new(e.ty.base, nullable);
                    self.cols[*id].ty = ty;
                    cols.push(self.new_col("grouping_key", ty));
                }
                let gid = self.new_col("grouping_set", Ty::non_null(Base::BIGINT));
                let rows: Vec<Vec<Expr>> = sets
                    .iter()
                    .enumerate()
                    .map(|(n, s)| {
                        let mut row: Vec<Expr> = keys
                            .iter()
                            .enumerate()
                            .map(|(i, (_, e))| {
                                if s.contains(&i) {
                                    e.clone()
                                } else {
                                    Expr::lit(Lit::Null, Ty::new(e.ty.base, true))
                                }
                            })
                            .collect();
                        row.push(Expr::lit(Lit::Int(n as i128), Ty::non_null(Base::BIGINT)));
                        row
                    })
                    .collect();
                let mut ecols = cols.clone();
                ecols.push(gid);
                plan = Plan::Expand {
                    input: Box::new(plan),
                    cols: ecols,
                    sets: rows,
                };
                let gid_out = self.new_col("grouping_set", Ty::non_null(Base::BIGINT));
                self.grouping = Some(Grouping {
                    keys: keys.iter().map(|k| k.1.clone()).collect(),
                    sets: sets.clone(),
                    gid: self.col_expr(gid),
                    expanded: cols.iter().map(|c| self.col_expr(*c)).collect(),
                });
                keys.push((gid_out, self.col_expr(gid)));
            } else {
                self.grouping = Some(Grouping {
                    keys: keys.iter().map(|k| k.1.clone()).collect(),
                    sets: vec![(0..keys.len()).collect()],
                    gid: Expr::lit(Lit::Int(0), Ty::non_null(Base::BIGINT)),
                    expanded: vec![],
                });
            }
        }

        // SELECT expressions (window functions are allowed from here on)
        self.win_ok = true;
        let mut aggs: Vec<(ColId, AggCall)> = vec![];
        let mut outs: Vec<(String, Expr)> = vec![];
        for (name, it) in &items {
            let e = match it {
                Item::Col(c) => self.col_expr(*c),
                Item::Expr(e) => self
                    .expr(e, cx(sel_mode))
                    .map_err(|err| format!("in SELECT `{name}`: {err}"))?,
            };
            let e = if agg_mode {
                self.extract(e, &keys, &mut aggs)?
            } else {
                e
            };
            outs.push((name.clone(), e));
        }
        self.win_ok = false;
        let having = match &s.having {
            Some(h) => {
                let e = self
                    .expr(h, cx(sel_mode))
                    .map_err(|err| format!("in HAVING: {err}"))?;
                require_bool(&e, "HAVING")?;
                Some(self.extract(e, &keys, &mut aggs)?)
            }
            None => None,
        };
        self.win_ok = true;

        // ORDER BY: output column (position / alias / same expression) or a hidden sort key.
        let mut sort: Vec<(usize, bool, bool)> = vec![]; // (index into outs ++ hidden, desc, nulls_first)
        let mut hidden: Vec<Expr> = vec![];
        for o in order {
            if o.with_fill.is_some() {
                return Err("ORDER BY ... WITH FILL is not supported".into());
            }
            let (desc, nf) = (desc(o), nulls_first(o));
            if is_all(&o.expr) {
                sort.extend((0..outs.len()).map(|i| (i, desc, nf)));
                continue;
            }
            let idx = if let Some(p) = position(&o.expr) {
                let k = p?;
                if k == 0 || k > outs.len() {
                    return Err(format!("ORDER BY position {k} is out of range"));
                }
                k - 1
            } else if let Some(k) = match &o.expr {
                ast::Expr::Identifier(id) => outs
                    .iter()
                    .position(|(n, _)| n.eq_ignore_ascii_case(&id.value)),
                _ => None,
            } {
                k
            } else {
                let e = self
                    .expr(&o.expr, cx(sel_mode))
                    .map_err(|err| format!("in ORDER BY: {err}"))?;
                let e = if agg_mode {
                    self.extract(e, &keys, &mut aggs)?
                } else {
                    e
                };
                if let Some(k) = outs.iter().position(|(_, oe)| *oe == e) {
                    k
                } else if distinct {
                    return Err(format!(
                        "for SELECT DISTINCT, ORDER BY expression `{}` must appear in the select list",
                        o.expr
                    ));
                } else {
                    hidden.push(e);
                    outs.len() + hidden.len() - 1
                }
            };
            sort.push((idx, desc, nf));
        }
        let qualify = match &s.qualify {
            Some(q) => {
                let e = self
                    .expr(q, cx(sel_mode))
                    .map_err(|err| format!("in QUALIFY: {err}"))?;
                require_bool(&e, "QUALIFY")?;
                Some(if agg_mode {
                    self.extract(e, &keys, &mut aggs)?
                } else {
                    e
                })
            }
            None => None,
        };
        // DISTINCT ON keys: output columns or hidden ones, like ORDER BY.
        let mut on_keys: Vec<usize> = vec![];
        for e in distinct_on.into_iter().flatten() {
            let idx = match position(e) {
                Some(p) => {
                    let k = p?;
                    if k == 0 || k > outs.len() {
                        return Err(format!("DISTINCT ON position {k} is out of range"));
                    }
                    k - 1
                }
                None => {
                    let by_name = match e {
                        ast::Expr::Identifier(id) => outs
                            .iter()
                            .position(|(n, _)| n.eq_ignore_ascii_case(&id.value)),
                        _ => None,
                    };
                    match by_name {
                        Some(k) => k,
                        None => {
                            let x = self
                                .expr(e, cx(sel_mode))
                                .map_err(|err| format!("in DISTINCT ON: {err}"))?;
                            let x = if agg_mode {
                                self.extract(x, &keys, &mut aggs)?
                            } else {
                                x
                            };
                            match outs.iter().position(|(_, oe)| *oe == x) {
                                Some(k) => k,
                                None => {
                                    hidden.push(x);
                                    outs.len() + hidden.len() - 1
                                }
                            }
                        }
                    }
                }
            };
            on_keys.push(idx);
        }
        let distinct_on = s
            .distinct
            .as_ref()
            .is_some_and(|d| matches!(d, ast::Distinct::On(_)));
        self.win_ok = false;
        if agg_mode {
            // Window function inputs are evaluated after aggregation.
            let wins = std::mem::take(&mut self.windows);
            for mut w in wins {
                w.args = w
                    .args
                    .into_iter()
                    .map(|e| self.extract(e, &keys, &mut aggs))
                    .collect::<R<_>>()?;
                w.partition = w
                    .partition
                    .into_iter()
                    .map(|e| self.extract(e, &keys, &mut aggs))
                    .collect::<R<_>>()?;
                let mut order = vec![];
                for (e, d, n) in w.order {
                    order.push((self.extract(e, &keys, &mut aggs)?, d, n));
                }
                w.order = order;
                self.windows.push(w);
            }
        }

        // Subqueries of the select list, HAVING and ORDER BY are joined in
        // before the projection, after aggregation if there is one.
        if agg_mode {
            let pend = std::mem::take(&mut self.pending);
            let mut lifted = vec![];
            for mut p in pend {
                let right: BTreeSet<ColId> = p.right.output().into_iter().collect();
                if let Some(on) = p.on.take() {
                    p.on = Some(self.extract_outer(on, &right, &keys, &mut aggs)?);
                }
                lifted.push(p);
            }
            self.pending = std::mem::take(&mut self.pre_agg);
            plan = self.apply_pending(plan)?;
            self.pending = lifted;
            let mut keys = keys;
            if let Some(g) = &self.grouping {
                // Grouping sets group by the expanded (partly NULL) keys.
                for (k, x) in keys.iter_mut().zip(&g.expanded) {
                    k.1 = x.clone();
                }
            }
            plan = Plan::Aggregate {
                input: Box::new(plan),
                keys,
                aggs,
            };
            plan = self.apply_pending(plan)?;
            if let Some(h) = having {
                plan = Plan::Filter {
                    input: Box::new(plan),
                    pred: h,
                };
            }
        }
        plan = self.apply_pending(plan)?;
        let wins = std::mem::take(&mut self.windows);
        if !wins.is_empty() {
            plan = self.build_windows(plan, wins);
        }
        if let Some(pred) = qualify {
            plan = Plan::Filter {
                input: Box::new(plan),
                pred,
            };
        }
        // unnest() in the SELECT list: a Plan::Unnest under the projection.
        let mut un: Vec<(ColId, Expr)> = vec![];
        for e in outs.iter_mut().map(|o| &mut o.1).chain(hidden.iter_mut()) {
            self.take_unnests(e, &mut un)?;
        }
        if !un.is_empty() {
            let (cols, lists) = un.into_iter().unzip();
            plan = Plan::Unnest {
                input: Box::new(plan),
                cols,
                lists,
            };
        }
        let mut exprs: Vec<(ColId, Expr)> = vec![];
        for (name, e) in &outs {
            let id = self.new_col(name, e.ty);
            exprs.push((id, e.clone()));
        }
        for e in hidden.iter() {
            let id = self.new_col("sort_key", e.ty);
            exprs.push((id, e.clone()));
        }
        let ids: Vec<ColId> = exprs.iter().map(|e| e.0).collect();
        plan = Plan::Project {
            input: Box::new(plan),
            exprs,
        };
        if distinct {
            plan = Plan::Distinct {
                input: Box::new(plan),
            };
        }
        let keys: Vec<SortKey> = sort
            .into_iter()
            .map(|(i, desc, nulls_first)| SortKey {
                col: ids[i],
                desc,
                nulls_first,
            })
            .collect();
        if distinct_on {
            // The first row (in ORDER BY order) of each DISTINCT ON group.
            let rn = self.new_col("row_number", Ty::non_null(Base::BIGINT));
            plan = Plan::Window {
                input: Box::new(plan),
                partition: on_keys.iter().map(|i| ids[*i]).collect(),
                order: keys.clone(),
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
            plan = Plan::Filter {
                input: Box::new(plan),
                pred: fns::binary(
                    Func::Eq,
                    self.col_expr(rn),
                    Expr::lit(Lit::Int(1), Ty::non_null(Base::BIGINT)),
                )?,
            };
        }
        plan = self.sort_limit(plan, keys, limit, offset);
        if !hidden.is_empty() || distinct_on {
            plan = Plan::Project {
                input: Box::new(plan),
                exprs: ids[..outs.len()]
                    .iter()
                    .map(|c| (*c, self.col_expr(*c)))
                    .collect(),
            };
        }
        Ok(Rel {
            plan,
            names: outs.into_iter().map(|o| o.0).collect(),
        })
    }

    fn wildcard<'q>(
        &mut self,
        cols: Vec<(String, ColId)>,
        opts: &'q WildcardAdditionalOptions,
        items: &mut Vec<(String, Item<'q>)>,
    ) -> R<()> {
        if opts.opt_except.is_some() {
            return Err(format!("unsupported wildcard options: *{opts}"));
        }
        let cols: Vec<(String, ColId)> = match &opts.opt_ilike {
            Some(p) => cols
                .into_iter()
                .filter(|(n, _)| like_match(n, &p.pattern, true))
                .collect(),
            None => cols,
        };
        let excluded: Vec<String> = match &opts.opt_exclude {
            None => vec![],
            Some(ast::ExcludeSelectItem::Single(i)) => vec![object_name_last(i)],
            Some(ast::ExcludeSelectItem::Multiple(v)) => v.iter().map(object_name_last).collect(),
        };
        for x in &excluded {
            if !cols.iter().any(|(n, _)| n.eq_ignore_ascii_case(x)) {
                return Err(format!("EXCLUDE column `{x}` not found"));
            }
        }
        let replace: Vec<(&str, &'q ast::Expr)> = match &opts.opt_replace {
            Some(r) => r
                .items
                .iter()
                .map(|x| (x.column_name.value.as_str(), &x.expr))
                .collect(),
            None => vec![],
        };
        for (n, _) in &replace {
            if !cols.iter().any(|(c, _)| c.eq_ignore_ascii_case(n)) {
                return Err(format!(
                    "Column \"{n}\" in REPLACE list not found in FROM clause"
                ));
            }
        }
        let rename: Vec<&ast::IdentWithAlias> = match &opts.opt_rename {
            Some(ast::RenameSelectItem::Single(r)) => vec![r],
            Some(ast::RenameSelectItem::Multiple(v)) => v.iter().collect(),
            None => vec![],
        };
        for r in &rename {
            if !cols
                .iter()
                .any(|(c, _)| c.eq_ignore_ascii_case(&r.ident.value))
            {
                return Err(format!(
                    "Column \"{}\" in RENAME list not found in FROM clause",
                    r.ident.value
                ));
            }
        }
        for (n, c) in cols {
            if excluded.iter().any(|x| x.eq_ignore_ascii_case(&n)) {
                continue;
            }
            let name = rename
                .iter()
                .find(|r| r.ident.value.eq_ignore_ascii_case(&n))
                .map_or(n.clone(), |r| r.alias.value.clone());
            match replace.iter().find(|(r, _)| r.eq_ignore_ascii_case(&n)) {
                Some((_, e)) => items.push((name, Item::Expr(std::borrow::Cow::Borrowed(*e)))),
                None => items.push((name, Item::Col(c))),
            }
        }
        Ok(())
    }

    /// A select item with `COLUMNS(...)`: one item per matching column, the
    /// call replaced by a reference to it.
    fn columns_items<'q>(
        &mut self,
        e: &ast::Expr,
        alias: Option<&str>,
        scope: &Scope,
        items: &mut Vec<(String, Item<'q>)>,
    ) -> R<()> {
        let mut arg: Option<ast::FunctionArguments> = None;
        let _ = ast::visit_expressions(e, |x| {
            if let ast::Expr::Function(f) = x {
                if func_name(f) == "columns" && arg.is_none() {
                    arg = Some(f.args.clone());
                }
            }
            std::ops::ControlFlow::<()>::Continue(())
        });
        let arg = arg.unwrap();
        // Visible columns, with a name that reaches each unambiguously.
        let mut cols: Vec<(String, ColId, ast::Expr)> = vec![];
        for en in &scope.entries {
            for (n, c) in en.cols.iter().filter(|c| !en.hidden.contains(&c.1)) {
                let r = if en.alias.is_empty() {
                    ast::Expr::Identifier(ast::Ident::with_quote('"', n.clone()))
                } else {
                    ast::Expr::CompoundIdentifier(vec![
                        ast::Ident::with_quote('"', en.alias.clone()),
                        ast::Ident::with_quote('"', n.clone()),
                    ])
                };
                cols.push((n.clone(), *c, r));
            }
        }
        let args = match &arg {
            ast::FunctionArguments::List(l) if l.args.len() == 1 => &l.args[0],
            _ => return Err(format!("COLUMNS() takes one argument: {e}")),
        };
        let chosen: Vec<(String, ColId, ast::Expr)> = match args {
            FunctionArg::Unnamed(FunctionArgExpr::Wildcard) => cols,
            FunctionArg::Unnamed(FunctionArgExpr::WildcardWithOptions(o)) => {
                let mut tmp = vec![];
                let plain: Vec<(String, ColId)> = cols.iter().map(|c| (c.0.clone(), c.1)).collect();
                self.wildcard(plain, o, &mut tmp)?;
                tmp.into_iter()
                    .filter_map(|(n, it)| match it {
                        Item::Col(c) => cols.iter().find(|x| x.1 == c).cloned().map(|mut x| {
                            x.0 = n;
                            x
                        }),
                        Item::Expr(_) => None,
                    })
                    .collect()
            }
            FunctionArg::Unnamed(FunctionArgExpr::Expr(x)) => match x {
                ast::Expr::Value(v) => {
                    let Value::SingleQuotedString(p) = &v.value else {
                        return Err(format!("COLUMNS() needs a regex, a list or a lambda: {e}"));
                    };
                    let re = crate::minire::Regex::new(p).map_err(|err| {
                        format!("COLUMNS(): invalid regular expression '{p}': {err}")
                    })?;
                    let m: Vec<_> = cols.into_iter().filter(|c| re.is_match(&c.0)).collect();
                    if m.is_empty() {
                        return Err(format!(
                            "No matching columns found that match regex \"{p}\""
                        ));
                    }
                    m
                }
                ast::Expr::Array(a) => {
                    let mut m = vec![];
                    for n in &a.elem {
                        let name = match n {
                            ast::Expr::Value(v) => match &v.value {
                                Value::SingleQuotedString(s) => s.clone(),
                                _ => {
                                    return Err(format!(
                                        "COLUMNS() list entries must be strings: {e}"
                                    ))
                                }
                            },
                            _ => {
                                return Err(format!("COLUMNS() list entries must be strings: {e}"))
                            }
                        };
                        let c = cols
                            .iter()
                            .find(|c| c.0.eq_ignore_ascii_case(&name))
                            .ok_or_else(|| {
                                format!("Column \"{name}\" referenced by COLUMNS() not found")
                            })?;
                        m.push(c.clone());
                    }
                    m
                }
                ast::Expr::Lambda(l) => {
                    if l.syntax == ast::LambdaSyntax::Arrow {
                        return Err("Deprecated lambda arrow (->) detected. Please use the lambda syntax, i.e. lambda x: x + 1".into());
                    }
                    let ast::OneOrManyWithParens::One(p) = &l.params else {
                        return Err(format!("COLUMNS() lambda takes one parameter: {e}"));
                    };
                    let mut m = vec![];
                    for c in cols {
                        if lambda_bool(&l.body, &p.name.value, &c.0)? {
                            m.push(c);
                        }
                    }
                    m
                }
                _ => return Err(format!("COLUMNS() needs a regex, a list or a lambda: {e}")),
            },
            _ => return Err(format!("unsupported COLUMNS() argument: {e}")),
        };
        let bare = matches!(e, ast::Expr::Function(f) if func_name(f) == "columns");
        for (name, c, r) in chosen {
            if bare {
                items.push((alias.map_or(name, str::to_string), Item::Col(c)));
                continue;
            }
            let mut x = e.clone();
            let _ = ast::visit_expressions_mut(&mut x, |y| {
                if matches!(y, ast::Expr::Function(f) if func_name(f) == "columns") {
                    *y = r.clone();
                }
                std::ops::ControlFlow::<()>::Continue(())
            });
            let n = match alias {
                Some(a) => a.to_string(),
                None => expr_name(&strip_qualifiers(&x)),
            };
            items.push((n, Item::Expr(std::borrow::Cow::Owned(x))));
        }
        Ok(())
    }

    /// Rewrites a post-aggregation expression: GROUP BY keys and aggregate
    /// calls become references to the Aggregate's output columns.
    fn extract(
        &mut self,
        e: Expr,
        keys: &[(ColId, Expr)],
        aggs: &mut Vec<(ColId, AggCall)>,
    ) -> R<Expr> {
        if let Some((id, k)) = keys.iter().find(|(_, k)| *k == e) {
            return Ok(Expr::col(*id, k.ty.storable()));
        }
        let ty = e.ty;
        Ok(match e.kind {
            ExprKind::Col(c) if self.subq_cols.contains(&c) => e,
            // An outer column is constant for each evaluation of a subquery.
            ExprKind::Col(c) if self.free.last().is_some_and(|f| f.contains(&c)) => e,
            ExprKind::Agg(call)
                if call.exprs().any(|a| {
                    a.col_set()
                        .iter()
                        .any(|c| self.subq_cols.contains(c) && !self.pre_agg_cols.contains(c))
                }) =>
            {
                return Err("this subquery inside an aggregate function is not supported yet".into())
            }
            ExprKind::Agg(call) => {
                let id = match aggs.iter().find(|(_, a)| *a == *call) {
                    Some((id, _)) => *id,
                    None => {
                        let name = format!("{:?}", call.kind).to_lowercase();
                        let id = self.new_col(&name, call.ty);
                        aggs.push((id, *call));
                        id
                    }
                };
                self.col_expr(id)
            }
            ExprKind::Col(c) => {
                return Err(format!(
                    "column `{}` must appear in the GROUP BY clause or be used in an aggregate function",
                    self.cols[c].name
                ))
            }
            ExprKind::Lit(_) => e,
            ExprKind::Call(f, args) => {
                let args = args.into_iter().map(|a| self.extract(a, keys, aggs)).collect::<R<Vec<_>>>()?;
                Expr {
                    kind: ExprKind::Call(f, args),
                    ty,
                }
            }
            ExprKind::Case(whens, els) => {
                let mut w = vec![];
                for (c, r) in whens {
                    w.push((self.extract(c, keys, aggs)?, self.extract(r, keys, aggs)?));
                }
                let els = match els {
                    Some(x) => Some(Box::new(self.extract(*x, keys, aggs)?)),
                    None => None,
                };
                Expr {
                    kind: ExprKind::Case(w, els),
                    ty,
                }
            }
        })
    }

    // --------------------------------------------------------- expressions

    fn expr(&mut self, e: &ast::Expr, cx: Cx) -> R<Expr> {
        use ast::Expr as E;
        Ok(match e {
            E::Identifier(id) if hash_ref(id).is_some() => {
                // `#n` outside ORDER BY: the n-th column of the FROM clause.
                let n = hash_ref(id).unwrap();
                let cols: Vec<ColId> = cx
                    .scope
                    .entries
                    .iter()
                    .flat_map(|e| {
                        e.cols
                            .iter()
                            .filter(|c| !e.hidden.contains(&c.1))
                            .map(|c| c.1)
                    })
                    .collect();
                match n.checked_sub(1).and_then(|i| cols.get(i)) {
                    Some(c) => self.col_expr(*c),
                    None => {
                        return Err(format!("positional reference {} is out of range", id.value))
                    }
                }
            }
            E::Identifier(id)
                if self
                    .lambda_params
                    .iter()
                    .any(|(n, _)| n.eq_ignore_ascii_case(&id.value)) =>
            {
                let c = self
                    .lambda_params
                    .iter()
                    .rev()
                    .find(|(n, _)| n.eq_ignore_ascii_case(&id.value))
                    .unwrap()
                    .1;
                self.col_expr(c)
            }
            E::Identifier(id) => match self.lookup(cx.scope, None, &id.value)? {
                Some(c) => self.col_expr(c),
                None => {
                    // Fall back to a SELECT alias (without allowing self-reference).
                    if let Some(i) = cx
                        .aliases
                        .iter()
                        .position(|(n, _)| n.eq_ignore_ascii_case(&id.value))
                    {
                        let rest: Vec<(String, &ast::Expr)> = cx
                            .aliases
                            .iter()
                            .enumerate()
                            .filter(|(j, _)| *j != i)
                            .map(|(_, a)| a.clone())
                            .collect();
                        return self.expr(
                            cx.aliases[i].1,
                            Cx {
                                aliases: &rest,
                                ..cx
                            },
                        );
                    }
                    if let Some(c) = self.lookup_outer(None, &id.value) {
                        return Ok(self.col_expr(c));
                    }
                    return Err(self.unknown_column(cx.scope, &id.value));
                }
            },
            E::CompoundIdentifier(ids) => {
                let k = ids.len();
                let (q, n) = (&ids[k - 2].value, &ids[k - 1].value);
                match self.lookup(cx.scope, Some(q), n) {
                    Ok(Some(c)) => self.col_expr(c),
                    res => match self.lookup_outer(Some(q), n) {
                        Some(c) => self.col_expr(c),
                        None => {
                            // A STRUCT column's fields: `t.col.f...` or `col.f...`.
                            let mut found = None;
                            if k >= 3 {
                                if let Ok(Some(c)) =
                                    self.lookup(cx.scope, Some(&ids[0].value), &ids[1].value)
                                {
                                    found = Some((c, 2));
                                } else if let Some(c) =
                                    self.lookup_outer(Some(&ids[0].value), &ids[1].value)
                                {
                                    found = Some((c, 2));
                                }
                            }
                            if found.is_none() {
                                if let Ok(Some(c)) = self.lookup(cx.scope, None, &ids[0].value) {
                                    found = Some((c, 1));
                                } else if let Some(c) = self.lookup_outer(None, &ids[0].value) {
                                    found = Some((c, 1));
                                }
                            }
                            match found {
                                Some((c, at)) if self.cols[c].ty.base.fields().is_some() => {
                                    let mut x = self.col_expr(c);
                                    for f in &ids[at..] {
                                        x = crate::nested::field(x, &f.value)?;
                                    }
                                    x
                                }
                                _ => {
                                    res?;
                                    return Err(self.unknown_column(cx.scope, &format!("{q}.{n}")));
                                }
                            }
                        }
                    },
                }
            }
            E::Array(a) => {
                let elems = a
                    .elem
                    .iter()
                    .map(|x| self.expr(x, cx))
                    .collect::<R<Vec<_>>>()?;
                crate::nested::list_value(elems)?
            }
            E::Dictionary(fields) => {
                let mut fs = vec![];
                for f in fields {
                    fs.push((f.key.value.clone(), self.expr(&f.value, cx)?));
                }
                crate::nested::struct_pack(fs)?
            }
            E::Map(m) => {
                let mut ps = vec![];
                for en in &m.entries {
                    ps.push((self.expr(&en.key, cx)?, self.expr(&en.value, cx)?));
                }
                crate::nested::map_value(ps)?
            }
            E::CompoundFieldAccess { root, access_chain } => {
                let mut x = self.expr(root, cx)?;
                for a in access_chain {
                    x = match a {
                        ast::AccessExpr::Dot(ast::Expr::Identifier(id)) => {
                            crate::nested::field(x, &id.value)?
                        }
                        ast::AccessExpr::Subscript(ast::Subscript::Index { index }) => {
                            let i = self.expr(index, cx)?;
                            crate::nested::index(x, i)?
                        }
                        ast::AccessExpr::Subscript(ast::Subscript::Slice {
                            lower_bound,
                            upper_bound,
                            stride: None,
                        }) => {
                            let b = lower_bound.as_ref().map(|b| self.expr(b, cx)).transpose()?;
                            let e = upper_bound.as_ref().map(|b| self.expr(b, cx)).transpose()?;
                            crate::nested::slice(x, b, e)?
                        }
                        other => return Err(format!("unsupported subscript: {other}")),
                    };
                }
                x
            }
            E::Value(v) => literal(v)?,
            E::Nested(inner) => self.expr(inner, cx)?,
            E::Collate { expr, collation } => {
                let mut x = self.expr(expr, cx)?;
                if x.ty.base == Base::Null {
                    x = fns::cast(x, Base::Text);
                }
                if x.ty.base != Base::Text {
                    return Err(format!(
                        "COLLATE applies to VARCHAR, not {}",
                        x.ty.base.sql_name()
                    ));
                }
                let mut coll = 0u16;
                let parts: Vec<String> = collation
                    .0
                    .iter()
                    .map(|p| p.as_ident().map_or(p.to_string(), |i| i.value.clone()))
                    .collect();
                for part in parts.iter().flat_map(|p| p.split('.')) {
                    coll |= match part.to_ascii_lowercase().as_str() {
                        "nocase" => crate::types::COLL_NOCASE,
                        "noaccent" => crate::types::COLL_NOACCENT,
                        "c" | "posix" | "binary" => 0,
                        "nfc" if crate::types::has_icu(coll) => {
                            return Err(format!(
                                "Binder Error: Cannot combine collation types and \"{part}\""
                            ))
                        }
                        "nfc" => crate::types::COLL_NFC,
                        other => match crate::types::icu_coll(other) {
                            Some(_)
                                if crate::types::has_icu(coll)
                                    || coll & crate::types::COLL_NFC != 0 =>
                            {
                                return Err(format!(
                                    "Binder Error: Cannot combine collation types and \"{part}\""
                                ))
                            }
                            Some(c) => c,
                            None => {
                                return Err(format!(
                                    "Catalog Error: Collation with name {part} does not exist!"
                                ))
                            }
                        },
                    };
                }
                x.ty = x.ty.with_coll(coll);
                x
            }
            E::BinaryOp { left, op, right } => {
                use BinaryOperator as B;
                let l = self.expr(left, cx)?;
                let r = self.expr(right, cx)?;
                // Operators that are functions in disguise.
                let named = match op {
                    B::PGExp => Some(("power", false)),
                    B::BitwiseAnd => Some(("&", false)),
                    B::BitwiseOr => Some(("|", false)),
                    B::BitwiseXor | B::PGBitwiseXor => Some(("xor", false)),
                    B::PGBitwiseShiftLeft => Some(("<<", false)),
                    B::PGBitwiseShiftRight => Some((">>", false)),
                    B::PGRegexMatch => Some(("regexp_matches", false)),
                    B::PGRegexNotMatch => Some(("regexp_matches", true)),
                    B::PGStartsWith => Some(("starts_with", false)),
                    _ => None,
                };
                match op {
                    _ if named.is_some() => {
                        let (name, negate) = named.unwrap();
                        let x = fns::scalar(name, vec![l, r])?;
                        if negate {
                            fns::not(x)?
                        } else {
                            x
                        }
                    }
                    B::PGRegexIMatch | B::PGRegexNotIMatch => {
                        let i = Expr::lit(Lit::Text("i".into()), Ty::non_null(Base::Text));
                        let x = fns::scalar("regexp_matches", vec![l, r, i])?;
                        if matches!(op, B::PGRegexNotIMatch) {
                            fns::not(x)?
                        } else {
                            x
                        }
                    }
                    B::PGLikeMatch | B::PGNotLikeMatch => {
                        fns::like(l, r, false, matches!(op, B::PGNotLikeMatch))?
                    }
                    B::PGILikeMatch | B::PGNotILikeMatch => {
                        fns::like(l, r, true, matches!(op, B::PGNotILikeMatch))?
                    }
                    BinaryOperator::StringConcat
                        if l.ty.base.elem().is_some() || r.ty.base.elem().is_some() =>
                    {
                        fns::scalar("list_concat", vec![l, r])?
                    }
                    B::Arrow => fns::scalar("json_extract", vec![l, r])?,
                    B::LongArrow => fns::scalar("json_extract_string", vec![l, r])?,
                    _ => fns::binary(binop_func(op)?, l, r)?,
                }
            }
            E::UnaryOp { op, expr } => {
                let x = self.expr(expr, cx)?;
                match op {
                    UnaryOperator::Not => fns::not(x)?,
                    UnaryOperator::Minus => fns::neg(x)?,
                    UnaryOperator::Plus => {
                        if !x.ty.is_numeric() {
                            return Err(type_err("unary + needs a number", &[&x]));
                        }
                        x
                    }
                    UnaryOperator::BitwiseNot => fns::scalar("~", vec![x])?,
                    UnaryOperator::PGAbs => fns::scalar("abs", vec![x])?,
                    UnaryOperator::PGSquareRoot => fns::scalar("sqrt", vec![x])?,
                    UnaryOperator::PGCubeRoot => fns::scalar("cbrt", vec![x])?,
                    UnaryOperator::PGPostfixFactorial | UnaryOperator::PGPrefixFactorial => {
                        fns::scalar("factorial", vec![x])?
                    }
                    other => return Err(format!("unsupported operator {other}")),
                }
            }
            E::IsNull(x) => fns::is_null(self.expr(x, cx)?, false),
            E::IsNotNull(x) => fns::is_null(self.expr(x, cx)?, true),
            E::IsDistinctFrom(a, b) => fns::distinct(self.expr(a, cx)?, self.expr(b, cx)?, false)?,
            E::IsNotDistinctFrom(a, b) => {
                fns::distinct(self.expr(a, cx)?, self.expr(b, cx)?, true)?
            }
            E::IsTrue(x) | E::IsNotTrue(x) | E::IsFalse(x) | E::IsNotFalse(x) => {
                let x = self.expr(x, cx)?;
                require_bool(&x, "IS TRUE / IS FALSE")?;
                let (b, negated) = match e {
                    E::IsTrue(_) => (true, true),
                    E::IsNotTrue(_) => (true, false),
                    E::IsFalse(_) => (false, true),
                    _ => (false, false),
                };
                fns::distinct(
                    x,
                    Expr::lit(Lit::Bool(b), Ty::non_null(Base::Bool)),
                    negated,
                )?
            }
            E::In {
                expr,
                target: ast::InTarget::List(list),
                negated,
                ..
            } => {
                let x = self.expr(expr, cx)?;
                let mut acc: Option<Expr> = None;
                for item in list {
                    let t = self.expr(item, cx)?;
                    let c = fns::binary(Func::Eq, x.clone(), t)?;
                    acc = Some(match acc {
                        None => c,
                        Some(a) => fns::binary(Func::Or, a, c)?,
                    });
                }
                let t = acc.ok_or("empty IN list")?;
                if *negated {
                    fns::not(t)?
                } else {
                    t
                }
            }
            E::Between {
                expr,
                negated,
                low,
                high,
            } => {
                let x = self.expr(expr, cx)?;
                let lo = self.expr(low, cx)?;
                let hi = self.expr(high, cx)?;
                let t = fns::binary(
                    Func::And,
                    fns::binary(Func::Ge, x.clone(), lo)?,
                    fns::binary(Func::Le, x, hi)?,
                )?;
                if *negated {
                    fns::not(t)?
                } else {
                    t
                }
            }
            E::Like {
                negated,
                any,
                expr,
                pattern,
                escape_char,
            }
            | E::ILike {
                negated,
                any,
                expr,
                pattern,
                escape_char,
            } => {
                if *any {
                    return Err(format!("unsupported LIKE form: {e}"));
                }
                let x = self.expr(expr, cx)?;
                let p = self.expr(pattern, cx)?;
                let ci = matches!(e, E::ILike { .. });
                match escape_char {
                    None => fns::like(x, p, ci, *negated)?,
                    Some(esc) => {
                        let esc = self.expr(esc, cx)?;
                        let name = if ci { "ilike_escape" } else { "like_escape" };
                        let m = fns::scalar(name, vec![x, p, esc])?;
                        if *negated {
                            fns::not(m)?
                        } else {
                            m
                        }
                    }
                }
            }
            E::SimilarTo {
                negated,
                expr,
                pattern,
                escape_char,
            } => {
                if escape_char.is_some() {
                    return Err(format!("unsupported SIMILAR TO form: {e}"));
                }
                let x = self.expr(expr, cx)?;
                let p = self.expr(pattern, cx)?;
                let m = fns::scalar("regexp_full_match", vec![x, p])?;
                if *negated {
                    fns::not(m)?
                } else {
                    m
                }
            }
            E::Position { expr, r#in } => {
                let needle = self.expr(expr, cx)?;
                fns::scalar("strpos", vec![self.expr(r#in, cx)?, needle])?
            }
            E::Case {
                operand,
                conditions,
                else_result,
                ..
            } => {
                let op = match operand {
                    Some(o) => Some(self.expr(o, cx)?),
                    None => None,
                };
                let mut whens = vec![];
                for w in conditions {
                    let (c, r) = (&w.condition, &w.result);
                    let c = self.expr(c, cx)?;
                    let c = match &op {
                        Some(o) => fns::binary(Func::Eq, o.clone(), c)?,
                        None => c,
                    };
                    whens.push((c, self.expr(r, cx)?));
                }
                let els = match else_result {
                    Some(x) => Some(self.expr(x, cx)?),
                    None => None,
                };
                fns::case(whens, els)?
            }
            E::Cast {
                kind,
                expr,
                data_type,
                format,
            } => {
                if format.is_some() {
                    return Err(format!("unsupported cast: {e}"));
                }
                let x = self.expr(expr, cx)?;
                let base = fns::type_base(&data_type.to_string())?;
                fns::check_cast(x.ty.base, base)?;
                match kind {
                    CastKind::Cast | CastKind::DoubleColon => fns::cast(x, base),
                    CastKind::TryCast | CastKind::SafeCast => fns::try_cast(x, base),
                }
            }
            E::TypedString(ast::TypedString {
                data_type, value, ..
            }) => {
                let value = match &value.value {
                    Value::SingleQuotedString(s) | Value::DoubleQuotedString(s) => s.clone(),
                    other => other.to_string(),
                };
                let base = fns::type_base(&data_type.to_string())?;
                let t = Expr::lit(Lit::Text(value.clone()), Ty::non_null(Base::Text));
                let x = fns::cast(t, base);
                // TIMESTAMPTZ and TIMETZ literals depend on the session
                // time zone (TIMETZ ones are checked here, read when the
                // program runs).
                let ok = match base {
                    Base::TimestampTz => true,
                    Base::TimeTz => timetz_syntax(&value),
                    Base::Blob => blob_syntax(&value),
                    _ => matches!(x.kind, ExprKind::Lit(_)),
                };
                if !ok {
                    return Err(format!(
                        "Conversion Error: invalid {} literal '{value}'",
                        base.sql_name()
                    ));
                }
                x
            }
            E::Interval(iv) => self.interval(iv, cx)?,
            E::AtTimeZone {
                timestamp,
                time_zone,
            } => {
                let ts = self.expr(timestamp, cx)?;
                let tz = self.expr(time_zone, cx)?;
                fns::scalar("timezone", vec![tz, ts])?
            }
            E::Extract { field, expr, .. } => {
                let name = field.to_string();
                let lower = name.to_ascii_lowercase();
                if matches!(
                    lower.as_str(),
                    "timezone" | "timezone_hour" | "timezone_minute"
                ) {
                    let x = self.expr(expr, cx)?;
                    return fns::scalar(
                        "date_part",
                        vec![Expr::lit(Lit::Text(lower), Ty::non_null(Base::Text)), x],
                    );
                }
                let part = Part::parse(&name)
                    .ok_or_else(|| format!("unsupported EXTRACT field `{name}`"))?;
                fns::scalar(
                    "date_part",
                    vec![
                        Expr::lit(
                            Lit::Text(format!("{part:?}").to_lowercase()),
                            Ty::non_null(Base::Text),
                        ),
                        self.expr(expr, cx)?,
                    ],
                )
                .or_else(|_| {
                    fns::scalar(
                        "date_part",
                        vec![
                            Expr::lit(Lit::Text(name.to_lowercase()), Ty::non_null(Base::Text)),
                            self.expr(expr, cx)?,
                        ],
                    )
                })?
            }
            E::Substring {
                expr,
                substring_from,
                substring_for,
                ..
            } => {
                let mut args = vec![self.expr(expr, cx)?];
                args.push(match substring_from {
                    Some(f) => self.expr(f, cx)?,
                    None => Expr::lit(Lit::Int(1), Ty::non_null(Base::BIGINT)),
                });
                if let Some(f) = substring_for {
                    args.push(self.expr(f, cx)?);
                }
                fns::scalar("substr", args)?
            }
            E::Trim {
                expr,
                trim_where,
                trim_what,
                trim_characters,
            } => {
                let name = match trim_where {
                    Some(ast::TrimWhereField::Leading) => "ltrim",
                    Some(ast::TrimWhereField::Trailing) => "rtrim",
                    _ => "trim",
                };
                let mut args = vec![self.expr(expr, cx)?];
                match (trim_what, trim_characters) {
                    (None, None) => {}
                    (Some(w), None) => args.push(self.expr(w, cx)?),
                    (None, Some(c)) if c.len() == 1 => args.push(self.expr(&c[0], cx)?),
                    _ => return Err(format!("unsupported TRIM form: {e}")),
                }
                fns::scalar(name, args)?
            }
            E::Floor { expr, field } | E::Ceil { expr, field } => {
                if !matches!(
                    field,
                    ast::CeilFloorKind::DateTimeField(ast::DateTimeField::NoDateTime)
                ) {
                    return Err(format!("unsupported form: {e}"));
                }
                let name = if matches!(e, E::Floor { .. }) {
                    "floor"
                } else {
                    "ceil"
                };
                fns::scalar(name, vec![self.expr(expr, cx)?])?
            }
            E::Function(f) => self.function(f, cx)?,
            E::Subquery(q) => self.scalar_subquery(q, cx)?,
            E::Exists { subquery, negated } => self.exists(subquery, *negated, cx, false)?,
            E::In {
                expr,
                target: ast::InTarget::Subquery(subquery),
                negated,
                ..
            } => self.in_subquery(expr, subquery, Func::Eq, *negated, cx, false)?,
            E::AnyOp {
                left,
                compare_op,
                right,
                ..
            } => {
                let E::Subquery(q) = right.as_ref() else {
                    return Err(format!("ANY needs a subquery: {e}"));
                };
                self.in_subquery(left, q, binop_func(compare_op)?, false, cx, false)?
            }
            E::AllOp {
                left,
                compare_op,
                right,
            } => {
                // x op ALL (S) = NOT (x op' ANY (S)), op' the opposite comparison.
                let E::Subquery(q) = right.as_ref() else {
                    return Err(format!("ALL needs a subquery: {e}"));
                };
                let op = match binop_func(compare_op)? {
                    Func::Eq => Func::Ne,
                    Func::Ne => Func::Eq,
                    Func::Lt => Func::Ge,
                    Func::Le => Func::Gt,
                    Func::Gt => Func::Le,
                    Func::Ge => Func::Lt,
                    _ => return Err(format!("ALL needs a comparison: {e}")),
                };
                self.in_subquery(left, q, op, true, cx, false)?
            }
            other => return Err(format!("unsupported expression: {other}")),
        })
    }

    fn function(&mut self, f: &ast::Function, cx: Cx) -> R<Expr> {
        let name = func_name(f);
        if f.over.is_some() {
            return self.window_call(f, &name, cx);
        }
        if f.null_treatment.is_some() {
            return Err(format!("unsupported function syntax: {f}"));
        }
        if name == "struct_pack" {
            let FunctionArguments::List(l) = &f.args else {
                return Err(format!("struct_pack() needs named arguments: {f}"));
            };
            let mut fields = vec![];
            for a in &l.args {
                let (n, e) = match a {
                    FunctionArg::Named {
                        name,
                        arg: FunctionArgExpr::Expr(e),
                        ..
                    } => (name.value.clone(), e),
                    FunctionArg::ExprNamed {
                        name: ast::Expr::Identifier(name),
                        arg: FunctionArgExpr::Expr(e),
                        ..
                    } => (name.value.clone(), e),
                    FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => (expr_name(e), e),
                    _ => return Err(format!("unsupported struct_pack argument `{a}`")),
                };
                fields.push((n, self.expr(e, cx)?));
            }
            return crate::nested::struct_pack(fields);
        }
        if let Some(kind) = lambda_kind(&name) {
            return self.lambda_call(f, &name, kind, cx);
        }
        if name == "unnest" {
            // A placeholder, replaced by a column of a Plan::Unnest under
            // the SELECT list (see `take_unnests`).
            let (raw, _, _) = func_args(f)?;
            if raw.len() != 1 {
                return Err(format!("unnest() takes one list: {f}"));
            }
            let mut l = self.expr(raw[0], cx)?;
            if l.ty.base == Base::Null {
                l = fns::cast(l, Base::list(Ty::new(Base::INTEGER, true)));
            }
            let Some(t) = l.ty.base.elem() else {
                return Err(if l.ty.base.fields().is_some() {
                    format!("unnest() of a STRUCT is not supported yet: {f}")
                } else {
                    format!("unnest() needs a LIST: {f}")
                });
            };
            return Ok(Expr {
                kind: ExprKind::Call(Func::Rt("__unnest"), vec![l]),
                ty: Ty::new(t.base, true),
            });
        }
        let (raw, star, distinct) = func_args(f)?;
        // percentile_cont(q) WITHIN GROUP (ORDER BY x): quantile_cont(x, q),
        // with a negative q for DESC.
        let within = !f.within_group.is_empty();
        let name = match name.as_str() {
            "percentile_cont" | "percentile_disc" | "mode" if within => {
                if f.within_group.len() != 1 {
                    return Err(format!("WITHIN GROUP needs exactly one ORDER BY key: {f}"));
                }
                name.replacen("percentile", "quantile", 1)
            }
            _ if within => return Err(format!("unsupported WITHIN GROUP: {f}")),
            _ => name,
        };
        if name == "grouping" || name == "grouping_id" {
            return self.grouping_call(f, &raw, cx);
        }
        if fns::is_aggregate(&name) {
            let AggMode::Allowed { global } = cx.agg else {
                let AggMode::Forbidden(clause) = cx.agg else {
                    unreachable!()
                };
                return Err(if clause == "aggregate arguments" {
                    format!("nested aggregate functions are not allowed: {f}")
                } else {
                    format!("aggregate functions are not allowed in {clause}: {f}")
                });
            };
            let inner = Cx {
                agg: AggMode::Forbidden("aggregate arguments"),
                ..cx
            };
            let mark = self.pending.len();
            let mut args = vec![];
            if within {
                let o = &f.within_group[0];
                args.push(self.expr(&o.expr, inner)?);
                if name != "mode" {
                    if raw.len() != 1 {
                        return Err(format!("{name}() takes one quantile: {f}"));
                    }
                    let q = self.expr(raw[0], inner)?;
                    args.push(if desc(o) { fns::neg(q)? } else { q });
                } else if !raw.is_empty() {
                    return Err(format!("mode() WITHIN GROUP takes no arguments: {f}"));
                }
            } else {
                for a in raw {
                    args.push(self.expr(a, inner)?);
                }
            }
            let filter = match &f.filter {
                Some(x) => {
                    let mut e = self.expr(x, inner)?;
                    if e.ty.base == Base::Null {
                        e = Expr::lit(Lit::Bool(false), Ty::non_null(Base::Bool));
                    }
                    require_bool(&e, "FILTER")?;
                    Some(e)
                }
                None => None,
            };
            let mut order = vec![];
            for o in func_order_by(f) {
                let e = self.expr(&o.expr, inner)?;
                order.push((e, desc(o), nulls_first(o)));
            }
            // Subqueries in aggregate arguments are joined before aggregation.
            let pre: Vec<Pending> = self.pending.drain(mark..).collect();
            for p in &pre {
                self.pre_agg_cols.extend(p.right_cols());
            }
            self.pre_agg.extend(pre);
            let mut call = fns::aggregate(&name, args, star, distinct, global)
                .map_err(|e| format!("{e}: {f}"))?;
            if filter.is_some() && !matches!(call.kind, AggKind::Count | AggKind::CountStar) {
                call.ty.nullable = true; // no row may pass the filter
            }
            call.filter = filter;
            // Only some aggregates depend on the order of their input.
            if !order.is_empty() && fns::agg_order_matters(&call) {
                if order.len() > 64 {
                    return Err(format!("too many ORDER BY keys in {f}"));
                }
                call.order = order;
            }
            let ty = call.ty;
            return Ok(Expr {
                kind: ExprKind::Agg(Box::new(call)),
                ty,
            });
        }
        if star || distinct {
            return Err(format!("unsupported function call: {f}"));
        }
        let mut args = vec![];
        for a in raw {
            args.push(self.expr(a, cx)?);
        }
        fns::scalar(&name, args)
    }
}

impl Binder<'_> {
    /// `INTERVAL '1 day 2 hours'`, `INTERVAL '3' DAY`, `INTERVAL 3 DAY` and
    /// `INTERVAL (n) DAY` (n times one day).
    fn interval(&mut self, iv: &ast::Interval, cx: Cx) -> R<Expr> {
        let shown = format!("INTERVAL {iv}");
        if iv.last_field.is_some() {
            return Err(format!("unsupported interval: {shown}"));
        }
        let field = iv.leading_field.as_ref().map(|f| f.to_string());
        let parse = |text: &str| -> R<Expr> {
            let (m, d, u) = crate::temporal::parse_interval(text)
                .ok_or_else(|| format!("Conversion Error: invalid interval '{text}'"))?;
            Ok(Expr::lit(
                Lit::Interval(m, d, u),
                Ty::non_null(Base::Interval),
            ))
        };
        let v = self.expr(&iv.value, cx)?;
        match (&v.kind, &field) {
            (ExprKind::Lit(Lit::Text(t)), None) => parse(t),
            (ExprKind::Lit(Lit::Text(t)), Some(f)) => parse(&format!("{t} {f}")),
            (ExprKind::Lit(Lit::Int(i)), Some(f)) => parse(&format!("{i} {f}")),
            (ExprKind::Lit(Lit::Decimal(_)), Some(f)) => parse(&format!("{} {f}", iv.value)),
            (_, Some(f)) if v.ty.base.is_int() || v.ty.base == Base::Null => {
                fns::binary(Func::Mul, v, parse(&format!("1 {f}"))?)
            }
            _ => Err(format!("unsupported interval: {shown}")),
        }
    }
}

fn rename(mut names: Vec<String>, cols: &[ast::Ident]) -> R<Vec<String>> {
    if cols.len() > names.len() {
        return Err(format!(
            "{} column aliases given but the relation has only {} columns",
            cols.len(),
            names.len()
        ));
    }
    for (n, a) in names.iter_mut().zip(cols) {
        *n = a.value.clone();
    }
    Ok(names)
}

fn literal(v: &Value) -> R<Expr> {
    Ok(match v {
        Value::Number(n, _) => {
            let sci = n.contains(['e', 'E']);
            if let Ok(i) = n.parse::<i128>() {
                Expr::lit(Lit::Int(i), Ty::non_null(Base::Int(IntW::of_literal(i))))
            } else if let Some((v, w, sc)) = crate::temporal::parse_decimal(n).filter(|_| !sci) {
                // `1.50` is DECIMAL(3,2).
                Expr::lit(Lit::Decimal(v), Ty::non_null(Base::Decimal(w, sc)))
            } else if let Ok(f) = n.parse::<f64>() {
                Expr::lit(Lit::Float(f), Ty::non_null(Base::Float))
            } else {
                return Err(format!("invalid number `{n}`"));
            }
        }
        Value::SingleQuotedString(s)
        | Value::EscapedStringLiteral(s)
        | Value::NationalStringLiteral(s)
        | Value::TripleSingleQuotedString(s) => {
            Expr::lit(Lit::Text(s.clone()), Ty::non_null(Base::Text))
        }
        Value::Boolean(b) => Expr::lit(Lit::Bool(*b), Ty::non_null(Base::Bool)),
        Value::Null => Expr::lit(Lit::Null, Ty::new(Base::Null, true)),
        other => return Err(format!("unsupported literal `{other}`")),
    })
}

// ------------------------------------------------------------- subqueries
//
// A subquery in an expression becomes a join of the enclosing query's plan
// with the subquery's plan. Correlated subqueries are decorrelated first:
// predicates referencing outer columns are pulled up out of the subquery and
// become the join condition (under an aggregate, the inner sides of
// equalities become extra grouping keys).
//
// - EXISTS: mark join (semi / anti join directly in WHERE)
// - x IN (SELECT y ...): mark joins implementing three-valued logic: TRUE
//   if some y = x; else NULL if x is NULL and the subquery is non-empty, or
//   some y is NULL; else FALSE (semi join directly in WHERE)
// - scalar subquery: single join (an error if a row matches twice); an
//   aggregate over no rows (COUNT = 0) is used for outer rows without match

impl<'a> Binder<'a> {
    /// Resolves a column of an enclosing query and records it as free in
    /// every subquery level in between.
    fn lookup_outer(&mut self, qual: Option<&str>, name: &str) -> Option<ColId> {
        for j in (0..self.outer.len()).rev() {
            if let Ok(Some(c)) = self.lookup(&self.outer[j], qual, name) {
                for f in &mut self.free[j..] {
                    f.insert(c);
                }
                return Some(c);
            }
        }
        None
    }

    /// Binds a subquery with `cx.scope` visible; returns it and the outer
    /// columns it references.
    fn bind_sub(&mut self, q: &Query, cx: Cx) -> R<(Rel, BTreeSet<ColId>)> {
        self.outer.push(cx.scope.clone());
        self.free.push(BTreeSet::new());
        let saved = std::mem::take(&mut self.pending);
        let saved_pre = std::mem::take(&mut self.pre_agg);
        let saved_win = std::mem::take(&mut self.windows);
        let r = self.query(q);
        self.pending = saved;
        self.pre_agg = saved_pre;
        self.windows = saved_win;
        self.outer.pop();
        let f = self.free.pop().unwrap();
        Ok((r.map_err(|e| format!("in subquery: {e}"))?, f))
    }

    fn apply_pending(&mut self, mut plan: Plan) -> R<Plan> {
        for mut p in std::mem::take(&mut self.pending) {
            self.fill_domains(&mut p, &plan)?;
            plan = Plan::Join {
                kind: p.kind,
                left: Box::new(plan),
                right: Box::new(p.right),
                on: p.on,
                remap: p.remap,
            };
        }
        Ok(plan)
    }

    /// Fails if expressions just bound contain subqueries (for clauses
    /// where they are not supported).
    fn no_pending(&mut self, what: &str) -> R<()> {
        if self.pending.is_empty() {
            Ok(())
        } else {
            self.pending.clear();
            Err(format!("subqueries are not supported in {what} yet"))
        }
    }

    /// `extract` for a join condition after aggregation: parts that only
    /// read the outer query are rewritten to the aggregate's outputs.
    fn extract_outer(
        &mut self,
        e: Expr,
        right: &BTreeSet<ColId>,
        keys: &[(ColId, Expr)],
        aggs: &mut Vec<(ColId, AggCall)>,
    ) -> R<Expr> {
        if e.col_set().is_disjoint(right) {
            return self.extract(e, keys, aggs);
        }
        let ty = e.ty;
        let kind = match e.kind {
            ExprKind::Call(f, args) => ExprKind::Call(
                f,
                args.into_iter()
                    .map(|a| self.extract_outer(a, right, keys, aggs))
                    .collect::<R<_>>()?,
            ),
            ExprKind::Case(whens, els) => {
                let mut w = vec![];
                for (c, r) in whens {
                    w.push((
                        self.extract_outer(c, right, keys, aggs)?,
                        self.extract_outer(r, right, keys, aggs)?,
                    ));
                }
                let els = match els {
                    Some(x) => Some(Box::new(self.extract_outer(*x, right, keys, aggs)?)),
                    None => None,
                };
                ExprKind::Case(w, els)
            }
            k => k,
        };
        Ok(Expr { kind, ty })
    }

    /// Removes references to the outer columns `f` from `p`. Returns the
    /// uncorrelated plan, the pulled-up predicates (over its output and
    /// `f`), and, if `p` is a global aggregate that became grouped, its
    /// aggregates as (column, is COUNT).
    #[allow(clippy::type_complexity)]
    /// Pulls the conditions on outer columns `f` out of subquery plan `p`:
    /// the plan without them, the conditions (for the join with the outer
    /// query), and for a global aggregate its columns (and whether each is
    /// a COUNT, 0 for outer rows without match).
    fn decorrelate(
        &mut self,
        p: Plan,
        f: &BTreeSet<ColId>,
    ) -> R<(Plan, Vec<Expr>, Option<Vec<(ColId, bool)>>)> {
        if f.is_empty() || !reads_any(&p, f) {
            return Ok((p, vec![], None));
        }
        match self.pull_up(p.clone(), f) {
            Ok(r) => Ok(r),
            Err(_) => self.unnest(p, f),
        }
    }

    fn pull_up(
        &mut self,
        p: Plan,
        f: &BTreeSet<ColId>,
    ) -> R<(Plan, Vec<Expr>, Option<Vec<(ColId, bool)>>)> {
        if f.is_empty() || !reads_any(&p, f) {
            return Ok((p, vec![], None));
        }
        let touches = |e: &Expr| !e.col_set().is_disjoint(f);
        let unsupported = |what: &str| -> R<(Plan, Vec<Expr>, Option<Vec<(ColId, bool)>>)> {
            Err(format!(
                "this correlated subquery is not supported yet (outer column used in {what})"
            ))
        };
        match p {
            Plan::Filter { input, pred } => {
                let mut cs = vec![];
                conjuncts(pred, &mut cs);
                let (corr, rest): (Vec<_>, Vec<_>) = cs.into_iter().partition(|e| touches(e));
                let (input, mut conds, g) = self.pull_up(*input, f)?;
                if g.is_some() {
                    return unsupported("HAVING");
                }
                conds.extend(corr);
                let plan = match conjunction(rest) {
                    Some(pred) => Plan::Filter {
                        input: Box::new(input),
                        pred,
                    },
                    None => input,
                };
                Ok((plan, conds, None))
            }
            Plan::Project { input, mut exprs } => {
                if exprs.iter().any(|e| touches(&e.1)) {
                    return unsupported("a nested select list");
                }
                let (input, conds, g) = self.pull_up(*input, f)?;
                if g.is_some() {
                    return unsupported("a nested aggregate");
                }
                // The pulled-up predicates read columns that must stay visible.
                let mut need = BTreeSet::new();
                for c in &conds {
                    c.cols(&mut need);
                }
                for c in need.difference(f) {
                    if !exprs.iter().any(|e| e.0 == *c) {
                        exprs.push((*c, self.col_expr(*c)));
                    }
                }
                Ok((
                    Plan::Project {
                        input: Box::new(input),
                        exprs,
                    },
                    conds,
                    None,
                ))
            }
            Plan::Aggregate {
                input,
                mut keys,
                aggs,
            } => {
                if keys.iter().any(|k| touches(&k.1))
                    || aggs.iter().any(|a| a.1.exprs().any(|e| touches(e)))
                {
                    return unsupported("an aggregate or GROUP BY");
                }
                let global = keys.is_empty();
                let (input, inner, g) = self.pull_up(*input, f)?;
                if g.is_some() {
                    return unsupported("a nested aggregate");
                }
                // inner_expr = outer_expr becomes GROUP BY inner_expr.
                let mut conds = vec![];
                for c in inner {
                    let pair = match &c.kind {
                        ExprKind::Call(Func::Eq, a) => {
                            let (s0, s1) = (a[0].col_set(), a[1].col_set());
                            let outer = |s: &BTreeSet<ColId>| !s.is_empty() && s.is_subset(f);
                            if outer(&s1) && s0.is_disjoint(f) {
                                Some((a[0].clone(), a[1].clone()))
                            } else if outer(&s0) && s1.is_disjoint(f) {
                                Some((a[1].clone(), a[0].clone()))
                            } else {
                                None
                            }
                        }
                        _ => None,
                    };
                    let Some((inner_e, outer_e)) = pair else {
                        return Err(
                            "correlated subqueries with aggregates only support equality conditions on outer columns yet"
                                .into(),
                        );
                    };
                    let id = match keys.iter().find(|k| k.1 == inner_e) {
                        Some(k) => k.0,
                        None => {
                            let id = self.new_col("corr", inner_e.ty);
                            keys.push((id, inner_e));
                            id
                        }
                    };
                    conds.push(fns::binary(Func::Eq, self.col_expr(id), outer_e)?);
                }
                let g = global.then(|| {
                    aggs.iter()
                        .map(|a| (a.0, matches!(a.1.kind, AggKind::Count | AggKind::CountStar)))
                        .collect()
                });
                Ok((
                    Plan::Aggregate {
                        input: Box::new(input),
                        keys,
                        aggs,
                    },
                    conds,
                    g,
                ))
            }
            Plan::Join {
                kind: JoinKind::Inner,
                left,
                right,
                on,
                remap,
            } => {
                let mut cs = vec![];
                if let Some(on) = on {
                    conjuncts(on, &mut cs);
                }
                let (corr, rest): (Vec<_>, Vec<_>) = cs.into_iter().partition(|e| touches(e));
                let (l, mut conds, g1) = self.pull_up(*left, f)?;
                let (r, c2, g2) = self.pull_up(*right, f)?;
                if g1.is_some() || g2.is_some() {
                    return unsupported("an aggregate inside a join");
                }
                conds.extend(c2);
                conds.extend(corr);
                Ok((
                    Plan::Join {
                        kind: JoinKind::Inner,
                        left: Box::new(l),
                        right: Box::new(r),
                        on: conjunction(rest),
                        remap,
                    },
                    conds,
                    None,
                ))
            }
            // Joins that keep left rows intact: the left side may be correlated.
            Plan::Join {
                kind,
                left,
                right,
                on,
                remap,
            } if !matches!(kind, JoinKind::Right | JoinKind::Full)
                && !reads_any(&right, f)
                && !on.as_ref().is_some_and(touches) =>
            {
                let (l, conds, g) = self.pull_up(*left, f)?;
                if g.is_some() {
                    return unsupported("an aggregate inside a join");
                }
                Ok((
                    Plan::Join {
                        kind,
                        left: Box::new(l),
                        right,
                        on,
                        remap,
                    },
                    conds,
                    None,
                ))
            }
            Plan::Join { .. } => unsupported("an outer join or a nested subquery"),
            Plan::Limit { .. } => unsupported("a subquery with LIMIT"),
            Plan::Distinct { .. } => unsupported("a subquery with DISTINCT"),
            Plan::Union { .. } | Plan::SetOp { .. } => unsupported("a set operation"),
            _ => unsupported("this position"),
        }
    }

    fn exists(&mut self, q: &Query, negated: bool, cx: Cx, top: bool) -> R<Expr> {
        let (rel, f) = self.bind_sub(q, cx)?;
        let (core, _) = peel(rel.plan, false);
        // An aggregate without GROUP BY always returns one row.
        if matches!(&core, Plan::Aggregate { keys, .. } if keys.is_empty()) {
            return Ok(bool_lit(!negated));
        }
        let (core, conds, _) = self.decorrelate(core, &f)?;
        let on = conjunction(conds);
        if top {
            self.pending.push(Pending {
                kind: if negated {
                    JoinKind::Anti
                } else {
                    JoinKind::Semi
                },
                right: core,
                on,
                remap: vec![],
            });
            return Ok(bool_lit(true));
        }
        let m = self.new_col("exists", Ty::non_null(Base::Bool));
        self.subq_cols.insert(m);
        self.pending.push(Pending {
            kind: JoinKind::Mark(m),
            right: core,
            on,
            remap: vec![],
        });
        let e = self.col_expr(m);
        if negated {
            fns::not(e)
        } else {
            Ok(e)
        }
    }

    /// `x [NOT] IN (q)` with op `=`, and `x op ANY (q)` in general.
    fn in_subquery(
        &mut self,
        x: &ast::Expr,
        q: &Query,
        op: Func,
        negated: bool,
        cx: Cx,
        top: bool,
    ) -> R<Expr> {
        if !matches!(
            op,
            Func::Eq | Func::Ne | Func::Lt | Func::Le | Func::Gt | Func::Ge
        ) {
            return Err("ANY / ALL need a comparison operator".into());
        }
        let x = self.expr(x, cx)?;
        let (rel, f) = self.bind_sub(q, cx)?;
        if rel.names.len() != 1 {
            return Err(format!(
                "subquery in IN returns {} columns, expected 1",
                rel.names.len()
            ));
        }
        let out0 = rel.plan.output()[0];
        let (core, outs) = peel(rel.plan, false);
        let y = match outs {
            Some(mut o) => o.remove(0),
            None => self.col_expr(out0),
        };
        let (core, conds, _) = self.decorrelate(core, &f)?;
        let eq = fns::binary(op, x, y)?;
        let ExprKind::Call(_, args) = &eq.kind else {
            unreachable!()
        };
        let (x, y) = (args[0].clone(), args[1].clone());
        let (xn, yn) = (x.ty.nullable, y.ty.nullable);
        let with = |extra: Option<Expr>| conjunction(conds.iter().cloned().chain(extra).collect());
        // In WHERE, NULL and FALSE both reject the row.
        if top && (!negated || (!xn && !yn)) {
            self.pending.push(Pending {
                kind: if negated {
                    JoinKind::Anti
                } else {
                    JoinKind::Semi
                },
                right: core,
                on: with(Some(eq)),
                remap: vec![],
            });
            return Ok(bool_lit(true));
        }
        // One mark join per question; the subquery is shared through a CTE
        // when it is needed more than once.
        let uses = 1 + xn as usize + yn as usize;
        let mut rights: Vec<(Plan, HashMap<ColId, Expr>)> = vec![];
        if uses == 1 {
            rights.push((core, HashMap::new()));
        } else {
            let out = core.output();
            let names = out.iter().map(|c| self.cols[*c].name.clone()).collect();
            self.ctes.push((core, names));
            let cte = self.ctes.len() - 1;
            for _ in 0..uses {
                let fresh: Vec<ColId> = out
                    .iter()
                    .map(|c| {
                        let info = self.cols[*c].clone();
                        self.new_col(&info.name, info.ty)
                    })
                    .collect();
                let map = out
                    .iter()
                    .zip(&fresh)
                    .map(|(o, n)| (*o, self.col_expr(*n)))
                    .collect();
                rights.push((Plan::CteRef { cte, cols: fresh }, map));
            }
        }
        let mark = |b: &mut Self, (right, map): (Plan, HashMap<ColId, Expr>), extra| {
            let on = with(extra).map(|e| subst(e, &map));
            let m = b.new_col("in", Ty::non_null(Base::Bool));
            b.subq_cols.insert(m);
            b.pending.push(Pending {
                kind: JoinKind::Mark(m),
                right,
                on,
                remap: vec![],
            });
            b.col_expr(m)
        };
        let mut rights = rights.into_iter();
        // Some y = x?
        let found = mark(self, rights.next().unwrap(), Some(eq));
        let mut result = found.clone();
        if xn || yn {
            let mut unknown = vec![];
            if yn {
                // Some y IS NULL?
                let y_null = fns::is_null(y, false);
                unknown.push(mark(self, rights.next().unwrap(), Some(y_null)));
            }
            if xn {
                // Non-empty, and x IS NULL?
                let any = mark(self, rights.next().unwrap(), None);
                unknown.push(fns::binary(Func::And, fns::is_null(x, false), any)?);
            }
            let mut cond = unknown.remove(0);
            for u in unknown {
                cond = fns::binary(Func::Or, cond, u)?;
            }
            result = fns::case(
                vec![
                    (found, bool_lit(true)),
                    (cond, Expr::lit(Lit::Null, Ty::new(Base::Bool, true))),
                ],
                Some(bool_lit(false)),
            )?;
        }
        if negated {
            fns::not(result)
        } else {
            Ok(result)
        }
    }

    fn scalar_subquery(&mut self, q: &Query, cx: Cx) -> R<Expr> {
        let (rel, f) = self.bind_sub(q, cx)?;
        if rel.names.len() != 1 {
            return Err(format!(
                "scalar subquery returns {} columns, expected 1",
                rel.names.len()
            ));
        }
        let name = rel.names[0].clone();
        let out0 = rel.plan.output()[0];
        let (core, outs) = peel(rel.plan, true);
        let e = match outs {
            Some(mut o) => o.remove(0),
            None => self.col_expr(out0),
        };
        let (core, conds, aggs) = self.decorrelate(core, &f)?;
        let ecols = e.col_set();
        let counts: Vec<ColId> = aggs.iter().flatten().filter(|a| a.1).map(|a| a.0).collect();
        // The value is computed after the join if it reads outer columns, or
        // if it involves a COUNT that must be 0 for outer rows without match.
        let lift = !ecols.is_disjoint(&f) || counts.iter().any(|c| ecols.contains(c));
        let core_out = core.output();
        let mut exprs: Vec<(ColId, Expr)> = vec![];
        let v = self.new_col(&name, e.ty);
        let matched = self.new_col("matched", Ty::non_null(Base::Bool));
        if lift {
            exprs.extend(core_out.iter().map(|c| (*c, self.col_expr(*c))));
            exprs.push((matched, bool_lit(true)));
        } else {
            exprs.push((v, e.clone()));
            let mut need = BTreeSet::new();
            for c in &conds {
                c.cols(&mut need);
            }
            for c in need.difference(&f) {
                exprs.push((*c, self.col_expr(*c)));
            }
        }
        let right = Plan::Project {
            input: Box::new(core),
            exprs,
        };
        let mut remap = vec![];
        let mut map = HashMap::new();
        for c in right.output() {
            let info = self.cols[c].clone();
            let n = self.new_col(&info.name, Ty::new(info.ty.base, true));
            self.subq_cols.insert(n);
            remap.push((n, c));
            map.insert(c, n);
        }
        let result = if lift {
            // CASE WHEN matched THEN <value> ELSE <value over no rows> END
            let sub: HashMap<ColId, Expr> = core_out
                .iter()
                .map(|c| {
                    let n = self.col_expr(map[c]);
                    let ty = self.cols[*c].ty;
                    let x = if ty.nullable {
                        n
                    } else {
                        Expr {
                            kind: ExprKind::Call(Func::Unwrap, vec![n]),
                            ty,
                        }
                    };
                    (*c, x)
                })
                .collect();
            let value = subst(e.clone(), &sub);
            let empty = match &aggs {
                Some(aggs) => {
                    let m: HashMap<ColId, Expr> = aggs
                        .iter()
                        .map(|(c, is_count)| {
                            let x = if *is_count {
                                Expr::lit(Lit::Int(0), Ty::non_null(Base::BIGINT))
                            } else {
                                Expr::lit(Lit::Null, Ty::new(self.cols[*c].ty.base, true))
                            };
                            (*c, x)
                        })
                        .collect();
                    crate::optimizer::fold(subst(e, &m))
                }
                None => Expr::lit(Lit::Null, Ty::new(e.ty.base, true)),
            };
            if !empty
                .col_set()
                .is_disjoint(&core_out.iter().copied().collect())
            {
                return Err("this correlated scalar subquery is not supported yet".into());
            }
            let is_matched = fns::is_null(self.col_expr(map[&matched]), true);
            fns::case(vec![(is_matched, value)], Some(empty))?
        } else {
            self.col_expr(map[&v])
        };
        self.pending.push(Pending {
            kind: JoinKind::Single,
            right,
            on: conjunction(conds),
            remap,
        });
        Ok(result)
    }
}

// -------------------------------------------------------- window functions

fn const_int(e: &Expr, what: &str) -> R<i64> {
    match crate::optimizer::fold(e.clone()).kind {
        ExprKind::Lit(Lit::Int(n)) => {
            i64::try_from(n).map_err(|_| format!("{what} is out of range"))
        }
        _ => Err(format!("{what} must be a constant integer")),
    }
}

/// A frame bound; for RANGE, `offset` turns an offset expression into the
/// constant kept in `Frame::range_off`.
fn frame_bound(
    b: &ast::WindowFrameBound,
    units: Units,
    start: bool,
    offset: &mut dyn FnMut(&ast::Expr) -> R<Lit>,
) -> R<(Bound, Option<Lit>)> {
    use ast::WindowFrameBound as B;
    let mut off = |e: &ast::Expr| -> R<(u64, Option<Lit>)> {
        if units == Units::Range {
            Ok((0, Some(offset(e)?)))
        } else {
            Ok((const_u64(e, "a window frame offset")?, None))
        }
    };
    Ok(match b {
        B::CurrentRow => (Bound::CurrentRow, None),
        B::Preceding(None) if start => (Bound::UnboundedPreceding, None),
        B::Following(None) if !start => (Bound::UnboundedFollowing, None),
        B::Preceding(None) | B::Following(None) => {
            return Err(format!("invalid window frame bound: {b}"))
        }
        B::Preceding(Some(e)) => {
            let (n, l) = off(e)?;
            (Bound::Preceding(n), l)
        }
        B::Following(Some(e)) => {
            let (n, l) = off(e)?;
            (Bound::Following(n), l)
        }
    })
}

impl<'a> Binder<'a> {
    fn window_call(&mut self, f: &ast::Function, name: &str, cx: Cx) -> R<Expr> {
        if !self.win_ok {
            return Err(format!(
                "window functions are only allowed in SELECT, ORDER BY and QUALIFY: {f}"
            ));
        }
        if !f.within_group.is_empty() {
            return Err(format!("unsupported window function syntax: {f}"));
        }
        let ignore_nulls = ignore_nulls(f)?;
        let named = |b: &Self, n: &ast::Ident| {
            b.named_windows
                .iter()
                .find(|(m, _)| m.eq_ignore_ascii_case(&n.value))
                .map(|x| x.1.clone())
                .ok_or_else(|| format!("unknown window `{n}`"))
        };
        // A frame's EXCLUDE comes as a marker window name (see
        // `dialect::rewrite_frame_exclude`), naming the base window if any.
        let marker = |w: &ast::WindowSpec| -> (Option<String>, Option<ast::Ident>) {
            match &w.window_name {
                Some(n) => match crate::dialect::frame_exclude(&n.value) {
                    Some((k, base)) => (Some(k.to_string()), base.map(ast::Ident::new)),
                    None => (None, Some(n.clone())),
                },
                None => (None, None),
            }
        };
        let exclude;
        let spec = match f.over.as_ref().unwrap() {
            ast::WindowType::NamedWindow(n) => {
                let s = named(self, n)?;
                exclude = marker(&s).0;
                s
            }
            ast::WindowType::WindowSpec(w) => match marker(w) {
                (x, name) if name.is_none() => {
                    exclude = x;
                    w.clone()
                }
                // OVER (base ORDER BY ...): refines a named window.
                (x, name) => {
                    let n = name.as_ref().unwrap();
                    let mut base = named(self, n)?;
                    exclude = if w.window_frame.is_some() {
                        x
                    } else {
                        marker(&base).0
                    };
                    if !w.partition_by.is_empty() {
                        base.partition_by = w.partition_by.clone();
                    }
                    if !w.order_by.is_empty() {
                        base.order_by = w.order_by.clone();
                    }
                    if w.window_frame.is_some() {
                        base.window_frame = w.window_frame.clone();
                    }
                    base
                }
            },
        };
        let (raw, star, distinct) = func_args(f)?;
        if !func_order_by(f).is_empty() && !fns::is_aggregate(name) {
            return Err(format!("unsupported window function: {f}"));
        }
        // Arguments, PARTITION BY and ORDER BY may not contain windows.
        self.win_ok = false;
        let bound = (|| -> R<_> {
            let args: Vec<Expr> = raw.iter().map(|a| self.expr(a, cx)).collect::<R<_>>()?;
            let partition: Vec<Expr> = spec
                .partition_by
                .iter()
                .map(|e| self.expr(e, cx))
                .collect::<R<_>>()?;
            let mut order = vec![];
            for o in &spec.order_by {
                order.push((self.expr(&o.expr, cx)?, desc(o), nulls_first(o)));
            }
            let filter = match &f.filter {
                Some(e) => {
                    let e = self.expr(e, cx)?;
                    require_bool(&e, "FILTER")?;
                    Some(e)
                }
                None => None,
            };
            let mut arg_order = vec![];
            for o in func_order_by(f) {
                arg_order.push((self.expr(&o.expr, cx)?, desc(o), nulls_first(o)));
            }
            Ok((args, partition, order, filter, arg_order))
        })();
        self.win_ok = true;
        let (mut args, partition, order, filter, arg_order) = bound?;
        let frame = match &spec.window_frame {
            None => DEFAULT_FRAME,
            Some(fr) => {
                let units = match fr.units {
                    ast::WindowFrameUnits::Rows => Units::Rows,
                    ast::WindowFrameUnits::Range => Units::Range,
                    ast::WindowFrameUnits::Groups => Units::Groups,
                };
                let key = order.first().map(|o| o.0.ty.base);
                let n_order = order.len();
                let mut offset = |e: &ast::Expr| -> R<Lit> { self.range_offset(e, key, n_order) };
                let (start, o1) = frame_bound(&fr.start_bound, units, true, &mut offset)?;
                let (end, o2) = match &fr.end_bound {
                    Some(b) => frame_bound(b, units, false, &mut offset)?,
                    None => (Bound::CurrentRow, None),
                };
                Frame {
                    units,
                    start,
                    end,
                    range_off: [o1, o2],
                    exclude: match exclude.as_deref() {
                        Some("current_row") => Exclude::CurrentRow,
                        Some("group") => Exclude::Group,
                        Some("ties") => Exclude::Ties,
                        _ => Exclude::NoOthers,
                    },
                }
            }
        };
        let n = args.len();
        let want = |lo: usize, hi: usize| -> R<()> {
            if n < lo || n > hi {
                Err(format!(
                    "wrong number of arguments for window function {name}"
                ))
            } else {
                Ok(())
            }
        };
        let int = Ty::non_null(Base::BIGINT);
        let dbl = Ty::non_null(Base::Float);
        let mut param = 0;
        let mut params = vec![];
        let is_agg =
            fns::is_aggregate(name) && !matches!(name, "first_value" | "last_value" | "nth_value");
        if !is_agg && (filter.is_some() || distinct) {
            return Err(format!(
                "FILTER and DISTINCT are only allowed for aggregates: {f}"
            ));
        }
        if ignore_nulls
            && !matches!(
                name,
                "first_value" | "last_value" | "nth_value" | "lag" | "lead"
            )
        {
            return Err(format!("IGNORE NULLS is not supported for {name}"));
        }
        let (kind, ty, args) = match name {
            "row_number" | "rank" | "dense_rank" | "percent_rank" | "cume_dist" => {
                want(0, 0)?;
                let (k, ty) = match name {
                    "row_number" => (WinKind::RowNumber, int),
                    "rank" => (WinKind::Rank, int),
                    "dense_rank" => (WinKind::DenseRank, int),
                    "percent_rank" => (WinKind::PercentRank, dbl),
                    _ => (WinKind::CumeDist, dbl),
                };
                (k, ty, vec![])
            }
            "ntile" => {
                want(1, 1)?;
                param = const_int(&args[0], "the argument of ntile")?;
                if param <= 0 {
                    return Err("the argument of ntile must be positive".into());
                }
                (WinKind::Ntile, int, vec![])
            }
            "lag" | "lead" => {
                want(1, 3)?;
                param = if n > 1 {
                    const_int(&args[1], "the offset of lag / lead")?
                } else {
                    1
                };
                let mut x = args.remove(0);
                let mut out = vec![];
                let mut ty = Ty::new(x.ty.base, true);
                if n == 3 {
                    // The default is cast to the value's type.
                    let mut d = args.remove(1);
                    unify(x.ty, d.ty).ok_or_else(|| {
                        type_err("lag / lead default has the wrong type", &[&x, &d])
                    })?;
                    let base = match (x.ty.base, d.ty.base) {
                        (Base::Null, Base::Null) => Base::INTEGER,
                        (Base::Null, b) => b,
                        (b, _) => b,
                    };
                    if x.ty.base == Base::Null {
                        x.ty = Ty::new(base, true);
                    }
                    if d.ty.base == Base::Null {
                        d.ty = Ty::new(base, true);
                    } else if d.ty.base != base {
                        d = fns::cast(d, base);
                    }
                    ty = Ty::new(base, x.ty.nullable || d.ty.nullable);
                    out.push(x);
                    out.push(d);
                } else {
                    out.push(x);
                }
                let k = if name == "lag" {
                    WinKind::Lag
                } else {
                    WinKind::Lead
                };
                (k, ty.storable(), out)
            }
            "first_value" | "last_value" | "nth_value" => {
                if name == "nth_value" {
                    want(2, 2)?;
                    param = const_int(&args[1], "the argument of nth_value")?;
                    if param <= 0 {
                        return Err("the argument of nth_value must be positive".into());
                    }
                    args.truncate(1);
                } else {
                    want(1, 1)?;
                }
                let k = match name {
                    "first_value" => WinKind::FirstValue,
                    "last_value" => WinKind::LastValue,
                    _ => WinKind::NthValue,
                };
                let ty = Ty::new(args[0].ty.base, true).storable();
                (k, ty, args)
            }
            _ if fns::is_aggregate(name) => {
                let call = fns::aggregate(name, args, star, distinct, true)
                    .map_err(|e| format!("{e}: {f}"))?;
                params = call.params;
                if call.kind == AggKind::StringAgg {
                    params = vec![Lit::Text(call.sep.clone())];
                }
                let args = call.arg.into_iter().chain(call.extra).collect();
                (WinKind::Agg(call.kind), call.ty, args)
            }
            _ => return Err(format!("unsupported window function: {f}")),
        };
        // FILTER can make every row of a frame drop out.
        let ty = if filter.is_some()
            && !matches!(kind, WinKind::Agg(AggKind::Count | AggKind::CountStar))
        {
            Ty::new(ty.base, true)
        } else {
            ty
        };
        let result = self.new_col(name, ty);
        self.subq_cols.insert(result);
        self.windows.push(PendingWin {
            result,
            kind,
            args,
            param,
            params,
            frame,
            filter,
            distinct,
            ignore_nulls,
            partition,
            order,
            arg_order: if fns::agg_order_matters_kind(match kind {
                WinKind::Agg(k) => k,
                _ => AggKind::CountStar,
            }) {
                arg_order
            } else {
                vec![]
            },
        });
        Ok(self.col_expr(result))
    }

    /// Projects window inputs to columns, then adds one Window node per
    /// distinct PARTITION BY / ORDER BY specification.
    fn build_windows(&mut self, plan: Plan, wins: Vec<PendingWin>) -> Plan {
        let mut exprs: Vec<(ColId, Expr)> = plan
            .output()
            .into_iter()
            .map(|c| (c, self.col_expr(c)))
            .collect();
        let mut col_of = |b: &mut Self, e: Expr| -> ColId {
            // (A column under COLLATE is a new column: its type differs.)
            if let ExprKind::Col(c) = e.kind {
                if b.cols[c].ty.coll == e.ty.coll {
                    return c;
                }
            }
            if let Some((c, _)) = exprs.iter().find(|x| x.1 == e) {
                return *c;
            }
            let id = b.new_col("window_input", e.ty);
            exprs.push((id, e));
            id
        };
        type Spec = (Vec<ColId>, Vec<SortKey>, Vec<(ColId, WinFunc)>);
        let mut specs: Vec<Spec> = vec![];
        for w in wins {
            let args = w.args.into_iter().map(|e| col_of(self, e)).collect();
            let partition: Vec<ColId> = w.partition.into_iter().map(|e| col_of(self, e)).collect();
            let order: Vec<SortKey> = w
                .order
                .into_iter()
                .map(|(e, desc, nulls_first)| SortKey {
                    col: col_of(self, e),
                    desc,
                    nulls_first,
                })
                .collect();
            let filter = w.filter.map(|e| col_of(self, e));
            let arg_order = w
                .arg_order
                .into_iter()
                .map(|(e, d, n)| (col_of(self, e), d, n))
                .collect();
            let func = WinFunc {
                kind: w.kind,
                args,
                param: w.param,
                params: w.params,
                frame: w.frame,
                ty: self.cols[w.result].ty,
                filter,
                distinct: w.distinct,
                ignore_nulls: w.ignore_nulls,
                arg_order,
            };
            let same_order = |a: &[SortKey], b: &[SortKey]| {
                a.len() == b.len()
                    && a.iter().zip(b).all(|(x, y)| {
                        x.col == y.col && x.desc == y.desc && x.nulls_first == y.nulls_first
                    })
            };
            match specs
                .iter_mut()
                .find(|s| s.0 == partition && same_order(&s.1, &order))
            {
                Some(s) => s.2.push((w.result, func)),
                None => specs.push((partition, order, vec![(w.result, func)])),
            }
        }
        let mut plan = Plan::Project {
            input: Box::new(plan),
            exprs,
        };
        for (partition, order, funcs) in specs {
            plan = Plan::Window {
                input: Box::new(plan),
                partition,
                order,
                funcs,
            };
        }
        plan
    }
}

// ---------------------------------------------------------- WITH RECURSIVE

impl<'a> Binder<'a> {
    /// Binds `name AS (base UNION [ALL] step)` where `step` references
    /// `name`. Returns false (binding nothing) if it is not recursive.
    fn recursive_cte(&mut self, cte: &ast::Cte) -> R<bool> {
        let q = &cte.query;
        let SetExpr::SetOperation {
            op: SetOperator::Union,
            set_quantifier,
            left,
            right,
        } = q.body.as_ref()
        else {
            return Ok(false);
        };
        if q.order_by.is_some() || q.limit_clause.is_some() || q.with.is_some() {
            return Ok(false);
        }
        let distinct = match set_quantifier {
            SetQuantifier::All => false,
            SetQuantifier::Distinct | SetQuantifier::None => true,
            other => return Err(format!("UNION {other} is not supported in recursive CTEs")),
        };
        let name = cte.alias.name.value.clone();
        // The base cannot see the CTE itself.
        let base = self.set_expr(left)?;
        let names = rename(base.names, &alias_names(&cte.alias.columns))?;
        let bout = base.plan.output();
        let mut tys: Vec<Ty> = bout.iter().map(|c| self.cols[*c].ty).collect();
        let idx = self.ctes.len();
        self.ctes.push((
            Plan::Values {
                rows: vec![],
                cols: vec![],
            },
            names.clone(),
        ));
        self.cte_scope.last_mut().unwrap().push((name.clone(), idx));
        // The step is bound against the working table; repeat until the
        // column types (widened by the step's results) are stable.
        for _ in 0..4 {
            let work: Vec<ColId> = names
                .iter()
                .zip(&tys)
                .map(|(n, t)| self.new_col(n, *t))
                .collect();
            self.ctes[idx].0 = Plan::Values {
                rows: vec![],
                cols: work.clone(),
            };
            let step = self.set_expr(right)?;
            let sout = step.plan.output();
            if sout.len() != work.len() {
                return Err(format!(
                    "the recursive part returns {} columns, the base {}",
                    sout.len(),
                    work.len()
                ));
            }
            // The base decides the column types; the step's values
            // are cast to them, and may only add nullability.
            let mut uni = vec![];
            for (i, (t, c)) in tys.iter().zip(&sout).enumerate() {
                let st = self.cols[*c].ty;
                unify(*t, st).ok_or_else(|| {
                    format!(
                        "column `{}` has type {} in the base but {} in the recursive part",
                        names[i],
                        t.sql_name(),
                        st.sql_name()
                    )
                })?;
                uni.push(Ty::new(t.base, t.nullable || st.nullable));
            }
            if uni != tys {
                tys = uni;
                continue;
            }
            let mut recursive = false;
            visit_plans(&step.plan, &mut |p| {
                recursive |= matches!(p, Plan::CteRef { cte, .. } if *cte == idx);
            });
            if !recursive {
                // Not recursive after all: forget the placeholder.
                self.cte_scope.last_mut().unwrap().pop();
                return Ok(false);
            }
            let mut step_plan = step.plan;
            if sout
                .iter()
                .zip(&tys)
                .any(|(c, t)| self.cols[*c].ty.base != t.base)
            {
                let exprs = sout
                    .iter()
                    .zip(&tys)
                    .map(|(c, t)| {
                        let e = self.col_expr(*c);
                        let e = if e.ty.base == t.base || e.ty.base == Base::Null {
                            e
                        } else {
                            fns::cast(e, t.base)
                        };
                        (self.new_col(&self.cols[*c].name.clone(), e.ty), e)
                    })
                    .collect();
                step_plan = Plan::Project {
                    input: Box::new(step_plan),
                    exprs,
                };
            }
            self.ctes[idx].0 = Plan::Recursive {
                base: Box::new(base.plan),
                step: Box::new(step_plan),
                distinct,
                cols: work,
            };
            return Ok(true);
        }
        Err("the column types of the recursive CTE do not converge; add casts".into())
    }
}

fn alias_names(cols: &[ast::TableAliasColumnDef]) -> Vec<ast::Ident> {
    cols.iter().map(|c| c.name.clone()).collect()
}

/// The last part of a (possibly qualified) name, as written.
fn object_name_last(n: &ObjectName) -> String {
    match n.0.last().and_then(|p| p.as_ident()) {
        Some(i) => i.value.clone(),
        None => n.to_string(),
    }
}

impl Binder<'_> {
    /// `grouping(a, b, ...)`: a bit per argument (the first is the most
    /// significant), set when the row's grouping set leaves that key out.
    fn grouping_call(&mut self, f: &ast::Function, raw: &[&ast::Expr], cx: Cx) -> R<Expr> {
        if !matches!(cx.agg, AggMode::Allowed { .. }) {
            return Err(format!("grouping() is only allowed with GROUP BY: {f}"));
        }
        let Some(g) = self.grouping.clone() else {
            return Err(format!("grouping() needs a GROUP BY: {f}"));
        };
        if raw.is_empty() {
            return Err(format!("grouping() needs at least one argument: {f}"));
        }
        let inner = Cx {
            agg: AggMode::Forbidden("grouping() arguments"),
            ..cx
        };
        let mut idx = vec![];
        for a in raw {
            let e = self.expr(a, inner)?;
            let i = g
                .keys
                .iter()
                .position(|k| *k == e)
                .ok_or_else(|| format!("grouping() arguments must be GROUP BY keys: {f}"))?;
            idx.push(i);
        }
        let mask = |s: &BTreeSet<usize>| -> i128 {
            idx.iter()
                .fold(0, |m, i| (m << 1) | i128::from(!s.contains(i)))
        };
        let lit = |v: i128| Expr::lit(Lit::Int(v), Ty::non_null(Base::BIGINT));
        let whens = g
            .sets
            .iter()
            .enumerate()
            .map(|(n, s)| {
                Ok((
                    fns::binary(Func::Eq, g.gid.clone(), lit(n as i128))?,
                    lit(mask(s)),
                ))
            })
            .collect::<R<Vec<_>>>()?;
        if whens.len() == 1 {
            return Ok(whens.into_iter().next().unwrap().1);
        }
        fns::case(whens, Some(lit(0)))
    }
}

/// The GROUP BY items as distinct grouping expressions and, if any item is
/// GROUPING SETS, ROLLUP or CUBE, the grouping sets (the cross product of
/// the items' sets) as indices into them.
#[allow(clippy::type_complexity)]
fn grouping_sets<'a>(items: &[&'a ast::Expr]) -> R<(Vec<&'a ast::Expr>, Option<Vec<Vec<usize>>>)> {
    let mut exprs: Vec<&'a ast::Expr> = vec![];
    let index = |e: &'a ast::Expr, exprs: &mut Vec<&'a ast::Expr>| -> R<usize> {
        if matches!(
            e,
            ast::Expr::GroupingSets(_) | ast::Expr::Rollup(_) | ast::Expr::Cube(_)
        ) {
            return Err(format!("nested grouping sets are not supported: {e}"));
        }
        Ok(match exprs.iter().position(|x| *x == e) {
            Some(i) => i,
            None => {
                exprs.push(e);
                exprs.len() - 1
            }
        })
    };
    let mut sets: Vec<Vec<usize>> = vec![vec![]];
    let mut special = false;
    for item in items {
        let group = |v: &'a [ast::Expr], exprs: &mut Vec<&'a ast::Expr>| -> R<Vec<usize>> {
            v.iter().map(|e| index(e, exprs)).collect()
        };
        // The sets this item contributes.
        let options: Vec<Vec<usize>> = match item {
            ast::Expr::GroupingSets(v) => {
                special = true;
                v.iter().map(|s| group(s, &mut exprs)).collect::<R<_>>()?
            }
            ast::Expr::Rollup(v) => {
                special = true;
                let parts: Vec<Vec<usize>> =
                    v.iter().map(|s| group(s, &mut exprs)).collect::<R<_>>()?;
                (0..=parts.len())
                    .rev()
                    .map(|n| parts[..n].concat())
                    .collect()
            }
            ast::Expr::Cube(v) => {
                special = true;
                let parts: Vec<Vec<usize>> =
                    v.iter().map(|s| group(s, &mut exprs)).collect::<R<_>>()?;
                if parts.len() > 12 {
                    return Err("CUBE has too many grouping sets".into());
                }
                let n = parts.len();
                (0..1usize << n)
                    .map(|m| {
                        (0..n)
                            .filter(|i| m & (1 << (n - 1 - i)) == 0)
                            .flat_map(|i| parts[i].clone())
                            .collect()
                    })
                    .collect()
            }
            // `GROUP BY ()`: the empty grouping set.
            ast::Expr::Tuple(v) if v.is_empty() => vec![vec![]],
            e => vec![vec![index(e, &mut exprs)?]],
        };
        sets = sets
            .iter()
            .flat_map(|s| {
                options.iter().map(move |o| {
                    let mut x = s.clone();
                    x.extend(o.iter().filter(|i| !s.contains(i)));
                    x
                })
            })
            .collect();
    }
    Ok((exprs, if special { Some(sets) } else { None }))
}

/// Does the expression use `COLUMNS(...)`?
fn has_columns_expr(e: &ast::Expr) -> bool {
    ast::visit_expressions(e, |x| match x {
        ast::Expr::Function(f) if func_name(f) == "columns" => std::ops::ControlFlow::Break(()),
        _ => std::ops::ControlFlow::Continue(()),
    })
    .is_break()
}

/// The expression with qualified column names reduced to the column, for
/// naming `COLUMNS(...)` results (`max(x)`).
fn strip_qualifiers(e: &ast::Expr) -> ast::Expr {
    let mut x = e.clone();
    let _ = ast::visit_expressions_mut(&mut x, |y| {
        if let ast::Expr::CompoundIdentifier(parts) = y {
            let mut last = parts.last().unwrap().clone();
            last.quote_style = None;
            *y = ast::Expr::Identifier(last);
        } else if let ast::Expr::Identifier(i) = y {
            i.quote_style = None;
        }
        std::ops::ControlFlow::<()>::Continue(())
    });
    x
}

/// SQL LIKE / ILIKE on a column name (no escape character).
fn like_match(s: &str, p: &str, ci: bool) -> bool {
    let norm = |x: &str| -> Vec<char> {
        if ci {
            x.to_lowercase().chars().collect()
        } else {
            x.chars().collect()
        }
    };
    let (s, p) = (norm(s), norm(p));
    fn go(s: &[char], p: &[char]) -> bool {
        match p.split_first() {
            None => s.is_empty(),
            Some(('%', rest)) => (0..=s.len()).any(|i| go(&s[i..], rest)),
            Some(('_', rest)) => !s.is_empty() && go(&s[1..], rest),
            Some((c, rest)) => s.first() == Some(c) && go(&s[1..], rest),
        }
    }
    go(&s, &p)
}

/// A value while evaluating a `COLUMNS(lambda c: ...)` predicate.
#[derive(Clone, PartialEq)]
enum LVal {
    Str(String),
    Bool(bool),
    Null,
}

/// Evaluates a `COLUMNS()` lambda's body for the column name `col`.
fn lambda_bool(body: &ast::Expr, var: &str, col: &str) -> R<bool> {
    Ok(lambda_eval(body, var, col)? == LVal::Bool(true))
}

fn lambda_eval(e: &ast::Expr, var: &str, col: &str) -> R<LVal> {
    use ast::Expr as E;
    let unsupported = || Err(format!("unsupported expression in COLUMNS() lambda: {e}"));
    let s = |x: &ast::Expr| -> R<Option<String>> {
        Ok(match lambda_eval(x, var, col)? {
            LVal::Str(s) => Some(s),
            LVal::Null => None,
            LVal::Bool(b) => Some(b.to_string()),
        })
    };
    let b = |x: &ast::Expr| -> R<Option<bool>> {
        Ok(match lambda_eval(x, var, col)? {
            LVal::Bool(b) => Some(b),
            LVal::Null => None,
            LVal::Str(_) => return Err(format!("COLUMNS() lambda: `{x}` is not a boolean")),
        })
    };
    let lb = |v: Option<bool>| v.map_or(LVal::Null, LVal::Bool);
    Ok(match e {
        E::Identifier(i) if i.value.eq_ignore_ascii_case(var) => LVal::Str(col.to_string()),
        E::Value(v) => match &v.value {
            Value::SingleQuotedString(s) => LVal::Str(s.clone()),
            Value::Boolean(b) => LVal::Bool(*b),
            Value::Null => LVal::Null,
            _ => return unsupported(),
        },
        E::Nested(x) => lambda_eval(x, var, col)?,
        E::UnaryOp {
            op: UnaryOperator::Not,
            expr,
        } => lb(b(expr)?.map(|v| !v)),
        E::Like {
            negated,
            expr,
            pattern,
            escape_char: None,
            any: false,
        }
        | E::ILike {
            negated,
            expr,
            pattern,
            escape_char: None,
            any: false,
        } => {
            let ci = matches!(e, E::ILike { .. });
            match (s(expr)?, s(pattern)?) {
                (Some(x), Some(p)) => LVal::Bool(like_match(&x, &p, ci) != *negated),
                _ => LVal::Null,
            }
        }
        E::In {
            expr,
            target: ast::InTarget::List(list),
            negated,
            ..
        } => {
            let Some(x) = s(expr)? else {
                return Ok(LVal::Null);
            };
            let mut found = false;
            for i in list {
                if s(i)?.as_deref() == Some(x.as_str()) {
                    found = true;
                }
            }
            LVal::Bool(found != *negated)
        }
        E::BinaryOp { left, op, right } => match op {
            BinaryOperator::And | BinaryOperator::Or => {
                let (l, r) = (b(left)?, b(right)?);
                let and = matches!(op, BinaryOperator::And);
                lb(match (l, r) {
                    (Some(x), Some(y)) => Some(if and { x && y } else { x || y }),
                    (Some(v), None) | (None, Some(v)) if v != and => Some(v),
                    _ => None,
                })
            }
            BinaryOperator::Eq | BinaryOperator::NotEq => match (s(left)?, s(right)?) {
                (Some(x), Some(y)) => LVal::Bool((x == y) == matches!(op, BinaryOperator::Eq)),
                _ => LVal::Null,
            },
            BinaryOperator::StringConcat => match (s(left)?, s(right)?) {
                (Some(x), Some(y)) => LVal::Str(x + &y),
                _ => LVal::Null,
            },
            BinaryOperator::PGRegexMatch | BinaryOperator::PGRegexNotMatch => {
                match (s(left)?, s(right)?) {
                    (Some(x), Some(p)) => {
                        let re = crate::minire::Regex::new(&p)?;
                        LVal::Bool(re.is_match(&x) == matches!(op, BinaryOperator::PGRegexMatch))
                    }
                    _ => LVal::Null,
                }
            }
            _ => return unsupported(),
        },
        E::Function(f) => {
            let name = func_name(f);
            let ast::FunctionArguments::List(l) = &f.args else {
                return unsupported();
            };
            let mut args = vec![];
            for a in &l.args {
                let FunctionArg::Unnamed(FunctionArgExpr::Expr(x)) = a else {
                    return unsupported();
                };
                args.push(s(x)?);
            }
            let two = |args: &[Option<String>]| -> R<Option<(String, String)>> {
                if args.len() != 2 {
                    return Err(format!("{name}() takes 2 arguments"));
                }
                Ok(args[0].clone().zip(args[1].clone()))
            };
            match name.as_str() {
                "regexp_matches" | "regexp_full_match" => match two(&args)? {
                    Some((x, p)) => {
                        let re = crate::minire::Regex::new(&p)?;
                        LVal::Bool(if name == "regexp_matches" {
                            re.is_match(&x)
                        } else {
                            re.is_full_match(&x)
                        })
                    }
                    None => LVal::Null,
                },
                "starts_with" | "prefix" => lb(two(&args)?.map(|(x, p)| x.starts_with(&p))),
                "ends_with" | "suffix" => lb(two(&args)?.map(|(x, p)| x.ends_with(&p))),
                "contains" => lb(two(&args)?.map(|(x, p)| x.contains(&p))),
                "lower" | "lcase" if args.len() == 1 => args[0]
                    .clone()
                    .map_or(LVal::Null, |x| LVal::Str(x.to_lowercase())),
                "upper" | "ucase" if args.len() == 1 => args[0]
                    .clone()
                    .map_or(LVal::Null, |x| LVal::Str(x.to_uppercase())),
                _ => return unsupported(),
            }
        }
        _ => return unsupported(),
    })
}

impl Binder<'_> {
    /// `left [LEFT] JOIN LATERAL (q) alias [ON cond]` (also `, LATERAL (q)`):
    /// `q` may read the left side's columns.
    fn lateral(
        &mut self,
        left: Plan,
        mut entries: Vec<Entry>,
        q: &Query,
        alias: &Option<ast::TableAlias>,
        left_join: bool,
        on: Option<&ast::Expr>,
    ) -> R<(Plan, Vec<Entry>)> {
        let scope = Scope {
            entries: entries.clone(),
        };
        let cx = Cx {
            scope: &scope,
            agg: AggMode::Forbidden("FROM"),
            aliases: &[],
        };
        let (rel, f) = self.bind_sub(q, cx)?;
        let out = rel.plan.output();
        let names = rel.names.clone();
        let (core, outs) = peel(rel.plan, true);
        let outs: Vec<Expr> = match outs {
            Some(o) => o,
            None => out.iter().map(|c| self.col_expr(*c)).collect(),
        };
        let orig = core.clone();
        let (core, conds, g) = self
            .decorrelate(core, &f)
            .map_err(|e| format!("in LATERAL: {e}"))?;
        // A global aggregate has a row for every outer row: unnest it.
        let (mut core, conds, _) = if g.is_some() {
            self.unnest(orig, &f)
                .map_err(|e| format!("in LATERAL: {e}"))?
        } else {
            (core, conds, g)
        };
        // A marker that the right side matched (for LEFT JOIN LATERAL).
        let matched = if left_join {
            let m = self.new_col("matched", Ty::non_null(Base::Bool));
            let mut exprs: Vec<(ColId, Expr)> = core
                .output()
                .into_iter()
                .map(|c| (c, self.col_expr(c)))
                .collect();
            exprs.push((m, bool_lit(true)));
            core = Plan::Project {
                input: Box::new(core),
                exprs,
            };
            Some(m)
        } else {
            None
        };
        // The lateral's columns, as seen by ON and afterwards.
        let ids: Vec<ColId> = names
            .iter()
            .zip(&outs)
            .map(|(n, e)| {
                self.new_col(
                    n,
                    if left_join {
                        Ty::new(e.ty.base, true)
                    } else {
                        e.ty
                    },
                )
            })
            .collect();
        let mut entry = Entry {
            alias: String::new(),
            cols: names.iter().cloned().zip(ids.iter().copied()).collect(),
            hidden: BTreeSet::new(),
        };
        if let Some(a) = alias {
            if a.columns.len() > entry.cols.len() {
                return Err(format!(
                    "{} column aliases given for `{}` but it has only {} columns",
                    a.columns.len(),
                    a.name.value,
                    entry.cols.len()
                ));
            }
            for (c, n) in entry.cols.iter_mut().zip(&a.columns) {
                c.0 = n.name.value.clone();
            }
            entry.alias = a.name.value.clone();
        }
        let mut on_parts = conds;
        if let Some(on) = on {
            let mut both = scope.clone();
            both.entries.push(entry.clone());
            let cx = Cx {
                scope: &both,
                agg: AggMode::Forbidden("JOIN conditions"),
                aliases: &[],
            };
            let e = self
                .expr(on, cx)
                .map_err(|err| format!("in JOIN condition: {err}"))?;
            self.no_pending("JOIN conditions")?;
            require_bool(&e, "JOIN condition")?;
            let m: HashMap<ColId, Expr> = ids.iter().copied().zip(outs.iter().cloned()).collect();
            on_parts.push(subst(e, &m));
        }
        let mut pd = Pending {
            kind: JoinKind::Inner,
            right: core,
            on: conjunction(on_parts),
            remap: vec![],
        };
        self.fill_domains(&mut pd, &left)?;
        let (core, on) = (pd.right, pd.on);
        let left_out = left.output();
        let (plan, outs) = if left_join {
            let mut remap = vec![];
            let mut map = HashMap::new();
            for c in core.output() {
                let info = self.cols[c].clone();
                let n = self.new_col(&info.name, Ty::new(info.ty.base, true));
                remap.push((n, c));
                map.insert(c, self.col_expr(n));
            }
            let m = self.col_expr(match map[&matched.unwrap()].kind {
                ExprKind::Col(c) => c,
                _ => unreachable!(),
            });
            let outs = outs
                .into_iter()
                .map(|e| {
                    let e = subst(e, &map);
                    fns::case(vec![(m.clone(), e)], None)
                })
                .collect::<R<Vec<_>>>()?;
            let plan = Plan::Join {
                kind: JoinKind::Left,
                left: Box::new(left),
                right: Box::new(core),
                on,
                remap,
            };
            (plan, outs)
        } else {
            let plan = Plan::Join {
                kind: JoinKind::Inner,
                left: Box::new(left),
                right: Box::new(core),
                on,
                remap: vec![],
            };
            (plan, outs)
        };
        let mut exprs: Vec<(ColId, Expr)> =
            left_out.iter().map(|c| (*c, self.col_expr(*c))).collect();
        for (id, e) in ids.iter().zip(outs) {
            let e = if e.ty != self.cols[*id].ty && e.ty.base == self.cols[*id].ty.base {
                e
            } else {
                fns::cast(e, self.cols[*id].ty.base)
            };
            exprs.push((*id, e));
        }
        entries.push(entry);
        Ok((
            Plan::Project {
                input: Box::new(plan),
                exprs,
            },
            entries,
        ))
    }
}

impl Binder<'_> {
    /// `range(...)` / `generate_series(...)` in FROM.
    fn range(&mut self, fname: &str, args: &[FunctionArg]) -> R<(Plan, Entry)> {
        let inclusive = fname == "generate_series";
        let scope = Scope::default();
        let cx = Cx {
            scope: &scope,
            agg: AggMode::Forbidden("table function arguments"),
            aliases: &[],
        };
        let mut xs = vec![];
        for a in args {
            let FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) = a else {
                return Err(format!("unsupported argument to {fname}(): {a}"));
            };
            xs.push(self.expr(e, cx)?);
        }
        self.no_pending("table function arguments")?;
        let temporal = xs
            .first()
            .is_some_and(|e| matches!(e.ty.base, Base::Date | Base::Timestamp | Base::TimestampTz));
        let int = |v: i128| Expr::lit(Lit::Int(v), Ty::non_null(Base::BIGINT));
        let (ty, args) = if temporal {
            let [a, b, c]: [Expr; 3] = xs.try_into().map_err(|_| {
                format!("{fname}() over dates needs start, stop and an INTERVAL step")
            })?;
            if !matches!(
                b.ty.base,
                Base::Date | Base::Timestamp | Base::TimestampTz | Base::Null
            ) || !matches!(c.ty.base, Base::Interval | Base::Null)
            {
                return Err(format!(
                    "{fname}(): expected (TIMESTAMP, TIMESTAMP, INTERVAL)"
                ));
            }
            let tz = a.ty.base == Base::TimestampTz || b.ty.base == Base::TimestampTz;
            let t = if tz {
                Base::TimestampTz
            } else {
                Base::Timestamp
            };
            let ts = |e: Expr| {
                if e.ty.base != t {
                    fns::cast(e, t)
                } else {
                    e
                }
            };
            (t, [ts(a), ts(b), c])
        } else {
            for e in &xs {
                if !e.ty.base.is_int() && e.ty.base != Base::Null {
                    return Err(format!(
                        "{fname}() takes integer arguments, got {}",
                        e.ty.sql_name()
                    ));
                }
            }
            let big = |e: Expr| {
                if e.ty.base == Base::BIGINT {
                    e
                } else {
                    fns::cast(e, Base::BIGINT)
                }
            };
            let mut it = xs.into_iter().map(big);
            let args = match it.len() {
                1 => [int(0), it.next().unwrap(), int(1)],
                2 => [it.next().unwrap(), it.next().unwrap(), int(1)],
                3 => [it.next().unwrap(), it.next().unwrap(), it.next().unwrap()],
                n => return Err(format!("{fname}() takes 1 to 3 arguments, got {n}")),
            };
            (Base::BIGINT, args)
        };
        let col = self.new_col(fname, Ty::non_null(ty));
        let entry = Entry {
            alias: fname.to_string(),
            cols: vec![(fname.to_string(), col)],
            hidden: BTreeSet::new(),
        };
        Ok((
            Plan::Range {
                col,
                args,
                inclusive,
            },
            entry,
        ))
    }
}

impl Binder<'_> {
    /// A RANGE frame offset for an ORDER BY key of type `key`: a
    /// non-negative constant of the key's type (INTERVAL for dates and
    /// timestamps).
    fn range_offset(&mut self, e: &ast::Expr, key: Option<Base>, n_order: usize) -> R<Lit> {
        if n_order != 1 {
            return Err("Binder Error: RANGE frames must have only one ORDER BY expression".into());
        }
        let key = key.unwrap();
        let scope = Scope::default();
        let cx = Cx {
            scope: &scope,
            agg: AggMode::Forbidden("window frame offsets"),
            aliases: &[],
        };
        let x = self.expr(e, cx)?;
        let target = match key {
            Base::Date | Base::Timestamp => Base::Interval,
            Base::Int(_) if matches!(x.ty.base, Base::Float | Base::Decimal(..)) => Base::Float,
            Base::Int(_) => Base::BIGINT,
            Base::Float | Base::Decimal(..) => key,
            other => {
                return Err(format!(
                    "RANGE frames with an offset need a numeric or temporal ORDER BY key, not {}",
                    other.sql_name()
                ))
            }
        };
        if target == Base::Interval && x.ty.base != Base::Interval {
            return Err("RANGE offsets for dates and timestamps must be INTERVALs".into());
        }
        let x = if x.ty.base == target {
            x
        } else {
            fns::cast(x, target)
        };
        let lit = match crate::optimizer::fold(x).kind {
            ExprKind::Lit(l) => l,
            _ => return Err("a window frame offset must be a constant".into()),
        };
        let negative = match &lit {
            Lit::Int(n) | Lit::Decimal(n) => *n < 0,
            Lit::Float(f) => *f < 0.0,
            Lit::Interval(m, d, us) => *m < 0 || *d < 0 || *us < 0,
            Lit::Null => return Err("a window frame offset cannot be NULL".into()),
            _ => false,
        };
        if negative {
            return Err(
                "Invalid Input Error: invalid RANGE frame offset: must be non-negative".into(),
            );
        }
        if matches!(lit, Lit::Int(n) | Lit::Decimal(n) if i64::try_from(n).is_err()) {
            return Err("a window frame offset is out of range".into());
        }
        Ok(lit)
    }
}

// ------------------------------------------------------------------ writes
//
// A script's CREATE / INSERT / UPDATE / DELETE (see dml.rs) is bound as a
// query whose rows are the table's new contents, plus a last BOOLEAN column
// marking the rows the statement affected (`WriteOut`).

/// A statement of a script, as dml.rs prepares it.
pub enum WriteStmt<'q> {
    /// `CREATE TABLE … AS query`.
    Create(&'q Query),
    /// `CREATE TABLE (columns)`: no rows.
    Empty,
    /// `INSERT INTO t [(columns) | BY NAME] query` (`None`: DEFAULT VALUES).
    Insert {
        src: Option<&'q Query>,
        columns: Vec<String>,
        by_name: bool,
    },
    /// `UPDATE t [AS a] SET col = e, … [FROM …] [WHERE p]`: the assigned
    /// columns by index.
    Update {
        alias: Option<String>,
        set: Vec<(usize, &'q ast::Expr)>,
        from: &'q [TableWithJoins],
        selection: Option<&'q ast::Expr>,
    },
    /// `DELETE FROM t [AS a] [USING …] [WHERE p]`.
    Delete {
        alias: Option<String>,
        using: &'q [TableWithJoins],
        selection: Option<&'q ast::Expr>,
    },
}

/// The new contents of table `t` (its key in `cat.tables` is `key`) after
/// statement `w`. For `Create`, `t`'s columns are the query's.
pub fn bind_write(w: &WriteStmt, t: &TableInfo, key: &str, cat: &Catalog) -> R<Program> {
    let mut b = Binder::new(cat);
    let target = match key.strip_prefix('\'') {
        Some(p) => format!("'{}'", p.replace('\'', "''")),
        None => format!("\"{}\"", t.name.replace('"', "\"\"")),
    };
    let n = t.schema.cols.len();
    let (plan, names) = match w {
        WriteStmt::Create(q) => {
            let rel = b.query(q)?;
            let names = dedup_names(rel.names);
            let out = rel.plan.output();
            let mut exprs: Vec<(ColId, Expr)> = out.iter().map(|c| (*c, b.col_expr(*c))).collect();
            let f = b.new_col("__castql_flag", Ty::non_null(Base::Bool));
            exprs.push((f, Expr::lit(Lit::Bool(true), Ty::non_null(Base::Bool))));
            let plan = Plan::Project {
                input: Box::new(rel.plan),
                exprs,
            };
            (plan, names)
        }
        WriteStmt::Empty => {
            let mut cols: Vec<ColId> = t
                .schema
                .cols
                .iter()
                .map(|c| b.new_col(&c.name, c.ty))
                .collect();
            cols.push(b.new_col("__castql_flag", Ty::non_null(Base::Bool)));
            (
                Plan::Values { rows: vec![], cols },
                t.schema.cols.iter().map(|c| c.name.clone()).collect(),
            )
        }
        WriteStmt::Insert {
            src,
            columns,
            by_name,
        } => b.bind_insert(t, &target, *src, columns, *by_name)?,
        WriteStmt::Update {
            alias,
            set,
            from,
            selection,
        } => {
            let mut sql = format!(
                "SELECT *, {} AS __castql_p",
                pred(from, selection.is_some())
            );
            for (k, _) in set.iter().enumerate() {
                if from.is_empty() {
                    sql += &format!(", (__castql_e{k}) AS __castql_e{k}");
                } else {
                    sql +=
                        &format!(
                        ", (SELECT __castql_e{k} FROM __castql_from WHERE {} LIMIT 1) AS __castql_e{k}",
                        if selection.is_some() { "__castql_w" } else { "true" }
                    );
                }
            }
            sql += &format!(" FROM {target}{}", alias_sql(alias));
            let mut exprs: Vec<(String, ast::Expr)> = set
                .iter()
                .enumerate()
                .map(|(k, (_, e))| (format!("__castql_e{k}"), (*e).clone()))
                .collect();
            if let Some(s) = selection {
                exprs.push(("__castql_w".into(), (*s).clone()));
            }
            let q = template(&sql, &exprs, from)?;
            let rel = b.query(&q)?;
            let out = rel.plan.output();
            let p = b.col_expr(out[n]);
            if !matches!(p.ty.base, Base::Bool | Base::Null) {
                return Err(format!(
                    "Binder Error: WHERE clause must be BOOLEAN, not {}",
                    p.ty.base.sql_name()
                ));
            }
            let mut ex = vec![];
            for (i, c) in t.schema.cols.iter().enumerate() {
                let old = b.col_expr(out[i]);
                let e = match set.iter().position(|(j, _)| *j == i) {
                    Some(k) => {
                        let v = b.cast_to(out[n + 1 + k], c.ty.base)?;
                        let ty = Ty::new(c.ty.base, v.ty.nullable || old.ty.nullable);
                        Expr {
                            kind: ExprKind::Case(vec![(p.clone(), v)], Some(Box::new(old))),
                            ty,
                        }
                    }
                    None => old,
                };
                ex.push((b.new_col(&c.name, e.ty), e));
            }
            let f = flag(p);
            ex.push((b.new_col("__castql_flag", f.ty), f));
            let plan = Plan::Project {
                input: Box::new(rel.plan),
                exprs: ex,
            };
            (plan, t.schema.cols.iter().map(|c| c.name.clone()).collect())
        }
        WriteStmt::Delete {
            alias,
            using,
            selection,
        } => {
            let sql = format!(
                "SELECT *, {} AS __castql_p FROM {target}{}",
                pred(using, selection.is_some()),
                alias_sql(alias)
            );
            let exprs: Vec<(String, ast::Expr)> = selection
                .iter()
                .map(|s| ("__castql_w".to_string(), (*s).clone()))
                .collect();
            let q = template(&sql, &exprs, using)?;
            let rel = b.query(&q)?;
            let out = rel.plan.output();
            let p = b.col_expr(out[n]);
            if !matches!(p.ty.base, Base::Bool | Base::Null) {
                return Err(format!(
                    "Binder Error: WHERE clause must be BOOLEAN, not {}",
                    p.ty.base.sql_name()
                ));
            }
            let mut ex: Vec<(ColId, Expr)> =
                out[..n].iter().map(|c| (*c, b.col_expr(*c))).collect();
            let f = flag(p);
            ex.push((b.new_col("__castql_flag", f.ty), f));
            let plan = Plan::Project {
                input: Box::new(rel.plan),
                exprs: ex,
            };
            (plan, t.schema.cols.iter().map(|c| c.name.clone()).collect())
        }
    };
    // The written columns: NOT NULL constraints checked.
    let out = plan.output();
    let nullable: Vec<bool> = match w {
        WriteStmt::Create(_) => vec![true; out.len() - 1],
        _ => t.schema.cols.iter().map(|c| c.ty.nullable).collect(),
    };
    let mut ex = vec![];
    for (i, c) in out.iter().enumerate() {
        let mut e = b.col_expr(*c);
        if i < nullable.len() && !nullable[i] && e.ty.nullable {
            let msg = format!(
                "Constraint Error: NOT NULL constraint failed: {}.{}",
                t.name, names[i]
            );
            let ty = Ty::non_null(e.ty.base);
            e = Expr {
                kind: ExprKind::Call(
                    Func::RtVar("not_null"),
                    vec![e, Expr::lit(Lit::Text(msg), Ty::non_null(Base::Text))],
                ),
                ty,
            };
        }
        let name = names.get(i).map_or("__castql_flag", |s| s.as_str());
        ex.push((b.new_col(name, e.ty), e));
    }
    let mut names = names;
    names.push("__castql_flag".into());
    Ok(Program {
        cols: b.cols,
        sources: b.sources,
        ctes: b.ctes.into_iter().map(|c| c.0).collect(),
        root: Plan::Project {
            input: Box::new(plan),
            exprs: ex,
        },
        names,
        write: Some(WriteOut {
            skip_flagged: matches!(w, WriteStmt::Delete { .. }),
            nullable,
        }),
    })
}

/// The predicate column of an UPDATE or DELETE: WHERE, or with FROM /
/// USING whether a row of those matches.
fn pred(from: &[TableWithJoins], filter: bool) -> String {
    let w = if filter { "__castql_w" } else { "true" };
    if from.is_empty() {
        format!("({w})")
    } else {
        format!("EXISTS (SELECT 1 FROM __castql_from WHERE {w})")
    }
}

fn alias_sql(alias: &Option<String>) -> String {
    alias.as_ref().map_or(String::new(), |a| {
        format!(" AS \"{}\"", a.replace('"', "\"\""))
    })
}

/// `CASE WHEN p THEN true ELSE false END`: whether a row is affected.
fn flag(p: Expr) -> Expr {
    let ty = Ty::non_null(Base::Bool);
    Expr {
        kind: ExprKind::Case(
            vec![(p, Expr::lit(Lit::Bool(true), ty))],
            Some(Box::new(Expr::lit(Lit::Bool(false), ty))),
        ),
        ty,
    }
}

/// Parses `sql` and puts the given expressions in place of identifiers of
/// their names, and `from` in place of `FROM __castql_from`.
fn template(sql: &str, exprs: &[(String, ast::Expr)], from: &[TableWithJoins]) -> R<Box<Query>> {
    use sqlparser::ast::{VisitMut, VisitorMut};
    use std::ops::ControlFlow;
    let stmts = sqlparser::parser::Parser::parse_sql(&crate::dialect::CastqlDialect, sql)
        .map_err(|e| format!("internal: {e}: {sql}"))?;
    let Some(ast::Statement::Query(mut q)) = stmts.into_iter().next() else {
        return Err(format!("internal: not a query: {sql}"));
    };
    struct Splice<'a> {
        exprs: &'a [(String, ast::Expr)],
        from: &'a [TableWithJoins],
    }
    impl VisitorMut for Splice<'_> {
        type Break = ();
        fn pre_visit_query(&mut self, q: &mut Query) -> ControlFlow<()> {
            if let SetExpr::Select(s) = q.body.as_mut() {
                let named = |t: &TableWithJoins| matches!(&t.relation, TableFactor::Table { name, .. } if name.to_string() == "__castql_from");
                if s.from.len() == 1 && named(&s.from[0]) {
                    s.from = self.from.to_vec();
                }
            }
            ControlFlow::Continue(())
        }
        fn post_visit_expr(&mut self, e: &mut ast::Expr) -> ControlFlow<()> {
            if let ast::Expr::Identifier(i) = e {
                if let Some((_, x)) = self.exprs.iter().find(|(n, _)| *n == i.value) {
                    *e = x.clone();
                }
            }
            ControlFlow::Continue(())
        }
    }
    let _ = q.visit(&mut Splice { exprs, from });
    crate::dialect::rewrite_json_aggs(&mut q);
    Ok(q)
}

impl Binder<'_> {
    /// Column `c` cast to `base`, as an INSERT or UPDATE stores it.
    fn cast_to(&mut self, c: ColId, base: Base) -> R<Expr> {
        let e = self.col_expr(c);
        if self.untyped.contains(&c) || e.ty.base == Base::Null {
            return Ok(Expr::lit(Lit::Null, Ty::new(base, true)));
        }
        if e.ty.base == base {
            return Ok(e);
        }
        fns::check_cast(e.ty.base, base)?;
        Ok(fns::cast(e, base))
    }

    /// INSERT: the old rows, then the new ones (cast to the table's types;
    /// missing columns get their DEFAULT or NULL).
    fn bind_insert(
        &mut self,
        t: &TableInfo,
        target: &str,
        src: Option<&Query>,
        columns: &[String],
        by_name: bool,
    ) -> R<(Plan, Vec<String>)> {
        let n = t.schema.cols.len();
        let names: Vec<String> = t.schema.cols.iter().map(|c| c.name.clone()).collect();
        let find = |c: &str| {
            names
                .iter()
                .position(|m| m.eq_ignore_ascii_case(c))
                .ok_or_else(|| {
                    format!(
                        "Binder Error: Table \"{}\" does not have a column with name \"{c}\"",
                        t.name
                    )
                })
        };
        let old = template(&format!("SELECT * FROM {target}"), &[], &[])?;
        let old = self.query(&old)?;
        let new = match src {
            Some(q) => self.query(q)?,
            None => self.query(&*template("SELECT 1 AS __castql_one", &[], &[])?)?,
        };
        let new_out = new.plan.output();
        // Per table column: the new rows' column, if any.
        let mut from: Vec<Option<usize>> = vec![None; n];
        if src.is_none() {
        } else if by_name {
            for (j, c) in new.names.iter().enumerate() {
                from[find(c)?] = Some(j);
            }
        } else if !columns.is_empty() {
            if columns.len() != new_out.len() {
                return Err(format!(
                    "Binder Error: Column name/value mismatch for insert on {}: expected {} columns but {} values were supplied",
                    t.name,
                    columns.len(),
                    new_out.len()
                ));
            }
            for (j, c) in columns.iter().enumerate() {
                let i = find(c)?;
                if from[i].is_some() {
                    return Err(format!(
                        "Binder Error: Duplicate column name \"{c}\" in INSERT"
                    ));
                }
                from[i] = Some(j);
            }
        } else {
            if new_out.len() != n {
                return Err(format!(
                    "Binder Error: table \"{}\" has {n} columns but {} values were supplied",
                    t.name,
                    new_out.len()
                ));
            }
            from = (0..n).map(Some).collect();
        }
        let old_out = old.plan.output();
        let mut old_ex: Vec<(ColId, Expr)> = vec![];
        let mut new_ex: Vec<(ColId, Expr)> = vec![];
        let mut cols = vec![];
        for (i, c) in t.schema.cols.iter().enumerate() {
            let o = self.cast_to(old_out[i], c.ty.base)?;
            let v = match from[i] {
                Some(j) => self.cast_to(new_out[j], c.ty.base)?,
                None => match t.defaults.get(i).cloned().flatten() {
                    Some(d) => {
                        let scope = Scope::default();
                        let cx = Cx {
                            scope: &scope,
                            agg: AggMode::Forbidden("DEFAULT"),
                            aliases: &[],
                        };
                        let e = self.expr(&d, cx)?;
                        if e.ty.base == c.ty.base || e.ty.base == Base::Null {
                            fns::cast(e, c.ty.base)
                        } else {
                            fns::check_cast(e.ty.base, c.ty.base)?;
                            fns::cast(e, c.ty.base)
                        }
                    }
                    None => Expr::lit(Lit::Null, Ty::new(c.ty.base, true)),
                },
            };
            let ty = Ty::new(c.ty.base, o.ty.nullable || v.ty.nullable);
            old_ex.push((self.new_col(&c.name, o.ty), o));
            new_ex.push((self.new_col(&c.name, v.ty), v));
            cols.push(self.new_col(&c.name, ty));
        }
        let bt = Ty::non_null(Base::Bool);
        old_ex.push((
            self.new_col("__castql_flag", bt),
            Expr::lit(Lit::Bool(false), bt),
        ));
        new_ex.push((
            self.new_col("__castql_flag", bt),
            Expr::lit(Lit::Bool(true), bt),
        ));
        cols.push(self.new_col("__castql_flag", bt));
        let plan = Plan::Union {
            inputs: vec![
                Plan::Project {
                    input: Box::new(old.plan),
                    exprs: old_ex,
                },
                Plan::Project {
                    input: Box::new(new.plan),
                    exprs: new_ex,
                },
            ],
            cols,
        };
        Ok((plan, names))
    }
}
