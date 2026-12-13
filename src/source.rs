//! Data sources: where a table's rows come from, and in which format.
//!
//! A source is named by a location string: `FROM 'data/raw.csv'`,
//! `read_parquet('events.parquet')`, a seed file, or the materialized output
//! of another query. Locations are local files today, relative to the project
//! root. Remote locations (`https://...`, `s3://...`) are recognized and
//! rejected with a clear error, so that supporting them later means adding a
//! fetcher here, not changing the binder.
//!
//! Each format has a schema inference function (compile time) and a reader
//! class in the C++ runtime with the same interface (`column`, `next`,
//! `get<T>`), so the code generator treats all formats alike.

use crate::types::{Base, Schema};
use std::path::Path;

/// CSV dialect options (`read_csv(..., delim=';', header=false)`). They
/// shape what the file holds, so they key the schema cache and are passed
/// to the runtime reader.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CsvOpts {
    /// None: detected from the file (`,`, `|`, `;` or tab).
    pub delim: Option<u8>,
    pub quote: u8,
    pub escape: u8,
    pub header: bool,
    /// Lines skipped before the header.
    pub skip: usize,
    /// Lines starting with this byte are skipped.
    pub comment: Option<u8>,
    /// Values read as NULL (besides the empty field).
    pub nullstr: Vec<String>,
}

impl Default for CsvOpts {
    fn default() -> Self {
        CsvOpts {
            delim: None,
            quote: b'"',
            escape: b'"',
            header: true,
            skip: 0,
            comment: None,
            nullstr: vec![],
        }
    }
}

/// What a table function or file reference reads: one or more files or
/// glob patterns of one format, and how.
#[derive(Clone, Debug, Default)]
pub struct ReadSpec {
    pub patterns: Vec<String>,
    /// The table, for a database.
    pub table: String,
    pub xlsx: crate::xlsx::XlsxOpts,
    pub json: crate::json::JsonOpts,
    pub format: Option<Format>,
    pub csv: CsvOpts,
    /// `filename=true` (or a column name): a column with each row's file.
    pub filename: Option<String>,
    /// Columns of all files, matched by name (missing ones are NULL).
    pub union_by_name: bool,
    /// `names` / `column_names`: renames the first columns.
    pub names: Vec<String>,
    /// `types` / `dtypes`: by name, or by position (None).
    pub types: Vec<(Option<String>, Base)>,
    /// `columns`: every column's name and type (no detection).
    pub columns: Option<Vec<(String, Base)>>,
    pub all_varchar: bool,
    /// `compression`: "auto" (by extension), "none", "gzip" or "zstd".
    pub compression: String,
    /// `hive_partitioning`: None detects it (every path has `key=value`
    /// directories).
    pub hive: Option<bool>,
    /// `hive_types`, and `hive_types_autocast=false`.
    pub hive_types: Vec<(String, Base)>,
    pub hive_no_autocast: bool,
}

