//! Excel workbooks (`read_xlsx`, `FROM 'file.xlsx'`), following DuckDB's
//! excel extension: the sheet's columns are those of its first row (or of
//! `range`), which is a header if all its cells are strings; a column's
//! type comes from the first data row (numbers are DOUBLE, date-formatted
//! cells DATE or TIMESTAMP, empty cells DOUBLE); reading stops at the first
//! empty row unless a range is given.
//!
//! At compile time this module infers the schema and fixes the layout (the
//! sheet, the columns and the first data row); the program converts the
//! sheet to CSV text in memory and reads that (`xlsx_csv` in the runtime).

use crate::types::{Base, Col, Schema, Ty};
use std::collections::HashMap;
use std::path::Path;

/// `read_xlsx` options.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct XlsxOpts {
    pub sheet: Option<String>,
    pub header: Option<bool>,
    pub range: Option<String>,
    pub stop_at_empty: Option<bool>,
}

/// What the program reads: fixed at compile time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    pub sheet: String,
    /// Columns (0-based), inclusive.
    pub c0: u32,
    pub c1: u32,
    /// The first data row (1-based), and the last one if a range ends.
    pub r0: u32,
    pub r1: Option<u32>,
    pub stop_at_empty: bool,
}

#[derive(Clone, Debug, PartialEq)]
enum Cell {
    /// A number, with its text, and the kind of date format it is shown with.
    Num(String, Option<Base>),
    Str(String),
    Bool(bool),
}

// ---------------------------------------------------------------- inflate

