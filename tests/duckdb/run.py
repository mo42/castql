#!/usr/bin/env python3
"""DuckDB conformance harness for sqlc.

Runs every query of a corpus through sqlc (as models of one project) and
through DuckDB (as views), then compares the results.

    pip install duckdb
    python3 tests/duckdb/run.py [--sqlc target/debug/sqlc] [-v] [-k FILTER]

Corpus format (tests/duckdb/corpus/*.sql):

    query <name> [ordered] [error]
    SELECT ...
    <blank line>

`ordered` compares row order (otherwise rows are compared as multisets),
`error` expects both engines to reject the query, `xfail` marks a known
divergence (reported as XFAIL, or XPASS once it is fixed). Queries can reference
seeds (tests/duckdb/seeds/*.csv) and earlier queries by name.

Outcomes: PASS; FAIL (different results: a bug); UNSUPPORTED (sqlc rejects a
query DuckDB accepts: the roadmap); ERROR-MISMATCH (one engine errors).
Exit status is 1 if anything FAILs.
"""
import argparse
import csv
import glob
import math
import os
import re
import shutil
import struct
import subprocess
import sys
import tempfile

# TIMESTAMP WITH TIME ZONE values are shown in the session time zone: pin
# both engines to one with daylight saving time (before DuckDB loads ICU).
os.environ["TZ"] = os.environ.get("SQLC_TEST_TZ", "Europe/Berlin")

import duckdb

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(os.path.dirname(HERE))


def parse_corpus(paths):
    queries = []
    for path in paths:
        cur = None
        for line in open(path):
            if line.startswith("#"):
                continue
            m = re.match(r"^query\s+(\w+)((?:\s+\w+)*)\s*$", line)
            if m:
                cur = {"name": m.group(1), "flags": m.group(2).split(), "sql": [], "file": os.path.basename(path)}
                queries.append(cur)
            elif line.strip() == "":
                cur = None
            elif cur is not None:
                cur["sql"].append(line.rstrip("\n"))
    for q in queries:
        q["sql"] = "\n".join(q["sql"]).strip().rstrip(";")
    names = [q["name"] for q in queries]
    dup = {n for n in names if names.count(n) > 1}
    if dup:
        sys.exit(f"duplicate query names: {dup}")
    return queries


FLOAT_TYPES = ("DOUBLE", "FLOAT", "REAL")


def cell(v, ty):
    """A comparable value for one cell given as text ('' or None is NULL).

    DOUBLE values are compared numerically (both sides print the shortest
    round-trip form, but may legitimately differ in the last digit after
    arithmetic); everything else must match DuckDB's text exactly.
    """
    if v is None or v == "":
        return None
    if ty in FLOAT_TYPES:
        try:
            f = float(v)
        except ValueError:
            return v
        if math.isnan(f):
            return "nan"
        return round(f, 9) if abs(f) < 1e15 else float(f"{f:.12g}")
    return v


def sort_key(row):
    return tuple((x is None, type(x).__name__, x if x is not None else 0) for x in row)


