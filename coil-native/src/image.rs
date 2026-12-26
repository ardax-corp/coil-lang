//! A program's compiled code as bytes, for the code cache: what each function
//! compiled to, with its relocations, and what the runtime needs beside it.
//! [`load`] hands the bytes back to a new module, so nothing is compiled, and
//! the module relocates them for this process as it would fresh code.

use cranelift_codegen::binemit::Reloc;
use cranelift_codegen::ir::LibCall;
use cranelift_jit::JITModule;
use cranelift_module::{FuncId, Linkage, Module, ModuleReloc, ModuleRelocTarget};
use machine::native::{NativeEntry, NativeEntryFn, NativeSite};
use sha2::{Digest, Sha256};

use crate::NativeProgram;

/// Bump when the layout changes; a reader refuses any other format.
const FORMAT: u32 = 4;
const MAGIC: &[u8; 8] = b"COILCODE";
const DIGEST: usize = 32;

/// The relocations native code uses, by their index here in the image.
const RELOCS: &[Reloc] = &[
    Reloc::Abs4,
    Reloc::Abs8,
    Reloc::X86PCRel4,
    Reloc::X86CallPCRel4,
    Reloc::X86CallPLTRel4,
    Reloc::X86GOTPCRel4,
    Reloc::Arm64Call,
    Reloc::Aarch64AdrGotPage21,
    Reloc::Aarch64AdrPrelPgHi21,
    Reloc::Aarch64AddAbsLo12Nc,
    Reloc::Aarch64Ld64GotLo12Nc,
];

pub(crate) const LINKAGES: &[Linkage] = &[Linkage::Import, Linkage::Local, Linkage::Preemptible, Linkage::Hidden, Linkage::Export];

const TARGET_FUNC: u8 = 0;
const TARGET_LIBCALL: u8 = 1;
const TARGET_OFFSET: u8 = 2;
/// A data object's address: only in a module with data
/// ([`crate::coil_jit`]'s images).
const TARGET_DATA: u8 = 3;

/// One compiled function, as a module takes it.
pub(crate) struct Func {
    pub(crate) id: FuncId,
    pub(crate) align: u64,
    pub(crate) bytes: Vec<u8>,
    pub(crate) relocs: Vec<ModuleReloc>,
    /// Its code's source locations, `(start, end, loc)` byte ranges of the
    /// code, sorted ([`crate::aot`] writes them as DWARF).
    pub(crate) lines: Vec<(u32, u32, common::DebugLoc)>,
    /// How to unwind through it, for DWARF's `.debug_frame`.
    pub(crate) frame: Option<cranelift_codegen::isa::unwind::systemv::UnwindInfo>,
    /// Where its labelled values are, for DWARF's variables.
    pub(crate) labels: crate::dwarf::LabelRanges,
    /// Its `(body, part, spills, reloads)`, when counted
    /// ([`crate::jit_counting_spills`]); never in an image.
    pub(crate) spills: Option<(usize, &'static str, u32, u32)>,
}

impl Func {
    /// Function `id`, which `ctx` just compiled.
    pub(crate) fn of(id: FuncId, ctx: &cranelift_codegen::Context) -> Option<Self> {
        Some(Self::compiled(id, &ctx.func, ctx.compiled_code()?))
    }

    /// Function `id`: `func`, compiled to `code`.
    pub(crate) fn compiled(id: FuncId, func: &cranelift_codegen::ir::Function, code: &cranelift_codegen::CompiledCode) -> Self {
        let relocs = code.buffer.relocs().iter().map(|r| ModuleReloc::from_mach_reloc(r, func, id)).collect();
        Self::raw(id, u64::from(code.buffer.min_alignment), code.code_buffer().to_vec(), relocs)
    }

    /// Function `id`: `bytes` at `align`, with `relocs`.
    pub(crate) fn raw(id: FuncId, align: u64, bytes: Vec<u8>, relocs: Vec<ModuleReloc>) -> Self {
        Self { id, align, bytes, relocs, lines: Vec::new(), frame: None, labels: Vec::new(), spills: None }
    }
}

/// The compiled functions of a module, as it defines them.
#[derive(Default)]
pub(crate) struct Recorder {
    funcs: Vec<Func>,
}

impl Recorder {
    pub(crate) fn add(&mut self, func: Func) {
        self.funcs.push(func);
    }
}

#[derive(Default)]
pub(crate) struct Writer(pub(crate) Vec<u8>);

impl Writer {
    pub(crate) fn u8(&mut self, x: u8) {
        self.0.push(x);
    }
    pub(crate) fn u16(&mut self, x: u16) {
        self.0.extend_from_slice(&x.to_le_bytes());
    }
    pub(crate) fn u32(&mut self, x: u32) {
        self.0.extend_from_slice(&x.to_le_bytes());
    }
    pub(crate) fn u64(&mut self, x: u64) {
        self.0.extend_from_slice(&x.to_le_bytes());
    }
    pub(crate) fn len(&mut self, n: usize) {
        self.u32(n as u32);
    }
    pub(crate) fn bytes(&mut self, b: &[u8]) {
        self.len(b.len());
        self.0.extend_from_slice(b);
    }
}

pub(crate) struct Reader<'a> {
    pub(crate) bytes: &'a [u8],
    pub(crate) at: usize,
}