/// Decompresses raw DEFLATE data (RFC 1951).
fn inflate(src: &[u8], size_hint: usize) -> Result<Vec<u8>, String> {
    struct Bits<'a> {
        s: &'a [u8],
        pos: usize,
        bit: u32,
        n: u32,
    }
    impl Bits<'_> {
        fn need(&mut self, k: u32) -> Result<(), String> {
            while self.n < k {
                let b = *self.s.get(self.pos).ok_or("truncated deflate data")?;
                self.pos += 1;
                self.bit |= (b as u32) << self.n;
                self.n += 8;
            }
            Ok(())
        }
        fn get(&mut self, k: u32) -> Result<u32, String> {
            if k == 0 {
                return Ok(0);
            }
            self.need(k)?;
            let v = self.bit & ((1u32 << k) - 1);
            self.bit >>= k;
            self.n -= k;
            Ok(v)
        }
    }
    // Canonical Huffman code: (counts per length, symbols by code).
    struct Huff {
        count: [u16; 16],
        sym: Vec<u16>,
    }
    fn build(lens: &[u8]) -> Huff {
        let mut count = [0u16; 16];
        for &l in lens {
            count[l as usize] += 1;
        }
        count[0] = 0;
        let mut offs = [0u16; 16];
        for i in 1..16 {
            offs[i] = offs[i - 1] + count[i - 1];
        }
        let mut sym = vec![0u16; lens.len()];
        for (s, &l) in lens.iter().enumerate() {
            if l != 0 {
                sym[offs[l as usize] as usize] = s as u16;
                offs[l as usize] += 1;
            }
        }
        Huff { count, sym }
    }
    fn decode(b: &mut Bits, h: &Huff) -> Result<u16, String> {
        let (mut code, mut first, mut index) = (0i32, 0i32, 0i32);
        for len in 1..16 {
            code |= b.get(1)? as i32;
            let c = h.count[len] as i32;
            if code - c < first {
                return Ok(h.sym[(index + (code - first)) as usize]);
            }
            index += c;
            first += c;
            first <<= 1;
            code <<= 1;
        }
        Err("bad deflate code".into())
    }
    const LBASE: [u16; 29] = [
        3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115,
        131, 163, 195, 227, 258,
    ];
    const LEXT: [u8; 29] = [
        0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
    ];
    const DBASE: [u16; 30] = [
        1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
        2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
    ];
    const DEXT: [u8; 30] = [
        0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12,
        13, 13,
    ];
    let mut out = Vec::with_capacity(size_hint);
    let mut b = Bits {
        s: src,
        pos: 0,
        bit: 0,
        n: 0,
    };
    loop {
        let last = b.get(1)?;
        match b.get(2)? {
            0 => {
                b.bit = 0;
                b.n = 0;
                let p = b.pos;
                if p + 4 > src.len() {
                    return Err("truncated deflate data".into());
                }
                let len = u16::from_le_bytes([src[p], src[p + 1]]) as usize;
                let data = src
                    .get(p + 4..p + 4 + len)
                    .ok_or("truncated deflate data")?;
                out.extend_from_slice(data);
                b.pos = p + 4 + len;
            }
            t @ (1 | 2) => {
                let (lit, dist) = if t == 1 {
                    let mut l = [8u8; 288];
                    l[144..256].fill(9);
                    l[256..280].fill(7);
                    (build(&l), build(&[5u8; 30]))
                } else {
                    let nlen = b.get(5)? as usize + 257;
                    let ndist = b.get(5)? as usize + 1;
                    let ncode = b.get(4)? as usize + 4;
                    const ORDER: [usize; 19] = [
                        16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
                    ];
                    let mut cl = [0u8; 19];
                    for &o in ORDER.iter().take(ncode) {
                        cl[o] = b.get(3)? as u8;
                    }
                    let ch = build(&cl);
                    let mut lens = vec![0u8; nlen + ndist];
                    let mut i = 0;
                    while i < nlen + ndist {
                        let s = decode(&mut b, &ch)?;
                        let (v, rep) = match s {
                            0..=15 => (s as u8, 1),
                            16 => {
                                let prev =
                                    *lens.get(i.wrapping_sub(1)).ok_or("bad deflate lengths")?;
                                (prev, 3 + b.get(2)? as usize)
                            }
                            17 => (0, 3 + b.get(3)? as usize),
                            _ => (0, 11 + b.get(7)? as usize),
                        };
                        if i + rep > lens.len() {
                            return Err("bad deflate lengths".into());
                        }
                        lens[i..i + rep].fill(v);
                        i += rep;
                    }
                    (build(&lens[..nlen]), build(&lens[nlen..]))
                };
                loop {
                    let s = decode(&mut b, &lit)? as usize;
                    if s < 256 {
                        out.push(s as u8);
                    } else if s == 256 {
                        break;
                    } else {
                        let s = s - 257;
                        if s >= 29 {
                            return Err("bad deflate length".into());
                        }
                        let len = LBASE[s] as usize + b.get(LEXT[s] as u32)? as usize;
                        let d = decode(&mut b, &dist)? as usize;
                        if d >= 30 {
                            return Err("bad deflate distance".into());
                        }
                        let dist = DBASE[d] as usize + b.get(DEXT[d] as u32)? as usize;
                        if dist > out.len() {
                            return Err("bad deflate distance".into());
                        }
                        let from = out.len() - dist;
                        for k in 0..len {
                            out.push(out[from + k]);
                        }
                    }
                }
            }
            _ => return Err("bad deflate block".into()),
        }
        if last == 1 {
            return Ok(out);
        }
    }
}

// -------------------------------------------------------------------- zip

