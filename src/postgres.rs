//! PostgreSQL databases (`ATTACH '…' AS pg (TYPE postgres)`, then
//! `pg.table`, `pg.schema.table` or `postgres_query('pg', 'SELECT …')`):
//! the columns of a table or query, read through the system's libpq
//! (loaded when needed, as the runtime does), DuckDB's mapping of their
//! types, and how the runtime fetches each column (see `Layout`).

use crate::types::{Base, Col, Schema, Ty};
use std::ffi::{c_char, c_int, c_void, CStr, CString};

#[link(name = "dl")]
extern "C" {
    fn dlopen(name: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(h: *mut c_void, name: *const c_char) -> *mut c_void;
}

/// What the runtime selects: `COPY (SELECT <exprs> FROM <from>) TO STDOUT`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    /// `"schema"."table"`, or `(<query>) AS q`.
    pub from: String,
    /// Per column: the expression selected, and how its text is read:
    /// '.' as is, 'b' a boolean (`true`/`false`), 'T' microseconds since
    /// the epoch, 'I' an interval (`months days micros`), 'X' bytes in hex,
    /// 'A' an array as JSON.
    pub exprs: Vec<(String, char)>,
}

/// `"name"` (a PostgreSQL identifier, quoted).
pub fn quote_ident(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

fn quote_lit(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// DuckDB's type for a PostgreSQL type (`format_type` text); unknown
/// types are VARCHAR (read as text).
pub fn base_of(ty: &str) -> Base {
    let t = ty.trim();
    let head = t.split('(').next().unwrap_or(t).trim();
    match head {
        "boolean" => Base::Bool,
        "smallint" => Base::SMALLINT,
        "integer" => Base::INTEGER,
        "bigint" => Base::BIGINT,
        "real" | "double precision" => Base::Float,
        "numeric" => {
            // numeric(p,s) is DECIMAL(p,s); without a precision, DOUBLE.
            let inner = t.strip_prefix("numeric(").and_then(|r| r.strip_suffix(')'));
            match inner.map(|i| {
                i.split(',')
                    .map(|x| x.trim().parse::<u8>())
                    .collect::<Vec<_>>()
            }) {
                Some(v) if v.len() == 2 && v.iter().all(|x| x.is_ok()) => {
                    let (p, s) = (*v[0].as_ref().unwrap(), *v[1].as_ref().unwrap());
                    if (1..=38).contains(&p) && s <= p {
                        Base::Decimal(p, s)
                    } else {
                        Base::Float
                    }
                }
                Some(v) if v.len() == 1 && v[0].is_ok() => {
                    let p = *v[0].as_ref().unwrap();
                    if (1..=38).contains(&p) {
                        Base::Decimal(p, 0)
                    } else {
                        Base::Float
                    }
                }
                _ => Base::Float,
            }
        }
        "date" => Base::Date,
        _ if t.starts_with("timestamp")
            && t.ends_with("with time zone")
            && !t.contains("without") =>
        {
            Base::TimestampTz
        }
        _ if t.starts_with("timestamp") => Base::Timestamp,
        _ if t.starts_with("time") && t.ends_with("with time zone") => Base::TimeTz,
        _ if t.starts_with("time") => Base::Time,
        _ if t.starts_with("interval") => Base::Interval,
        "bytea" => Base::Blob,
        _ => Base::Text,
    }
}

/// The expression fetching column `c` (an SQL expression) of a type.
fn fetch(c: &str, b: Base, array: bool) -> (String, char) {
    if array {
        return (format!("array_to_json({c})::text"), 'A');
    }
    match b {
        Base::Bool => (format!("{c}::text"), 'b'),
        Base::Timestamp | Base::TimestampTz => {
            (format!("(extract(epoch from {c}) * 1000000)::int8"), 'T')
        }
        Base::Interval => (
            format!(
                "(extract(year from {c}) * 12 + extract(month from {c}))::int8 || ' ' || \
                 extract(day from {c})::int8 || ' ' || (extract(hour from {c}) * 3600000000 + \
                 extract(minute from {c}) * 60000000 + extract(microseconds from {c}))::int8"
            ),
            'I',
        ),
        Base::Blob => (format!("encode({c}, 'hex')"), 'X'),
        Base::Text | Base::Enum(_) => (format!("{c}::text"), '.'),
        _ => (c.to_string(), '.'),
    }
}

type Connect = unsafe extern "C" fn(*const c_char) -> *mut c_void;
type Status = unsafe extern "C" fn(*const c_void) -> c_int;
type ErrMsg = unsafe extern "C" fn(*const c_void) -> *const c_char;
type Exec = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void;
type GetValue = unsafe extern "C" fn(*const c_void, c_int, c_int) -> *const c_char;
type Count = unsafe extern "C" fn(*const c_void) -> c_int;
type Free = unsafe extern "C" fn(*mut c_void);

struct Pq {
    conn: *mut c_void,
    status: Status,
    result_status: Status,
    result_error: ErrMsg,
    exec: Exec,
    get: GetValue,
    ntuples: Count,
    clear: Free,
    finish: Free,
}

impl Pq {
    fn connect(conninfo: &str) -> Result<Pq, String> {
        unsafe {
            let mut h = std::ptr::null_mut();
            for n in [c"libpq.so.5", c"libpq.so", c"libpq.5.dylib", c"libpq.dylib"] {
                h = dlopen(n.as_ptr(), 2 /* RTLD_NOW */);
                if !h.is_null() {
                    break;
                }
            }
            if h.is_null() {
                return Err("reading PostgreSQL databases needs libpq".into());
            }
            let sym = |n: &CStr| {
                let p = dlsym(h, n.as_ptr());
                if p.is_null() {
                    Err("libpq is missing functions".to_string())
                } else {
                    Ok(p)
                }
            };
            let connect: Connect = std::mem::transmute(sym(c"PQconnectdb")?);
            let status: Status = std::mem::transmute(sym(c"PQstatus")?);
            let errmsg: ErrMsg = std::mem::transmute(sym(c"PQerrorMessage")?);
            let finish: Free = std::mem::transmute(sym(c"PQfinish")?);
            let c = CString::new(conninfo).map_err(|_| "invalid connection string")?;
            let conn = connect(c.as_ptr());
            if conn.is_null() || status(conn) != 0 {
                let m = if conn.is_null() {
                    "out of memory".to_string()
                } else {
                    CStr::from_ptr(errmsg(conn))
                        .to_string_lossy()
                        .trim()
                        .to_string()
                };
                if !conn.is_null() {
                    finish(conn);
                }
                return Err(format!("IO Error: Unable to connect to Postgres: {m}"));
            }
            Ok(Pq {
                conn,
                status,
                result_status: std::mem::transmute(sym(c"PQresultStatus")?),
                result_error: std::mem::transmute(sym(c"PQresultErrorMessage")?),
                exec: std::mem::transmute(sym(c"PQexec")?),
                get: std::mem::transmute(sym(c"PQgetvalue")?),
                ntuples: std::mem::transmute(sym(c"PQntuples")?),
                clear: std::mem::transmute(sym(c"PQclear")?),
                finish,
            })
        }
    }

    /// The rows of a query (text values; NULL is empty).
    fn query(&self, sql: &str, ncols: usize) -> Result<Vec<Vec<String>>, String> {
        let _ = self.status;
        unsafe {
            let q = CString::new(sql).map_err(|_| "invalid query")?;
            let r = (self.exec)(self.conn, q.as_ptr());
            if r.is_null() {
                return Err("PostgreSQL: out of memory".into());
            }
            let st = (self.result_status)(r);
            if st != 2 /* PGRES_TUPLES_OK */ && st != 1 {
                let m = CStr::from_ptr((self.result_error)(r))
                    .to_string_lossy()
                    .trim()
                    .to_string();
                (self.clear)(r);
                return Err(m);
            }
            let mut rows = vec![];
            for i in 0..(self.ntuples)(r) {
                let row = (0..ncols as c_int)
                    .map(|j| {
                        CStr::from_ptr((self.get)(r, i, j))
                            .to_string_lossy()
                            .into_owned()
                    })
                    .collect();
                rows.push(row);
            }
            (self.clear)(r);
            Ok(rows)
        }
    }
}

impl Drop for Pq {
    fn drop(&mut self) {
        unsafe { (self.finish)(self.conn) }
    }
}

/// Columns given as (name, format_type, is_array, element format_type,
/// enum labels separated by \x01 or "" if not an enum).
fn layout(
    cols: Vec<(String, String, bool, String, String)>,
    from: String,
    qualify: &str,
) -> (Schema, Layout) {
    let mut schema = Schema::default();
    let mut exprs = vec![];
    for (name, ty, array, elem, labels) in cols {
        let c = format!("{qualify}{}", quote_ident(&name));
        let base = if array {
            // Arrays are read as JSON: elements that JSON cannot hold
            // exactly (intervals, bytes) are text.
            let e = match base_of(&elem) {
                Base::Interval => Base::Text,
                _ if elem == "bytea" => Base::Text,
                b => b,
            };
            Base::list(Ty::new(e, true))
        } else if !labels.is_empty() {
            Base::enum_of(labels.split('\x01').map(str::to_string).collect())
        } else {
            base_of(&ty)
        };
        exprs.push(fetch(&c, base, array));
        schema.cols.push(Col {
            name,
            ty: Ty::new(base, true),
        });
    }
    (schema, Layout { from, exprs })
}

const COLS_SQL: &str = "SELECT a.attname, format_type(a.atttypid, a.atttypmod), \
     t.typcategory = 'A', coalesce(format_type(t.typelem, a.atttypmod), ''), \
     coalesce((SELECT string_agg(e.enumlabel, chr(1) ORDER BY e.enumsortorder) FROM pg_enum e \
     WHERE e.enumtypid = t.oid), '') \
     FROM pg_attribute a JOIN pg_type t ON t.oid = a.atttypid \
     WHERE a.attrelid = {rel}::regclass AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum";

/// The columns of `schema.table`.
pub fn table_schema(conninfo: &str, schema: &str, table: &str) -> Result<(Schema, Layout), String> {
    let pq = Pq::connect(conninfo)?;
    let from = format!("{}.{}", quote_ident(schema), quote_ident(table));
    let exists = pq.query(
        &format!(
            "SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = {} AND c.relname = {}",
            quote_lit(schema),
            quote_lit(table)
        ),
        1,
    )?;
    if exists.is_empty() {
        return Err(format!(
            "Catalog Error: Table with name {table} does not exist!"
        ));
    }
    let rows = pq.query(&COLS_SQL.replace("{rel}", &quote_lit(&from)), 5)?;
    let cols = rows
        .into_iter()
        .map(|r| {
            (
                r[0].clone(),
                r[1].clone(),
                r[2] == "t",
                r[3].clone(),
                r[4].clone(),
            )
        })
        .collect();
    Ok(layout(cols, from, ""))
}

/// The columns of a query (`postgres_query`), from a temporary view.
pub fn query_schema(conninfo: &str, sql: &str) -> Result<(Schema, Layout), String> {
    let pq = Pq::connect(conninfo)?;
    let sql = sql.trim().trim_end_matches(';');
    pq.query(&format!("CREATE TEMPORARY VIEW castql_query AS {sql}"), 0)
        .map_err(|e| format!("Invalid Input Error: Failed to prepare query: {e}"))?;
    let rows = pq.query(&COLS_SQL.replace("{rel}", "'castql_query'"), 5)?;
    let cols = rows
        .into_iter()
        .map(|r| {
            (
                r[0].clone(),
                r[1].clone(),
                r[2] == "t",
                r[3].clone(),
                r[4].clone(),
            )
        })
        .collect();
    Ok(layout(cols, format!("({sql}) AS q"), "q."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types() {
        assert_eq!(base_of("numeric(10,2)"), Base::Decimal(10, 2));
        assert_eq!(base_of("numeric"), Base::Float);
        assert_eq!(base_of("numeric(40,2)"), Base::Float);
        assert_eq!(base_of("timestamp(3) without time zone"), Base::Timestamp);
        assert_eq!(base_of("timestamp with time zone"), Base::TimestampTz);
        assert_eq!(base_of("time without time zone"), Base::Time);
        assert_eq!(base_of("time with time zone"), Base::TimeTz);
        assert_eq!(base_of("character varying(5)"), Base::Text);
        assert_eq!(base_of("interval"), Base::Interval);
        assert_eq!(quote_ident("a\"b"), "\"a\"\"b\"");
    }
}