impl<'a> Reader<'a> {
    pub(crate) fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let end = self.at.checked_add(n).filter(|&e| e <= self.bytes.len()).ok_or("code image is truncated")?;
        let out = &self.bytes[self.at..end];
        self.at = end;
        Ok(out)
    }
    pub(crate) fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }
    pub(crate) fn u16(&mut self) -> Result<u16, String> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().map_err(|_| "code image is truncated")?))
    }
    pub(crate) fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().map_err(|_| "code image is truncated")?))
    }
    pub(crate) fn u64(&mut self) -> Result<u64, String> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().map_err(|_| "code image is truncated")?))
    }
    pub(crate) fn len(&mut self) -> Result<usize, String> {
        Ok(self.u32()? as usize)
    }
    pub(crate) fn bytes(&mut self) -> Result<&'a [u8], String> {
        let n = self.len()?;
        self.take(n)
    }
    pub(crate) fn text(&mut self) -> Result<String, String> {
        Ok(std::str::from_utf8(self.bytes()?).map_err(|_| "code image: bad text")?.to_string())
    }
}

/// `r`; `data`: the module defines data objects, which a target may name.
pub(crate) fn write_reloc(w: &mut Writer, r: &ModuleReloc, data: bool) -> Option<()> {
    w.u32(r.offset);
    w.u8(RELOCS.iter().position(|k| *k == r.kind)? as u8);
    w.u64(r.addend as u64);
    write_target(w, &r.name, data)
}

/// Where a relocation points; `data` as for [`write_reloc`].
pub(crate) fn write_target(w: &mut Writer, target: &ModuleRelocTarget, data: bool) -> Option<()> {
    match target {
        ModuleRelocTarget::User { namespace: 0, index } => {
            w.u8(TARGET_FUNC);
            w.u32(*index);
        }
        ModuleRelocTarget::User { namespace: 1, index } if data => {
            w.u8(TARGET_DATA);
            w.u32(*index);
        }
        ModuleRelocTarget::LibCall(call) => {
            w.u8(TARGET_LIBCALL);
            w.u32(LibCall::all_libcalls().iter().position(|c| c == call)? as u32);
        }
        ModuleRelocTarget::FunctionOffset(id, offset) => {
            w.u8(TARGET_OFFSET);
            w.u32(id.as_u32());
            w.u32(*offset);
        }
        _ => return None,
    }
    Some(())
}

pub(crate) fn read_reloc(r: &mut Reader<'_>, data: bool) -> Result<ModuleReloc, String> {
    let offset = r.u32()?;
    let kind = *RELOCS.get(usize::from(r.u8()?)).ok_or("code image: bad relocation")?;
    let addend = r.u64()? as i64;
    let name = read_target(r, data)?;
    Ok(ModuleReloc { offset, kind, name, addend })
}

/// What [`write_target`] wrote.
pub(crate) fn read_target(r: &mut Reader<'_>, data: bool) -> Result<ModuleRelocTarget, String> {
    Ok(match r.u8()? {
        TARGET_FUNC => ModuleRelocTarget::user(0, r.u32()?),
        TARGET_DATA if data => ModuleRelocTarget::user(1, r.u32()?),
        TARGET_LIBCALL => ModuleRelocTarget::LibCall(*LibCall::all_libcalls().get(r.u32()? as usize).ok_or("code image: bad library call")?),
        TARGET_OFFSET => ModuleRelocTarget::FunctionOffset(FuncId::from_u32(r.u32()?), r.u32()?),
        _ => return Err("code image: bad relocation target".to_string()),
    })
}

/// What [`encode`] stores of an entry, beside its function.
pub(crate) struct Entry {
    pub(crate) func: FuncId,
    pub(crate) entry: NativeEntry,
}

/// What a compile produced, as a module and its program describe it.
pub(crate) struct Parts<'a> {
    pub(crate) module: &'a JITModule,
    pub(crate) reserve: usize,
    pub(crate) recorder: Recorder,
    pub(crate) entries: &'a [Entry],
    pub(crate) sites: &'a [NativeSite],
    pub(crate) compiled: &'a [String],
}

