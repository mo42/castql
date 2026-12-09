//! Data sources: where a table's rows come from, and in which format.
//!
//! A source is named by a location string: `FROM 'data/raw.csv'`,
//! `read_parquet('events.parquet')`, a seed file, or the materialized output
//! of another model. Locations are local files today, relative to the project
//! root. Remote locations (`https://...`, `s3://...`) are recognized and
//! rejected with a clear error, so that supporting them later means adding a
//! fetcher here, not changing the binder.
//!
//! Each format has a schema inference function (compile time) and a reader
//! class in the C++ runtime with the same interface (`column`, `next`,
//! `get<T>`), so the code generator treats all formats alike.

use crate::types::Schema;
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Format {
    Csv,
    Parquet,
}

impl Format {
    pub const ALL: [Format; 2] = [Format::Csv, Format::Parquet];

    pub fn name(self) -> &'static str {
        match self {
            Format::Csv => "CSV",
            Format::Parquet => "Parquet",
        }
    }

    /// File extensions (lowercase, without the dot).
    pub fn extensions(self) -> &'static [&'static str] {
        match self {
            Format::Csv => &["csv"],
            Format::Parquet => &["parquet"],
        }
    }

    /// The format of a path, by its extension.
    pub fn of_path(path: &str) -> Option<Format> {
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
            _ => None,
        }
    }

    /// The runtime class reading this format.
    pub fn reader_cpp(self) -> &'static str {
        match self {
            Format::Csv => "sqlc::CsvReader",
            Format::Parquet => "sqlc::ParquetReader",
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
            Location::File(p) => {
                if p.contains(['*', '?', '[']) {
                    return Err(format!("glob patterns are not supported yet: `{p}`"));
                }
                Ok(p)
            }
            Location::Remote(u) => Err(format!(
                "remote sources are not supported yet: `{u}` (download the file into the project)"
            )),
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

fn is_url(s: &str) -> bool {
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

/// Infers the schema of a local file, cached in `cache_dir` by path, size,
/// modification time and sqlc build.
pub fn infer_schema(path: &Path, format: Format, cache_dir: &Path) -> Result<Schema, String> {
    use std::hash::{Hash, Hasher};
    let infer = || match format {
        Format::Csv => crate::types::infer_csv_schema(path),
        Format::Parquet => crate::parquet::infer_schema(path),
    };
    let key = (|| -> Option<String> {
        let meta = std::fs::metadata(path).ok()?;
        let exe = std::fs::metadata(std::env::current_exe().ok()?).ok()?;
        let mut h = std::collections::hash_map::DefaultHasher::new();
        std::fs::canonicalize(path).ok()?.hash(&mut h);
        format.hash(&mut h);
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
        assert!(u.local_path().unwrap_err().contains("not supported yet"));
        assert_eq!(u.default_alias(), "b");
        assert!(SourceRef::parse("d/*.csv", None).local_path().is_err());
        assert!(names_source("s3://bucket/x"));
        assert!(names_source("x.csv"));
        assert!(!names_source("orders"));
        assert!(!names_source("c:/x")); // a drive letter is not a scheme
    }
}