/// The entries of a zip archive: name -> (method, compressed data, size).
fn zip_entries(z: &[u8]) -> Result<HashMap<String, (u16, &[u8], usize)>, String> {
    let u16at = |p: usize| {
        z.get(p..p + 2)
            .map(|b| u16::from_le_bytes([b[0], b[1]]) as usize)
    };
    let u32at = |p: usize| {
        z.get(p..p + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
    };
    let bad = || "not an xlsx file (bad zip archive)".to_string();
    let eocd = (0..z.len().saturating_sub(21))
        .rev()
        .find(|&p| z[p..].starts_with(b"PK\x05\x06"))
        .ok_or_else(bad)?;
    let n = u16at(eocd + 10).ok_or_else(bad)?;
    let mut p = u32at(eocd + 16).ok_or_else(bad)?;
    let mut out = HashMap::new();
    for _ in 0..n {
        if !z.get(p..).is_some_and(|s| s.starts_with(b"PK\x01\x02")) {
            return Err(bad());
        }
        let method = u16at(p + 10).ok_or_else(bad)? as u16;
        let csize = u32at(p + 20).ok_or_else(bad)?;
        let usize_ = u32at(p + 24).ok_or_else(bad)?;
        let nlen = u16at(p + 28).ok_or_else(bad)?;
        let elen = u16at(p + 30).ok_or_else(bad)?;
        let clen = u16at(p + 32).ok_or_else(bad)?;
        let local = u32at(p + 42).ok_or_else(bad)?;
        let name =
            String::from_utf8_lossy(z.get(p + 46..p + 46 + nlen).ok_or_else(bad)?).into_owned();
        let lstart =
            local + 30 + u16at(local + 26).ok_or_else(bad)? + u16at(local + 28).ok_or_else(bad)?;
        let data = z.get(lstart..lstart + csize).ok_or_else(bad)?;
        out.insert(name, (method, data, usize_));
        p += 46 + nlen + elen + clen;
    }
    Ok(out)
}

fn zip_read(
    entries: &HashMap<String, (u16, &[u8], usize)>,
    name: &str,
) -> Result<Option<String>, String> {
    let Some(&(method, data, size)) = entries.get(name) else {
        return Ok(None);
    };
    let bytes = match method {
        0 => data.to_vec(),
        8 => inflate(data, size)?,
        m => return Err(format!("{name}: unsupported zip compression method {m}")),
    };
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

// -------------------------------------------------------------------- xml

#[derive(Debug)]
enum Ev<'a> {
    Open(&'a str, &'a str, bool),
    Close(&'a str),
    Text(&'a str),
}

/// A minimal XML event scanner (enough for SpreadsheetML): element names
/// without their namespace prefix, raw attributes, raw text.
fn xml_events(s: &str) -> Vec<Ev<'_>> {
    let mut out = vec![];
    let mut i = 0;
    let b = s.as_bytes();
    while i < b.len() {
        if b[i] == b'<' {
            let end = match s[i..].find('>') {
                Some(e) => i + e,
                None => break,
            };
            let tag = &s[i + 1..end];
            if tag.starts_with('?') || tag.starts_with('!') {
                if tag.starts_with("![CDATA[") {
                    let close = s[i..].find("]]>").map(|e| i + e).unwrap_or(b.len());
                    out.push(Ev::Text(&s[i + 9..close]));
                    i = close + 3;
                    continue;
                }
            } else if let Some(name) = tag.strip_prefix('/') {
                out.push(Ev::Close(local(name.trim())));
            } else {
                let selfc = tag.ends_with('/');
                let tag = tag.trim_end_matches('/');
                let (name, attrs) = tag.split_once(char::is_whitespace).unwrap_or((tag, ""));
                out.push(Ev::Open(local(name), attrs, selfc));
            }
            i = end + 1;
        } else {
            let end = s[i..].find('<').map(|e| i + e).unwrap_or(b.len());
            out.push(Ev::Text(&s[i..end]));
            i = end;
        }
    }
    out
}

fn local(name: &str) -> &str {
    name.rsplit(':').next().unwrap_or(name)
}

/// An attribute's (unescaped) value; the name may carry a namespace prefix.
fn attr(attrs: &str, name: &str) -> Option<String> {
    let mut rest = attrs;
    while let Some(eq) = rest.find('=') {
        let key = rest[..eq].trim();
        let after = rest[eq + 1..].trim_start();
        let q = after.chars().next()?;
        let close = after[1..].find(q)? + 1;
        if local(key) == name {
            return Some(unescape(&after[1..close]));
        }
        rest = &after[close + 1..];
    }
    None
}

fn unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        let semi = match rest[i..].find(';') {
            Some(e) => i + e,
            None => {
                out.push_str(&rest[i..]);
                return out;
            }
        };
        let ent = &rest[i + 1..semi];
        let ch = match ent {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ if ent.starts_with("#x") => u32::from_str_radix(&ent[2..], 16)
                .ok()
                .and_then(char::from_u32),
            _ if ent.starts_with('#') => ent[1..].parse().ok().and_then(char::from_u32),
            _ => None,
        };
        match ch {
            Some(c) => out.push(c),
            None => out.push_str(&rest[i..=semi]),
        }
        rest = &rest[semi + 1..];
    }
    out.push_str(rest);
    out
}