/// The image of `parts`; `None` for code it has no way to hold.
pub(crate) fn encode(parts: Parts<'_>) -> Option<Vec<u8>> {
    let mut w = Writer::default();
    w.u64(parts.reserve as u64);
    let decls: Vec<_> = parts.module.declarations().get_functions().collect();
    w.len(decls.len());
    for (_, decl) in decls {
        w.bytes(decl.name.as_deref()?.as_bytes());
        w.u8(LINKAGES.iter().position(|l| *l == decl.linkage)? as u8);
    }
    w.len(parts.recorder.funcs.len());
    for f in &parts.recorder.funcs {
        w.u32(f.id.as_u32());
        w.u64(f.align);
        w.bytes(&f.bytes);
        w.len(f.relocs.len());
        for r in &f.relocs {
            write_reloc(&mut w, r, false)?;
        }
    }
    w.len(parts.entries.len());
    for e in parts.entries {
        let n = &e.entry;
        w.u32(e.func.as_u32());
        w.u32(n.pc);
        w.u16(n.arity);
        w.u16(n.reads);
        w.u8(n.ret_words);
        w.u8(u8::from(n.suspends) | u8::from(n.generator) << 1 | u8::from(n.cleanup) << 2);
        w.u32(n.twin);
    }
    w.len(parts.sites.len());
    for s in parts.sites {
        w.u32(s.body_id);
        w.u32(s.loc.file);
        w.u32(s.loc.start_byte);
        w.u32(s.loc.end_byte);
        w.u32(s.loc.scope);
    }
    w.len(parts.compiled.len());
    parts.compiled.iter().for_each(|name| w.bytes(name.as_bytes()));
    Some(seal(MAGIC, FORMAT, &w.0))
}

/// `payload` behind its kind (`magic`, `format`) and digest.
pub(crate) fn seal(magic: &[u8; 8], format: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = magic.to_vec();
    out.extend_from_slice(&format.to_le_bytes());
    out.extend_from_slice(&Sha256::digest(payload));
    out.extend_from_slice(payload);
    out
}

/// The payload [`seal`] put in `image`. The digest refuses a damaged file:
/// running one would be a crash, not an error.
pub(crate) fn unseal<'a>(magic: &[u8; 8], format: u32, image: &'a [u8]) -> Result<&'a [u8], String> {
    let header = magic.len() + 4 + DIGEST;
    let (head, payload) = image.split_at_checked(header).ok_or("code image is truncated")?;
    if &head[..magic.len()] != magic || head[magic.len()..magic.len() + 4] != format.to_le_bytes() {
        return Err("not a code image of this format".to_string());
    }
    if head[magic.len() + 4..] != Sha256::digest(payload)[..] {
        return Err("code image is damaged".to_string());
    }
    Ok(payload)
}

/// The program in `image`, mapped and relocated for this process
/// ([`unseal`]).
pub fn load(image: &[u8]) -> Result<NativeProgram, String> {
    let payload = unseal(MAGIC, FORMAT, image)?;
    let mut r = Reader { bytes: payload, at: 0 };
    let reserve = r.u64()? as usize;
    let mut module = crate::jit_module(reserve)?;
    let sig = module.make_signature();
    for _ in 0..r.len()? {
        let name = r.text()?;
        let linkage = *LINKAGES.get(usize::from(r.u8()?)).ok_or("code image: bad linkage")?;
        module.declare_function(&name, linkage, &sig).map_err(|e| e.to_string())?;
    }
    for _ in 0..r.len()? {
        let id = FuncId::from_u32(r.u32()?);
        let align = r.u64()?;
        let bytes = r.bytes()?;
        let relocs = (0..r.len()?).map(|_| read_reloc(&mut r, false)).collect::<Result<Vec<_>, _>>()?;
        module.define_function_bytes(id, align, bytes, &relocs).map_err(|e| e.to_string())?;
    }
    module.finalize_definitions().map_err(|e| e.to_string())?;
    let mut entries = Vec::new();
    for _ in 0..r.len()? {
        let func = FuncId::from_u32(r.u32()?);
        let (pc, arity, reads, ret_words, flags, twin) = (r.u32()?, r.u16()?, r.u16()?, r.u8()?, r.u8()?, r.u32()?);
        // SAFETY: `build_entry` gave this function the `NativeEntryFn` ABI.
        let entry: NativeEntryFn = unsafe { std::mem::transmute::<*const u8, NativeEntryFn>(module.get_finalized_function(func)) };
        entries.push(NativeEntry { pc, arity, suspends: flags & 1 != 0, reads, ret_words, generator: flags & 2 != 0, cleanup: flags & 4 != 0, entry, data: 0, twin });
    }
    let mut sites = Vec::new();
    for _ in 0..r.len()? {
        let body_id = r.u32()?;
        let (file, start_byte, end_byte, scope) = (r.u32()?, r.u32()?, r.u32()?, r.u32()?);
        sites.push(NativeSite { body_id, loc: common::DebugLoc { file, start_byte, end_byte, scope } });
    }
    let compiled = (0..r.len()?).map(|_| r.text()).collect::<Result<Vec<_>, _>>()?;
    Ok(NativeProgram { entries, compiled, refused: Vec::new(), sites, image: None, spills: Vec::new(), keep: crate::Code::keep(module) })
}
