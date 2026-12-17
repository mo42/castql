//! DuckDB database files (`ATTACH 'file.duckdb' AS d`, then `d.table` or
//! `d.schema.table`): the columns of a table or view, read through DuckDB's
//! own library (libduckdb, loaded when needed; `CASTQL_LIBDUCKDB` names it).
//! The program has DuckDB copy the columns it uses to a temporary Parquet
//! file, which it reads as any other (see `castql::duckdb_export`).

use crate::postgres::Layout;
use crate::types::{Base, Col, Schema, Ty};
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::Path;

#[link(name = "dl")]
extern "C" {
    fn dlopen(name: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(h: *mut c_void, name: *const c_char) -> *mut c_void;
    fn dlerror() -> *const c_char;
}

/// `"name"` (a DuckDB identifier, quoted).
pub fn quote_ident(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

/// Whether a file is a DuckDB database (by its header).
pub fn is_duckdb_file(path: &Path) -> bool {
    use std::io::Read;
    let mut b = [0u8; 12];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut b))
        .is_ok()
        && &b[8..12] == b"DUCK"
}

/// `duckdb_result`: only passed by pointer (six words, as in duckdb.h).
#[repr(C)]
struct DuckResult([u64; 6]);

type OpenExt =
    unsafe extern "C" fn(*const c_char, *mut *mut c_void, *mut c_void, *mut *mut c_char) -> c_int;
type CreateConfig = unsafe extern "C" fn(*mut *mut c_void) -> c_int;
type SetConfig = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int;
type Destroy = unsafe extern "C" fn(*mut *mut c_void);
type Connect = unsafe extern "C" fn(*mut c_void, *mut *mut c_void) -> c_int;
type Query = unsafe extern "C" fn(*mut c_void, *const c_char, *mut DuckResult) -> c_int;
type ResultError = unsafe extern "C" fn(*mut DuckResult) -> *const c_char;
type Count = unsafe extern "C" fn(*mut DuckResult) -> u64;
type Value = unsafe extern "C" fn(*mut DuckResult, u64, u64) -> *mut c_char;
type DestroyResult = unsafe extern "C" fn(*mut DuckResult);
type ColumnName = unsafe extern "C" fn(*mut DuckResult, u64) -> *const c_char;
type ColumnType = unsafe extern "C" fn(*mut DuckResult, u64) -> c_int;
type IsNull = unsafe extern "C" fn(*mut DuckResult, u64, u64) -> bool;
type FreeFn = unsafe extern "C" fn(*mut c_void);

struct Duck {
    db: *mut c_void,
    conn: *mut c_void,
    query: Query,
    error: ResultError,
    rows: Count,
    value: Value,
    destroy_result: DestroyResult,
    free: FreeFn,
    disconnect: Destroy,
    close: Destroy,
    column_count: Count,
    column_name: ColumnName,
    column_type: ColumnType,
    is_null: IsNull,
}

/// The library: `CASTQL_LIBDUCKDB`, else libduckdb from the system.
fn library() -> Result<*mut c_void, String> {
    let names: Vec<String> = match std::env::var("CASTQL_LIBDUCKDB") {
        Ok(p) if !p.is_empty() => vec![p],
        _ => vec!["libduckdb.so".into(), "libduckdb.dylib".into()],
    };
    let mut why = String::new();
    for n in &names {
        let c = CString::new(n.as_str()).map_err(|_| "invalid CASTQL_LIBDUCKDB")?;
        let h = unsafe {
            dlopen(c.as_ptr(), 1 /* RTLD_LAZY */)
        };
        if !h.is_null() {
            return Ok(h);
        }
        why = unsafe { CStr::from_ptr(dlerror()).to_string_lossy().into_owned() };
    }
    Err(format!(
        "reading DuckDB database files needs DuckDB's library, libduckdb \
         (install it, or set CASTQL_LIBDUCKDB to its path): {why}"
    ))
}

impl Duck {
    fn open(path: &Path) -> Result<Duck, String> {
        Duck::open_with(Some(path))
    }