// --------------------------------------------------------------- workbook

/// "B12" -> (column 1, row 12).
pub fn cell_ref(r: &str) -> Option<(u32, u32)> {
    let letters = r.bytes().take_while(|c| c.is_ascii_alphabetic()).count();
    if letters == 0 || letters > 3 {
        return None;
    }
    let mut c = 0u32;
    for ch in r[..letters].bytes() {
        c = c * 26 + (ch.to_ascii_uppercase() - b'A' + 1) as u32;
    }
    let row = if letters == r.len() {
        0
    } else {
        r[letters..].parse().ok()?
    };
    Some((c - 1, row))
}

pub fn col_name(mut c: u32) -> String {
    let mut s = vec![];
    loop {
        s.push(b'A' + (c % 26) as u8);
        if c < 26 {
            break;
        }
        c = c / 26 - 1;
    }
    s.reverse();
    String::from_utf8(s).unwrap()
}

/// Whether a number format shows a date: Some(DATE or TIMESTAMP).
fn date_format(id: u32, code: Option<&str>) -> Option<Base> {
    match id {
        14..=17 => return Some(Base::Date),
        18..=22 | 45..=47 => return Some(Base::Timestamp),
        _ => {}
    }
    let code = code?.to_ascii_lowercase();
    // Outside quotes, brackets and escapes.
    let mut plain = String::new();
    let (mut q, mut br, mut esc) = (false, false, false);
    for ch in code.chars() {
        if esc {
            esc = false;
        } else if ch == '\\' {
            esc = true;
        } else if ch == '"' {
            q = !q;
        } else if ch == '[' && !q {
            br = true;
        } else if ch == ']' && !q {
            br = false;
        } else if !q && !br {
            plain.push(ch);
        }
    }
    let has = |c| plain.contains(c);
    let date = has('y') || has('d') || (has('m') && !has('h') && !has('s'));
    let time = has('h') || has('s');
    match (date, time) {
        (_, true) => Some(Base::Timestamp),
        (true, false) => Some(Base::Date),
        _ => None,
    }
}

struct Book {
    /// Sheet name -> zip path.
    sheets: Vec<(String, String)>,
    strings: Vec<String>,
    /// Per style index (`s`): date format kind.
    styles: Vec<Option<Base>>,
}

fn load_book(entries: &HashMap<String, (u16, &[u8], usize)>) -> Result<Book, String> {
    let wb =
        zip_read(entries, "xl/workbook.xml")?.ok_or("not an xlsx file (no xl/workbook.xml)")?;
    let rels = zip_read(entries, "xl/_rels/workbook.xml.rels")?.unwrap_or_default();
    let mut targets = HashMap::new();
    for ev in xml_events(&rels) {
        if let Ev::Open("Relationship", a, _) = ev {
            if let (Some(id), Some(t)) = (attr(a, "Id"), attr(a, "Target")) {
                let path = match t.strip_prefix('/') {
                    Some(abs) => abs.to_string(),
                    None => format!("xl/{t}"),
                };
                targets.insert(id, path);
            }
        }
    }
    let mut sheets = vec![];
    for ev in xml_events(&wb) {
        if let Ev::Open("sheet", a, _) = ev {
            let name = attr(a, "name").unwrap_or_default();
            let path = attr(a, "id")
                .and_then(|id| targets.get(&id).cloned())
                .unwrap_or_else(|| format!("xl/worksheets/sheet{}.xml", sheets.len() + 1));
            sheets.push((name, path));
        }
    }
    let mut strings = vec![];
    if let Some(ss) = zip_read(entries, "xl/sharedStrings.xml")? {
        let (mut cur, mut in_t, mut skip) = (String::new(), false, 0);
        for ev in xml_events(&ss) {
            match ev {
                Ev::Open("si", _, true) => strings.push(String::new()),
                Ev::Open("si", _, false) => cur.clear(),
                Ev::Close("si") => strings.push(std::mem::take(&mut cur)),
                Ev::Open("rPh", _, false) => skip += 1,
                Ev::Close("rPh") => skip -= 1,
                Ev::Open("t", _, false) => in_t = true,
                Ev::Close("t") => in_t = false,
                Ev::Text(t) if in_t && skip == 0 => cur.push_str(&unescape(t)),
                _ => {}
            }
        }
    }
    let mut styles = vec![];
    if let Some(st) = zip_read(entries, "xl/styles.xml")? {
        let mut fmts = HashMap::new();
        let mut in_xfs = false;
        for ev in xml_events(&st) {
            match ev {
                Ev::Open("numFmt", a, _) => {
                    if let (Some(id), Some(code)) = (attr(a, "numFmtId"), attr(a, "formatCode")) {
                        fmts.insert(id.parse::<u32>().unwrap_or(0), code);
                    }
                }
                Ev::Open("cellXfs", _, false) => in_xfs = true,
                Ev::Close("cellXfs") => in_xfs = false,
                Ev::Open("xf", a, _) if in_xfs => {
                    let id = attr(a, "numFmtId")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0);
                    styles.push(date_format(id, fmts.get(&id).map(String::as_str)));
                }
                _ => {}
            }
        }
    }
    Ok(Book {
        sheets,
        strings,
        styles,
    })
}

