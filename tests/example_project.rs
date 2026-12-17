//! End-to-end test: compiles and runs the example project with the system C++
//! compiler, then checks a materialized result.
use std::path::Path;
use std::process::Command;

#[test]
fn shop_example_runs() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/shop");
    let status = Command::new(env!("CARGO_BIN_EXE_castql"))
        .args(["run", "--portable", "-p"])
        .arg(&root)
        .status()
        .expect("run castql");
    assert!(status.success());
    // Read by other queries: materialized as Parquet.
    let out = root.join("target/out");
    let pq = std::fs::read(out.join("customer_revenue.parquet")).unwrap();
    assert!(pq.starts_with(b"PAR1") && pq.ends_with(b"PAR1"));
    assert!(!out.join("customer_revenue.csv").exists());
    // Final queries are CSV; these read customer_revenue back.
    let top = std::fs::read_to_string(out.join("top_customers.csv")).unwrap();
    assert_eq!(
        top,
        "name,revenue\nAlice,187.9\n\"Carol, Jr.\",99.8\nBob,99.0\n"
    );
    let by_country = std::fs::read_to_string(out.join("revenue_by_country.csv")).unwrap();
    assert_eq!(
        by_country,
        "country,customers,revenue,avg_revenue\n\
         DE,2,287.7,143.85\n\
         US,1,99.0,99.0\n\
         FR,1,36.75,36.75\n"
    );
}