/// The Hive partitions (`key=value` directories) of a path, decoded;
/// `__HIVE_DEFAULT_PARTITION__` is NULL.
pub fn hive_parts(path: &str) -> Vec<(String, Option<String>)> {
    let path = path.split(['?', '#']).next().unwrap_or(path);
    let mut segs: Vec<&str> = path.split('/').collect();
    segs.pop(); // the file name
    let decode = |s: &str| -> String {
        let b = s.as_bytes();
        let mut out = Vec::with_capacity(b.len());
        let mut i = 0;
        while i < b.len() {
            if b[i] == b'%' && i + 2 < b.len() {
                let hex = std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("");
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
            out.push(b[i]);
            i += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    };
    segs.iter()
        .filter_map(|s| {
            let (k, v) = s.split_once('=')?;
            if k.is_empty() {
                return None;
            }
            let v = (v != "__HIVE_DEFAULT_PARTITION__").then(|| decode(v));
            Some((decode(k), v))
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Format {
    Csv,
    Parquet,
    /// A table of a SQLite database (`sqlite_scan`).
    Sqlite,
    /// A sheet of an Excel workbook (read as CSV converted in memory).
    Xlsx,
    /// JSON values: newline-delimited, a sequence or one array.
    Json,
    /// A table or query of an attached PostgreSQL database.
    Postgres,
    /// A table or query of an attached MySQL database.
    Mysql,
    /// A table of an attached DuckDB database file (read as Parquet that
    /// DuckDB writes).
    DuckDb,
}

impl Format {
    pub const ALL: [Format; 4] = [Format::Csv, Format::Parquet, Format::Xlsx, Format::Json];

    pub fn name(self) -> &'static str {
        match self {
            Format::Csv => "CSV",
            Format::Parquet => "Parquet",
            Format::Sqlite => "SQLite",
            Format::Xlsx => "Excel",
            Format::Json => "JSON",
            Format::Postgres => "PostgreSQL",
            Format::Mysql => "MySQL",
            Format::DuckDb => "DuckDB",
        }
    }

    /// File extensions (lowercase, without the dot).
    pub fn extensions(self) -> &'static [&'static str] {
        match self {
            Format::Csv => &["csv", "tsv"],
            Format::Parquet => &["parquet"],
            Format::Sqlite => &[],
            Format::Xlsx => &["xlsx"],
            Format::Json => &["json", "jsonl", "ndjson"],
            Format::Postgres | Format::Mysql | Format::DuckDb => &[],
        }
    }

    /// The format of a path, by its extension.
    pub fn of_path(path: &str) -> Option<Format> {
        let path = if is_url(path) {
            path.split(['?', '#']).next().unwrap_or(path)
        } else {
            path
        };
        let path = strip_compression(path);
        let ext = Path::new(path).extension()?.to_str()?.to_ascii_lowercase();
        Format::ALL
            .into_iter()
            .find(|f| f.extensions().contains(&ext.as_str()))
    }

    /// The format read by a table function such as `read_parquet(...)`.
    pub fn of_function(name: &str) -> Option<Format> {
        match name.to_ascii_lowercase().as_str() {
            "read_csv" | "read_csv_auto" => Some(Format::Csv),
            "read_parquet" | "parquet_scan" => Some(Format::Parquet),
            "sqlite_scan" => Some(Format::Sqlite),
            "read_xlsx" => Some(Format::Xlsx),
            "read_json" | "read_json_auto" | "read_ndjson" | "read_ndjson_auto" => {
                Some(Format::Json)
            }
            _ => None,
        }
    }

    /// The runtime class reading this format.
    pub fn reader_cpp(self) -> &'static str {
        match self {
            Format::Csv => "castql::CsvReader",
            Format::Parquet => "castql::ParquetReader",
            Format::Sqlite => "castql::SqliteReader",
            Format::Xlsx => "castql::CsvReader",
            Format::Json => "castql::JsonReader",
            Format::Postgres => "castql::PgReader",
            Format::Mysql => "castql::MyReader",
            Format::DuckDb => "castql::ParquetReader",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Location {
    /// A local file, relative to the project root (or absolute).
    File(String),
    /// A URL such as `https://host/data.csv` (not supported yet).
    Remote(String),
}

/// A source named in a query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceRef {
    pub location: Location,
    pub format: Format,
}

impl SourceRef {
    /// Resolves a location string. The format comes from the table function
    /// used, if any, else from the extension; CSV is the default.
    pub fn parse(s: &str, format: Option<Format>) -> SourceRef {
        let location = if is_url(s) {
            Location::Remote(s.to_string())
        } else {
            Location::File(s.to_string())
        };
        // `https://host/x.parquet?raw=1`: the extension is before the query.
        let path = s.split(['?', '#']).next().unwrap_or(s);
        let format = format
            .or_else(|| Format::of_path(path))
            .unwrap_or(Format::Csv);
        SourceRef { location, format }
    }

    /// The local path to read, or why there is none.
    pub fn local_path(&self) -> Result<&str, String> {
        match &self.location {
            Location::File(p) => Ok(p),
            Location::Remote(u) => Err(format!("internal: `{u}` is remote")),
        }
    }

    /// The name a table gets without an alias: the file stem.
    pub fn default_alias(&self) -> String {
        let s = match &self.location {
            Location::File(p) | Location::Remote(p) => p.as_str(),
        };
        let s = s.split(['?', '#']).next().unwrap_or(s);
        Path::new(s)
            .file_stem()
            .map_or(s.to_string(), |x| x.to_string_lossy().to_string())
    }
}

pub fn is_url(s: &str) -> bool {
    match s.find("://") {
        Some(i) => {
            i > 1
                && s[..i]
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '+')
        }
        None => false,
    }
}

/// Whether an unquoted or double-quoted table name is really a file or URL
/// (`FROM data.parquet` is a table `parquet` in schema `data` otherwise).
pub fn names_source(s: &str) -> bool {
    is_url(s) || Format::of_path(s).is_some()
}

/// Detects a CSV file's delimiter: of `,`, `|`, `;` and tab, the one that
/// splits the first lines (outside quotes) into the same number of fields,
/// more than one; `,` if none does.
pub fn sniff_delim(path: &Path, opts: &CsvOpts) -> u8 {
    use std::io::Read;
    let mut buf = vec![0u8; 1 << 16];
    let n = std::fs::File::open(path)
        .and_then(|mut f| f.read(&mut buf))
        .unwrap_or(0);
    buf.truncate(n);
    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<&str> = text.lines().skip(opts.skip).collect();
    if n == buf.capacity() && lines.len() > 1 {
        lines.pop(); // possibly cut off
    }
    let lines: Vec<&str> = lines
        .into_iter()
        .filter(|l| !l.trim().is_empty() && opts.comment.is_none_or(|c| !l.starts_with(c as char)))
        .take(32)
        .collect();
    let count = |l: &str, d: u8| {
        let mut inq = false;
        let mut k = 1;
        for b in l.bytes() {
            if b == opts.quote {
                inq = !inq;
            } else if b == d && !inq {
                k += 1;
            }
        }
        k
    };
    let mut best = (b',', 0usize, 0usize); // delimiter, consistent lines, fields
    for d in [b',', b'|', b';', b'\t'] {
        let Some(first) = lines.first() else { break };
        let k = count(first, d);
        if k < 2 {
            continue;
        }
        let same = lines.iter().take_while(|l| count(l, d) == k).count();
        if (same, k) > (best.1, best.2) {
            best = (d, same, k);
        }
    }
    best.0
}

/// A database attached by `ATTACH '…' AS name (TYPE …)` before a query's
/// query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attach {
    pub alias: String,
    pub kind: AttachKind,
    /// A PostgreSQL connection string (libpq), or a SQLite file.
    pub target: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttachKind {
    Postgres,
    Sqlite,
    Mysql,
    /// A DuckDB database file (or, found by its header, a SQLite one).
    Duckdb,
}

impl Attach {
    /// From the parts of an ATTACH statement, as DuckDB reads them: the
    /// type from `TYPE`, else a `postgres:` / `sqlite:` prefix.
    pub fn new(path: &str, alias: Option<&str>, ty: Option<&str>) -> Result<Attach, String> {
        let lower = path.to_ascii_lowercase();
        let (kind, target) = match ty.map(|t| t.to_ascii_lowercase()) {
            Some(t) if t == "postgres" || t == "postgresql" => {
                let t = path
                    .strip_prefix("postgres:")
                    .or_else(|| path.strip_prefix("postgresql:").filter(|r| !r.starts_with("//")))
                    .unwrap_or(path);
                (AttachKind::Postgres, t.to_string())
            }
            Some(t) if t == "sqlite" || t == "sqlite3" => {
                (AttachKind::Sqlite, path.strip_prefix("sqlite:").unwrap_or(path).to_string())
            }
            Some(t) if t == "duckdb" => (AttachKind::Duckdb, path.to_string()),
            Some(t) if t == "mysql" => {
                (AttachKind::Mysql, path.strip_prefix("mysql:").unwrap_or(path).to_string())
            }
            Some(t) => return Err(format!("ATTACH of databases of type {t} is not supported (duckdb, postgres, mysql, sqlite)")),
            None if lower.starts_with("mysql:") => (AttachKind::Mysql, path["mysql:".len()..].to_string()),
            None if lower.starts_with("postgres:") && !lower.starts_with("postgres://") => {
                (AttachKind::Postgres, path["postgres:".len()..].to_string())
            }
            None if lower.starts_with("postgresql://") || lower.starts_with("postgres://") => {
                (AttachKind::Postgres, path.to_string())
            }
            None if lower.starts_with("sqlite:") => (AttachKind::Sqlite, path["sqlite:".len()..].to_string()),
            None if crate::source::is_url(path) => {
                return Err(format!("ATTACH '{path}': remote DuckDB database files are not supported"))
            }
            None => (AttachKind::Duckdb, path.strip_prefix("duckdb:").unwrap_or(path).to_string()),
        };
        let alias = match alias {
            Some(a) => a.to_string(),
            None if matches!(kind, AttachKind::Sqlite | AttachKind::Duckdb) => {
                std::path::Path::new(&target)
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default()
            }
            None => return Err(format!("ATTACH '{path}' needs a name: ATTACH '…' AS name")),
        };
        Ok(Attach {
            alias,
            kind,
            target,
        })
    }
}

/// Whether a local path has glob wildcards (`*`, `?`, `[...]`).
pub fn has_glob(s: &str) -> bool {
    !is_url(s) && s.contains(['*', '?', '['])
}

/// How `curl` fetches a remote file: the URL and a curl config (`-K`)
/// with credentials, kept off the command line. `s3://bucket/key` uses
/// virtual-host style at AWS (region from `AWS_REGION`), or path style at
/// `AWS_ENDPOINT_URL`, signed with SigV4 when `AWS_ACCESS_KEY_ID` and
/// `AWS_SECRET_ACCESS_KEY` are set; `gs://` / `gcs://` read public objects.
/// The runtime's `remote_request` mirrors this.
pub fn remote_request(url: &str) -> Result<(String, String), String> {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
    let quote = |s: &str| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""));
    match scheme.to_ascii_lowercase().as_str() {
        "http" | "https" => Ok((url.to_string(), String::new())),
        "s3" | "s3a" | "s3n" => {
            let (bucket, key) = rest
                .split_once('/')
                .ok_or_else(|| format!("{url}: expected s3://bucket/key"))?;
            let region = env("AWS_REGION")
                .or_else(|| env("AWS_DEFAULT_REGION"))
                .unwrap_or_else(|| "us-east-1".into());
            let https = match env("AWS_ENDPOINT_URL_S3").or_else(|| env("AWS_ENDPOINT_URL")) {
                Some(ep) => format!("{}/{bucket}/{key}", ep.trim_end_matches('/')),
                None => format!("https://{bucket}.s3.{region}.amazonaws.com/{key}"),
            };
            let mut cfg = String::new();
            if let (Some(id), Some(secret)) =
                (env("AWS_ACCESS_KEY_ID"), env("AWS_SECRET_ACCESS_KEY"))
            {
                cfg += &format!("aws-sigv4 = {}\n", quote(&format!("aws:amz:{region}:s3")));
                cfg += &format!("user = {}\n", quote(&format!("{id}:{secret}")));
                if let Some(t) = env("AWS_SESSION_TOKEN") {
                    cfg += &format!(
                        "header = {}\n",
                        quote(&format!("x-amz-security-token: {t}"))
                    );
                }
            }
            Ok((https, cfg))
        }
        "gs" | "gcs" => Ok((
            format!("https://storage.googleapis.com/{rest}"),
            String::new(),
        )),
        _ => Err(format!(
            "unsupported URL scheme `{scheme}://` in `{url}` (http, https, s3 and gs work)"
        )),
    }
}

/// Downloads a remote file with the `curl` program into `cache_dir` (for
/// schema inference), unless the server says the cached copy is current.
/// A path's compression by its extension: "gzip", "zstd" or "".
pub fn compression_of(path: &str) -> &'static str {
    let p = path
        .split(['?', '#'])
        .next()
        .unwrap_or(path)
        .to_ascii_lowercase();
    if p.ends_with(".gz") || p.ends_with(".gzip") {
        "gzip"
    } else if p.ends_with(".zst") || p.ends_with(".zstd") {
        "zstd"
    } else {
        ""
    }
}

