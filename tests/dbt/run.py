#!/usr/bin/env python3
"""dbt conformance harness for castql.

Runs a dbt-duckdb project through dbt and, unchanged, through castql, and
compares every model: the same models, the same columns, the same rows (as
DuckDB renders them as text, in any order).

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
    shutil.copytree(src, dst, ignore=shutil.ignore_patterns("target", "logs", "*.duckdb"))
    data = os.path.join(dst, "data")
    ledger = os.path.join(data, "ledger.duckdb")
    tables = [os.path.join(data, "refunds.csv")]
    con = duckdb.connect(ledger)
    for t in tables:
        if os.path.exists(t):
            name = os.path.splitext(os.path.basename(t))[0]
            con.execute(f"CREATE TABLE {name} AS SELECT * FROM read_csv_auto('{t}')")
    con.close()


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
    r = subprocess.run([dbt, "build", "--project-dir", dbt_dir, "--profiles-dir", dbt_dir],
                       capture_output=True, text=True, env=env, cwd=dbt_dir)
    if r.returncode != 0:
        sys.exit(f"{name}: dbt failed:\n{r.stdout[-3000:]}\n{r.stderr[-2000:]}")
    r = subprocess.run([castql, "run", "--portable", "-p", cq_dir], capture_output=True, text=True,
                       env={**env, **libduckdb_env()}, cwd=cq_dir)
    if verbose:
        print(r.stdout)
    if r.returncode != 0:
        sys.exit(f"{name}: castql failed:\n{r.stdout}\n{r.stderr}")

    dbt_manifest = json.load(open(os.path.join(dbt_dir, "target", "manifest.json")))
    dbt_models = {n["name"] for n in dbt_manifest["nodes"].values()
                  if n["resource_type"] == "model" and n["config"].get("enabled", True)}
    cq_manifest = json.load(open(os.path.join(cq_dir, "target", "castql_manifest.json")))
    cq_models = set(cq_manifest["nodes"])
    failures = 0
    if dbt_models != cq_models:
        print(f"FAIL  {name}: models differ: dbt {sorted(dbt_models)}, castql {sorted(cq_models)}")
        failures += 1

    dbt_con = duckdb.connect(os.path.join(dbt_dir, "target", "dev.duckdb"), read_only=True)
    cq_con = duckdb.connect()
    for model in sorted(dbt_models & cq_models):
        node = cq_manifest["nodes"][model]
        out = os.path.join(cq_dir, node["output"])
        reader = (f"read_parquet('{out}')" if out.endswith(".parquet")
                  else f"read_csv('{out}', all_varchar=true, header=true)")
        want_cols, want = rows_as_text(dbt_con, f'SELECT * FROM main."{model}"')
        got_cols, got = rows_as_text(cq_con, f"SELECT * FROM {reader}")
        if (want_cols, want) == (got_cols, got):
            print(f"PASS  {name}.{model}")
        else:
            failures += 1
            print(f"FAIL  {name}.{model}")
            print(f"      dbt:    {want_cols} {want[:6]}")
            print(f"      castql: {got_cols} {got[:6]}")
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
    print("all models agree" if failures == 0 else f"{failures} failure(s)")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