#[test]
fn cycles_are_rejected() {
    let dir = std::env::temp_dir().join(format!("castql-cycle-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("queries")).unwrap();
    std::fs::write(dir.join("queries/a.sql"), "SELECT * FROM b").unwrap();
    std::fs::write(dir.join("queries/b.sql"), "SELECT * FROM a").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_castql"))
        .args(["build", "-p"])
        .arg(&dir)
        .output()
        .unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("dependency cycle detected: a -> b -> a"));
}

#[test]
fn failing_model_only_skips_downstream() {
    let dir = std::env::temp_dir().join(format!("castql-isolation-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("queries")).unwrap();
    std::fs::write(dir.join("queries/good.sql"), "SELECT 1 AS x").unwrap();
    std::fs::write(dir.join("queries/bad.sql"), "SELECT 'a' + 1 AS y").unwrap();
    std::fs::write(dir.join("queries/after_bad.sql"), "SELECT * FROM bad").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_castql"))
        .args(["run", "--portable", "-p"])
        .arg(&dir)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let good = std::fs::read_to_string(dir.join("target/out/good.csv"));
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(!out.status.success());
    assert!(stdout.contains("ERROR bad"), "{stdout}");
    assert!(stdout.contains("SKIP  after_bad"), "{stdout}");
    assert_eq!(good.unwrap(), "x\n1\n");
}

/// Parallel pipelines give byte-identical results: runs a project on one
/// thread, then on five with tiny file parts (so even these small files are
/// split), and compares every output. `s.csv` has stray quotes, which can
/// misplace the split points: its query reruns on one thread.
#[test]
fn parallel_matches_sequential() {
    let dir = std::env::temp_dir().join(format!("castql-parallel-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("queries")).unwrap();
    std::fs::create_dir_all(dir.join("seeds")).unwrap();
    let mut csv = String::from("id,grp,name,v,note\n");
    for i in 0..3000 {
        let name = match i % 13 {
            3 => "\"quoted, with comma\"".to_string(),
            5 => "\"two\nlines\"".to_string(),
            _ => format!("n{}", i % 97),
        };
        let v = if i % 17 == 0 {
            String::new()
        } else {
            (i * 7919 % 1000).to_string()
        };
        csv += &format!("{i},{},{name},{v},x{}\n", i % 23, i % 5);
    }
    std::fs::write(dir.join("seeds/t.csv"), &csv).unwrap();
    // A stray quote in an unquoted field.
    std::fs::write(dir.join("seeds/s.csv"), csv.replace(",n7,", ",a\"b,")).unwrap();
    let mut dim = String::from("grp,label\n");
    for g in 0..20 {
        dim += &format!("{g},g{g}\n");
    }
    std::fs::write(dir.join("seeds/dim.csv"), dim).unwrap();
    let queries = [
        ("rows", "SELECT id, name, v FROM t WHERE v > 500"),
        (
            "agg",
            "SELECT grp, count(*) AS n, count(v) AS nv, sum(v) AS sv, min(name) AS mn, max(v) AS mx, \
             string_agg(name, '|') AS names, string_agg(id::VARCHAR, ',' ORDER BY v DESC) AS ids, \
             first(name) AS f, last(id) AS l, any_value(v) AS a, mode(v) AS mo, arg_max(id, v) AS am, \
             count(DISTINCT name) AS dn FROM t GROUP BY grp",
        ),
        ("total", "SELECT count(*) AS n, sum(v) AS s, string_agg(name, ';') AS all_names FROM t"),
        ("topk", "SELECT id, v FROM t ORDER BY v DESC NULLS LAST LIMIT 25"),
        ("sorted", "SELECT id, grp FROM t ORDER BY grp"),
        ("distinct", "SELECT DISTINCT name, v % 7 AS m FROM t"),
        ("distinct_limit", "SELECT DISTINCT grp FROM t LIMIT 5"),
        ("many_groups", "SELECT id % 1500 AS k, count(*) AS n, min(name) AS mn FROM t GROUP BY k"),
        ("full_dups", "SELECT a.id, b.id AS bid FROM t a FULL JOIN t b ON a.v = b.v + 1 AND b.grp < 3"),
        ("sorted_text", "SELECT id, name, v FROM t ORDER BY name DESC, v NULLS FIRST"),
        ("win_whole", "SELECT id, rank() OVER (ORDER BY name, v DESC) AS r FROM t"),
        ("win", "SELECT id, row_number() OVER (PARTITION BY grp ORDER BY v) AS rn FROM t"),
        ("joined", "SELECT t.id, d.label FROM t JOIN dim d ON t.grp = d.grp"),
        ("lefted", "SELECT t.id, d.label FROM t LEFT JOIN dim d ON t.grp = d.grp"),
        ("righted", "SELECT t.id, d.label FROM t RIGHT JOIN dim d ON t.grp = d.grp AND t.v > 990"),
        ("mid", "SELECT id, grp, name FROM t WHERE id % 3 = 0"),
        ("from_mid", "SELECT grp, string_agg(name, ',') AS names FROM mid GROUP BY grp"),
        ("cte", "WITH c AS (SELECT id, v FROM t WHERE v < 100) SELECT * FROM c"),
        ("stray", "SELECT grp, string_agg(name, '|') AS names FROM s GROUP BY grp"),
    ];
    for (name, sql) in queries {
        std::fs::write(dir.join(format!("queries/{name}.sql")), sql).unwrap();
    }
    let run = |threads: &str, agg_local_max: &str| {
        let out = Command::new(env!("CARGO_BIN_EXE_castql"))
            .args(["run", "--portable", "-p"])
            .arg(&dir)
            .env("CASTQL_THREADS", threads)
            .env("CASTQL_MIN_PART_BYTES", "64")
            // Small values make grouping and DISTINCT spill to partitions.
            .env("CASTQL_AGG_LOCAL_MAX", agg_local_max)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
        let mut files = std::collections::BTreeMap::new();
        for e in std::fs::read_dir(dir.join("target/out")).unwrap() {
            let p = e.unwrap().path();
            files.insert(
                p.file_name().unwrap().to_owned(),
                std::fs::read(&p).unwrap(),
            );
        }
        files
    };
    let seq = run("1", "32768");
    let par = run("5", "32768");
    let spilled = run("5", "3");
    let spilled_seq = run("1", "2");
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(seq.len(), queries.len());
    for (name, data) in &seq {
        assert!(
            par[name] == *data,
            "{name:?} differs between 1 and 5 threads"
        );
        assert!(spilled[name] == *data, "{name:?} differs when spilled");
        assert!(
            spilled_seq[name] == *data,
            "{name:?} differs when spilled on 1 thread"
        );
    }
}

/// Sorts whose input is known to be sorted (it reads a query ending in
/// ORDER BY) are skipped: the results equal those of really sorting (the
/// same queries reading the upstream file by path, whose order is unknown),
/// and an input that is not in the declared order is an error.
#[test]
fn presorted_inputs_skip_sorts() {
    let dir = std::env::temp_dir().join(format!("castql-presorted-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("queries")).unwrap();
    std::fs::create_dir_all(dir.join("seeds")).unwrap();
    let mut csv = String::from("id,g,name,v\n");
    for i in 0..4000u64 {
        let h = i.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 40;
        let v = if h % 11 == 0 {
            String::new()
        } else {
            (h % 101).to_string()
        };
        csv += &format!("{i},{},n{},{v}\n", h % 17, h % 7);
    }
    std::fs::write(dir.join("seeds/t.csv"), &csv).unwrap();
    let upstream = [
        (
            "up",
            "SELECT id, g, name, v FROM t ORDER BY v NULLS FIRST, name DESC, id",
        ),
        (
            "up2",
            "SELECT id, g, v FROM t ORDER BY g, v DESC NULLS LAST, id",
        ),
        // Same schema as up, in another order (read below, so Parquet).
        ("other", "SELECT id, g, name, v FROM t ORDER BY id DESC"),
        ("from_other", "SELECT count(*) AS n FROM other"),
    ];
    let downstream = [
        (
            "prefix",
            "SELECT * FROM up ORDER BY v NULLS FIRST, name DESC",
            "up",
        ),
        (
            "filtered",
            "SELECT id, v AS w FROM up WHERE g < 9 ORDER BY w NULLS FIRST",
            "up",
        ),
        (
            "limited",
            "SELECT id, v FROM up ORDER BY v NULLS FIRST LIMIT 9 OFFSET 2",
            "up",
        ),
        (
            "grouped",
            "SELECT g, count(*) AS n FROM up2 GROUP BY g ORDER BY g",
            "up2",
        ),
        (
            "win",
            "SELECT id, row_number() OVER (PARTITION BY g ORDER BY v DESC NULLS LAST) AS rn, \
             sum(v) OVER (PARTITION BY g ORDER BY v DESC NULLS LAST) AS s FROM up2",
            "up2",
        ),
        (
            "win_whole",
            "SELECT id, rank() OVER (ORDER BY g, v DESC NULLS LAST) AS r FROM up2",
            "up2",
        ),
    ];
    for (name, sql) in upstream {
        std::fs::write(dir.join(format!("queries/{name}.sql")), sql).unwrap();
    }
    for (name, sql, _) in downstream {
        std::fs::write(dir.join(format!("queries/{name}.sql")), sql).unwrap();
    }
    let castql = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_castql"))
            .args(args)
            .arg("-p")
            .arg(&dir)
            .args(["--portable"].iter().filter(|_| args[0] != "explain"))
            .env("CASTQL_THREADS", "3")
            .env("CASTQL_MIN_PART_BYTES", "64")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    castql(&["run"]);
    // References: the same queries reading the files, which do sort.
    for (name, sql, up) in downstream {
        let path = format!("FROM 'target/out/{up}.parquet' {up}");
        let sql = sql.replace(&format!("FROM {up}"), &path);
        std::fs::write(dir.join(format!("queries/{name}_ref.sql")), sql).unwrap();
    }
    castql(&["run"]);
    for (name, _, _) in downstream {
        let plan = castql(&["explain", name]);
        assert!(
            plan.contains("sort skipped") || plan.contains("presorted"),
            "{name} still sorts:\n{plan}"
        );
        let reference = castql(&["explain", &format!("{name}_ref")]);
        assert!(!reference.contains("sort skipped") && !reference.contains("presorted"));
        let got = std::fs::read(dir.join(format!("target/out/{name}.csv"))).unwrap();
        let want = std::fs::read(dir.join(format!("target/out/{name}_ref.csv"))).unwrap();
        assert!(got == want, "{name} differs from its sorted reference");
    }
    // An upstream file in another order is detected.
    std::fs::copy(
        dir.join("target/out/other.parquet"),
        dir.join("target/out/up.parquet"),
    )
    .unwrap();
    let out = Command::new(dir.join("target/bin/prefix"))
        .current_dir(&dir)
        .output()
        .unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("not in the order"));
}

#[test]
fn jinja_templates() {
    let dir = std::env::temp_dir().join(format!("castql-jinja-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("queries")).unwrap();
    std::fs::create_dir_all(dir.join("macros")).unwrap();
    std::fs::write(
        dir.join("macros/util.sql"),
        "{% macro money(col) %}round({{ col }}, 2){% endmacro %}\n\
         {% macro star_except(rel, skip) -%}\n\
         {%- set cols = [] -%}\n\
         {%- for c in adapter.get_columns_in_relation(rel) if c.name not in skip -%}\n\
         {{ c.quoted }}{{ ', ' if not loop.last }}\n\
         {%- endfor -%}\n\
         {%- endmacro %}\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("queries/base.sql"),
        "SELECT * FROM (VALUES (1, 2.345, 'x'), (2, 1.5, 'y')) t(id, amount, note)",
    )
    .unwrap();
    std::fs::write(
        dir.join("queries/report.sql"),
        "{{ config(materialized='table') }}\n\
         SELECT {{ star_except(ref('base'), ['note']) }}, {{ money('amount') }} AS m\n\
         FROM {{ ref('base') }}\n\
         WHERE id >= {{ var('min_id', 0) }}\n\
         ORDER BY id\n",
    )
    .unwrap();
    let run = |extra: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_castql"))
            .args(["run", "--portable", "-p"])
            .arg(&dir)
            .args(extra)
            .output()
            .unwrap()
    };
    let out = run(&["--vars", r#"{"min_id": 2}"#]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let csv = std::fs::read_to_string(dir.join("target/out/report.csv")).unwrap();
    assert_eq!(csv, "id,amount,m\n2,1.500,1.50\n");
    let compiled = std::fs::read_to_string(dir.join("target/compiled/queries/report.sql")).unwrap();
    assert_eq!(
        compiled,
        "\nSELECT \"id\", \"amount\", round(amount, 2) AS m\n\
         FROM \"base\"\n\
         WHERE id >= 2\n\
         ORDER BY id\n"
    );
    // An unknown ref stops the project from loading.
    std::fs::write(
        dir.join("queries/bad.sql"),
        "SELECT * FROM {{ ref('nope') }}",
    )
    .unwrap();
    let out = run(&[]);
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("queries/bad.sql: ref('nope'): no query or seed is named `nope`"),
        "{err}"
    );
}

#[test]
fn project_file_layout() {
    let dir = std::env::temp_dir().join(format!("castql-layout-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for d in ["models/staging", "models/marts", "seeds", "data", "macros"] {
        std::fs::create_dir_all(dir.join(d)).unwrap();
    }
    let write = |p: &str, s: &str| std::fs::write(dir.join(p), s).unwrap();
    write(
        "dbt_project.yml",
        "name: demo\nprofile: demo\nvars:\n  demo:\n    factor: 10\n\
         models:\n  demo:\n    +materialized: table\n    marts:\n      +tags: [daily]\n",
    );
    write(
        "profiles.yml",
        "demo:\n  target: dev\n  outputs:\n    dev:\n      type: duckdb\n      path: \"{{ env_var('NO_SUCH_VAR_XYZ', 'dev.duckdb') }}\"\n",
    );
    write("seeds/people.csv", "id,name\n1,ann\n2,bo\n");
    write("data/events.csv", "id,person_id,n\n1,1,3\n2,1,4\n3,2,5\n");
    write(
        "models/staging/sources.yml",
        "version: 2\nsources:\n  - name: raw\n    meta:\n      external_location: 'data/{name}.csv'\n    tables:\n      - name: events\n",
    );
    write(
        "models/staging/stg_events.sql",
        "select person_id, n * {{ var('factor') }} as n from {{ source('raw', 'events') }}",
    );
    write(
        "models/marts/totals.sql",
        "select p.name, sum(e.n) as total, '{{ target.name }}' as t\n\
         from {{ ref('people') }} p join {{ ref('stg_events') }} e on e.person_id = p.id\n\
         group by all order by p.name",
    );
    write(
        "models/marts/off.sql",
        "{{ config(enabled=false) }} select * from {{ ref('gone') }}",
    );
    let castql = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_castql"))
            .args(args)
            .arg("--portable")
            .arg("--no-publish")
            .arg("--project-dir")
            .arg(&dir)
            .output()
            .unwrap()
    };
    let out = castql(&["run", "-s", "+tag:daily"]);
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let csv = std::fs::read_to_string(dir.join("target/out/totals.csv")).unwrap();
    assert_eq!(csv, "name,total,t\nann,70,dev\nbo,50,dev\n");
    assert!(dir
        .join("target/compiled/demo/models/marts/totals.sql")
        .is_file());
    let manifest = std::fs::read_to_string(dir.join("target/castql_manifest.json")).unwrap();
    assert!(manifest.contains("\"daily\"") && !manifest.contains("\"off\""));
    // target/manifest.json, for the tools that read it: the lineage.
    let artifact: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("target/manifest.json")).unwrap())
            .unwrap();
    assert_eq!(
        artifact["parent_map"]["model.demo.totals"],
        serde_json::json!(["model.demo.stg_events", "seed.demo.people"])
    );
    assert_eq!(
        artifact["child_map"]["source.demo.raw.events"],
        serde_json::json!(["model.demo.stg_events"])
    );
    assert_eq!(
        artifact["sources"]["source.demo.raw.events"]["fqn"],
        serde_json::json!(["demo", "staging", "raw", "events"])
    );
    assert_eq!(
        artifact["nodes"]["model.demo.totals"]["config"]["tags"],
        serde_json::json!(["daily"])
    );
    // Selecting the mart alone uses the staging model's earlier output.
    let out = castql(&["run", "-s", "totals"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("[1/1] OK    totals"));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn data_tests_gate_build() {
    let dir = std::env::temp_dir().join(format!("castql-tests-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for d in ["models", "tests"] {
        std::fs::create_dir_all(dir.join(d)).unwrap();
    }
    let write = |p: &str, s: &str| std::fs::write(dir.join(p), s).unwrap();
    write("dbt_project.yml", "name: t\n");
    write(
        "models/base.sql",
        "select * from (values (1, 'a'), (1, 'b'), (2, null)) v(id, tag)",
    );
    write(
        "models/after.sql",
        "select count(*) as n from {{ ref('base') }}",
    );
    write("models/other.sql", "select 42 as x");
    write(
        "models/schema.yml",
        "version: 2\nmodels:\n  - name: base\n    columns:\n      - name: id\n        tests: [unique]\n      - name: tag\n        tests:\n          - not_null:\n              config: {severity: warn}\n",
    );
    write(
        "tests/no_big_x.sql",
        "select * from {{ ref('other') }} where x > 100",
    );
    let castql = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_castql"))
            .args(args)
            .arg("--portable")
            .arg("-p")
            .arg(&dir)
            .output()
            .unwrap()
    };
    let out = castql(&["build"]);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(!out.status.success(), "{stdout}");
    assert!(stdout.contains("FAIL  unique_base_id"), "{stdout}");
    assert!(stdout.contains("WARN  not_null_base_tag"), "{stdout}");
    assert!(stdout.contains("SKIP  after"), "{stdout}");
    assert!(
        stdout.contains("OK    other") && stdout.contains("PASS  no_big_x"),
        "{stdout}"
    );
    // The failing rows are kept.
    let rows = std::fs::read_to_string(dir.join("target/out/tests/unique_base_id.csv")).unwrap();
    assert_eq!(rows, "unique_field,n_records\n1,2\n");
    let results = std::fs::read_to_string(dir.join("target/run_results.json")).unwrap();
    assert!(results.contains("\"test.t.unique_base_id\"") && results.contains("\"fail\""));
    // `run` runs models only; `test -s base` runs base's tests only.
    let out = castql(&["run"]);
    assert!(out.status.success());
    assert!(!String::from_utf8_lossy(&out.stdout).contains("unique_base_id"));
    let out = castql(&["test", "-s", "base"]);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        stdout.contains("[2/2]") && !stdout.contains("no_big_x"),
        "{stdout}"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn materializations() {
    let dir = std::env::temp_dir().join(format!("castql-mat-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("models")).unwrap();
    std::fs::create_dir_all(dir.join("data")).unwrap();
    let write = |p: &str, s: &str| std::fs::write(dir.join(p), s).unwrap();
    // No profile: an in-memory database, nothing to publish.
    write("dbt_project.yml", "name: m\n");
    write("data/events.csv", "id,day,n\n1,1,10\n2,1,20\n3,2,5\n");
    // A view (the default) and an ephemeral model, both read by others.
    write("models/events.sql", "select * from 'data/events.csv'");
    write(
        "models/big.sql",
        "{{ config(materialized='ephemeral') }} select * from {{ ref('events') }} where n >= 10",
    );
    write(
        "models/daily.sql",
        "{{ config(materialized='incremental', unique_key='day') }}\n\
         select day, sum(n) as n, count(*) as events from {{ ref('events') }}\n\
         {% if is_incremental() %} where day >= (select max(day) from {{ this }}) {% endif %}\n\
         group by day",
    );
    write(
        "models/log.sql",
        "{{ config(materialized='incremental', incremental_strategy='append') }}\n\
         select id, n from {{ ref('big') }}\n\
         {% if is_incremental() %} where id > (select max(id) from {{ this }}) {% endif %}",
    );
    write(
        "models/export.sql",
        "{{ config(materialized='external', location='exports/big.csv') }} select id from {{ ref('big') }}",
    );
    write(
        "models/top.sql",
        "select max(id) as id from {{ ref('export') }}",
    );
    let castql = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_castql"))
            .args(args)
            .arg("--portable")
            .arg("-p")
            .arg(&dir)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            out.status.success(),
            "{stdout}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        stdout
    };
    let read = |p: &str| std::fs::read_to_string(dir.join(p)).unwrap();
    let stdout = castql(&["run"]);
    assert!(
        stdout.contains("events                       inlined (view)"),
        "{stdout}"
    );
    assert!(
        stdout.contains("big                          inlined (ephemeral)"),
        "{stdout}"
    );
    assert!(!dir.join("target/out/events.parquet").exists());
    assert!(!dir.join("target/out/events.csv").exists());
    // External: its location, read by its readers.
    assert_eq!(read("exports/big.csv"), "id\n1\n2\n");
    assert_eq!(read("target/out/top.csv"), "id\n2\n");
    // New events: day 2 is replaced, day 3 added; the log gets the new row.
    write(
        "data/events.csv",
        "id,day,n\n1,1,10\n2,1,20\n3,2,5\n4,2,30\n5,3,40\n",
    );
    let stdout = castql(&["run"]);
    assert!(stdout.contains("(incremental)"), "{stdout}");
    let mut con = duck_rows(&dir, "target/out/daily.parquet");
    con.sort();
    assert_eq!(con, ["1,30,2", "2,35,2", "3,40,1"]);
    let mut log = duck_rows(&dir, "target/out/log.parquet");
    log.sort();
    assert_eq!(log, ["1,10", "2,20", "4,30", "5,40"]);
    // A full refresh rebuilds from scratch: the same rows here.
    let stdout = castql(&["run", "--full-refresh", "-s", "daily"]);
    assert!(!stdout.contains("(incremental)"), "{stdout}");
    let mut con = duck_rows(&dir, "target/out/daily.parquet");
    con.sort();
    assert_eq!(con, ["1,30,2", "2,35,2", "3,40,1"]);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The rows of a Parquet file, as CSV lines: read back by a castql query.
fn duck_rows(dir: &std::path::Path, parquet: &str) -> Vec<String> {
    let q = dir.join("target/peek");
    let _ = std::fs::remove_dir_all(&q);
    std::fs::create_dir_all(q.join("queries")).unwrap();
    std::fs::write(
        q.join("queries/peek.sql"),
        format!("select * from '{}'", dir.join(parquet).display()),
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_castql"))
        .args(["run", "--portable", "-p"])
        .arg(&q)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = std::fs::read_to_string(q.join("target/out/peek.csv")).unwrap();
    text.lines().skip(1).map(String::from).collect()
}

#[test]
fn changed_parquet_types_are_caught() {
    // A program compiled against a Parquet file whose column type changed
    // since refuses it rather than misreading the values.
    let dir = std::env::temp_dir().join(format!("castql-pqcheck-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("queries")).unwrap();
    std::fs::write(dir.join("queries/a.sql"), "select 1 as id, 'x' as name").unwrap();
    std::fs::write(dir.join("queries/b.sql"), "select id + 1 as n from a").unwrap();
    let run = || {
        Command::new(env!("CARGO_BIN_EXE_castql"))
            .args(["run", "--portable", "-p"])
            .arg(&dir)
            .output()
            .unwrap()
    };
    assert!(run().status.success());
    let old_b = dir.join("old_b");
    std::fs::copy(dir.join("target/bin/b"), &old_b).unwrap();
    // `a` now writes id as text; b's old program reads the new file.
    std::fs::write(dir.join("queries/a.sql"), "select 'one' as id, 'x' as name").unwrap();
    let _ = run();
    let out = Command::new(&old_b).current_dir(&dir).output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(!out.status.success());
    assert!(
        err.contains("target/out/a.parquet: column 'id' is no longer"),
        "{err}"
    );
}

/// `run_query` on a model built in the same run: castqlc defers the query
/// (its template needs the model's rows), castql compiles it when it runs,
/// and again on later runs, after what it reads has been rebuilt.
#[test]
fn run_query_compiles_when_it_runs() {
    if !castql::libduckdb_available() {
        eprintln!("skipped: libduckdb is not installed");
        return;
    }
    let dir = std::env::temp_dir().join(format!("castql-rq-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("models")).unwrap();
    std::fs::create_dir_all(dir.join("data")).unwrap();
    let write = |p: &str, s: &str| std::fs::write(dir.join(p), s).unwrap();
    write(
        "dbt_project.yml",
        "name: rq\nmodels:\n  rq:\n    +materialized: table\n",
    );
    write("data/sales.csv", "region,amount\neast,1\nwest,2\neast,3\n");
    write(
        "models/regions.sql",
        "select distinct region from 'data/sales.csv'",
    );
    write(
        "models/by_region.sql",
        "-- depends_on: {{ ref('regions') }}\n\
         {{ config(materialized='external', location='exports/by_region.csv') }}\n\
         {% set regions = run_query('select region from ' ~ ref('regions') ~ ' order by 1').columns[0].values() if execute else [] %}\n\
         select {% for r in regions %}sum(case when region = '{{ r }}' then amount else 0 end) as {{ r }}, {% endfor %}count(*) as n\n\
         from 'data/sales.csv'",
    );
    let run = |exe: &str, args: &[&str]| {
        let out = Command::new(exe)
            .args(args)
            .arg("-p")
            .arg(&dir)
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "{text}");
        text
    };
    let castqlc = env!("CARGO_BIN_EXE_castqlc");
    let castql = env!("CARGO_BIN_EXE_castql");
    let text = run(castqlc, &["compile", "--portable"]);
    assert!(text.contains("DEFER by_region"), "{text}");
    run(castql, &["run", "--portable"]);
    let read = |p: &str| std::fs::read_to_string(dir.join(p)).unwrap();
    assert_eq!(read("exports/by_region.csv"), "east,west,n\n4,2,3\n");
    // A new region: compiled again once `regions` has it.
    write(
        "data/sales.csv",
        "region,amount\neast,1\nwest,2\neast,3\nnorth,5\n",
    );
    run(castql, &["run", "--portable"]);
    assert_eq!(
        read("exports/by_region.csv"),
        "east,north,west,n\n4,5,2,4\n"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A local package: its models, seeds, macros and tests are built with the
/// root project's, under the root's configs and vars for the package.
#[test]
fn package_models_build() {
    let dir = std::env::temp_dir().join(format!("castql-pkg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for d in ["models", "lib/models", "lib/macros", "lib/seeds"] {
        std::fs::create_dir_all(dir.join(d)).unwrap();
    }
    let write = |p: &str, s: &str| std::fs::write(dir.join(p), s).unwrap();
    write(
        "dbt_project.yml",
        "name: app\nvars:\n  lib:\n    factor: 3\nmodels:\n  lib:\n    broken:\n      +enabled: false\n",
    );
    write("packages.yml", "packages:\n  - local: lib\n");
    write(
        "models/top.sql",
        "select sum(scaled) as total from {{ ref('lib', 'scaled') }}",
    );
    write("lib/dbt_project.yml", "name: lib\nvars:\n  factor: 1\n");
    write("lib/seeds/nums.csv", "n\n1\n2\n3\n");
    write(
        "lib/macros/times.sql",
        "{% macro times(x) %}{{ x }} * {{ var('factor') }}{% endmacro %}",
    );
    write(
        "lib/models/scaled.sql",
        "select n, {{ lib.times('n') }} as scaled from {{ ref('nums') }}",
    );
    write(
        "lib/models/broken.sql",
        "select * from {{ ref('missing') }}",
    );
    write(
        "lib/models/schema.yml",
        "version: 2\nmodels:\n  - name: scaled\n    columns:\n      - name: n\n        data_tests: [unique]\n",
    );
    let out = Command::new(env!("CARGO_BIN_EXE_castql"))
        .args(["build", "--portable", "-p"])
        .arg(&dir)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains("PASS  unique_scaled_n"), "{stdout}");
    let total = std::fs::read_to_string(dir.join("target/out/top.csv")).unwrap();
    assert_eq!(total, "total\n18\n");
    let artifact: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("target/manifest.json")).unwrap())
            .unwrap();
    assert_eq!(
        artifact["parent_map"]["model.app.top"],
        serde_json::json!(["model.lib.scaled"])
    );
    assert_eq!(artifact["nodes"]["model.lib.scaled"]["package_name"], "lib");
    assert!(dir.join("target/compiled/lib/models/scaled.sql").is_file());
    std::fs::remove_dir_all(&dir).unwrap();
}