/// The path without a compression extension (`x.csv.gz`: `x.csv`).
pub fn strip_compression(path: &str) -> &str {
    let lower = path.to_ascii_lowercase();
    for ext in [".gz", ".gzip", ".zst", ".zstd"] {
        if lower.ends_with(ext) {
            return &path[..path.len() - ext.len()];
        }
    }
    path
}

/// A decompressed copy of `path` ("gzip" or "zstd"), made with the gzip or
/// zstd program and cached in `cache_dir` by path, size and modification
/// time.
pub fn decompress(path: &Path, kind: &str, cache_dir: &Path) -> Result<std::path::PathBuf, String> {
    use std::hash::{Hash, Hasher};
    let meta = std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (path, meta.len(), meta.modified().ok(), kind).hash(&mut h);
    std::fs::create_dir_all(cache_dir).map_err(|e| format!("{}: {e}", cache_dir.display()))?;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let out = cache_dir.join(format!("{:016x}-{}", h.finish(), strip_compression(name)));
    if out.exists() {
        return Ok(out);
    }
    let prog = match kind {
        "gzip" => "gzip",
        "zstd" => "zstd",
        _ => return Err(format!("unknown compression '{kind}' (gzip, zstd, none)")),
    };
    let tmp = cache_dir.join(format!(".{:016x}.{}.tmp", h.finish(), std::process::id()));
    let file = std::fs::File::create(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
    let res = std::process::Command::new(prog)
        .arg("-dc")
        .arg(path)
        .stdout(file)
        .stderr(std::process::Stdio::piped())
        .output()
        .map_err(|e| format!("reading `{}` needs the {prog} program: {e}", path.display()))?;
    if !res.status.success() {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "{}: cannot decompress: {}",
            path.display(),
            String::from_utf8_lossy(&res.stderr).trim()
        ));
    }
    std::fs::rename(&tmp, &out).map_err(|e| e.to_string())?;
    Ok(out)
}

