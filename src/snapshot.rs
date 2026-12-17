//! Snapshots: type 2 slowly changing dimensions. A snapshot keeps every
//! version of each row of its query, with the time each version was valid.
//!
//! It is built like an incremental model (see driver.rs). The first run
//! takes the query's rows, with the snapshot's columns added. Later runs
//! write the whole table again: the previous versions, with the end of
//! validity set on those that changed or disappeared, then the new
//! versions.

use serde_json::{Map, Value};

/// The names of the columns a snapshot adds
/// (`snapshot_meta_column_names`).
#[derive(Debug, Clone)]
pub struct MetaColumns {
    pub scd_id: String,
    pub updated_at: String,
    pub valid_from: String,
    pub valid_to: String,
    pub is_deleted: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Strategy {
    /// Rows changed when `updated_at` is newer.
    Timestamp { updated_at: String },
    /// Rows changed when one of the columns did (None: all of them).
    Check {
        cols: Option<Vec<String>>,
        updated_at: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HardDeletes {
    Ignore,
    Invalidate,
    NewRecord,
}

#[derive(Debug, Clone)]
pub struct Snapshot {
    pub unique_key: Vec<String>,
    pub strategy: Strategy,
    pub hard_deletes: HardDeletes,
    /// `dbt_valid_to_current`: the `dbt_valid_to` of current rows (else
    /// null).
    pub valid_to_current: Option<String>,
    pub cols: MetaColumns,
}

/// The time of the run, as snapshots record it.
const NOW: &str = "now()::timestamp";

fn str_list(v: Option<&Value>, what: &str) -> Result<Option<Vec<String>>, String> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(vec![s.clone()])),
        Some(Value::Array(a)) => a
            .iter()
            .map(|v| {
                v.as_str()
                    .map(String::from)
                    .ok_or_else(|| format!("{what} must be a column or a list of columns"))
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        Some(_) => Err(format!("{what} must be a column or a list of columns")),
    }
}

impl Snapshot {
    pub fn from_config(config: &Map<String, Value>) -> Result<Snapshot, String> {
        let get = |k: &str| config.get(k).and_then(|v| v.as_str()).map(String::from);
        let unique_key = str_list(config.get("unique_key"), "unique_key")?
            .filter(|k| !k.is_empty())
            .ok_or("a snapshot needs a `unique_key`")?;
        let strategy = match get("strategy").as_deref() {
            Some("timestamp") => Strategy::Timestamp {
                updated_at: get("updated_at")
                    .ok_or("the timestamp strategy needs an `updated_at` column")?,
            },
            Some("check") => {
                let cols = match config.get("check_cols") {
                    Some(Value::String(s)) if s == "all" => None,
                    Some(v @ Value::Array(_)) => str_list(Some(v), "check_cols")?,
                    _ => {
                        return Err("the check strategy needs `check_cols` ('all' or a list)".into())
                    }
                };
                Strategy::Check {
                    cols,
                    updated_at: get("updated_at"),
                }
            }
            Some(other) => {
                return Err(format!(
                    "snapshot strategy `{other}` is not supported (timestamp, check)"
                ))
            }
            None => return Err("a snapshot needs a `strategy` (timestamp or check)".into()),
        };
        let legacy = config
            .get("invalidate_hard_deletes")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let hard_deletes = match get("hard_deletes").as_deref() {
            None if legacy => HardDeletes::Invalidate,
            None | Some("ignore") => HardDeletes::Ignore,
            Some("invalidate") => HardDeletes::Invalidate,
            Some("new_record") => HardDeletes::NewRecord,
            Some(other) => {
                return Err(format!(
                    "hard_deletes `{other}` is not one of ignore, invalidate, new_record"
                ))
            }
        };
        let names = config
            .get("snapshot_meta_column_names")
            .and_then(|v| v.as_object());
        let name = |k: &str| {
            names
                .and_then(|n| n.get(k))
                .and_then(|v| v.as_str())
                .unwrap_or(k)
                .to_string()
        };
        Ok(Snapshot {
            unique_key,
            strategy,
            hard_deletes,
            valid_to_current: get("dbt_valid_to_current"),
            cols: MetaColumns {
                scd_id: name("dbt_scd_id"),
                updated_at: name("dbt_updated_at"),
                valid_from: name("dbt_valid_from"),
                valid_to: name("dbt_valid_to"),
                is_deleted: name("dbt_is_deleted"),
            },
        })
    }

    /// The columns the snapshot adds, in the order it adds them.
    pub fn meta_columns(&self) -> Vec<&str> {
        let c = &self.cols;
        let mut v = vec![
            c.scd_id.as_str(),
            c.updated_at.as_str(),
            c.valid_from.as_str(),
            c.valid_to.as_str(),
        ];
        if self.hard_deletes == HardDeletes::NewRecord {
            v.push(c.is_deleted.as_str());
        }
        v
    }

    /// When a version starts: the `updated_at` column (timestamp
    /// strategy), else the time of the run.
    fn updated_at(&self) -> String {
        match &self.strategy {
            Strategy::Timestamp { updated_at } => updated_at.clone(),
            Strategy::Check { updated_at, .. } => {
                updated_at.clone().unwrap_or_else(|| NOW.to_string())
            }
        }
    }

    /// A version's id: a hash of its key and start.
    fn version_id(&self, start: &str) -> String {
        let mut parts = self.unique_key.clone();
        parts.push(start.to_string());
        hash(&parts)
    }

    /// What `dbt_valid_to` holds for the current version: null (of the
    /// start's type), or `dbt_valid_to_current`.
    fn open_end(&self, start: &str) -> String {
        let none = format!("case when false then {start} end");
        match &self.valid_to_current {
            Some(v) => format!("coalesce({none}, {v})"),
            None => none,
        }
    }

    /// The first run's SQL: the query's rows, each a current version.
    pub fn first_sql(&self, query: &str) -> String {
        let c = &self.cols;
        let start = self.updated_at();
        let mut cols = vec![
            format!("{} as {}", self.version_id(&start), c.scd_id),
            format!("{start} as {}", c.updated_at),
            format!("{start} as {}", c.valid_from),
            format!("{} as {}", self.open_end(&start), c.valid_to),
        ];
        if self.hard_deletes == HardDeletes::NewRecord {
            cols.push(format!("'False' as {}", c.is_deleted));
        }
        format!(
            "select q.*, {}\nfrom (\n{}\n) as q",
            cols.join(", "),
            trim_query(query)
        )
    }

    /// Columns holding the key, added to both sides so they can be
    /// matched whatever the key expressions are.
    fn key_columns(&self) -> Vec<(String, &str)> {
        (self.unique_key.iter().enumerate())
            .map(|(i, k)| (format!("__castql_key{i}"), k.as_str()))
            .collect()
    }

    fn keys_match(&self, a: &str, b: &str) -> String {
        let parts: Vec<String> = (self.key_columns().iter())
            .map(|(k, _)| format!("{a}.{k} = {b}.{k}"))
            .collect();
        parts.join(" and ")
    }

    /// Whether a version of `t` is still current.
    fn is_current(&self, t: &str) -> String {
        let end = format!("{t}.{}", self.cols.valid_to);
        match &self.valid_to_current {
            Some(v) => format!("({end} is null or {end} = {v})"),
            None => format!("{end} is null"),
        }
    }

    /// Whether incoming row `i` differs from current version `c`.
    fn differs(&self, source_cols: &[String]) -> String {
        let mut test = match &self.strategy {
            // A newer start than the current version's.
            Strategy::Timestamp { .. } => {
                format!("c.{} < i.__castql_start", self.cols.valid_from)
            }
            // A changed value (null and a value differ).
            Strategy::Check { cols, .. } => {
                let names: Vec<String> = match cols {
                    Some(list) => list.iter().map(|x| quote(x)).collect(),
                    None => source_cols.iter().map(|x| quote(x)).collect(),
                };
                let each: Vec<String> = names
                    .iter()
                    .map(|n| format!("c.{n} is distinct from i.{n}"))
                    .collect();
                format!("({})", each.join(" or "))
            }
        };
        // After a recorded deletion, the row is back.
        if self.hard_deletes == HardDeletes::NewRecord {
            test = format!("({test} or c.{} = 'True')", self.cols.is_deleted);
        }
        test
    }

    /// The SQL of a later run: the snapshot's new contents, from its
    /// previous output `this` (whose columns and types are `target`) and
    /// the query.
    pub fn merge_sql(&self, this: &str, query: &str, target: &[(String, String)]) -> String {
        let c = &self.cols;
        let meta = self.meta_columns();
        let source_cols: Vec<String> = (target.iter())
            .map(|(n, _)| n.clone())
            .filter(|n| !meta.contains(&n.as_str()))
            .collect();
        let type_of = |name: &str| {
            (target.iter().find(|(n, _)| n == name))
                .map_or("timestamp".to_string(), |(_, t)| t.clone())
        };
        let keys = self.key_columns();
        let key_select: Vec<String> = keys.iter().map(|(n, e)| format!("{e} as {n}")).collect();
        let key_select = key_select.join(", ");
        let first_key = &keys[0].0;
        let start = self.updated_at();
        let tracks_deletes = self.hard_deletes != HardDeletes::Ignore;
        let records_deletes = self.hard_deletes == HardDeletes::NewRecord;
        // Deletions are recorded once.
        let not_yet_deleted = if records_deletes {
            format!(" and not (c.{} = 'True')", c.is_deleted)
        } else {
            String::new()
        };
        let mut ctes = vec![
            // The query's rows, with their keys and starts.
            format!(
                "incoming as (\n    select q.*, {key_select}, {start} as __castql_start\n    from (\n{}\n    ) as q\n)",
                trim_query(query)
            ),
            // The current versions.
            format!(
                "current_versions as (\n    select t.*, {key_select}\n    from {this} as t\n    where {}\n)",
                self.is_current("t")
            ),
            // Each incoming row, with the current version of its key.
            format!(
                "paired as (\n    select i.*, c.{id} as __castql_previous,\n        \
                 c.{first_key} is null or {} as __castql_new_version\n    \
                 from incoming as i\n    left join current_versions as c on {}\n)",
                self.differs(&source_cols),
                self.keys_match("c", "i"),
                id = c.scd_id,
            ),
        ];
        // When versions end: replaced by a new one, or deleted.
        let mut ends = format!(
            "select __castql_previous as __castql_id, __castql_start as __castql_end\n        \
             from paired where __castql_previous is not null and __castql_new_version"
        );
        let gone = format!(
            "from current_versions as c\n    left join incoming as i on {}\n    where i.{first_key} is null{not_yet_deleted}",
            self.keys_match("c", "i")
        );
        if tracks_deletes {
            ends += &format!(
                "\n        union all\n        select c.{}, cast({NOW} as {}) {gone}",
                c.scd_id,
                type_of(&c.valid_to)
            );
        }
        ctes.push(format!(
            "ended as (\n    select __castql_id, max(__castql_end) as __castql_end from (\n        {ends}\n    ) as e\n    group by __castql_id\n)"
        ));
        let mut fresh = vec![
            format!("{} as {}", self.version_id(&start), c.scd_id),
            format!("{start} as {}", c.updated_at),
            format!("{start} as {}", c.valid_from),
            format!("{} as {}", self.open_end(&start), c.valid_to),
        ];
        if records_deletes {
            fresh.push(format!("'False' as {}", c.is_deleted));
        }
        let src_list: Vec<String> = source_cols.iter().map(|n| quote(n)).collect();
        ctes.push(format!(
            "new_versions as (\n    select {}, {}\n    from paired where __castql_new_version\n)",
            src_list.join(", "),
            fresh.join(", ")
        ));
        if records_deletes {
            // A version saying the row was deleted.
            let from_c: Vec<String> = source_cols
                .iter()
                .map(|n| format!("c.{}", quote(n)))
                .collect();
            ctes.push(format!(
                "deletion_versions as (\n    select {}, {} as {}, cast({NOW} as {}) as {}, cast({NOW} as {}) as {}, c.{} as {}, 'True' as {}\n    {gone}\n)",
                from_c.join(", "),
                hash(&[format!("c.{}", c.scd_id), NOW.to_string()]),
                c.scd_id,
                type_of(&c.updated_at),
                c.updated_at,
                type_of(&c.valid_from),
                c.valid_from,
                c.valid_to,
                c.valid_to,
                c.is_deleted,
            ));
        }
        // The previous versions, with their ends set.
        let previous: Vec<String> = (target.iter())
            .map(|(n, t)| {
                if n == &c.valid_to {
                    format!(
                        "cast(case when e.__castql_id is null or not ({}) then t.{n} else e.__castql_end end as {t}) as {n}",
                        self.is_current("t"),
                        n = quote(n),
                    )
                } else {
                    format!("t.{}", quote(n))
                }
            })
            .collect();
        let all: Vec<String> = target.iter().map(|(n, _)| quote(n)).collect();
        let all = all.join(", ");
        let mut sql = format!(
            "with {}\nselect {}\nfrom {this} as t\nleft join ended as e on e.__castql_id = t.{}\n\
             union all\nselect {all} from new_versions",
            ctes.join(",\n"),
            previous.join(", "),
            c.scd_id,
        );
        if records_deletes {
            sql += &format!("\nunion all\nselect {all} from deletion_versions");
        }
        sql + "\n"
    }
}

fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

/// A version id: md5 of the values (null as empty), joined by `|`.
fn hash(args: &[String]) -> String {
    let parts: Vec<String> = args
        .iter()
        .map(|a| format!("coalesce(cast({a} as varchar ), '')"))
        .collect();
    format!("md5({})", parts.join(" || '|' || "))
}

fn trim_query(q: &str) -> &str {
    q.trim().trim_end_matches(';')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configs() {
        let c = |v: serde_json::Value| Snapshot::from_config(v.as_object().unwrap());
        let s =
            c(serde_json::json!({"unique_key": "id", "strategy": "timestamp", "updated_at": "u"}))
                .unwrap();
        assert_eq!(
            s.meta_columns(),
            [
                "dbt_scd_id",
                "dbt_updated_at",
                "dbt_valid_from",
                "dbt_valid_to"
            ]
        );
        assert!(s.first_sql("select 1;").contains(
            "md5(coalesce(cast(id as varchar ), '') || '|' || coalesce(cast(u as varchar ), '')) as dbt_scd_id"
        ));
        assert!(c(serde_json::json!({"unique_key": "id", "strategy": "check"})).is_err());
        let s = c(serde_json::json!({
            "unique_key": ["a", "b"], "strategy": "check", "check_cols": "all",
            "hard_deletes": "new_record",
            "snapshot_meta_column_names": {"dbt_valid_to": "valid_to"}
        }))
        .unwrap();
        assert_eq!(s.cols.valid_to, "valid_to");
        assert_eq!(s.meta_columns().len(), 5);
        assert!(s
            .merge_sql("\"t\"", "select 1", &[])
            .contains("b as __castql_key1"));
    }
}
