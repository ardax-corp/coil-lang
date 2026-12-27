//! Reading the runner module and merging compiled functions into it.
//!
//! The runner is a `coil-embed` built for `wasm32-wasip1`. Merging keeps
//! every section and index it has and appends: function types, functions
//! (after its own, so no index moves), entries in its function table (which
//! grows to hold them), and one global, the call-depth budget.

use std::collections::HashMap;
use std::ops::Range;

use crate::enc::{self, uleb};

const MAGIC: &[u8; 8] = b"\0asm\x01\0\0\0";
const SEC_TYPE: u8 = 1;
const SEC_IMPORT: u8 = 2;
const SEC_FUNCTION: u8 = 3;
const SEC_TABLE: u8 = 4;
const SEC_MEMORY: u8 = 5;
const SEC_GLOBAL: u8 = 6;
const SEC_EXPORT: u8 = 7;
const SEC_START: u8 = 8;
const SEC_ELEMENT: u8 = 9;
const SEC_CODE: u8 = 10;
const SEC_DATA: u8 = 11;
const SEC_DATA_COUNT: u8 = 12;

/// A function type: parameter and result value types.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct FuncType {
    pub params: Vec<u8>,
    pub results: Vec<u8>,
}

pub struct Runner<'a> {
    bytes: &'a [u8],
    sections: Vec<(u8, Range<usize>)>,
    pub types: Vec<FuncType>,
    /// Each function's type index, imports first.
    pub func_types: Vec<u32>,
    pub n_func_imports: u32,
    pub n_globals: u32,
    /// Exported functions and globals by name: (kind, index).
    pub exports: HashMap<String, (u8, u32)>,
    /// Imported functions: module, name and index.
    pub imports: Vec<(String, String, u32)>,
    /// Each global's `i32.const` initial value, where it has one.
    pub global_i32: Vec<Option<i32>>,
    pub table: (u64, Option<u64>),
    /// The memory's initial size in pages: packaging puts the code table
    /// there (`crate::code_table`).
    pub memory_pages: u64,
}

/// What [`Runner::absorb`] adds: each function's type is an index of
/// `types`, every other index one of the module made.
pub struct Absorb<'a> {
    pub types: &'a [FuncType],
    pub funcs: &'a [(u32, Vec<u8>)],
    pub table: &'a [u32],
    pub globals: &'a [i32],
    pub exports: &'a [(String, u32)],
    pub data: &'a [(u32, &'a [u8])],
    /// The data goes in passive segments, which the module's own code copies
    /// to their places once: in a memory its threads share.
    pub passive: bool,
    pub pages: u64,
}

pub struct Reader<'a> {
    pub b: &'a [u8],
    pub at: usize,
}

impl Reader<'_> {
    pub fn byte(&mut self) -> Result<u8, String> {
        let b = *self.b.get(self.at).ok_or("truncated module")?;
        self.at += 1;
        Ok(b)
    }

    pub fn u(&mut self) -> Result<u64, String> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let b = self.byte()?;
            v |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return Ok(v);
            }
        }
        Err("bad LEB128".to_string())
    }

    pub fn u32(&mut self) -> Result<u32, String> {
        u32::try_from(self.u()?).map_err(|_| "bad LEB128".to_string())
    }

    pub fn s(&mut self) -> Result<i64, String> {
        let mut v = 0i64;
        let mut shift = 0;
        loop {
            let b = self.byte()?;
            v |= i64::from(b & 0x7f) << shift;
            shift += 7;
            if b & 0x80 == 0 {
                if shift < 64 && b & 0x40 != 0 {
                    v |= -1 << shift;
                }
                return Ok(v);
            }
            if shift >= 64 {
                return Err("bad LEB128".to_string());
            }
        }
    }

    fn name(&mut self) -> Result<String, String> {
        let n = self.u()? as usize;
        let s = self.b.get(self.at..self.at + n).ok_or("truncated module")?;
        self.at += n;
        Ok(String::from_utf8_lossy(s).into_owned())
    }

    fn limits(&mut self) -> Result<(u64, Option<u64>), String> {
        let flags = self.byte()?;
        let min = self.u()?;
        let max = if flags & 1 != 0 { Some(self.u()?) } else { None };
        Ok((min, max))
    }

    /// A constant expression, up to and with its `end`: its `i32.const`
    /// value when that is all it is.
    fn const_expr(&mut self) -> Result<Option<i32>, String> {
        let op = self.byte()?;
        let v = match op {
            0x41 => Some(self.s()? as i32),
            0x42 => {
                self.s()?;
                None
            }
            0x43 => {
                self.at += 4;
                None
            }
            0x44 => {
                self.at += 8;
                None
            }
            0x23 | 0xd2 => {
                self.u()?;
                None
            }
            0xd0 => {
                self.byte()?;
                None
            }
            _ => return Err(format!("unsupported constant expression {op:#x}")),
        };
        if self.byte()? != 0x0b {
            return Err("unsupported constant expression".to_string());
        }
        Ok(v)
    }
}