pub fn fetch(url: &str, cache_dir: &Path) -> Result<std::path::PathBuf, String> {
    use std::hash::{Hash, Hasher};
    use std::io::Write;
    let (https, cfg) = remote_request(url)?;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    url.hash(&mut h);
    std::fs::create_dir_all(cache_dir).map_err(|e| format!("{}: {e}", cache_dir.display()))?;
    let name = url
        .rsplit('/')
        .next()
        .unwrap_or("file")
        .split(['?', '#'])
        .next()
        .unwrap_or("file");
    let path = cache_dir.join(format!("{:016x}-{name}", h.finish()));
    let tmp = cache_dir.join(format!(".{:016x}.{}.tmp", h.finish(), std::process::id()));
    let mut cmd = std::process::Command::new("curl");
    cmd.args(["-sSfL", "--retry", "2", "-R", "-K", "-", "-o"])
        .arg(&tmp);
    if path.exists() {
        cmd.arg("-z").arg(&path);
    }
    cmd.arg("--").arg(&https);
    let mut child = cmd
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("reading `{url}` needs the curl program: {e}"))?;
    let _ = child.stdin.take().unwrap().write_all(cfg.as_bytes());
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "IO Error: cannot read `{url}`: {}",
            String::from_utf8_lossy(&out.stderr)
                .trim()
                .trim_start_matches("curl: ")
        ));
    }
    if tmp.exists() {
        std::fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
    }
    Ok(path)
}

