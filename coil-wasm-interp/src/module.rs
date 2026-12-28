//! A module read: its types, imports, functions, table, globals and data.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::OnceLock;

use crate::code::{self, Code};
use crate::memory::Memory;

pub const PAGE: usize = 65536;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Ty {
    I32,
    I64,
    F32,
    F64,
    V128,
}

impl Ty {
    pub(crate) fn of(b: u8) -> Result<Self, String> {
        Ok(match b {
            0x7f => Ty::I32,
            0x7e => Ty::I64,
            0x7d => Ty::F32,
            0x7c => Ty::F64,
            0x7b => Ty::V128,
            _ => return Err(format!("value type {b:#x}")),
        })
    }

    /// The frame words a value takes.
    pub(crate) fn words(self) -> u32 {
        if self == Ty::V128 { 2 } else { 1 }
    }
}

#[derive(Clone, PartialEq, Eq, Debug, Hash)]
pub struct FuncTy {
    pub params: Vec<Ty>,
    pub results: Vec<Ty>,
}

impl FuncTy {
    pub(crate) fn param_words(&self) -> u32 {
        self.params.iter().map(|t| t.words()).sum()
    }
}

#[derive(Debug)]
pub struct Import {
    pub module: String,
    pub name: String,
    /// Index into [`Module::types`].
    pub ty: u32,
}

pub(crate) struct Func {
    /// Index into [`Module::types`].
    pub ty: u32,
    pub body: Range<usize>,
    pub code: OnceLock<Result<Code, String>>,
}

/// What to do besides running a function's code.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Watch {
    /// Calls of the function and rounds of its loops take fuel.
    pub counts: bool,
    /// The host is asked before the function runs ([`crate::Host::enter`]),
    /// by this number.
    pub hook: Option<u32>,
}

pub struct Module {
    bytes: Vec<u8>,
    /// The function types, each once: two functions have one type where
    /// their indices are the same.
    pub types: Vec<FuncTy>,
    pub imports: Vec<Import>,
    pub(crate) funcs: Vec<Func>,
    pub(crate) watch: Vec<Watch>,
    pub(crate) globals: Vec<(Ty, u64)>,
    pub(crate) table: Vec<u32>,
    pub(crate) pages: usize,
    pub(crate) max_pages: usize,
    /// The module's type indices, as indices into `types`.
    pub(crate) type_of: Vec<u32>,
    exports: HashMap<String, u32>,
    data: Vec<(usize, Range<usize>)>,
    pub(crate) start: Option<u32>,
}

/// No function, in a table.
pub(crate) const NO_FUNC: u32 = u32::MAX;

pub(crate) struct Reader<'a> {
    pub b: &'a [u8],
    pub at: usize,
}

impl Reader<'_> {
    pub fn byte(&mut self) -> Result<u8, String> {
        let b = *self.b.get(self.at).ok_or("the module ends early")?;
        self.at += 1;
        Ok(b)
    }

    pub fn u(&mut self) -> Result<u32, String> {
        let mut v = 0u64;
        for shift in (0..35).step_by(7) {
            let b = self.byte()?;
            v |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return u32::try_from(v).map_err(|_| "a number is too large".to_string());
            }
        }
        Err("a number is too long".to_string())
    }

    pub fn s(&mut self) -> Result<i64, String> {
        let mut v = 0i64;
        for shift in (0..70).step_by(7) {
            let b = self.byte()?;
            v |= i64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return Ok(if shift + 7 < 64 && b & 0x40 != 0 { v | -1 << (shift + 7) } else { v });
            }
        }
        Err("a number is too long".to_string())
    }

    pub fn bytes<const N: usize>(&mut self) -> Result<[u8; N], String> {
        let s = self.b.get(self.at..self.at + N).ok_or("the module ends early")?;
        self.at += N;
        Ok(s.try_into().expect("N bytes"))
    }

    fn range(&mut self) -> Result<Range<usize>, String> {
        let n = self.u()? as usize;
        let r = self.at..self.at + n;
        if r.end > self.b.len() {
            return Err("the module ends early".to_string());
        }
        self.at = r.end;
        Ok(r)
    }

    fn name(&mut self) -> Result<String, String> {
        let r = self.range()?;
        String::from_utf8(self.b[r].to_vec()).map_err(|_| "a name is not UTF-8".to_string())
    }

    /// A constant expression: one constant.
    fn constant(&mut self) -> Result<u64, String> {
        let v = match self.byte()? {
            0x41 => self.s()? as u32 as u64,
            0x42 => self.s()? as u64,
            0x43 => u64::from(u32::from_le_bytes(self.bytes()?)),
            0x44 => u64::from_le_bytes(self.bytes()?),
            op => return Err(format!("a constant expression with opcode {op:#x}")),
        };
        if self.byte()? != 0x0b {
            return Err("a constant expression of several instructions".to_string());
        }
        Ok(v)
    }

    fn limits(&mut self) -> Result<(usize, usize), String> {
        let flags = self.byte()?;
        if flags > 1 {
            return Err("a shared or 64-bit memory".to_string());
        }
        let min = self.u()? as usize;
        let max = if flags == 1 { self.u()? as usize } else { PAGE };
        Ok((min, max))
    }
}

