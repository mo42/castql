#!/usr/bin/env python3
"""Generates the Unicode case mapping tables of runtime/castql_runtime.cpp
from DuckDB itself, so that upper() / lower() match it exactly.

    pip install duckdb
    python3 tests/duckdb/tools/gen_case_tables.py > /tmp/tables.inc

The output replaces the block between the `BEGIN/END CASE TABLES` markers.
"""
import duckdb

db = duckdb.connect()
cps = [c for c in range(1, 0x110000) if not 0xD800 <= c <= 0xDFFF]
db.execute("CREATE TABLE cp AS SELECT unnest($1) AS c", [cps])
for fn in ("upper", "lower"):
    rows = db.execute(f"SELECT c, unicode({fn}(chr(c))) AS m, length({fn}(chr(c))) AS n FROM cp WHERE {fn}(chr(c)) <> chr(c) ORDER BY c").fetchall()
    assert all(n == 1 for _, _, n in rows), f"{fn}: multi-character mapping"
    print(f"// {fn}(): {len(rows)} code points, sorted by source")
    print(f"static const uint32_t CASE_{fn.upper()}[][2] = {{")
    line = ""
    for c, m, _ in rows:
        item = f"{{0x{c:X}, 0x{m:X}}}, "
        if len(line) + len(item) > 96:
            print("    " + line.rstrip())
            line = ""
        line += item
    print("    " + line.rstrip())
    print("};")