/// Matches one path segment against a pattern: `*`, `?`, `[abc]`,
/// `[!a-z]`, `\x`.
fn seg_match(p: &[u8], s: &[u8]) -> bool {
    let (mut pi, mut si) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    // A class at p[i] ('['): Some((matched, index after it)).
    let class = |i: usize, c: u8| -> Option<(bool, usize)> {
        let mut j = i + 1;
        let neg = j < p.len() && (p[j] == b'!' || p[j] == b'^');
        if neg {
            j += 1;
        }
        let mut hit = false;
        let mut first = true;
        while j < p.len() && (first || p[j] != b']') {
            if j + 2 < p.len() && p[j + 1] == b'-' && p[j + 2] != b']' {
                hit |= c >= p[j] && c <= p[j + 2];
                j += 3;
            } else {
                hit |= c == p[j];
                j += 1;
            }
            first = false;
        }
        (j < p.len()).then_some((hit != neg, j + 1))
    };
    while si < s.len() {
        if pi < p.len() {
            match p[pi] {
                b'*' => {
                    star = Some((pi, si));
                    pi += 1;
                    continue;
                }
                b'?' => {
                    pi += 1;
                    si += 1;
                    continue;
                }
                b'[' => match class(pi, s[si]) {
                    Some((true, next)) => {
                        pi = next;
                        si += 1;
                        continue;
                    }
                    None if s[si] == b'[' => {
                        pi += 1;
                        si += 1;
                        continue;
                    }
                    _ => {}
                },
                c => {
                    let (c, w) = if c == b'\\' && pi + 1 < p.len() {
                        (p[pi + 1], 2)
                    } else {
                        (c, 1)
                    };
                    if c == s[si] {
                        pi += w;
                        si += 1;
                        continue;
                    }
                }
            }
        }
        match star {
            Some((sp, ss)) => {
                pi = sp + 1;
                si = ss + 1;
                star = Some((sp, ss + 1));
            }
            None => return false,
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

/// The files a glob pattern matches under `root`, as paths relative to it
/// (the pattern's form), sorted; `**` matches any number of directories.
/// A pattern without wildcards is returned as is.
pub fn expand_glob(root: &Path, pattern: &str) -> Vec<String> {
    if !has_glob(pattern) {
        return vec![pattern.to_string()];
    }
    let abs = pattern.starts_with('/');
    let segs: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    let mut k = 0;
    while k + 1 < segs.len() && !has_glob(segs[k]) {
        k += 1;
    }
    let mut base = segs[..k].join("/");
    if abs {
        base.insert(0, '/');
    }
    let mut out = vec![];
    glob_from(root, &base, &segs[k..], &mut out);
    out.sort();
    out.dedup();
    out
}

fn glob_from(root: &Path, base: &str, segs: &[&str], out: &mut Vec<String>) {
    let join = |n: &str| {
        if base.is_empty() {
            n.to_string()
        } else if base.ends_with('/') {
            format!("{base}{n}")
        } else {
            format!("{base}/{n}")
        }
    };
    let full = |p: &str| root.join(p);
    let Some((&sg, rest)) = segs.split_first() else {
        if full(base).is_file() {
            out.push(base.to_string());
        }
        return;
    };
    let names = || -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(full(if base.is_empty() { "." } else { base }))
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    };
    let step = |p: String, out: &mut Vec<String>| {
        let ok = if rest.is_empty() {
            full(&p).is_file()
        } else {
            full(&p).is_dir()
        };
        if ok {
            glob_from(root, &p, rest, out);
        }
    };
    if sg == "**" {
        glob_from(root, base, rest, out);
        for n in names() {
            let p = join(&n);
            if !n.starts_with('.') && full(&p).is_dir() {
                glob_from(root, &p, segs, out);
            }
        }
    } else if !has_glob(sg) {
        step(join(sg), out);
    } else {
        for n in names() {
            if n.starts_with('.') && !sg.starts_with('.') {
                continue;
            }
            if seg_match(sg.as_bytes(), n.as_bytes()) {
                step(join(&n), out);
            }
        }
    }
}

/// Whether a whole path matches a glob, segment by segment (`**` is any
/// number of segments).
pub fn path_match(pattern: &str, path: &str) -> bool {
    fn go(p: &[&str], s: &[&str]) -> bool {
        match p.split_first() {
            None => s.is_empty(),
            Some((&"**", rest)) => (0..=s.len()).any(|k| go(rest, &s[k..])),
            Some((sg, rest)) => {
                !s.is_empty() && seg_match(sg.as_bytes(), s[0].as_bytes()) && go(rest, &s[1..])
            }
        }
    }
    let p: Vec<&str> = pattern.split('/').collect();
    let s: Vec<&str> = path.split('/').collect();
    go(&p, &s)
}

/// Whether a remote URL has glob wildcards in its path.
pub fn has_remote_glob(url: &str) -> bool {
    is_url(url)
        && url
            .split_once("://")
            .is_some_and(|(_, r)| r.contains(['*', '?', '[']))
}

fn xml_unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn url_encode(s: &str) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            o.push(b as char);
        } else {
            o += &format!("%{b:02X}");
        }
    }
    o
}

