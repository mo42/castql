//! MySQL and MariaDB databases (`ATTACH 'host=… database=…' AS my (TYPE
//! mysql)`, then `my.table`, `my.db.table` or `mysql_query('my', 'SELECT
//! …')`): the columns of a table or query, read through the system's
//! MariaDB/MySQL client library (loaded when needed, as the runtime does),
//! DuckDB's mapping of their types, and how the runtime fetches each column
//! (see `postgres::Layout`; the runtime runs `SELECT <exprs> FROM <from>`).

use crate::postgres::Layout;
use crate::types::{Base, Col, IntW, Schema, Ty};
use std::ffi::{c_char, c_int, c_uint, c_ulong, c_void, CStr, CString};

#[link(name = "dl")]
extern "C" {
    fn dlopen(name: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(h: *mut c_void, name: *const c_char) -> *mut c_void;
}

/// The client libraries tried, in order (as in the runtime).
pub const LIBS: [&CStr; 6] = [
    c"libmariadb.so.3",
    c"libmariadb.so",
    c"libmysqlclient.so.24",
    c"libmysqlclient.so.21",
    c"libmysqlclient.so",
    c"libmariadb.dylib",
];

/// `` `name` `` (a MySQL identifier, quoted).
pub fn quote_ident(s: &str) -> String {
    format!("`{}`", s.replace('`', "``"))
}

/// The parts of a connection string (`key=value` pairs, as DuckDB's mysql
/// extension reads them).
#[derive(Debug, Default, PartialEq)]
pub struct Conn {
    pub host: Option<String>,
    pub user: Option<String>,
    pub password: Option<String>,
    pub database: Option<String>,
    pub port: u32,
    pub socket: Option<String>,
}

pub fn parse_conn(s: &str) -> Result<Conn, String> {
    let mut c = Conn::default();
    for part in s.split_whitespace() {
        let Some((k, v)) = part.split_once('=') else {
            return Err(format!(
                "Invalid Input Error: invalid MySQL connection string `{s}`"
            ));
        };
        let v = Some(v.to_string());
        match k.to_ascii_lowercase().as_str() {
            "host" => c.host = v,
            "user" => c.user = v,
            "passwd" | "password" => c.password = v,
            "db" | "database" => c.database = v,
            "socket" => c.socket = v,
            "port" => {
                c.port = v
                    .unwrap()
                    .parse()
                    .map_err(|_| format!("Invalid Input Error: invalid port in `{s}`"))?
            }
            "ssl_mode" | "ssl_ca" | "ssl_capath" | "ssl_cert" | "ssl_cipher" | "ssl_crl"
            | "ssl_crlpath" | "ssl_key" | "compress" => {}
            _ => {
                return Err(format!(
                    "Invalid Input Error: unknown MySQL connection option `{k}`"
                ))
            }
        }
    }
    Ok(c)
}

/// DuckDB's type for a MySQL column type (`SHOW COLUMNS`' Type, such as
/// `int(10) unsigned` or `decimal(10,2)`), and how it is fetched: '.' as is,
/// 'b' a boolean (`0`/`1`), 'z' a date or time (zero dates are NULL), 't' a
/// TIME as text (without trailing zero fraction digits).
pub fn base_of(ty: &str) -> (Base, char) {
    let t = ty.trim().to_ascii_lowercase();
    let unsigned = t.contains(" unsigned");
    let head = t.split(['(', ' ']).next().unwrap_or("");
    let args: Vec<u32> = t
        .split_once('(')
        .and_then(|(_, r)| r.split_once(')'))
        .map(|(a, _)| a.split(',').filter_map(|x| x.trim().parse().ok()).collect())
        .unwrap_or_default();
    let int = |s: IntW, u: IntW| (Base::Int(if unsigned { u } else { s }), '.');
    match head {
        "tinyint" if !unsigned && args == [1] => (Base::Bool, 'b'),
        "bool" | "boolean" => (Base::Bool, 'b'),
        "tinyint" => int(IntW::I8, IntW::U8),
        "smallint" => int(IntW::I16, IntW::U16),
        "mediumint" | "int" | "integer" => int(IntW::I32, IntW::U32),
        "bigint" => int(IntW::I64, IntW::U64),
        "year" => (Base::INTEGER, '.'),
        "float" | "double" | "real" => (Base::Float, '.'),
        "decimal" | "numeric" | "dec" | "fixed" => match args.as_slice() {
            [p, s] if *p <= 38 => (Base::Decimal(*p as u8, *s as u8), '.'),
            [p] if *p <= 38 => (Base::Decimal(*p as u8, 0), '.'),
            [] => (Base::Decimal(10, 0), '.'),
            _ => (Base::Float, '.'),
        },
        "bit" if args.first().copied().unwrap_or(1) == 1 => (Base::Bool, 'b'),
        "bit" | "binary" | "varbinary" | "tinyblob" | "blob" | "mediumblob" | "longblob" => {
            (Base::Blob, '.')
        }
        "date" => (Base::Date, 'z'),
        "datetime" | "timestamp" => (Base::Timestamp, 'z'),
        "time" => (Base::Text, 't'),
        _ => (Base::Text, '.'),
    }
}

/// The expression selecting a column of a type.
fn fetch(name: &str, ty: &str, qualify: &str) -> String {
    let c = format!("{qualify}{}", quote_ident(name));
    if ty.trim().to_ascii_lowercase().starts_with("bit(1)") {
        // BIT(1) as 0 or 1 (it is sent as a byte).
        format!("({c} + 0)")
    } else {
        c
    }
}

type Init = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type Connect = unsafe extern "C" fn(
    *mut c_void,
    *const c_char,
    *const c_char,
    *const c_char,
    *const c_char,
    c_uint,
    *const c_char,
    c_ulong,
) -> *mut c_void;
type Error = unsafe extern "C" fn(*mut c_void) -> *const c_char;
type Errno = unsafe extern "C" fn(*mut c_void) -> c_uint;
type Query = unsafe extern "C" fn(*mut c_void, *const c_char, c_ulong) -> c_int;
type Result_ = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type FetchRow = unsafe extern "C" fn(*mut c_void) -> *mut *mut c_char;
type FetchLengths = unsafe extern "C" fn(*mut c_void) -> *mut c_ulong;
type NumFields = unsafe extern "C" fn(*mut c_void) -> c_uint;
type Free = unsafe extern "C" fn(*mut c_void);

struct My {
    conn: *mut c_void,
    error: Error,
    errno: Errno,
    query: Query,
    store: Result_,
    fetch_row: FetchRow,
    lengths: FetchLengths,
    num_fields: NumFields,
    free_result: Free,
    close: Free,
}

impl My {
    fn connect(conninfo: &str) -> Result<My, String> {
        let c = parse_conn(conninfo)?;
        unsafe {
            let mut h = std::ptr::null_mut();
            for n in LIBS {
                h = dlopen(n.as_ptr(), 2 /* RTLD_NOW */);
                if !h.is_null() {
                    break;
                }
            }
            if h.is_null() {
                return Err(
                    "reading MySQL databases needs the MariaDB or MySQL client library (libmariadb)"
                        .into(),
                );
            }
            let sym = |n: &CStr| {
                let p = dlsym(h, n.as_ptr());
                if p.is_null() {
                    Err(format!(
                        "the MySQL client library is missing {}",
                        n.to_string_lossy()
                    ))
                } else {
                    Ok(p)
                }
            };
            let init: Init = std::mem::transmute(sym(c"mysql_init")?);
            let connect: Connect = std::mem::transmute(sym(c"mysql_real_connect")?);
            let error: Error = std::mem::transmute(sym(c"mysql_error")?);
            let close: Free = std::mem::transmute(sym(c"mysql_close")?);
            let conn = init(std::ptr::null_mut());
            if conn.is_null() {
                return Err("MySQL: out of memory".into());
            }
            let cs = |s: &Option<String>| s.as_deref().map(|s| CString::new(s).unwrap_or_default());
            let (host, user, pw, db, sock) = (
                cs(&c.host),
                cs(&c.user),
                cs(&c.password),
                cs(&c.database),
                cs(&c.socket),
            );
            let p = |s: &Option<CString>| s.as_ref().map_or(std::ptr::null(), |s| s.as_ptr());
            if connect(
                conn,
                p(&host),
                p(&user),
                p(&pw),
                p(&db),
                c.port,
                p(&sock),
                0,
            )
            .is_null()
            {
                let m = CStr::from_ptr(error(conn)).to_string_lossy().into_owned();
                close(conn);
                return Err(format!("IO Error: Failed to connect to MySQL database with parameters \"{conninfo}\": {m}"));
            }
            let my = My {
                conn,
                error,
                errno: std::mem::transmute(sym(c"mysql_errno")?),
                query: std::mem::transmute(sym(c"mysql_real_query")?),
                store: std::mem::transmute(sym(c"mysql_store_result")?),
                fetch_row: std::mem::transmute(sym(c"mysql_fetch_row")?),
                lengths: std::mem::transmute(sym(c"mysql_fetch_lengths")?),
                num_fields: std::mem::transmute(sym(c"mysql_num_fields")?),
                free_result: std::mem::transmute(sym(c"mysql_free_result")?),
                close,
            };
            my.query("SET NAMES utf8mb4")?;
            Ok(my)
        }
    }

    /// The rows of a statement (text values; NULL is empty); the error
    /// number and message on failure.
    fn rows(&self, sql: &str) -> Result<Vec<Vec<String>>, (u32, String)> {
        unsafe {
            if (self.query)(self.conn, sql.as_ptr().cast(), sql.len() as c_ulong) != 0 {
                return Err((
                    (self.errno)(self.conn),
                    CStr::from_ptr((self.error)(self.conn))
                        .to_string_lossy()
                        .into_owned(),
                ));
            }
            let r = (self.store)(self.conn);
            if r.is_null() {
                return Ok(vec![]);
            }
            let n = (self.num_fields)(r) as usize;
            let mut rows = vec![];
            loop {
                let row = (self.fetch_row)(r);
                if row.is_null() {
                    break;
                }
                let lens = std::slice::from_raw_parts((self.lengths)(r), n);
                let row = (0..n)
                    .map(|j| {
                        let p = *row.add(j);
                        if p.is_null() {
                            String::new()
                        } else {
                            let b = std::slice::from_raw_parts(p.cast::<u8>(), lens[j] as usize);
                            String::from_utf8_lossy(b).into_owned()
                        }
                    })
                    .collect();
                rows.push(row);
            }
            (self.free_result)(r);
            Ok(rows)
        }
    }

    fn query(&self, sql: &str) -> Result<Vec<Vec<String>>, String> {
        self.rows(sql).map_err(|(_, m)| format!("MySQL: {m}"))
    }
}

impl Drop for My {
    fn drop(&mut self) {
        unsafe { (self.close)(self.conn) }
    }
}

/// Columns from `SHOW COLUMNS` rows (Field, Type, ...).
fn layout(rows: Vec<Vec<String>>, from: String, qualify: &str) -> (Schema, Layout) {
    let mut schema = Schema::default();
    let mut exprs = vec![];
    for r in rows {
        let (name, ty) = (&r[0], &r[1]);
        let (base, kind) = base_of(ty);
        exprs.push((fetch(name, ty, qualify), kind));
        schema.cols.push(Col {
            name: name.clone(),
            ty: Ty::new(base, true),
        });
    }
    (schema, Layout { from, exprs })
}

/// The columns of `db.table` (`db` None: the connection's database).
pub fn table_schema(
    conninfo: &str,
    db: Option<&str>,
    table: &str,
) -> Result<(Schema, Layout), String> {
    let my = My::connect(conninfo)?;
    let from = match db {
        Some(d) => format!("{}.{}", quote_ident(d), quote_ident(table)),
        None => quote_ident(table),
    };
    let rows = my
        .rows(&format!("SHOW COLUMNS FROM {from}"))
        .map_err(|(n, m)| {
            if n == 1146 || n == 1049 {
                // ER_NO_SUCH_TABLE, ER_BAD_DB_ERROR
                format!("Catalog Error: Table with name {table} does not exist!")
            } else {
                format!("MySQL: {m}")
            }
        })?;
    Ok(layout(rows, from, ""))
}

/// The columns of a query (`mysql_query`), from a temporary table made
/// from it.
pub fn query_schema(conninfo: &str, sql: &str) -> Result<(Schema, Layout), String> {
    let my = My::connect(conninfo)?;
    let sql = sql.trim().trim_end_matches(';');
    my.query(&format!(
        "CREATE TEMPORARY TABLE castql_query AS SELECT * FROM ({sql}) AS q LIMIT 0"
    ))
    .map_err(|e| format!("Invalid Input Error: Failed to prepare query: {e}"))?;
    let rows = my.query("SHOW COLUMNS FROM castql_query")?;
    Ok(layout(rows, format!("({sql}) AS q"), "q."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types() {
        assert_eq!(base_of("tinyint(1)"), (Base::Bool, 'b'));
        assert_eq!(base_of("tinyint(3) unsigned"), (Base::Int(IntW::U8), '.'));
        assert_eq!(base_of("int(10) unsigned"), (Base::Int(IntW::U32), '.'));
        assert_eq!(base_of("bigint(20) unsigned"), (Base::Int(IntW::U64), '.'));
        assert_eq!(base_of("mediumint(9)"), (Base::INTEGER, '.'));
        assert_eq!(base_of("decimal(10,2)"), (Base::Decimal(10, 2), '.'));
        assert_eq!(base_of("decimal(65,2)"), (Base::Float, '.'));
        assert_eq!(base_of("bit(1)"), (Base::Bool, 'b'));
        assert_eq!(base_of("bit(8)"), (Base::Blob, '.'));
        assert_eq!(base_of("datetime(6)"), (Base::Timestamp, 'z'));
        assert_eq!(base_of("time(6)"), (Base::Text, 't'));
        assert_eq!(base_of("enum('a','b')"), (Base::Text, '.'));
        assert_eq!(base_of("varbinary(10)"), (Base::Blob, '.'));
        assert_eq!(quote_ident("a`b"), "`a``b`");
        let c =
            parse_conn("host=localhost user=root database=shop socket=/tmp/s port=3307").unwrap();
        assert_eq!(c.database.as_deref(), Some("shop"));
        assert_eq!(c.port, 3307);
        assert!(parse_conn("bogus").is_err());
    }
}
