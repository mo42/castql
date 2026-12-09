//! Parquet schemas at compile time: reads a file's footer (Thrift compact
//! protocol) and maps its columns to sqlc types. The runtime's reader (in
//! `runtime/sqlc_io.cpp`) applies the same mapping when decoding values.

use crate::types::{Base, Col, IntW, Schema, Ty};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// One element of the flattened schema.
#[derive(Default, Debug)]
struct Element {
    name: String,
    phys: Option<i32>,
    type_len: i32,
    rep: i32,
    children: i32,
    conv: Option<i32>,
    scale: i32,
    precision: i32,
    /// The LogicalType union's field id and its parameters.
    logical: i16,
    unit: i16,
    bits: i8,
    signed: bool,
    /// TIMESTAMP's isAdjustedToUTC (TIMESTAMP WITH TIME ZONE).
    utc: bool,
}

struct In<'a> {
    b: &'a [u8],
    p: usize,
}

type R<T> = Result<T, String>;

impl<'a> In<'a> {
    fn byte(&mut self) -> R<u8> {
        let v = *self.b.get(self.p).ok_or("corrupt metadata")?;
        self.p += 1;
        Ok(v)
    }
    fn varint(&mut self) -> R<u64> {
        let mut v = 0u64;
        for s in (0..64).step_by(7) {
            let b = self.byte()?;
            v |= u64::from(b & 0x7f) << s;
            if b & 0x80 == 0 {
                return Ok(v);
            }
        }
        Err("corrupt metadata".into())
    }
    fn zz(&mut self) -> R<i64> {
        let v = self.varint()?;
        Ok((v >> 1) as i64 ^ -((v & 1) as i64))
    }
    fn i32(&mut self) -> R<i32> {
        Ok(self.zz()? as i32)
    }
    fn bin(&mut self) -> R<&'a [u8]> {
        let n = self.varint()? as usize;
        if n > self.b.len() - self.p {
            return Err("corrupt metadata".into());
        }
        let s = &self.b[self.p..self.p + n];
        self.p += n;
        Ok(s)
    }
    fn string(&mut self) -> R<String> {
        Ok(String::from_utf8_lossy(self.bin()?).into_owned())
    }
    fn list(&mut self) -> R<(u8, usize)> {
        let b = self.byte()?;
        let mut n = (b >> 4) as usize;
        if n == 15 {
            n = self.varint()? as usize;
        }
        if n > self.b.len() - self.p {
            return Err("corrupt metadata".into());
        }
        Ok((b & 15, n))
    }
    fn skip(&mut self, t: u8, depth: u32) -> R<()> {
        if depth > 64 {
            return Err("corrupt metadata".into());
        }
        match t {
            1 | 2 => {}
            3 => {
                self.byte()?;
            }
            4..=6 => {
                self.varint()?;
            }
            7 => {
                if self.b.len() - self.p < 8 {
                    return Err("corrupt metadata".into());
                }
                self.p += 8;
            }
            8 => {
                self.bin()?;
            }
            9 | 10 => {
                let (et, n) = self.list()?;
                for _ in 0..n {
                    self.elem(et, depth + 1)?;
                }
            }
            11 => {
                let n = self.varint()?;
                if n > 0 {
                    let kv = self.byte()?;
                    for _ in 0..n {
                        self.elem(kv >> 4, depth + 1)?;
                        self.elem(kv & 15, depth + 1)?;
                    }
                }
            }
            12 => self.each(&mut |_, _, _| Ok(false))?,
            _ => return Err("corrupt metadata".into()),
        }
        Ok(())
    }
    fn elem(&mut self, t: u8, depth: u32) -> R<()> {
        if t == 1 || t == 2 {
            self.byte().map(|_| ())
        } else {
            self.skip(t, depth)
        }
    }
    /// Calls `f(self, id, type)` for each field of a struct; `f` returns
    /// whether it read the value (otherwise it is skipped).
    fn each(&mut self, f: &mut dyn FnMut(&mut Self, i16, u8) -> R<bool>) -> R<()> {
        let mut id: i16 = 0;
        loop {
            let b = self.byte()?;
            if b == 0 {
                return Ok(());
            }
            let t = b & 15;
            let d = (b >> 4) as i16;
            id = if d != 0 {
                id.wrapping_add(d)
            } else {
                self.zz()? as i16
            };
            if !f(self, id, t)? {
                self.skip(t, 1)?;
            }
        }
    }
}

