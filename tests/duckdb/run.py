#!/usr/bin/env python3
"""DuckDB conformance harness for castql.

Runs every query of a corpus through castql (as queries of one project) and
through DuckDB (as views), then compares the results.

    pip install duckdb
    python3 tests/duckdb/run.py [--castql target/debug/castql] [-v] [-k FILTER]

Corpus format (tests/duckdb/corpus/*.sql):

    query <name> [ordered] [error]
    SELECT ...
    <blank line>

`$HTTP` in a query is the URL of a local web server serving the project
directory; it also serves `s3://<dir>/<file>` (path style, unsigned).

`$PG` is the connection string of a private PostgreSQL server (started if
`initdb` is installed, with tests/duckdb/pg_seed.sql loaded; otherwise
queries using it are skipped). `$MY` likewise is a private MariaDB server's
connection string (database `shop`, tests/duckdb/my_seed.sql loaded; needs
`mariadb-install-db`, `mariadbd` and `mariadb`). A query may start with
`ATTACH` statements; DuckDB runs each once, before the query. A query may
also be a script: statements writing tables (CREATE TABLE, INSERT, UPDATE,
DELETE, ...) before its final SELECT, which DuckDB runs once, in order (an
error in one of them is the query's error). Tables live on in DuckDB, so
every script names its own.

seeds/files/shop.duckdb is a DuckDB database made from
tests/duckdb/duckdb_seed.sql. castql reads it through libduckdb: the one in
`CASTQL_LIBDUCKDB` or the system's, else this Python module's own library
(with libpython preloaded, which it needs).

`ordered` compares row order (otherwise rows are compared as multisets),
`error` expects both engines to reject the query, `xfail` marks a known
divergence (reported as XFAIL, or XPASS once it is fixed). Queries can reference
seeds (tests/duckdb/seeds/*.csv) and earlier queries by name.

Outcomes: PASS; FAIL (different results: a bug); UNSUPPORTED (castql rejects a
query DuckDB accepts: the roadmap); ERROR-MISMATCH (one engine errors).
Exit status is 1 if anything FAILs.
"""
import argparse
import atexit
import csv
import ctypes.util
import socket
import functools
import http.server
import threading
import urllib.parse
import getpass
import glob
import math
import os
import re
import shutil
import struct
import subprocess
import sys
import sysconfig
import tempfile
import time