impl<'a> Runner<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self, String> {
        if !bytes.starts_with(MAGIC) {
            return Err("not a WebAssembly module (version 1)".to_string());
        }
        let mut r = Reader { b: bytes, at: MAGIC.len() };
        let mut sections = Vec::new();
        while r.at < bytes.len() {
            let id = r.byte()?;
            let size = r.u()? as usize;
            let end = r.at.checked_add(size).filter(|&e| e <= bytes.len()).ok_or("truncated module")?;
            sections.push((id, r.at..end));
            r.at = end;
        }
        let mut m = Runner {
            bytes,
            sections,
            types: Vec::new(),
            func_types: Vec::new(),
            n_func_imports: 0,
            n_globals: 0,
            exports: HashMap::new(),
            imports: Vec::new(),
            global_i32: Vec::new(),
            table: (0, None),
            memory_pages: 0,
        };
        let mut tables = 0;
        for (id, range) in m.sections.clone() {
            let mut r = Reader { b: &bytes[range.clone()], at: 0 };
            match id {
                SEC_TYPE => {
                    for _ in 0..r.u()? {
                        if r.byte()? != 0x60 {
                            return Err("unsupported type form".to_string());
                        }
                        let params = (0..r.u()?).map(|_| r.byte()).collect::<Result<_, _>>()?;
                        let results = (0..r.u()?).map(|_| r.byte()).collect::<Result<_, _>>()?;
                        m.types.push(FuncType { params, results });
                    }
                }
                SEC_IMPORT => {
                    for _ in 0..r.u()? {
                        let from = r.name()?;
                        let name = r.name()?;
                        match r.byte()? {
                            0 => {
                                m.imports.push((from, name, m.n_func_imports));
                                m.func_types.push(r.u32()?);
                                m.n_func_imports += 1;
                            }
                            1 => {
                                r.byte()?;
                                r.limits()?;
                                tables += 1;
                            }
                            // A memory the runner imports (shared, with
                            // threads): the code table goes past its minimum
                            // as past a memory it defines.
                            2 => {
                                m.memory_pages = r.limits()?.0;
                            }
                            3 => {
                                r.byte()?;
                                r.byte()?;
                                m.n_globals += 1;
                                m.global_i32.push(None);
                            }
                            k => return Err(format!("unsupported import kind {k}")),
                        }
                    }
                }
                SEC_FUNCTION => {
                    for _ in 0..r.u()? {
                        m.func_types.push(r.u32()?);
                    }
                }
                SEC_TABLE => {
                    let n = r.u()?;
                    if n != 1 || tables != 0 {
                        return Err("the runner does not have exactly one function table".to_string());
                    }
                    if r.byte()? != 0x70 {
                        return Err("the runner's table is not a function table".to_string());
                    }
                    m.table = r.limits()?;
                    tables += 1;
                }
                SEC_MEMORY => {
                    if r.u()? != 1 {
                        return Err("the runner does not have exactly one memory".to_string());
                    }
                    m.memory_pages = r.limits()?.0;
                }
                SEC_GLOBAL => {
                    for _ in 0..r.u()? {
                        r.byte()?;
                        r.byte()?;
                        let v = r.const_expr()?;
                        m.global_i32.push(v);
                        m.n_globals += 1;
                    }
                }
                SEC_EXPORT => {
                    for _ in 0..r.u()? {
                        let name = r.name()?;
                        let kind = r.byte()?;
                        let idx = r.u32()?;
                        m.exports.insert(name, (kind, idx));
                    }
                }
                _ => {}
            }
        }
        if tables != 1 {
            return Err("the runner has no function table".to_string());
        }
        Ok(m)
    }

    /// The index of exported function `name` and its type.
    pub fn func(&self, name: &str) -> Result<(u32, &FuncType), String> {
        match self.exports.get(name) {
            Some(&(0, idx)) => {
                let ty = self.func_types.get(idx as usize).and_then(|&t| self.types.get(t as usize)).ok_or("bad function index")?;
                Ok((idx, ty))
            }
            _ => Err(format!("the runner does not export `{name}` (build it again from this coil's sources)")),
        }
    }

    /// The index of exported global `name`.
    pub fn global(&self, name: &str) -> Result<u32, String> {
        match self.exports.get(name) {
            Some(&(3, idx)) => Ok(idx),
            _ => Err(format!("the runner does not export `{name}` (build it again from this coil's sources)")),
        }
    }

    /// Each active data segment: its address and bytes.
    fn segments(&self) -> Result<Vec<(u32, &[u8])>, String> {
        let Some((_, range)) = self.sections.iter().find(|(id, _)| *id == SEC_DATA) else { return Ok(Vec::new()) };
        let mut r = Reader { b: &self.bytes[range.clone()], at: 0 };
        let mut out = Vec::new();
        let mut passive = None;
        for segment in 0..r.u()? {
            let flags = r.u()?;
            let at = match flags {
                0 => r.const_expr()?,
                // A passive segment (a shared memory's): where the start
                // function copies it.
                1 => {
                    if passive.is_none() {
                        passive = Some(self.passive_addresses()?);
                    }
                    passive.as_ref().and_then(|p| p.get(&(segment as u32))).copied()
                }
                2 => {
                    r.u()?;
                    r.const_expr()?
                }
                _ => return Err("unsupported data segment".to_string()),
            };
            let n = r.u()? as usize;
            let bytes = r.b.get(r.at..r.at + n).ok_or("truncated module")?;
            r.at += n;
            if let Some(at) = at {
                out.push((at as u32, bytes));
            }
        }
        Ok(out)
    }

    /// Where the start function (a shared memory's `__wasm_init_memory`)
    /// copies each passive data segment: each `i32.const at, i32.const 0,
    /// i32.const len, memory.init segment` in its body.
    fn passive_addresses(&self) -> Result<HashMap<u32, i32>, String> {
        let mut out = HashMap::new();
        let Some((_, start)) = self.sections.iter().find(|(id, _)| *id == SEC_START) else { return Ok(out) };
        let f = Reader { b: &self.bytes[start.clone()], at: 0 }.u32()?;
        let Some(defined) = f.checked_sub(self.n_func_imports) else { return Ok(out) };
        let Some((_, code)) = self.sections.iter().find(|(id, _)| *id == SEC_CODE) else { return Ok(out) };
        let mut r = Reader { b: &self.bytes[code.clone()], at: 0 };
        r.u()?;
        for _ in 0..defined {
            let n = r.u()? as usize;
            r.at += n;
        }
        let n = r.u()? as usize;
        let body = self.bytes.get(code.start + r.at..code.start + r.at + n).ok_or("truncated module")?;
        let mut b = Reader { b: body, at: 0 };
        let mut consts: Vec<i64> = Vec::new();
        while b.at < body.len() {
            match b.byte()? {
                0x41 => consts.push(b.s()?),
                0xfc if b.b.get(b.at) == Some(&8) => {
                    b.at += 1;
                    let segment = b.u32()?;
                    if let [.., at, 0, _] = consts[..] {
                        out.insert(segment, at as i32);
                    }
                    consts.clear();
                }
                _ => consts.clear(),
            }
        }
        Ok(out)
    }

    /// `len` bytes of the module's initial memory at `addr`, from its
    /// active data segments: zero where none writes (an optimizer such as
    /// Emscripten's drops runs of zeros, splitting a segment), and an error
    /// when none writes any of them.
    pub fn memory_at(&self, addr: u32, len: usize) -> Result<Vec<u8>, String> {
        let mut out = vec![0u8; len];
        let mut any = false;
        let (lo, hi) = (u64::from(addr), u64::from(addr) + len as u64);
        for (at, bytes) in self.segments()? {
            let (start, end) = (u64::from(at), u64::from(at) + bytes.len() as u64);
            let (from, to) = (start.max(lo), end.min(hi));
            if from < to {
                out[(from - lo) as usize..(to - lo) as usize].copy_from_slice(&bytes[(from - start) as usize..(to - start) as usize]);
                any = true;
            }
        }
        if any { Ok(out) } else { Err(format!("no data at {addr:#x}")) }
    }

    /// The address of `magic` in the module's initial memory, when one data
    /// segment holds it once.
    pub fn find_data(&self, magic: &[u8]) -> Option<u32> {
        let mut found = None;
        for (at, bytes) in self.segments().ok()? {
            for (i, _) in bytes.windows(magic.len()).enumerate().filter(|(_, w)| *w == magic) {
                if found.is_some() {
                    return None;
                }
                found = Some(at + i as u32);
            }
        }
        found
    }

    /// The runner with `funcs` appended (each `(type, body)`), `table_funcs`
    /// (indices) appended to its function table, and `globals` (`i32`,
    /// mutable, with these initial values) appended to its globals.
    pub fn merge(&self, new_types: &[FuncType], funcs: &[(u32, Vec<u8>)], table_funcs: &[u32], globals: &[i32]) -> Result<Vec<u8>, String> {
        let mut out = MAGIC.to_vec();
        let n_types = self.types.len() as u64;
        let table_base = self.table.0;
        let elements = |out: &mut Vec<u8>, n: u64, own: &[u8]| {
            let mut b = Vec::new();
            uleb(&mut b, n + 1);
            b.extend_from_slice(own);
            // Active, table 0, at the old end of the table.
            b.push(0);
            b.push(0x41);
            enc::sleb(&mut b, table_base as i64);
            b.push(0x0b);
            uleb(&mut b, table_funcs.len() as u64);
            for &f in table_funcs {
                uleb(&mut b, u64::from(f));
            }
            enc::section(out, SEC_ELEMENT, &b);
        };
        // A module that takes no function's address has no elements; they
        // come before the code and the count of data ahead of it.
        let mut no_elements = !self.sections.iter().any(|(id, _)| *id == SEC_ELEMENT);
        for (id, range) in &self.sections {
            let body = &self.bytes[range.clone()];
            let mut r = Reader { b: body, at: 0 };
            if no_elements && matches!(*id, SEC_CODE | SEC_DATA_COUNT) {
                no_elements = false;
                elements(&mut out, 0, &[]);
            }
            match *id {
                SEC_TYPE => {
                    let n = r.u()?;
                    let mut b = Vec::new();
                    uleb(&mut b, n + new_types.len() as u64);
                    b.extend_from_slice(&body[r.at..]);
                    for t in new_types {
                        b.push(0x60);
                        uleb(&mut b, t.params.len() as u64);
                        b.extend_from_slice(&t.params);
                        uleb(&mut b, t.results.len() as u64);
                        b.extend_from_slice(&t.results);
                    }
                    enc::section(&mut out, SEC_TYPE, &b);
                }
                SEC_FUNCTION => {
                    let n = r.u()?;
                    let mut b = Vec::new();
                    uleb(&mut b, n + funcs.len() as u64);
                    b.extend_from_slice(&body[r.at..]);
                    for (t, _) in funcs {
                        uleb(&mut b, n_types + u64::from(*t));
                    }
                    enc::section(&mut out, SEC_FUNCTION, &b);
                }
                SEC_TABLE => {
                    let (min, max) = self.table;
                    let grown = min + table_funcs.len() as u64;
                    let mut b = vec![1, 0x70];
                    match max {
                        Some(max) => {
                            b.push(1);
                            uleb(&mut b, grown);
                            uleb(&mut b, max.max(grown));
                        }
                        None => {
                            b.push(0);
                            uleb(&mut b, grown);
                        }
                    }
                    enc::section(&mut out, SEC_TABLE, &b);
                }
                SEC_GLOBAL => {
                    let n = r.u()?;
                    let mut b = Vec::new();
                    uleb(&mut b, n + globals.len() as u64);
                    b.extend_from_slice(&body[r.at..]);
                    for &g in globals {
                        b.extend_from_slice(&[enc::I32, 1, 0x41]);
                        enc::sleb(&mut b, i64::from(g));
                        b.push(0x0b);
                    }
                    enc::section(&mut out, SEC_GLOBAL, &b);
                }
                SEC_ELEMENT => {
                    let n = r.u()?;
                    elements(&mut out, n, &body[r.at..]);
                }
                SEC_CODE => {
                    let n = r.u()?;
                    let mut b = Vec::new();
                    uleb(&mut b, n + funcs.len() as u64);
                    b.extend_from_slice(&body[r.at..]);
                    for (_, code) in funcs {
                        uleb(&mut b, code.len() as u64);
                        b.extend_from_slice(code);
                    }
                    enc::section(&mut out, SEC_CODE, &b);
                }
                id => enc::section(&mut out, id, body),
            }
        }
        if !self.sections.iter().any(|(id, _)| *id == SEC_TABLE) || !self.sections.iter().any(|(id, _)| *id == SEC_GLOBAL) {
            return Err("the module has no function table or global".to_string());
        }
        Ok(out)
    }

    /// The module with a compiled program added: types, functions, function
    /// table entries, globals and data after its own, in a memory of at
    /// least `pages`. Its exports are `exports` and those of its own that
    /// `keep` names.
    pub fn absorb(&self, a: &Absorb, keep: impl Fn(&str) -> bool) -> Result<Vec<u8>, String> {
        let merged = self.merge(a.types, a.funcs, a.table, a.globals)?;
        let m = Runner::parse(&merged)?;
        let mut out = MAGIC.to_vec();
        let segments = |b: &mut Vec<u8>| {
            for (at, bytes) in a.data {
                if a.passive {
                    b.push(0x01);
                } else {
                    b.extend_from_slice(&[0x00, 0x41]);
                    enc::sleb(b, i64::from(*at as i32));
                    b.push(0x0b);
                }
                uleb(b, bytes.len() as u64);
                b.extend_from_slice(bytes);
            }
        };
        let mut data_done = false;
        for (id, range) in &m.sections {
            let body = &merged[range.clone()];
            let mut r = Reader { b: body, at: 0 };
            match *id {
                SEC_MEMORY => {
                    r.u()?;
                    let (min, max) = r.limits()?;
                    let min = min.max(a.pages);
                    let mut b = vec![1, u8::from(max.is_some())];
                    uleb(&mut b, min);
                    if let Some(max) = max {
                        uleb(&mut b, max.max(min));
                    }
                    enc::section(&mut out, SEC_MEMORY, &b);
                }
                // A memory it imports (threads share it) is as large.
                SEC_IMPORT => {
                    let mut b = Vec::new();
                    let mut copied = 0;
                    for _ in 0..r.u()? {
                        r.name()?;
                        r.name()?;
                        match r.byte()? {
                            0 => {
                                r.u()?;
                            }
                            1 => {
                                r.byte()?;
                                r.limits()?;
                            }
                            2 => {
                                let flags = body[r.at];
                                b.extend_from_slice(&body[copied..=r.at]);
                                let (min, max) = r.limits()?;
                                uleb(&mut b, min.max(a.pages));
                                if flags & 1 != 0 {
                                    uleb(&mut b, max.unwrap_or(65536).max(a.pages));
                                }
                                copied = r.at;
                            }
                            _ => {
                                r.byte()?;
                                r.byte()?;
                            }
                        }
                    }
                    b.extend_from_slice(&body[copied..]);
                    enc::section(&mut out, SEC_IMPORT, &b);
                }
                SEC_EXPORT => {
                    let mut kept: Vec<(&String, u8, u32)> = m.exports.iter().filter(|(n, _)| keep(n)).map(|(n, &(k, i))| (n, k, i)).collect();
                    kept.sort();
                    let mut b = Vec::new();
                    uleb(&mut b, (kept.len() + a.exports.len()) as u64);
                    for (n, k, i) in kept.into_iter().chain(a.exports.iter().map(|(n, f)| (n, 0, *f))) {
                        uleb(&mut b, n.len() as u64);
                        b.extend_from_slice(n.as_bytes());
                        b.push(k);
                        uleb(&mut b, u64::from(i));
                    }
                    enc::section(&mut out, SEC_EXPORT, &b);
                }
                SEC_DATA_COUNT => {
                    let mut b = Vec::new();
                    uleb(&mut b, r.u()? + a.data.len() as u64);
                    enc::section(&mut out, SEC_DATA_COUNT, &b);
                }
                SEC_DATA => {
                    let mut b = Vec::new();
                    uleb(&mut b, r.u()? + a.data.len() as u64);
                    b.extend_from_slice(&body[r.at..]);
                    segments(&mut b);
                    enc::section(&mut out, SEC_DATA, &b);
                    data_done = true;
                }
                // Names of its functions alone would mislead.
                0 => {}
                id => enc::section(&mut out, id, body),
            }
        }
        if !data_done {
            let mut b = Vec::new();
            uleb(&mut b, a.data.len() as u64);
            segments(&mut b);
            enc::section(&mut out, SEC_DATA, &b);
        }
        Ok(out)
    }

    /// The function at function table index `index`, from the runner's
    /// active element segments of function indices (what `wasm-ld`
    /// writes); `None` when no such segment sets it.
    pub fn table_func(&self, index: u32) -> Option<u32> {
        let (_, range) = self.sections.iter().find(|(id, _)| *id == SEC_ELEMENT)?;
        let mut r = Reader { b: &self.bytes[range.clone()], at: 0 };
        for _ in 0..r.u().ok()? {
            // Only flags 0 (table 0, an offset, function indices) is read.
            if r.u().ok()? != 0 {
                return None;
            }
            let at = r.const_expr().ok()?? as u32;
            let n = r.u32().ok()?;
            for i in 0..n {
                let f = r.u32().ok()?;
                if at.checked_add(i) == Some(index) {
                    return Some(f);
                }
            }
        }
        None
    }

    /// How many data segments it has.
    pub fn data_segments(&self) -> Result<u32, String> {
        let Some((_, range)) = self.sections.iter().find(|(id, _)| *id == SEC_DATA) else { return Ok(0) };
        Reader { b: &self.bytes[range.clone()], at: 0 }.u32()
    }

    /// The index the next appended function gets.
    pub fn next_func(&self) -> u32 {
        self.func_types.len() as u32
    }

    /// Where the function table's appended entries start.
    pub fn table_base(&self) -> u32 {
        self.table.0 as u32
    }
}