fn element(r: &mut In) -> R<Element> {
    let mut e = Element {
        unit: 2,
        signed: true,
        ..Default::default()
    };
    r.each(&mut |r, id, _| {
        match id {
            1 => e.phys = Some(r.i32()?),
            2 => e.type_len = r.i32()?,
            3 => e.rep = r.i32()?,
            4 => e.name = r.string()?,
            5 => e.children = r.i32()?,
            6 => e.conv = Some(r.i32()?),
            7 => e.scale = r.i32()?,
            8 => e.precision = r.i32()?,
            10 => r.each(&mut |r, lid, lt| {
                e.logical = lid;
                if lt != 12 {
                    return Ok(false);
                }
                r.each(&mut |r, fid, ft| {
                    match (lid, fid) {
                        (5, 1) => e.scale = r.i32()?,
                        (5, 2) => e.precision = r.i32()?,
                        (7 | 8, 2) => r.each(&mut |r, uid, ut| {
                            e.unit = uid;
                            r.skip(ut, 1)?;
                            Ok(true)
                        })?,
                        (10, 1) => e.bits = r.byte()? as i8,
                        (8, 1) => e.utc = ft == 1,
                        (10, 2) => e.signed = ft == 1,
                        _ => return Ok(false),
                    }
                    Ok(true)
                })?;
                Ok(true)
            })?,
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    Ok(e)
}

struct Footer {
    schema: Vec<Element>,
    /// Per row group, per leaf: the null count, if recorded.
    null_counts: Vec<Vec<Option<i64>>>,
    /// Columns sqlc wrote as (months, days, micros) intervals.
    interval_cols: Vec<String>,
}

fn footer(b: &[u8]) -> R<Footer> {
    let mut r = In { b, p: 0 };
    let mut f = Footer {
        schema: vec![],
        null_counts: vec![],
        interval_cols: vec![],
    };
    r.each(&mut |r, id, _| {
        match id {
            2 => {
                let (_, n) = r.list()?;
                for _ in 0..n {
                    f.schema.push(element(r)?);
                }
            }
            4 => {
                let (_, n) = r.list()?;
                for _ in 0..n {
                    let mut counts = vec![];
                    r.each(&mut |r, gid, _| {
                        if gid != 1 {
                            return Ok(false);
                        }
                        let (_, nc) = r.list()?;
                        for _ in 0..nc {
                            let mut nulls = None;
                            r.each(&mut |r, cid, _| {
                                if cid != 3 {
                                    return Ok(false);
                                }
                                r.each(&mut |r, mid, _| {
                                    if mid != 12 {
                                        return Ok(false);
                                    }
                                    r.each(&mut |r, sid, _| {
                                        if sid != 3 {
                                            return Ok(false);
                                        }
                                        nulls = Some(r.zz()?);
                                        Ok(true)
                                    })?;
                                    Ok(true)
                                })?;
                                Ok(true)
                            })?;
                            counts.push(nulls);
                        }
                        Ok(true)
                    })?;
                    f.null_counts.push(counts);
                }
            }
            5 => {
                let (_, n) = r.list()?;
                for _ in 0..n {
                    let (mut k, mut v) = (String::new(), String::new());
                    r.each(&mut |r, kid, _| {
                        match kid {
                            1 => k = r.string()?,
                            2 => v = r.string()?,
                            _ => return Ok(false),
                        }
                        Ok(true)
                    })?;
                    if k == "sqlc:interval_columns" {
                        f.interval_cols = v.split('\n').map(String::from).collect();
                    }
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    Ok(f)
}

/// The sqlc type of a (flat) column.
fn base(e: &Element, interval: bool) -> R<Base> {
    let decimal = e.logical == 5 || e.conv == Some(5);
    if decimal {
        if !(1..=38).contains(&e.precision) || e.scale < 0 || e.scale > e.precision {
            return Err(format!(
                "DECIMAL({}, {}) is not supported (precision 1 to 38)",
                e.precision, e.scale
            ));
        }
        return Ok(Base::Decimal(e.precision as u8, e.scale as u8));
    }
    let unsigned = (e.logical == 10 && !e.signed) || matches!(e.conv, Some(11..=14));
    Ok(match e.phys {
        Some(0) => Base::Bool,
        Some(1) => {
            if e.logical == 6 || e.conv == Some(6) {
                Base::Date
            } else if e.logical == 7 || e.conv == Some(7) {
                Base::Time
            } else {
                let bits = match (e.logical, e.conv) {
                    (10, _) => e.bits,
                    (_, Some(11 | 15)) => 8,
                    (_, Some(12 | 16)) => 16,
                    _ => 32,
                };
                Base::Int(match (bits, unsigned) {
                    (8, false) => IntW::I8,
                    (16, false) => IntW::I16,
                    (8, true) => IntW::U8,
                    (16, true) => IntW::U16,
                    (_, true) => IntW::U32,
                    _ => IntW::I32,
                })
            }
        }
        Some(2) => {
            if e.logical == 8 && e.utc {
                Base::TimestampTz
            } else if e.logical == 8 || matches!(e.conv, Some(9 | 10)) {
                Base::Timestamp
            } else if e.logical == 7 || e.conv == Some(8) {
                Base::Time
            } else if unsigned {
                Base::Int(IntW::U64)
            } else {
                Base::Int(IntW::I64)
            }
        }
        Some(3) => Base::Timestamp,
        Some(4 | 5) => Base::Float,
        Some(6) => Base::Text,
        Some(7) => {
            if e.conv == Some(21) && e.type_len == 12 || interval && e.type_len == 16 {
                Base::Interval
            } else if e.logical == 15 {
                return Err("FLOAT16 is not supported".into());
            } else {
                Base::Text // UUID (formatted) or raw bytes
            }
        }
        _ => return Err("unknown physical type".into()),
    })
}

/// The schema of a Parquet file, from its footer.
pub fn infer_schema(path: &Path) -> Result<Schema, String> {
    let err = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
    let mut f = std::fs::File::open(path).map_err(|e| err(&e))?;
    let len = f.metadata().map_err(|e| err(&e))?.len();
    let bad = || err(&"not a Parquet file");
    if len < 12 {
        return Err(bad());
    }
    let mut tail = [0u8; 8];
    f.seek(SeekFrom::End(-8)).map_err(|e| err(&e))?;
    f.read_exact(&mut tail).map_err(|e| err(&e))?;
    if &tail[4..] == b"PARE" {
        return Err(err(&"encrypted Parquet files are not supported"));
    }
    if &tail[4..] != b"PAR1" {
        return Err(bad());
    }
    let flen = u64::from(u32::from_le_bytes(tail[..4].try_into().unwrap()));
    if flen > len - 12 {
        return Err(bad());
    }
    let mut buf = vec![0u8; flen as usize];
    f.seek(SeekFrom::End(-8 - flen as i64))
        .map_err(|e| err(&e))?;
    f.read_exact(&mut buf).map_err(|e| err(&e))?;
    let ft = footer(&buf).map_err(|e| err(&format!("invalid Parquet file ({e})")))?;
    if ft.schema.is_empty() {
        return Err(bad());
    }
    // Top-level columns: walk the flattened tree, counting leaves.
    let mut cols = vec![];
    let mut pos = 1;
    let mut leaf = 0;
    fn leaves(s: &[Element], pos: &mut usize) -> R<usize> {
        let e = s.get(*pos).ok_or("truncated schema")?;
        *pos += 1;
        if e.children == 0 {
            return Ok(1);
        }
        let mut n = 0;
        for _ in 0..e.children {
            n += leaves(s, pos)?;
        }
        Ok(n)
    }
    for _ in 0..ft.schema[0].children {
        let start = pos;
        let n = leaves(&ft.schema, &mut pos).map_err(|e| err(&e))?;
        let e = &ft.schema[start];
        if e.children > 0 || e.rep == 2 {
            return Err(err(&format!(
                "column `{}` is nested (LIST, STRUCT or MAP), which is not supported yet",
                e.name
            )));
        }
        let b = base(e, ft.interval_cols.contains(&e.name))
            .map_err(|m| err(&format!("column `{}`: {m}", e.name)))?;
        // OPTIONAL, unless every row group records zero NULLs.
        let nullable = e.rep == 1
            && (ft.null_counts.is_empty()
                || ft
                    .null_counts
                    .iter()
                    .any(|g| g.get(leaf).copied().flatten() != Some(0)));
        cols.push(Col {
            name: e.name.clone(),
            ty: Ty::new(b, nullable),
        });
        leaf += n;
    }
    Ok(Schema {
        cols,
        order: vec![],
    })
}