fn url_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = vec![];
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) =
                u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or(""), 16)
            {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(if b[i] == b'+' { b' ' } else { b[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The values of `<tag>` elements in an XML text.
fn xml_values(xml: &str, tag: &str) -> Vec<String> {
    let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
    let mut out = vec![];
    let mut rest = xml;
    while let Some(i) = rest.find(&open) {
        let after = &rest[i + open.len()..];
        let Some(j) = after.find(&close) else { break };
        out.push(xml_unescape(&after[..j]));
        rest = &after[j + close.len()..];
    }
    out
}

/// The objects of an `s3://bucket/pattern` glob, listed with S3's
/// ListObjectsV2 (by the `curl` program, signed like downloads), sorted.
pub fn remote_glob(pattern: &str) -> Result<Vec<String>, String> {
    use std::io::Write;
    let (scheme, rest) = pattern.split_once("://").unwrap_or(("", pattern));
    if !matches!(scheme.to_ascii_lowercase().as_str(), "s3" | "s3a" | "s3n") {
        return Err(format!(
            "glob patterns over remote files work for s3:// only: `{pattern}`"
        ));
    }
    let (bucket, key) = rest
        .split_once('/')
        .ok_or_else(|| format!("{pattern}: expected s3://bucket/key"))?;
    let prefix: String = key
        .chars()
        .take_while(|c| !matches!(c, '*' | '?' | '['))
        .collect();
    let (root, cfg) = remote_request(&format!("{scheme}://{bucket}/"))?;
    let base = root.trim_end_matches('/').to_string();
    let mut keys = vec![];
    let mut token: Option<String> = None;
    loop {
        let mut url = format!(
            "{base}?list-type=2&encoding-type=url&prefix={}",
            url_encode(&prefix)
        );
        if let Some(t) = &token {
            url += &format!("&continuation-token={}", url_encode(t));
        }
        let mut child = std::process::Command::new("curl")
            .args(["-sSfL", "--retry", "2", "-K", "-", "--", &url])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| format!("listing `{pattern}` needs the curl program: {e}"))?;
        let _ = child.stdin.take().unwrap().write_all(cfg.as_bytes());
        let out = child.wait_with_output().map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(format!(
                "IO Error: cannot list `{pattern}`: {}",
                String::from_utf8_lossy(&out.stderr)
                    .trim()
                    .trim_start_matches("curl: ")
            ));
        }
        let xml = String::from_utf8_lossy(&out.stdout);
        for k in xml_values(&xml, "Key") {
            let k = url_decode(&k);
            if path_match(key, &k) {
                keys.push(format!("{scheme}://{bucket}/{k}"));
            }
        }
        let truncated = xml_values(&xml, "IsTruncated")
            .first()
            .is_some_and(|v| v == "true");
        token = xml_values(&xml, "NextContinuationToken").into_iter().next();
        if !truncated || token.is_none() {
            break;
        }
    }
    keys.sort();
    keys.dedup();
    Ok(keys)
}

/// Infers the schema of a local file, cached in `cache_dir` by path, size,
/// modification time, CSV options and castql build.
pub fn infer_schema(
    path: &Path,
    format: Format,
    csv: &CsvOpts,
    table: &str,
    cache_dir: &Path,
) -> Result<Schema, String> {
    use std::hash::{Hash, Hasher};
    let infer = || match format {
        Format::Csv => crate::types::infer_csv_schema(path, csv),
        Format::Parquet => crate::parquet::infer_schema(path),
        Format::Sqlite => crate::sqlite::infer_schema(path, table),
        Format::Xlsx => Err("internal: xlsx schemas come from xlsx::infer".into()),
        Format::Json => Err("internal: JSON schemas come from json::infer".into()),
        Format::Postgres | Format::Mysql | Format::DuckDb => {
            Err("internal: database schemas come from postgres:: and mysql::".into())
        }
    };
    if format == Format::Sqlite {
        // Cheap to read, and a database changes in place.
        return infer();
    }
    let key = (|| -> Option<String> {
        let meta = std::fs::metadata(path).ok()?;
        let exe = std::fs::metadata(std::env::current_exe().ok()?).ok()?;
        let mut h = std::collections::hash_map::DefaultHasher::new();
        std::fs::canonicalize(path).ok()?.hash(&mut h);
        format.hash(&mut h);
        if format == Format::Csv {
            csv.hash(&mut h);
        }
        meta.len().hash(&mut h);
        meta.modified().ok()?.hash(&mut h);
        exe.len().hash(&mut h);
        exe.modified().ok()?.hash(&mut h);
        Some(format!("{:016x}", h.finish()))
    })();
    let Some(key) = key else {
        return infer();
    };
    let file = cache_dir.join(format!("{key}.schema"));
    if let Some(s) = std::fs::read_to_string(&file)
        .ok()
        .and_then(|t| Schema::decode(&t))
    {
        return Ok(s);
    }
    let s = infer()?;
    // Best effort: a failed write only costs a re-inference next time.
    if std::fs::create_dir_all(cache_dir).is_ok() {
        let tmp = cache_dir.join(format!("{key}.{}.tmp", std::process::id()));
        if std::fs::write(&tmp, s.encode()).is_ok() {
            let _ = std::fs::rename(&tmp, &file);
        }
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attach_kinds() {
        let a = Attach::new("data/shop.duckdb", None, None).unwrap();
        assert_eq!((a.kind, a.alias.as_str()), (AttachKind::Duckdb, "shop"));
        let a = Attach::new("x.db", Some("d"), Some("DUCKDB")).unwrap();
        assert_eq!((a.kind, a.target.as_str()), (AttachKind::Duckdb, "x.db"));
        let a = Attach::new("host=h database=d", Some("m"), Some("mysql")).unwrap();
        assert_eq!(a.kind, AttachKind::Mysql);
        let a = Attach::new("mysql:host=h", Some("m"), None).unwrap();
        assert_eq!((a.kind, a.target.as_str()), (AttachKind::Mysql, "host=h"));
        assert!(Attach::new("host=h", None, Some("mysql")).is_err());
        assert!(Attach::new("x", Some("a"), Some("oracle")).is_err());
    }

    #[test]
    fn resolves_locations() {
        let r = SourceRef::parse("data/x.PARQUET", None);
        assert_eq!(r.format, Format::Parquet);
        assert_eq!(r.local_path(), Ok("data/x.PARQUET"));
        assert_eq!(r.default_alias(), "x");
        assert_eq!(SourceRef::parse("x.txt", None).format, Format::Csv);
        assert_eq!(
            SourceRef::parse("x.txt", Some(Format::Parquet)).format,
            Format::Parquet
        );
        let u = SourceRef::parse("https://host/a/b.parquet?raw=1", None);
        assert_eq!(u.format, Format::Parquet);
        assert!(matches!(u.location, Location::Remote(_)));
        assert!(u.local_path().is_err());
        assert!(!has_glob("https://h/a.csv?x=1"));
        assert_eq!(u.default_alias(), "b");
        assert!(seg_match(b"*.csv", b"a.csv"));
        assert!(seg_match(b"[a-c]?.c*", b"b1.csv"));
        assert!(!seg_match(b"[!a-c]*", b"b1.csv"));
        assert!(!seg_match(b"*.csv", b"a.csv.gz"));
        assert!(seg_match(b"a*b*c", b"axxbyyc"));
        assert!(names_source("s3://bucket/x"));
        assert!(names_source("x.csv"));
        assert!(!names_source("orders"));
        assert!(!names_source("c:/x")); // a drive letter is not a scheme
    }
}
