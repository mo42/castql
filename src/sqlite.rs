//! SQLite databases (`sqlite_scan('file.db', 'table')`): the schema of a
//! table, read through the system's libsqlite3 (loaded when needed, as the
//! runtime does), and DuckDB's mapping of declared column types.

use crate::types::{Base, Col, IntW, Schema, Ty};
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::Path;

#[link(name = "dl")]
extern "C" {
    fn dlopen(name: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(h: *mut c_void, name: *const c_char) -> *mut c_void;
}

/// DuckDB's type for a declared SQLite column type (by SQLite's affinity
/// rules); None for untyped columns.
pub fn decl_type(decl: &str) -> Option<Base> {
    let d = decl.to_ascii_lowercase();
    let has = |s: &str| d.contains(s);
    if d.trim().is_empty() {
        return None;
    }
    if has("blob") {
        return Some(Base::Blob);
    }
    Some(if d.starts_with("date") && !has("time") {
        Base::Date
    } else if has("timestamp") || has("datetime") {
        Base::Timestamp
    } else if has("int") || has("bool") {
        Base::Int(IntW::I64)
    } else if has("char") || has("clob") || has("text") {
        Base::Text
    } else {
        Base::Float
    })
}

type Open = unsafe extern "C" fn(*const c_char, *mut *mut c_void, c_int, *const c_char) -> c_int;
type Prepare = unsafe extern "C" fn(
    *mut c_void,
    *const c_char,
    c_int,
    *mut *mut c_void,
    *mut *const c_char,
) -> c_int;
type Step = unsafe extern "C" fn(*mut c_void) -> c_int;
type Text = unsafe extern "C" fn(*mut c_void, c_int) -> *const c_char;
type Close = unsafe extern "C" fn(*mut c_void) -> c_int;
type ErrMsg = unsafe extern "C" fn(*mut c_void) -> *const c_char;

/// The columns of `table` in the database at `path`.
pub fn infer_schema(path: &Path, table: &str) -> Result<Schema, String> {
    let err = |m: &str| format!("{}: {m}", path.display());
    unsafe {
        let mut h = std::ptr::null_mut();
        for n in [c"libsqlite3.so.0", c"libsqlite3.so", c"libsqlite3.dylib"] {
            h = dlopen(n.as_ptr(), 2 /* RTLD_NOW */);
            if !h.is_null() {
                break;
            }
        }
        if h.is_null() {
            return Err(err("reading SQLite databases needs libsqlite3"));
        }
        let sym = |n: &CStr| {
            let p = dlsym(h, n.as_ptr());
            if p.is_null() {
                Err(err("libsqlite3 is missing functions"))
            } else {
                Ok(p)
            }
        };
        let open: Open = std::mem::transmute(sym(c"sqlite3_open_v2")?);
        let prepare: Prepare = std::mem::transmute(sym(c"sqlite3_prepare_v2")?);
        let step: Step = std::mem::transmute(sym(c"sqlite3_step")?);
        let text: Text = std::mem::transmute(sym(c"sqlite3_column_text")?);
        let finalize: Close = std::mem::transmute(sym(c"sqlite3_finalize")?);
        let close: Close = std::mem::transmute(sym(c"sqlite3_close")?);
        let errmsg: ErrMsg = std::mem::transmute(sym(c"sqlite3_errmsg")?);
        let cpath = CString::new(path.to_string_lossy().as_bytes()).map_err(|_| err("bad path"))?;
        let mut db = std::ptr::null_mut();
        if open(
            cpath.as_ptr(),
            &mut db,
            1, /* READONLY */
            std::ptr::null(),
        ) != 0
        {
            let m = CStr::from_ptr(errmsg(db)).to_string_lossy().into_owned();
            close(db);
            return Err(err(&m));
        }
        let q = CString::new(
            "SELECT name, type FROM pragma_table_info(?1)"
                .replace("?1", &format!("'{}'", table.replace('\'', "''"))),
        )
        .map_err(|_| err("bad table name"))?;
        let mut st = std::ptr::null_mut();
        if prepare(db, q.as_ptr(), -1, &mut st, std::ptr::null_mut()) != 0 {
            let m = CStr::from_ptr(errmsg(db)).to_string_lossy().into_owned();
            close(db);
            return Err(err(&m));
        }
        let mut cols = vec![];
        let mut bad = None;
        while step(st) == 100 {
            let s = |i| {
                let p = text(st, i);
                if p.is_null() {
                    String::new()
                } else {
                    CStr::from_ptr(p).to_string_lossy().into_owned()
                }
            };
            let (name, decl) = (s(0), s(1));
            match decl_type(&decl) {
                Some(b) => cols.push(Col {
                    name,
                    ty: Ty::new(b, true),
                }),
                None => bad = Some(name),
            }
        }
        finalize(st);
        close(db);
        if cols.is_empty() && bad.is_none() {
            return Err(format!(
                "Catalog Error: Table with name {table} does not exist in {}",
                path.display()
            ));
        }
        if let Some(b) = bad {
            return Err(err(&format!(
                "column `{b}` of `{table}` has no declared type, which is not supported yet"
            )));
        }
        Ok(Schema {
            cols,
            order: vec![],
        })
    }
}