impl Module {
    /// Read `bytes`. A function's code is read when it is first called.
    pub fn read(bytes: Vec<u8>) -> Result<Self, String> {
        if bytes.get(..8) != Some(b"\0asm\x01\0\0\0") {
            return Err("not a WebAssembly module".to_string());
        }
        let mut m = Module {
            bytes: Vec::new(),
            types: Vec::new(),
            imports: Vec::new(),
            funcs: Vec::new(),
            watch: Vec::new(),
            globals: Vec::new(),
            table: Vec::new(),
            pages: 0,
            max_pages: PAGE,
            type_of: Vec::new(),
            exports: HashMap::new(),
            data: Vec::new(),
            start: None,
        };
        let mut type_of: Vec<u32> = Vec::new();
        let mut func_types: Vec<u32> = Vec::new();
        let mut r = Reader { b: &bytes, at: 8 };
        while r.at < bytes.len() {
            let id = r.byte()?;
            let body = r.range()?;
            let mut r = Reader { b: &bytes[..body.end], at: body.start };
            let ty = |type_of: &[u32], i: u32| type_of.get(i as usize).copied().ok_or("no such type");
            match id {
                1 => {
                    for _ in 0..r.u()? {
                        if r.byte()? != 0x60 {
                            return Err("a type that is not a function's".to_string());
                        }
                        let mut list = || -> Result<Vec<Ty>, String> { (0..r.u()?).map(|_| Ty::of(r.byte()?)).collect() };
                        let t = FuncTy { params: list()?, results: list()? };
                        let i = m.types.iter().position(|x| *x == t).unwrap_or_else(|| {
                            m.types.push(t);
                            m.types.len() - 1
                        });
                        type_of.push(i as u32);
                    }
                }
                2 => {
                    for _ in 0..r.u()? {
                        let (module, name) = (r.name()?, r.name()?);
                        match r.byte()? {
                            0 => m.imports.push(Import { module, name, ty: ty(&type_of, r.u()?)? }),
                            _ => return Err(format!("an import that is not a function (`{module}.{name}`)")),
                        }
                    }
                }
                3 => func_types = (0..r.u()?).map(|_| Ok(ty(&type_of, r.u()?)?)).collect::<Result<_, String>>()?,
                4 => {
                    for _ in 0..r.u()? {
                        r.byte()?;
                        let (min, _) = r.limits()?;
                        m.table = vec![NO_FUNC; min];
                    }
                }
                5 => {
                    for _ in 0..r.u()? {
                        (m.pages, m.max_pages) = r.limits()?;
                    }
                }
                6 => {
                    for _ in 0..r.u()? {
                        let t = Ty::of(r.byte()?)?;
                        r.byte()?;
                        m.globals.push((t, r.constant()?));
                    }
                }
                7 => {
                    for _ in 0..r.u()? {
                        let name = r.name()?;
                        let kind = r.byte()?;
                        let i = r.u()?;
                        if kind == 0 {
                            m.exports.insert(name, i);
                        }
                    }
                }
                8 => m.start = Some(r.u()?),
                9 => {
                    for _ in 0..r.u()? {
                        if r.u()? != 0 {
                            return Err("an element segment that is not active".to_string());
                        }
                        let at = r.constant()? as usize;
                        for i in 0..r.u()? as usize {
                            let f = r.u()?;
                            *m.table.get_mut(at + i).ok_or("an element past the table")? = f;
                        }
                    }
                }
                10 => {
                    let n = r.u()? as usize;
                    if n != func_types.len() {
                        return Err("the functions and their code differ in number".to_string());
                    }
                    for &ty in &func_types {
                        m.funcs.push(Func { ty, body: r.range()?, code: OnceLock::new() });
                    }
                }
                11 => {
                    for _ in 0..r.u()? {
                        if r.u()? != 0 {
                            return Err("a data segment that is not active".to_string());
                        }
                        let at = r.constant()? as usize;
                        m.data.push((at, r.range()?));
                    }
                }
                _ => {}
            }
        }
        m.watch = vec![Watch::default(); m.funcs.len()];
        m.type_of = type_of;
        m.bytes = bytes;
        Ok(m)
    }

    /// The index of the exported function `name`.
    pub fn export(&self, name: &str) -> Option<u32> {
        self.exports.get(name).copied()
    }

    /// Watch function `f`; before anything ran.
    pub fn watch(&mut self, f: u32, watch: Watch) {
        if let Some(w) = (f as usize).checked_sub(self.imports.len()).and_then(|i| self.watch.get_mut(i)) {
            *w = watch;
        }
    }

    /// Watch every function; before anything ran.
    pub fn watch_all(&mut self, watch: Watch) {
        self.watch.fill(watch);
    }

    pub(crate) fn func_ty(&self, f: u32) -> Result<u32, String> {
        let n = self.imports.len();
        let f = f as usize;
        match f.checked_sub(n) {
            None => Ok(self.imports[f].ty),
            Some(i) => Ok(self.funcs.get(i).ok_or("no such function")?.ty),
        }
    }

    /// Function `i`'s code (its imports not counted), made the first time.
    pub(crate) fn code(&self, i: usize) -> Result<&Code, &str> {
        let f = &self.funcs[i];
        let made = f.code.get_or_init(|| code::translate(self, &self.bytes[..f.body.end], f.body.start, f.ty, self.watch[i]));
        made.as_ref().map_err(String::as_str)
    }

    /// Its memory at the start, with room to grow to `room` bytes in place.
    pub(crate) fn memory(&self, room: usize) -> Result<Memory, String> {
        let mut mem = Memory::new(self.pages * PAGE, room)?;
        for (at, r) in &self.data {
            mem.get_mut(*at..*at + r.len()).ok_or("data past the memory")?.copy_from_slice(&self.bytes[r.clone()]);
        }
        Ok(mem)
    }
}