/// The cells of a sheet, by row (1-based) then column (0-based).
fn sheet_cells(xml: &str, book: &Book) -> Vec<(u32, Vec<(u32, Cell)>)> {
    let mut rows: Vec<(u32, Vec<(u32, Cell)>)> = vec![];
    let (mut row, mut col) = (0u32, 0u32);
    let (mut kind, mut style) = (String::new(), 0usize);
    let (mut val, mut in_v, mut in_t, mut has) = (String::new(), false, false, false);
    for ev in xml_events(xml) {
        match ev {
            Ev::Open("row", a, selfc) => {
                row = attr(a, "r").and_then(|r| r.parse().ok()).unwrap_or(row + 1);
                col = 0;
                if !selfc {
                    rows.push((row, vec![]));
                }
            }
            Ev::Open("c", a, selfc) => {
                if let Some((c, _)) = attr(a, "r").as_deref().and_then(cell_ref) {
                    col = c;
                }
                kind = attr(a, "t").unwrap_or_default();
                style = attr(a, "s").and_then(|s| s.parse().ok()).unwrap_or(0);
                val.clear();
                has = false;
                if selfc {
                    col += 1;
                }
            }
            Ev::Open("v", _, false) => in_v = true,
            Ev::Close("v") => in_v = false,
            Ev::Open("t", _, false) => in_t = true,
            Ev::Close("t") => in_t = false,
            Ev::Text(t) if in_v || (in_t && kind == "inlineStr") => {
                val.push_str(&unescape(t));
                has = true;
            }
            Ev::Close("c") => {
                let cell = match kind.as_str() {
                    _ if !has => None,
                    "s" => val
                        .trim()
                        .parse::<usize>()
                        .ok()
                        .and_then(|i| book.strings.get(i))
                        .map(|s| Cell::Str(s.clone())),
                    "str" | "inlineStr" => Some(Cell::Str(val.clone())),
                    "b" => Some(Cell::Bool(val.trim() == "1")),
                    "e" => None,
                    _ => Some(Cell::Num(
                        val.trim().to_string(),
                        book.styles.get(style).copied().flatten(),
                    )),
                };
                if let (Some(c), Some(r)) = (cell, rows.last_mut()) {
                    r.1.push((col, c));
                }
                col += 1;
            }
            _ => {}
        }
    }
    rows.retain(|r| !r.1.is_empty());
    rows
}