    /// A database file (read-only), or an in-memory database.
    fn open_with(path: Option<&Path>) -> Result<Duck, String> {
        let shown = path.map_or("DuckDB".to_string(), |p| p.display().to_string());
        let h = library()?;
        unsafe {
            let sym = |n: &CStr| {
                let p = dlsym(h, n.as_ptr());
                if p.is_null() {
                    Err(format!("libduckdb is missing {}", n.to_string_lossy()))
                } else {
                    Ok(p)
                }
            };
            let open: OpenExt = std::mem::transmute(sym(c"duckdb_open_ext")?);
            let create_config: CreateConfig = std::mem::transmute(sym(c"duckdb_create_config")?);
            let set_config: SetConfig = std::mem::transmute(sym(c"duckdb_set_config")?);
            let destroy_config: Destroy = std::mem::transmute(sym(c"duckdb_destroy_config")?);
            let connect: Connect = std::mem::transmute(sym(c"duckdb_connect")?);
            let free: FreeFn = std::mem::transmute(sym(c"duckdb_free")?);
            let close: Destroy = std::mem::transmute(sym(c"duckdb_close")?);
            let mut cfg = std::ptr::null_mut();
            if create_config(&mut cfg) != 0 {
                return Err("DuckDB: out of memory".into());
            }
            if path.is_some() {
                set_config(cfg, c"access_mode".as_ptr(), c"READ_ONLY".as_ptr());
            }
            let p = match path {
                Some(path) => Some(
                    CString::new(path.to_string_lossy().as_bytes()).map_err(|_| "invalid path")?,
                ),
                None => None,
            };
            let mut db = std::ptr::null_mut();
            let mut err = std::ptr::null_mut();
            let rc = open(
                p.as_ref().map_or(std::ptr::null(), |p| p.as_ptr()),
                &mut db,
                cfg,
                &mut err,
            );
            destroy_config(&mut cfg);
            if rc != 0 {
                let m = if err.is_null() {
                    "unknown error".to_string()
                } else {
                    let m = CStr::from_ptr(err).to_string_lossy().into_owned();
                    free(err.cast());
                    m
                };
                return Err(format!("{shown}: {m}"));
            }
            let mut conn = std::ptr::null_mut();
            if connect(db, &mut conn) != 0 {
                close(&mut db);
                return Err(format!("{shown}: could not connect"));
            }
            Ok(Duck {
                db,
                conn,
                query: std::mem::transmute(sym(c"duckdb_query")?),
                error: std::mem::transmute(sym(c"duckdb_result_error")?),
                rows: std::mem::transmute(sym(c"duckdb_row_count")?),
                value: std::mem::transmute(sym(c"duckdb_value_varchar")?),
                destroy_result: std::mem::transmute(sym(c"duckdb_destroy_result")?),
                free,
                disconnect: std::mem::transmute(sym(c"duckdb_disconnect")?),
                close,
                column_count: std::mem::transmute(sym(c"duckdb_column_count")?),
                column_name: std::mem::transmute(sym(c"duckdb_column_name")?),
                column_type: std::mem::transmute(sym(c"duckdb_column_type")?),
                is_null: std::mem::transmute(sym(c"duckdb_value_is_null")?),
            })
        }
    }

    /// The first `ncols` columns of a query's rows, as text (NULL is empty).
    fn query(&self, sql: &str, ncols: u64) -> Result<Vec<Vec<String>>, String> {
        let q = CString::new(sql).map_err(|_| "invalid query")?;
        let mut r = DuckResult([0; 6]);
        unsafe {
            if (self.query)(self.conn, q.as_ptr(), &mut r) != 0 {
                let e = (self.error)(&mut r);
                let m = if e.is_null() {
                    "unknown error".to_string()
                } else {
                    CStr::from_ptr(e).to_string_lossy().into_owned()
                };
                (self.destroy_result)(&mut r);
                return Err(m);
            }
            let mut rows = vec![];
            for i in 0..(self.rows)(&mut r) {
                let row = (0..ncols)
                    .map(|j| {
                        let v = (self.value)(&mut r, j, i);
                        if v.is_null() {
                            String::new()
                        } else {
                            let s = CStr::from_ptr(v).to_string_lossy().into_owned();
                            (self.free)(v.cast());
                            s
                        }
                    })
                    .collect();
                rows.push(row);
            }
            (self.destroy_result)(&mut r);
            Ok(rows)
        }
    }
}