def parquet_text(db, path, types):
    """The rows of a Parquet file sqlc wrote, as DuckDB renders them. sqlc
    stores INTERVALs losslessly as 16 bytes (months, days, microseconds),
    which DuckDB reads as a BLOB."""
    rel = db.sql(f"SELECT * FROM read_parquet('{path}')")
    blobs = [i for i, (pt, t) in enumerate(zip(rel.types, types)) if str(pt) == "BLOB" and t == "INTERVAL"]
    text = db.execute(f"SELECT CAST(COLUMNS(*) AS VARCHAR) FROM read_parquet('{path}')").fetchall()
    if not blobs:
        return text
    raw = rel.fetchall()
    out = []
    for r, t in zip(raw, text):
        t = list(t)
        for i in blobs:
            if r[i] is not None:
                m, d, us = struct.unpack("<iiq", r[i])
                t[i] = db.execute(
                    "SELECT CAST(to_months($1) + to_days($2) + to_microseconds($3) AS VARCHAR)", [m, d, us]
                ).fetchone()[0]
        out.append(tuple(t))
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--sqlc", default=os.path.join(REPO, "target/debug/sqlc"))
    ap.add_argument("-v", "--verbose", action="store_true")
    ap.add_argument("-k", "--filter", default="")
    ap.add_argument("--keep", action="store_true", help="keep the generated project")
    args = ap.parse_args()

    queries = [q for q in parse_corpus(sorted(glob.glob(os.path.join(HERE, "corpus", "*.sql"))))]
    if args.filter:
        queries = [q for q in queries if args.filter in q["name"]]
    proj = tempfile.mkdtemp(prefix="sqlc-duckdb-")
    shutil.copytree(os.path.join(HERE, "seeds"), os.path.join(proj, "seeds"))
    os.makedirs(os.path.join(proj, "models"))
    for q in queries:
        with open(os.path.join(proj, "models", q["name"] + ".sql"), "w") as f:
            f.write(q["sql"] + "\n")

    run = subprocess.run([args.sqlc, "run", "--portable", "-p", proj], capture_output=True, text=True)
    errors = {}
    lines = (run.stdout + "\n" + run.stderr).splitlines()
    for i, line in enumerate(lines):
        m = re.match(r"^\[\d+/\d+\] (ERROR|SKIP)\s+(\w+)\s*(.*)$", line)
        if m:
            msg = m.group(3)
            if not msg and i + 1 < len(lines):
                msg = lines[i + 1].strip()
            errors.setdefault(m.group(2), (m.group(1), msg))
    if not errors and run.returncode != 0 and "Done." not in run.stdout:
        sys.exit(f"sqlc failed:\n{run.stdout}\n{run.stderr}")

    os.chdir(proj)  # relative CSV paths resolve against the project root
    db = duckdb.connect()
    for path in sorted(glob.glob(os.path.join(proj, "seeds", "*.csv"))):
        name = os.path.splitext(os.path.basename(path))[0]
        header = next(csv.reader(open(path, newline="")))
        typed = [re.match(r"^(\w+):<([\w(), ]+)>$", h) for h in header]
        if all(typed):
            cols = ", ".join(f"'{m.group(1)}': '{m.group(2).upper()}'" for m in typed)
            db.execute(f"CREATE TABLE {name} AS SELECT * FROM read_csv('{path}', header=true, columns={{{cols}}})")
        else:
            db.execute(f"CREATE TABLE {name} AS SELECT * FROM read_csv('{path}', header=true)")
    for path in sorted(glob.glob(os.path.join(proj, "seeds", "*.parquet"))):
        name = os.path.splitext(os.path.basename(path))[0]
        db.execute(f"CREATE VIEW {name} AS SELECT * FROM read_parquet('{path}')")

    counts = {"PASS": 0, "FAIL": 0, "UNSUPPORTED": 0, "ERROR-MISMATCH": 0, "XFAIL": 0, "XPASS": 0}
    for q in queries:
        name, sql, flags = q["name"], q["sql"], q["flags"]
        types = []
        try:
            types = [str(t) for t in db.sql(sql).types]
            # DuckDB's own text rendering of every value.
            rows = db.execute(f"SELECT CAST(COLUMNS(*) AS VARCHAR) FROM ({sql})").fetchall()
            duck = [tuple(cell(v, t) for v, t in zip(r, types)) for r in rows]
            duck_err = None
            db.execute(f"CREATE VIEW {name} AS {sql}")
        except duckdb.Error as e:
            duck, duck_err = None, str(e).splitlines()[0]
        out = os.path.join(proj, "target", "out", name)
        ours_err = errors.get(name)
        ours = None
        if ours_err is None and os.path.exists(out + ".csv"):
            ours = [
                tuple(cell(v, t) for v, t in zip(r, types or ["VARCHAR"] * len(r)))
                for r in list(csv.reader(open(out + ".csv", newline="")))[1:]
            ]
        elif ours_err is None and os.path.exists(out + ".parquet"):
            # Models that other models read are written as Parquet; reading
            # them with DuckDB also checks that the files are valid.
            ours = [
                tuple(cell(v, t) for v, t in zip(r, types or ["VARCHAR"] * len(r)))
                for r in parquet_text(db, out + ".parquet", types)
            ]
        elif ours_err is None:
            ours_err = ("ERROR", "no output")

        if duck_err and "error" not in flags:
            # The corpus expects this query to work: a broken query or seed.
            status, detail = "ERROR-MISMATCH", f"DuckDB failed on a query not marked `error`: {duck_err}"
        elif "error" in flags:
            if duck_err and ours_err:
                status, detail = "PASS", ""
            elif duck_err:
                status, detail = "ERROR-MISMATCH", f"DuckDB: {duck_err}; sqlc succeeded"
            else:
                status, detail = "ERROR-MISMATCH", f"expected an error; sqlc: {ours_err}"
        elif ours_err and ours_err[1].startswith("models/"):
            status, detail = "UNSUPPORTED", ours_err[1][:160]
        elif ours_err:
            status, detail = "ERROR-MISMATCH", f"sqlc failed at runtime: {ours_err[1][:160]}"
        else:
            same = ours == duck if "ordered" in flags else sorted(ours, key=sort_key) == sorted(duck, key=sort_key)
            status = "PASS" if same else "FAIL"
            detail = "" if same else f"\n      sqlc:   {ours[:8]}\n      duckdb: {duck[:8]}"
        if "xfail" in flags:
            status = "XPASS" if status == "PASS" else "XFAIL"
        counts[status] += 1
        if status != "PASS" or args.verbose:
            print(f"{status:<15} {name:<28} {detail}")

    total = len(queries)
    print(
        f"\n{counts['PASS']}/{total} pass ({100 * counts['PASS'] // max(total, 1)}%), "
        f"{counts['FAIL']} fail, {counts['UNSUPPORTED']} unsupported, {counts['ERROR-MISMATCH']} error mismatches, "
        f"{counts['XFAIL']} known divergences (xfail), {counts['XPASS']} xpass"
    )
    if args.keep:
        print(f"project kept at {proj}")
    else:
        os.chdir(REPO)
        shutil.rmtree(proj)
    sys.exit(1 if counts["FAIL"] else 0)


if __name__ == "__main__":
    main()