# TIMESTAMP WITH TIME ZONE values are shown in the session time zone: pin
# both engines to one with daylight saving time (before DuckDB loads ICU).
os.environ["TZ"] = os.environ.get("CASTQL_TEST_TZ", "Europe/Berlin")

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
    """The rows of a Parquet file castql wrote, as DuckDB renders them. castql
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


def start_postgres(tmp):
    """A private PostgreSQL server (Unix socket only), or None."""
    if not (shutil.which("initdb") and shutil.which("pg_ctl") and shutil.which("psql")):
        return None
    data, sock = os.path.join(tmp, "pgdata"), os.path.join(tmp, "pgsock")
    os.makedirs(sock)
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]
    quiet = {"stdout": subprocess.DEVNULL, "stderr": subprocess.DEVNULL}
    subprocess.run(["initdb", "-D", data, "-U", "postgres", "-A", "trust", "-E", "UTF8", "--locale=C.UTF-8"],
                   check=True, **quiet)
    opts = f"-c listen_addresses='' -c unix_socket_directories={sock} -p {port} -c fsync=off"
    subprocess.run(["pg_ctl", "-D", data, "-o", opts, "-l", os.path.join(tmp, "pg.log"), "-w", "start"],
                   check=True, **quiet)
    atexit.register(lambda: subprocess.run(["pg_ctl", "-D", data, "-m", "immediate", "stop"], **quiet))
    conn = f"host={sock} port={port} user=postgres dbname=postgres"
    subprocess.run(["psql", "-q", "-v", "ON_ERROR_STOP=1", "-f", os.path.join(HERE, "pg_seed.sql"), conn],
                   check=True, **quiet)
    return conn


def start_mysql(tmp):
    """A private MariaDB server (Unix socket only), or None."""
    tools = ["mariadb-install-db", "mariadbd", "mariadb"]
    if not all(shutil.which(t) for t in tools):
        return None
    data, sock = os.path.join(tmp, "data"), os.path.join(tmp, "sock")
    quiet = {"stdout": subprocess.DEVNULL, "stderr": subprocess.DEVNULL}
    env = dict(os.environ, TZ="UTC")
    subprocess.run(["mariadb-install-db", "--no-defaults", f"--datadir={data}", "--auth-root-authentication-method=normal",
                    "--skip-test-db", f"--user={getpass.getuser()}"], check=True, env=env, **quiet)
    proc = subprocess.Popen(["mariadbd", "--no-defaults", f"--datadir={data}", f"--socket={sock}", "--skip-networking",
                             f"--pid-file={os.path.join(tmp, 'pid')}", f"--log-error={os.path.join(tmp, 'err.log')}"],
                            env=env, **quiet)

    def stop():
        proc.terminate()
        try:
            proc.wait(30)
        except subprocess.TimeoutExpired:
            proc.kill()
    atexit.register(stop)
    client = ["mariadb", "--no-defaults", "-S", sock, "-u", "root"]
    for _ in range(200):
        if os.path.exists(sock) and subprocess.run(client + ["-e", "SELECT 1"], **quiet).returncode == 0:
            break
        time.sleep(0.1)
    subprocess.run(client + ["-e", "CREATE DATABASE shop CHARACTER SET utf8mb4"], check=True, **quiet)
    with open(os.path.join(HERE, "my_seed.sql")) as f:
        subprocess.run(client + ["shop"], stdin=f, check=True, **quiet)
    return f"host=localhost user=root database=shop socket={sock}"


def libduckdb_env():
    """Environment for castql to find libduckdb (see the module docstring)."""
    if os.environ.get("CASTQL_LIBDUCKDB") or ctypes.util.find_library("duckdb"):
        return {}
    lib = glob.glob(os.path.join(os.path.dirname(duckdb.__file__), "..", "_duckdb*.so"))
    lib += glob.glob(os.path.join(os.path.dirname(duckdb.__file__), "_duckdb*.so"))
    pylib = os.path.join(sysconfig.get_config_var("LIBDIR") or "", sysconfig.get_config_var("INSTSONAME") or "")
    if not lib or not os.path.isfile(pylib):
        return {}
    pre = os.environ.get("LD_PRELOAD", "")
    return {"CASTQL_LIBDUCKDB": os.path.abspath(lib[0]), "LD_PRELOAD": f"{pylib} {pre}".strip()}


def split_statements(sql):
    """The statements of a query, split at semicolons outside quotes."""
    out, cur, quote = [], [], None
    for ch in sql:
        if quote:
            if ch == quote:
                quote = None
        elif ch in "'\"":
            quote = ch
        elif ch == ";":
            out.append("".join(cur).strip())
            cur = []
            continue
        cur.append(ch)
    out.append("".join(cur).strip())
    return [s for s in out if s]


def split_attach(sql):
    """A query's leading ATTACH statements, its script statements and its
    final SELECT."""
    stmts = split_statements(sql)
    attach = [s for s in stmts[:-1] if re.match(r"ATTACH\b", s, re.I)]
    script = [s for s in stmts[:-1] if not re.match(r"ATTACH\b", s, re.I)]
    return attach, script, stmts[-1]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--castql", default=os.path.join(REPO, "target/debug/castql"))
    ap.add_argument("-v", "--verbose", action="store_true")
    ap.add_argument("-k", "--filter", default="")
    ap.add_argument("--keep", action="store_true", help="keep the generated project")
    args = ap.parse_args()

    queries = [q for q in parse_corpus(sorted(glob.glob(os.path.join(HERE, "corpus", "*.sql"))))]
    if args.filter:
        queries = [q for q in queries if args.filter in q["name"]]
    proj = tempfile.mkdtemp(prefix="castql-duckdb-")
    shutil.copytree(os.path.join(HERE, "seeds"), os.path.join(proj, "seeds"))
    with duckdb.connect(os.path.join(proj, "seeds", "files", "shop.duckdb")) as con:
        with open(os.path.join(HERE, "duckdb_seed.sql")) as f:
            con.execute(f.read())
    os.makedirs(os.path.join(proj, "queries"))
    pg = None
    if any("$PG" in q["sql"] for q in queries):
        pg_dir = tempfile.mkdtemp(prefix="castql-pg-")
        atexit.register(lambda: shutil.rmtree(pg_dir, ignore_errors=True))
        pg = start_postgres(pg_dir)
        if pg is None:
            skipped = [q["name"] for q in queries if "$PG" in q["sql"]]
            print(f"skipping {len(skipped)} PostgreSQL queries: initdb, pg_ctl or psql is not installed")
            queries = [q for q in queries if "$PG" not in q["sql"]]
    my = None
    if any("$MY" in q["sql"] for q in queries):
        my_dir = tempfile.mkdtemp(prefix="castql-my-")
        atexit.register(lambda: shutil.rmtree(my_dir, ignore_errors=True))
        my = start_mysql(my_dir)
        if my is None:
            skipped = [q["name"] for q in queries if "$MY" in q["sql"]]
            print(f"skipping {len(skipped)} MySQL queries: mariadb-install-db, mariadbd or mariadb is not installed")
            queries = [q for q in queries if "$MY" not in q["sql"]]

    # Remote sources: a local web server for http:// and (path-style) s3://.
    class Quiet(http.server.SimpleHTTPRequestHandler):
        def log_message(self, *a):
            pass

        def do_GET(self):
            # S3 ListObjectsV2 (`GET /bucket?list-type=2&prefix=...`), two
            # keys a page so that continuation tokens are used.
            url = urllib.parse.urlsplit(self.path)
            q = urllib.parse.parse_qs(url.query)
            if q.get("list-type") != ["2"]:
                return super().do_GET()
            bucket = urllib.parse.unquote(url.path.strip("/"))
            prefix = q.get("prefix", [""])[0]
            start = int(q.get("continuation-token", ["0"])[0])
            root = os.path.join(proj, bucket)
            keys = sorted(
                os.path.relpath(os.path.join(d, f), root).replace(os.sep, "/")
                for d, _, fs in os.walk(root)
                for f in fs
            )
            keys = [k for k in keys if k.startswith(prefix)]
            page = keys[start : start + 2]
            more = start + 2 < len(keys)
            enc = q.get("encoding-type") == ["url"]
            xml = ['<?xml version="1.0" encoding="UTF-8"?>',
                   '<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">',
                   f"<Name>{bucket}</Name><Prefix>{prefix}</Prefix><KeyCount>{len(page)}</KeyCount>",
                   f"<MaxKeys>2</MaxKeys><IsTruncated>{'true' if more else 'false'}</IsTruncated>"]
            if more:
                xml.append(f"<NextContinuationToken>{start + 2}</NextContinuationToken>")
            for k in page:
                size = os.path.getsize(os.path.join(root, k))
                name = urllib.parse.quote(k, safe="/") if enc else k.replace("&", "&amp;").replace("<", "&lt;")
                xml.append(f"<Contents><Key>{name}</Key><LastModified>2024-01-01T00:00:00.000Z</LastModified>"
                           f'<ETag>"0"</ETag><Size>{size}</Size><StorageClass>STANDARD</StorageClass></Contents>')
            xml.append("</ListBucketResult>")
            body = "".join(xml).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/xml")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), functools.partial(Quiet, directory=proj))
    threading.Thread(target=server.serve_forever, daemon=True).start()
    host = f"127.0.0.1:{server.server_address[1]}"
    env = {k: v for k, v in os.environ.items() if not k.startswith("AWS_")}
    env["AWS_ENDPOINT_URL"] = f"http://{host}"
    env.update(libduckdb_env())
    for q in queries:
        q["sql"] = q["sql"].replace("$HTTP", f"http://{host}")
        if pg:
            q["sql"] = q["sql"].replace("$PG", pg)
        if my:
            q["sql"] = q["sql"].replace("$MY", my)
        with open(os.path.join(proj, "queries", q["name"] + ".sql"), "w") as f:
            sql = q["sql"]
            # Query files are Jinja templates (as in dbt): keep SQL that
            # looks like Jinja as it is.
            if any(m in sql for m in ("{{", "{%", "{#")):
                sql = "{% raw %}" + sql + "{% endraw %}"
            f.write(sql + "\n")

    run = subprocess.run([args.castql, "run", "--portable", "-p", proj], capture_output=True, text=True, env=env)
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
        sys.exit(f"castql failed:\n{run.stdout}\n{run.stderr}")

    os.chdir(proj)  # relative CSV paths resolve against the project root
    db = duckdb.connect()
    db.execute(
        f"SET s3_endpoint='{host}'; SET s3_use_ssl=false; SET s3_url_style='path'; "
        "SET s3_region='us-east-1'; SET s3_access_key_id=''; SET s3_secret_access_key=''"
    )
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

    attached = set()
    counts = {"PASS": 0, "FAIL": 0, "UNSUPPORTED": 0, "ERROR-MISMATCH": 0, "XFAIL": 0, "XPASS": 0}
    for q in queries:
        name, sql, flags = q["name"], q["sql"], q["flags"]
        types = []
        try:
            attach, script, sql = split_attach(sql)
            for a in attach:
                if a not in attached:
                    db.execute(a)
                    attached.add(a)
            for s in script:
                db.execute(s)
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
            # Queries that other queries read are written as Parquet; reading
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
                status, detail = "ERROR-MISMATCH", f"DuckDB: {duck_err}; castql succeeded"
            else:
                status, detail = "ERROR-MISMATCH", f"expected an error; castql: {ours_err}"
        elif ours_err and ours_err[1].startswith("queries/"):
            status, detail = "UNSUPPORTED", ours_err[1][:160]
        elif ours_err:
            status, detail = "ERROR-MISMATCH", f"castql failed at runtime: {ours_err[1][:160]}"
        else:
            same = ours == duck if "ordered" in flags else sorted(ours, key=sort_key) == sorted(duck, key=sort_key)
            status = "PASS" if same else "FAIL"
            detail = "" if same else f"\n      castql:   {ours[:8]}\n      duckdb: {duck[:8]}"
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
    server.shutdown()
    if args.keep:
        print(f"project kept at {proj}")
    else:
        os.chdir(REPO)
        shutil.rmtree(proj)
    sys.exit(1 if counts["FAIL"] else 0)


if __name__ == "__main__":
    main()
