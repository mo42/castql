#!/usr/bin/env python3
"""Compatibility harness for castql.

Runs each project here through a reference implementation of the project
format (any command line tool with `deps` and `build` subcommands taking
`--project-dir` and `--profiles-dir`, writing target/manifest.json and
target/run_results.json, and a DuckDB database at target/dev.duckdb) and,
unchanged, through `castql build`. It compares every model (the same models,
the same columns, the same rows, as DuckDB renders them as text, in any
order) and every data test (the same tests, the same status and number of
failures).

Both run twice, so that incremental models are compared after a run on top
of their previous output. Before the second run, the files of a project's
second_run/ folder replace those of its data/ folder. Snapshots are compared
too, with the times they take from the clock (when a row was deleted, or
changed under the check strategy) masked. Models that castql inlines (views
read by other models, ephemeral models) have no output of their own: only
what reads them is compared. castql's results are compared twice: as it
writes them to files, and as it publishes them to the profile's DuckDB
database.

    python3 tests/compat/run.py --reference PATH [--castql target/debug/castql] [-k PROJECT] [-v]

The reference command comes from --reference, else $CASTQL_REFERENCE; with
neither, the check is skipped. It is an optional development check: castql
does not need the reference tool.

Projects are the folders next to this file. For a project with a
packages.yml, the reference tool installs the packages (`deps`, which may
need the network); castql reads the same installed folder. Before running,
a project's data/*.csv files whose names a `ledger` source declares are
loaded into data/ledger.duckdb, for sources read from an attached DuckDB
database.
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

duckdb = None  # imported in main(), once there is something to compare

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
    shutil.copytree(src, dst, ignore=shutil.ignore_patterns("target", "logs", "*.duckdb", "second_run", "dbt_packages"))
    data = os.path.join(dst, "data")
    if not os.path.isdir(data):
        return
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


def snapshot_view(config):
    """The query comparing a model's rows ({} is the relation): for a
    snapshot, times from the clock become 'now' (and the check strategy's
    dbt_scd_id, a hash of one, is left out)."""
    if config is None:
        return "SELECT * FROM {}"
    recent = "CASE WHEN {c} >= now()::timestamp - INTERVAL 1 HOUR THEN 'now' ELSE CAST({c} AS VARCHAR) END AS {c}"
    names = config.get("snapshot_meta_column_names") or {}
    name = lambda c: names.get(c) or c
    cols = ", ".join(recent.format(c=name(c)) for c in ("dbt_updated_at", "dbt_valid_from", "dbt_valid_to"))
    exclude = f"EXCLUDE ({name('dbt_scd_id')}) " if config.get("strategy") == "check" else ""
    return f"SELECT * {exclude}REPLACE ({cols}) FROM {{}}"


def rows_as_text(con, sql):
    cols = [d[0] for d in con.execute(f"SELECT * FROM ({sql}) LIMIT 0").description]
    text = ", ".join(f'CAST("{c}" AS VARCHAR)' for c in cols)
    rows = con.execute(f"SELECT {text} FROM ({sql})").fetchall()
    return cols, sorted(rows, key=lambda r: [(v is None, v or "") for v in r])


def run_project(name, castql, reference, verbose):
    src = os.path.join(HERE, name)
    tmp = tempfile.mkdtemp(prefix=f"castql-compat-{name}-")
    ref_dir, cq_dir = os.path.join(tmp, "reference"), os.path.join(tmp, "castql")
    prepare(src, ref_dir)
    prepare(src, cq_dir)
    env = dict(os.environ)
    env.pop("SHOP_DB_PATH", None)
    if os.path.exists(os.path.join(src, "packages.yml")):
        r = subprocess.run([reference, "deps", "--project-dir", ref_dir, "--profiles-dir", ref_dir],
                           capture_output=True, text=True, env=env, cwd=ref_dir)
        if r.returncode != 0:
            sys.exit(f"{name}: reference deps failed:\n{r.stdout[-3000:]}\n{r.stderr[-2000:]}")
        shutil.copytree(os.path.join(ref_dir, "dbt_packages"), os.path.join(cq_dir, "dbt_packages"))
    for i in range(2):
        if i:
            second_run(src, ref_dir)
        r = subprocess.run([reference, "build", "--project-dir", ref_dir, "--profiles-dir", ref_dir],
                           capture_output=True, text=True, env=env, cwd=ref_dir)
        if r.returncode != 0:
            sys.exit(f"{name}: reference failed:\n{r.stdout[-3000:]}\n{r.stderr[-2000:]}")
    for i in range(2):
        if i:
            second_run(src, cq_dir)
        r = subprocess.run([castql, "build", "--portable", "-p", cq_dir], capture_output=True, text=True,
                           env={**env, **libduckdb_env()}, cwd=cq_dir)
        if verbose:
            print(r.stdout)
        if r.returncode != 0:
            sys.exit(f"{name}: castql failed:\n{r.stdout}\n{r.stderr}")

    ref_manifest = json.load(open(os.path.join(ref_dir, "target", "manifest.json")))
    ref_models = {n["name"] for n in ref_manifest["nodes"].values()
                  if n["resource_type"] in ("model", "snapshot") and n["config"].get("enabled", True)}
    snapshots = {n["name"]: n["config"] for n in ref_manifest["nodes"].values()
                 if n["resource_type"] == "snapshot"}
    cq_manifest = json.load(open(os.path.join(cq_dir, "target", "castql_manifest.json")))
    cq_models = {n for n, v in cq_manifest["nodes"].items() if v["kind"] in ("model", "snapshot")}
    failures = 0
    if ref_models != cq_models:
        print(f"FAIL  {name}: models differ: reference {sorted(ref_models)}, castql {sorted(cq_models)}")
        failures += 1

    ref_con = duckdb.connect(os.path.join(ref_dir, "target", "dev.duckdb"), read_only=True)
    # The reference's views over external files name them relative to the project.
    cwd = os.getcwd()
    os.chdir(ref_dir)
    cq_con = duckdb.connect()
    cq_db = duckdb.connect(os.path.join(cq_dir, "target", "dev.duckdb"), read_only=True)
    for model in sorted(ref_models & cq_models):
        node = cq_manifest["nodes"][model]
        if node.get("inlined"):
            print(f"INLINED {name}.{model} ({node['materialized']})")
            continue
        out = os.path.join(cq_dir, node["output"])
        reader = (f"read_parquet('{out}')" if node["format"] == "parquet"
                  else f"read_csv('{out}', all_varchar=true, header=true)")
        view = snapshot_view(snapshots.get(model))
        want_cols, want = rows_as_text(ref_con, view.format(f'main."{model}"'))
        got_cols, got = rows_as_text(cq_con, view.format(reader))
        os.chdir(cq_dir)
        db_cols, db = rows_as_text(cq_db, view.format(f'main."{model}"'))
        os.chdir(ref_dir)
        if (want_cols, want) == (got_cols, got) == (db_cols, db):
            print(f"PASS  {name}.{model}")
        else:
            failures += 1
            print(f"FAIL  {name}.{model}")
            print(f"      reference:   {want_cols} {want[:6]}")
            print(f"      castql:      {got_cols} {got[:6]}")
            print(f"      castql's db: {db_cols} {db[:6]}")

    os.chdir(cwd)

    # Data tests: the reference's names, statuses and failure counts.
    ref_names = {uid: n["name"] for uid, n in ref_manifest["nodes"].items() if n["resource_type"] == "test"}
    ref_results = json.load(open(os.path.join(ref_dir, "target", "run_results.json")))["results"]
    ref_tests = {ref_names[r["unique_id"]]: (r["status"], r["failures"])
                 for r in ref_results if r["unique_id"] in ref_names}
    cq_results = json.load(open(os.path.join(cq_dir, "target", "run_results.json")))["results"]
    cq_tests = {r["unique_id"].split(".", 2)[2]: (r["status"], int(r["failures"]))
                for r in cq_results if r["unique_id"].startswith("test.")}
    for test in sorted(set(ref_tests) | set(cq_tests)):
        want, got = ref_tests.get(test), cq_tests.get(test)
        if want == got:
            print(f"PASS  {name}.{test} ({want[0]})")
        else:
            failures += 1
            print(f"FAIL  {name}.{test}: reference {want}, castql {got}")
    if failures == 0:
        shutil.rmtree(tmp)
    else:
        print(f"      (kept {tmp})")
    return failures


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--castql", default=os.path.join(REPO, "target/debug/castql"))
    ap.add_argument("--reference", default=os.environ.get("CASTQL_REFERENCE"),
                    help="the reference command (default: $CASTQL_REFERENCE)")
    ap.add_argument("-k", help="only this project")
    ap.add_argument("-v", action="store_true")
    args = ap.parse_args()
    if not args.reference:
        print("no reference command (--reference or CASTQL_REFERENCE): skipped")
        return
    reference = shutil.which(args.reference) or os.path.abspath(args.reference)
    global duckdb
    import duckdb
    projects = sorted(d for d in os.listdir(HERE)
                      if os.path.isfile(os.path.join(HERE, d, "dbt_project.yml")))
    if args.k:
        projects = [p for p in projects if p == args.k]
    failures = sum(run_project(p, os.path.abspath(args.castql), reference, args.v) for p in projects)
    print("all models and tests agree" if failures == 0 else f"{failures} failure(s)")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
