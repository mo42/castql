#!/usr/bin/env python3
"""dbt conformance harness for castql.

Runs a dbt-duckdb project through `dbt build` and, unchanged, through
`castql build`, and compares every model (the same models, the same columns,
the same rows, as DuckDB renders them as text, in any order) and every data
test (the same tests, the same status and number of failures).

Both run twice, so that incremental models are compared after a run on top
of their previous output. Before the second run, the files of a project's
second_run/ folder replace those of its data/ folder. Models that castql inlines (views read by other
models, ephemeral models) have no output of their own: only what reads them
is compared. castql's results are compared twice: as it writes them to
files, and as it publishes them to the profile's DuckDB database.

    pip install dbt-duckdb
    python3 tests/dbt/run.py [--castql target/debug/castql] [-k PROJECT] [-v]

Projects are the folders next to this file. Before running, a project's
data/*.csv files whose names a `ledger` source declares are loaded into
data/ledger.duckdb, for sources read from an attached DuckDB database.
"""

import argparse
import ctypes.util
import glob
import json
import os
import shutil
import subprocess
import sys
import sysconfig
import tempfile

import duckdb

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(os.path.dirname(HERE))


def libduckdb_env():
    """Environment for castql to find libduckdb: the one in the duckdb
    Python package, unless one is installed (see tests/duckdb/run.py)."""
    if os.environ.get("CASTQL_LIBDUCKDB") or ctypes.util.find_library("duckdb"):
        return {}
    lib = glob.glob(os.path.join(os.path.dirname(duckdb.__file__), "..", "_duckdb*.so"))
    lib += glob.glob(os.path.join(os.path.dirname(duckdb.__file__), "_duckdb*.so"))
    pylib = os.path.join(sysconfig.get_config_var("LIBDIR") or "", sysconfig.get_config_var("INSTSONAME") or "")
    if not lib or not os.path.isfile(pylib):
        return {}
    pre = os.environ.get("LD_PRELOAD", "")
    return {"CASTQL_LIBDUCKDB": os.path.abspath(lib[0]), "LD_PRELOAD": f"{pylib} {pre}".strip()}


def prepare(src, dst):
    """Copies a project and builds its data/ledger.duckdb."""
    shutil.copytree(src, dst, ignore=shutil.ignore_patterns("target", "logs", "*.duckdb", "second_run"))
    data = os.path.join(dst, "data")
    ledger = os.path.join(data, "ledger.duckdb")
    tables = [os.path.join(data, "refunds.csv")]
    con = duckdb.connect(ledger)
    for t in tables:
        if os.path.exists(t):
            name = os.path.splitext(os.path.basename(t))[0]
            con.execute(f"CREATE TABLE {name} AS SELECT * FROM read_csv_auto('{t}')")
    con.close()


def second_run(src, dst):
    """Replaces data files with those of the project's second_run/ folder."""
    for f in glob.glob(os.path.join(src, "second_run", "*")):
        shutil.copy(f, os.path.join(dst, "data", os.path.basename(f)))


def rows_as_text(con, sql):
    cols = [d[0] for d in con.execute(f"SELECT * FROM ({sql}) LIMIT 0").description]
    text = ", ".join(f'CAST("{c}" AS VARCHAR)' for c in cols)
    rows = con.execute(f"SELECT {text} FROM ({sql})").fetchall()
    return cols, sorted(rows, key=lambda r: [(v is None, v or "") for v in r])