/// The result of a query run at compile time (`run_query` in templates):
/// column names, DuckDB type ids (`duckdb_type`), and values as text.
#[derive(Debug, Clone, Default)]
pub struct QueryTable {
    pub columns: Vec<String>,
    pub types: Vec<i32>,
    pub rows: Vec<Vec<Option<String>>>,
}

/// An in-memory DuckDB database, for the queries templates run when they
/// are compiled.
pub struct Session(Duck);

// The library's handles are used from one thread at a time (a Mutex guards
// the session).
unsafe impl Send for Session {}

impl Session {
    pub fn memory() -> Result<Session, String> {
        Duck::open_with(None).map(Session)
    }

    /// Runs statements, keeping no result.
    pub fn execute(&self, sql: &str) -> Result<(), String> {
        self.table(sql).map(|_| ())
    }

    /// Runs a query (the last statement's result is returned).
    pub fn table(&self, sql: &str) -> Result<QueryTable, String> {
        let d = &self.0;
        let q = CString::new(sql).map_err(|_| "invalid query")?;
        let mut r = DuckResult([0; 6]);
        unsafe {
            if (d.query)(d.conn, q.as_ptr(), &mut r) != 0 {
                let e = (d.error)(&mut r);
                let m = if e.is_null() {
                    "unknown error".to_string()
                } else {
                    CStr::from_ptr(e).to_string_lossy().into_owned()
                };
                (d.destroy_result)(&mut r);
                return Err(m);
            }
            let mut t = QueryTable::default();
            let ncols = (d.column_count)(&mut r);
            for j in 0..ncols {
                let n = (d.column_name)(&mut r, j);
                t.columns.push(if n.is_null() {
                    String::new()
                } else {
                    CStr::from_ptr(n).to_string_lossy().into_owned()
                });
                t.types.push((d.column_type)(&mut r, j));
            }
            for i in 0..(d.rows)(&mut r) {
                let mut row = vec![];
                for j in 0..ncols {
                    if (d.is_null)(&mut r, j, i) {
                        row.push(None);
                        continue;
                    }
                    let v = (d.value)(&mut r, j, i);
                    row.push(if v.is_null() {
                        None
                    } else {
                        let s = CStr::from_ptr(v).to_string_lossy().into_owned();
                        (d.free)(v.cast());
                        Some(s)
                    });
                }
                t.rows.push(row);
            }
            (d.destroy_result)(&mut r);
            Ok(t)
        }
    }
}

impl Drop for Duck {
    fn drop(&mut self) {
        unsafe {
            (self.disconnect)(&mut self.conn);
            (self.close)(&mut self.db);
        }
    }
}

/// The columns of `schema.table` of a DuckDB file (`path` as written in
/// the query, `root` the project root), and what the program selects of
/// them: types DuckDB's Parquet files keep differently are converted
/// there.
pub fn table_schema(
    root: &Path,
    path: &str,
    schema: &str,
    table: &str,
) -> Result<(Schema, Layout), String> {
    let file = root.join(path);
    if !file.is_file() {
        return Err(format!(
            "IO Error: Cannot open database \"{path}\" in read-only mode: database does not exist"
        ));
    }
    let d = Duck::open(&file)?;
    let from = format!("{}.{}", quote_ident(schema), quote_ident(table));
    let rows = d.query(&format!("DESCRIBE {from}"), 2).map_err(|e| {
        if e.contains("does not exist") {
            format!("Catalog Error: Table with name {table} does not exist!")
        } else {
            format!("DuckDB: {e}")
        }
    })?;
    let mut s = Schema::default();
    let mut exprs = vec![];
    for r in rows {
        let (name, ty) = (&r[0], &r[1]);
        let base = crate::functions::type_base(ty).map_err(|_| {
            format!("column `{name}` of `{table}` has type {ty}, which is not supported yet")
        })?;
        let c = quote_ident(name);
        // HUGEINT is written as a DOUBLE (as DECIMAL(38,0) it stays exact),
        // INTERVAL in milliseconds and not when negative (as text, exactly).
        let e = match base {
            Base::HUGEINT => format!("CAST({c} AS DECIMAL(38,0))"),
            Base::Interval => format!("CAST({c} AS VARCHAR)"),
            _ => c,
        };
        exprs.push((e, '.'));
        s.cols.push(Col {
            name: name.clone(),
            ty: Ty::new(base, true),
        });
    }
    Ok((s, Layout { from, exprs }))
}