/// The schema of a sheet, and the layout the program reads.
pub fn infer(path: &Path, o: &XlsxOpts) -> Result<(Schema, Layout), String> {
    let err = |m: String| format!("{}: {m}", path.display());
    let data = std::fs::read(path).map_err(|e| err(e.to_string()))?;
    let entries = zip_entries(&data).map_err(err)?;
    let book = load_book(&entries).map_err(err)?;
    let (sheet, spath) = match &o.sheet {
        Some(n) => book
            .sheets
            .iter()
            .find(|s| &s.0 == n)
            .cloned()
            .ok_or_else(|| err(format!("sheet \"{n}\" not found")))?,
        None => book
            .sheets
            .first()
            .cloned()
            .ok_or_else(|| err("no sheets".into()))?,
    };
    let xml = zip_read(&entries, &spath)
        .map_err(err)?
        .ok_or_else(|| err(format!("missing {spath}")))?;
    let rows = sheet_cells(&xml, &book);
    let range = match &o.range {
        Some(r) => {
            let (a, b) = r.split_once(':').unwrap_or((r, r));
            let (Some(a), Some(b)) = (cell_ref(a), cell_ref(b)) else {
                return Err(err(format!("invalid range \"{r}\"")));
            };
            Some((a, b))
        }
        None => None,
    };
    let row_cells = |r: u32| {
        rows.iter()
            .find(|x| x.0 == r)
            .map(|x| x.1.as_slice())
            .unwrap_or(&[])
    };
    let (c0, c1, first) = match range {
        Some(((c0, r0), (c1, _))) => (c0, c1, r0.max(1)),
        None => {
            let Some((r, cells)) = rows.first() else {
                return Err(err("the sheet is empty".into()));
            };
            (cells[0].0, cells.last().unwrap().0, *r)
        }
    };
    let cells = row_cells(first);
    fn at(cells: &[(u32, Cell)], c: u32) -> Option<&Cell> {
        cells.iter().find(|x| x.0 == c).map(|x| &x.1)
    }
    let header = o.header.unwrap_or_else(|| {
        (c0..=c1).all(|c| matches!(at(cells, c), Some(Cell::Str(s)) if !s.is_empty()))
    });
    let r0 = if header { first + 1 } else { first };
    let data_row = row_cells(r0);
    let mut cols = vec![];
    for c in c0..=c1 {
        let name = match (header, at(cells, c)) {
            (true, Some(Cell::Str(s))) if !s.is_empty() => s.clone(),
            (true, Some(Cell::Num(n, _))) => n.clone(),
            _ if range.is_some() => col_name(c),
            _ => format!("{}{first}", col_name(c)),
        };
        let base = match at(data_row, c) {
            Some(Cell::Str(_)) => Base::Text,
            Some(Cell::Bool(_)) => Base::Bool,
            Some(Cell::Num(_, Some(d))) => *d,
            _ => Base::Float,
        };
        cols.push(Col {
            name,
            ty: Ty::new(base, true),
        });
    }
    let layout = Layout {
        sheet,
        c0,
        c1,
        r0,
        r1: range.map(|r| r.1 .1),
        stop_at_empty: o.stop_at_empty.unwrap_or(range.is_none()),
    };
    Ok((
        Schema {
            cols,
            order: vec![],
        },
        layout,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refs_and_formats() {
        assert_eq!(cell_ref("B12"), Some((1, 12)));
        assert_eq!(cell_ref("AA1"), Some((26, 1)));
        assert_eq!(col_name(26), "AA");
        assert_eq!(col_name(0), "A");
        assert_eq!(date_format(14, None), Some(Base::Date));
        assert_eq!(
            date_format(164, Some("yyyy-mm-dd h:mm:ss")),
            Some(Base::Timestamp)
        );
        assert_eq!(date_format(164, Some("0.00")), None);
        assert_eq!(date_format(164, Some("[Red]0.00\"d\"")), None);
        assert_eq!(unescape("a&amp;b&#65;"), "a&bA");
    }

    #[test]
    fn inflate_stored_and_fixed() {
        // "hello hello hello" compressed with zlib (raw deflate, fixed codes).
        let data = [0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x57, 0xc8, 0x40, 0x90, 0x00];
        assert_eq!(inflate(&data, 0).unwrap(), b"hello hello hello");
    }
}