def run_project(name, castql, verbose):
    src = os.path.join(HERE, name)
    tmp = tempfile.mkdtemp(prefix=f"castql-dbt-{name}-")
    dbt_dir, cq_dir = os.path.join(tmp, "dbt"), os.path.join(tmp, "castql")
    prepare(src, dbt_dir)
    prepare(src, cq_dir)
    env = dict(os.environ)
    env.pop("SHOP_DB_PATH", None)
    dbt = shutil.which("dbt") or os.path.join(os.path.dirname(sys.executable), "dbt")
    for i in range(2):
        if i:
            second_run(src, dbt_dir)
        r = subprocess.run([dbt, "build", "--project-dir", dbt_dir, "--profiles-dir", dbt_dir],
                           capture_output=True, text=True, env=env, cwd=dbt_dir)
        if r.returncode != 0:
            sys.exit(f"{name}: dbt failed:\n{r.stdout[-3000:]}\n{r.stderr[-2000:]}")
    for i in range(2):
        if i:
            second_run(src, cq_dir)
        r = subprocess.run([castql, "build", "--portable", "-p", cq_dir], capture_output=True, text=True,
                           env={**env, **libduckdb_env()}, cwd=cq_dir)
        if verbose:
            print(r.stdout)
        if r.returncode != 0:
            sys.exit(f"{name}: castql failed:\n{r.stdout}\n{r.stderr}")

    dbt_manifest = json.load(open(os.path.join(dbt_dir, "target", "manifest.json")))
    dbt_models = {n["name"] for n in dbt_manifest["nodes"].values()
                  if n["resource_type"] == "model" and n["config"].get("enabled", True)}
    cq_manifest = json.load(open(os.path.join(cq_dir, "target", "castql_manifest.json")))
    cq_models = {n for n, v in cq_manifest["nodes"].items() if v["kind"] == "model"}
    failures = 0
    if dbt_models != cq_models:
        print(f"FAIL  {name}: models differ: dbt {sorted(dbt_models)}, castql {sorted(cq_models)}")
        failures += 1

    dbt_con = duckdb.connect(os.path.join(dbt_dir, "target", "dev.duckdb"), read_only=True)
    # dbt-duckdb's views over external files name them relative to the project.
    cwd = os.getcwd()
    os.chdir(dbt_dir)
    cq_con = duckdb.connect()
    cq_db = duckdb.connect(os.path.join(cq_dir, "target", "dev.duckdb"), read_only=True)
    for model in sorted(dbt_models & cq_models):
        node = cq_manifest["nodes"][model]
        if node.get("inlined"):
            print(f"INLINED {name}.{model} ({node['materialized']})")
            continue
        out = os.path.join(cq_dir, node["output"])
        reader = (f"read_parquet('{out}')" if node["format"] == "parquet"
                  else f"read_csv('{out}', all_varchar=true, header=true)")
        want_cols, want = rows_as_text(dbt_con, f'SELECT * FROM main."{model}"')
        got_cols, got = rows_as_text(cq_con, f"SELECT * FROM {reader}")
        os.chdir(cq_dir)
        db_cols, db = rows_as_text(cq_db, f'SELECT * FROM main."{model}"')
        os.chdir(dbt_dir)
        if (want_cols, want) == (got_cols, got) == (db_cols, db):
            print(f"PASS  {name}.{model}")
        else:
            failures += 1
            print(f"FAIL  {name}.{model}")
            print(f"      dbt:         {want_cols} {want[:6]}")
            print(f"      castql:      {got_cols} {got[:6]}")
            print(f"      castql's db: {db_cols} {db[:6]}")

    os.chdir(cwd)

    # Data tests: dbt's names, statuses and failure counts.
    dbt_names = {uid: n["name"] for uid, n in dbt_manifest["nodes"].items() if n["resource_type"] == "test"}
    dbt_results = json.load(open(os.path.join(dbt_dir, "target", "run_results.json")))["results"]
    dbt_tests = {dbt_names[r["unique_id"]]: (r["status"], r["failures"])
                 for r in dbt_results if r["unique_id"] in dbt_names}
    cq_results = json.load(open(os.path.join(cq_dir, "target", "run_results.json")))["results"]
    cq_tests = {r["unique_id"].split(".", 2)[2]: (r["status"], int(r["failures"]))
                for r in cq_results if r["unique_id"].startswith("test.")}
    for test in sorted(set(dbt_tests) | set(cq_tests)):
        want, got = dbt_tests.get(test), cq_tests.get(test)
        if want == got:
            print(f"PASS  {name}.{test} ({want[0]})")
        else:
            failures += 1
            print(f"FAIL  {name}.{test}: dbt {want}, castql {got}")
    if failures == 0:
        shutil.rmtree(tmp)
    else:
        print(f"      (kept {tmp})")
    return failures


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--castql", default=os.path.join(REPO, "target/debug/castql"))
    ap.add_argument("-k", help="only this project")
    ap.add_argument("-v", action="store_true")
    args = ap.parse_args()
    projects = sorted(d for d in os.listdir(HERE)
                      if os.path.isfile(os.path.join(HERE, d, "dbt_project.yml")))
    if args.k:
        projects = [p for p in projects if p == args.k]
    failures = sum(run_project(p, os.path.abspath(args.castql), args.v) for p in projects)
    print("all models and tests agree" if failures == 0 else f"{failures} failure(s)")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
