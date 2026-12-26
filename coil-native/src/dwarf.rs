//! DWARF for native code (docs/internals/embedding.md, phase 6): one
//! compile unit with a subprogram and a line table sequence per compiled
//! function, so a native debugger or profiler shows Coil function names and
//! source lines in a host that links an AOT object (`coil package --emit`),
//! in an executable linked with `--strip-symbols none`, or for a program a
//! host loaded (`coil_runtime_load`, registered with [`crate::gdb_jit`]).

use cranelift_object::object::write::{Object, Relocation as ObjReloc, SectionId as ObjSectionId, SymbolId};
use cranelift_object::object::{BinaryFormat, RelocationEncoding, RelocationFlags, RelocationKind, SectionKind};
use gimli::write::{
    Address, AttributeValue, CommonInformationEntry, DwarfUnit, Expression, Location, LocationList, UnitEntryId, EndianVec, FileId, FrameTable, LineProgram, LineString, Range, RangeList, RelocateWriter, Relocation, RelocationTarget, Sections,
};
use gimli::{Encoding, Format, LineEncoding, RunTimeEndian, SectionId};

/// One compiled function: where its code is, its name, code size and
/// `(start, end, loc)` source ranges.
pub(crate) struct DebugFunc<At> {
    pub(crate) at: At,
    pub(crate) name: String,
    pub(crate) len: u32,
    pub(crate) lines: Vec<(u32, u32, common::DebugLoc)>,
    /// How to unwind through its code, for `.debug_frame`.
    pub(crate) frame: Option<cranelift_codegen::isa::unwind::systemv::UnwindInfo>,
    /// Its named locals, each with where its value is over which code.
    pub(crate) locals: Vec<(common::DebugLocal, VarRanges)>,
}

impl<At> DebugFunc<At> {
    /// The same, with its code at `at` of where it was.
    pub(crate) fn placed<To>(self, at: impl FnOnce(At) -> To) -> DebugFunc<To> {
        let Self { at: was, name, len, lines, frame, locals } = self;
        DebugFunc { at: at(was), name, len, lines, frame, locals }
    }
}

/// Where a local's value is over a range of code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VarAt {
    /// In this DWARF register.
    Reg(u16),
    /// In memory at this offset from the canonical frame address.
    Cfa(i64),
}

/// A value's ranges of code and where it is over each: `(start, end, where)`.
pub(crate) type VarRanges = Vec<(u32, u32, VarAt)>;

/// Each debug label's ranges of code.
pub(crate) type LabelRanges = Vec<(u32, VarRanges)>;

/// A section's bytes and the relocations gimli asked for.
#[derive(Clone)]
struct Section {
    data: EndianVec<RunTimeEndian>,
    relocs: Vec<Relocation>,
}

impl RelocateWriter for Section {
    type Writer = EndianVec<RunTimeEndian>;

    fn writer(&self) -> &Self::Writer {
        &self.data
    }

    fn writer_mut(&mut self) -> &mut Self::Writer {
        &mut self.data
    }

    fn relocate(&mut self, r: Relocation) {
        self.relocs.push(r);
    }
}

/// Whether `f` has a source line.
fn has_line<At>(f: &DebugFunc<At>, debug: &common::ProgramDebug) -> bool {
    f.lines.iter().any(|l| line_of(debug, l.2).is_some())
}

/// The functions of `funcs` to describe: none when none has a line (a
/// program compiled at `-g0`, or one whose debug info names no source
/// file), else those with a line or unwind info (an entry stub has only
/// the latter, which a debugger needs to unwind through it).
fn described<'a, At>(funcs: &'a [DebugFunc<At>], debug: &common::ProgramDebug) -> Vec<&'a DebugFunc<At>> {
    if debug.source_files.is_empty() || !funcs.iter().any(|f| has_line(f, debug)) {
        return Vec::new();
    }
    funcs.iter().filter(|f| f.frame.is_some() || has_line(f, debug)).collect()
}

/// The DWARF sections for `funcs` (at least one), each function's code at
/// `at(k, f)`; with the target's `cie`, the functions' unwind info too.
fn build<At>(
    funcs: &[&DebugFunc<At>],
    debug: &common::ProgramDebug,
    cie: Option<CommonInformationEntry>,
    at: impl Fn(usize, &DebugFunc<At>) -> Address,
) -> Result<Sections<Section>, String> {
    let encoding = Encoding { format: Format::Dwarf32, version: 4, address_size: 8 };
    let dir = std::env::current_dir().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default();
    // The unit is named after the program's own first file a function's
    // code comes from (the prelude's files are `<coil>/…`).
    let main = funcs
        .iter()
        .flat_map(|f| &f.lines)
        .filter_map(|l| debug.source_files.get(l.2.file as usize))
        .find(|f| !f.starts_with("<coil>"))
        .unwrap_or(&debug.source_files[0])
        .clone();
    let mut dwarf = DwarfUnit::new(encoding);
    dwarf.unit.line_program = LineProgram::new(
        encoding,
        LineEncoding::default(),
        LineString::String(dir.clone().into_bytes()),
        None,
        LineString::String(main.clone().into_bytes()),
        None,
    );
    let dir_id = dwarf.unit.line_program.default_directory();
    let files: Vec<FileId> = debug
        .source_files
        .iter()
        .map(|f| dwarf.unit.line_program.add_file(LineString::String(f.clone().into_bytes()), dir_id, None))
        .collect();

    let root = dwarf.unit.root();
    let mut types = Types::default();
    let mut ranges = Vec::new();
    for (k, f) in funcs.iter().enumerate() {
        let at = at(k, f);
        ranges.push(Range::StartLength { begin: at, length: u64::from(f.len) });
        let lp = &mut dwarf.unit.line_program;
        let mut first = None;
        if has_line(f, debug) {
            lp.begin_sequence(Some(at));
        }
        for &(start, _end, loc) in &f.lines {
            let Some(line) = line_of(debug, loc) else { continue };
            let Some(&file) = files.get(loc.file as usize) else { continue };
            first.get_or_insert((file, line.line));
            let row = lp.row();
            row.address_offset = u64::from(start);
            row.file = file;
            row.line = u64::from(line.line);
            row.column = u64::from(line.column) + 1;
            lp.generate_row();
        }
        if first.is_some() {
            lp.end_sequence(u64::from(f.len));
        }

        let sub = dwarf.unit.add(root, gimli::DW_TAG_subprogram);
        let die = dwarf.unit.get_mut(sub);
        die.set(gimli::DW_AT_name, AttributeValue::String(f.name.clone().into_bytes()));
        die.set(gimli::DW_AT_external, AttributeValue::Flag(true));
        die.set(gimli::DW_AT_low_pc, AttributeValue::Address(at));
        die.set(gimli::DW_AT_high_pc, AttributeValue::Udata(u64::from(f.len)));
        if let Some((file, line)) = first {
            die.set(gimli::DW_AT_decl_file, AttributeValue::FileIndex(Some(file)));
            die.set(gimli::DW_AT_decl_line, AttributeValue::Udata(u64::from(line)));
        }
        if f.locals.is_empty() {
            continue;
        }
        let mut cfa = Expression::new();
        cfa.op(gimli::DW_OP_call_frame_cfa);
        dwarf.unit.get_mut(sub).set(gimli::DW_AT_frame_base, AttributeValue::Exprloc(cfa));
        for (local, ranges) in &f.locals {
            let list: Vec<Location> = ranges
                .iter()
                .map(|&(start, end, place)| Location::StartEnd { begin: offset(at, start), end: offset(at, end), data: var_expr(place) })
                .collect();
            if list.is_empty() {
                continue;
            }
            let ty = types.of(&mut dwarf.unit, root, local);
            let list = dwarf.unit.locations.add(LocationList(list));
            let tag = if local.param { gimli::DW_TAG_formal_parameter } else { gimli::DW_TAG_variable };
            let var = dwarf.unit.add(sub, tag);
            let die = dwarf.unit.get_mut(var);
            die.set(gimli::DW_AT_name, AttributeValue::String(local.name.clone().into_bytes()));
            die.set(gimli::DW_AT_type, AttributeValue::UnitRef(ty));
            die.set(gimli::DW_AT_location, AttributeValue::LocationListRef(list));
            if let Some(&file) = files.get(local.file as usize) {
                die.set(gimli::DW_AT_decl_file, AttributeValue::FileIndex(Some(file)));
            }
        }
    }
    let ranges = dwarf.unit.ranges.add(RangeList(ranges));
    let cu = dwarf.unit.get_mut(root);
    cu.set(gimli::DW_AT_producer, AttributeValue::String(b"coil".to_vec()));
    // No DWARF language code names Coil; C reads its names as they are.
    cu.set(gimli::DW_AT_language, AttributeValue::Language(gimli::DW_LANG_C99));
    cu.set(gimli::DW_AT_name, AttributeValue::String(main.into_bytes()));
    cu.set(gimli::DW_AT_comp_dir, AttributeValue::String(dir.into_bytes()));
    cu.set(gimli::DW_AT_low_pc, AttributeValue::Address(Address::Constant(0)));
    cu.set(gimli::DW_AT_ranges, AttributeValue::RangeListRef(ranges));

    let mut sections = Sections::new(Section { data: EndianVec::new(RunTimeEndian::Little), relocs: Vec::new() });
    dwarf.write(&mut sections).map_err(|e| format!("DWARF: {e}"))?;
    if let Some(cie) = cie {
        let mut frames = FrameTable::default();
        let cie = frames.add_cie(cie);
        for (k, f) in funcs.iter().enumerate() {
            if let Some(frame) = &f.frame {
                frames.add_fde(cie, frame.to_fde(at(k, f)));
            }
        }
        frames.write_debug_frame(&mut sections.debug_frame).map_err(|e| format!("DWARF: {e}"))?;
    }
    Ok(sections)
}

/// Add the debug sections for `funcs` to `obj`, each function's code at its
/// symbol. Nothing when no function has a line.
pub(crate) fn write(obj: &mut Object, funcs: &[DebugFunc<SymbolId>], debug: &common::ProgramDebug, cie: Option<CommonInformationEntry>) -> Result<(), String> {
    let funcs = described(funcs, debug);
    if funcs.is_empty() {
        return Ok(());
    }
    let sections = build(&funcs, debug, cie, |k, _| Address::Symbol { symbol: k, addend: 0 })?;

    // Every section first: a relocation may name a later one.
    let macho = obj.format() == BinaryFormat::MachO;
    let mut written: Vec<(SectionId, ObjSectionId, Vec<u8>, Vec<Relocation>)> = Vec::new();
    sections
        .for_each(|id, s| -> Result<(), String> {
            if s.data.slice().is_empty() {
                return Ok(());
            }
            let name = if macho { format!("__{}", &id.name()[1..]) } else { id.name().to_string() };
            let segment = obj.segment_name(cranelift_object::object::write::StandardSegment::Debug).to_vec();
            let sid = obj.add_section(segment, name.into_bytes(), SectionKind::Debug);
            written.push((id, sid, s.data.slice().to_vec(), s.relocs.clone()));
            Ok(())
        })?;
    let placed: Vec<(SectionId, ObjSectionId)> = written.iter().map(|w| (w.0, w.1)).collect();
    let coff = obj.format() == BinaryFormat::Coff;
    for (id, sid, mut data, relocs) in written {
        let mut pending = Vec::new();
        for r in &relocs {
            match r.target {
                RelocationTarget::Symbol(k) => pending.push((r, funcs[k].at, RelocationKind::Absolute)),
                RelocationTarget::Section(target) => {
                    if macho {
                        // Mach-O's linker leaves DWARF in the objects: an
                        // offset into a section is the plain number.
                        let bytes = (r.addend as u64).to_le_bytes();
                        let n = usize::from(r.size);
                        data[r.offset..r.offset + n].copy_from_slice(&bytes[..n]);
                        continue;
                    }
                    let Some(&(_, t)) = placed.iter().find(|p| p.0 == target) else {
                        return Err(format!("DWARF: {} names {}, which is empty", id.name(), target.name()));
                    };
                    let kind = if coff { RelocationKind::SectionOffset } else { RelocationKind::Absolute };
                    pending.push((r, obj.section_symbol(t), kind));
                }
            }
        }
        obj.set_section_data(sid, data, 1);
        for (r, symbol, kind) in pending {
            let flags = RelocationFlags::Generic { kind, encoding: RelocationEncoding::Generic, size: r.size * 8 };
            obj.add_relocation(sid, ObjReloc { offset: r.offset as u64, symbol, addend: r.addend, flags }).map_err(|e| format!("DWARF: {e}"))?;
        }
    }
    Ok(())
}

/// The DWARF of a program compiled for a process to map
/// ([`crate::coil_jit`]), before its code has an address: that process makes
/// the object a debugger reads of it ([`DebugImage::object`]).
pub(crate) struct DebugImage {
    /// Each function described: which it is in the program's module, its
    /// name and code size.
    pub(crate) funcs: Vec<(u32, String, u32)>,
    pub(crate) sections: Vec<DebugSection>,
}

/// One section of a [`DebugImage`].
pub(crate) struct DebugSection {
    pub(crate) name: String,
    pub(crate) data: Vec<u8>,
    /// Where an address goes in `data`: the function (an index in
    /// [`DebugImage::funcs`]) and the offset in it.
    pub(crate) addresses: Vec<(u32, u32, u64)>,
}

/// The DWARF for `funcs`, each function known by its number. `None` when no
/// function has a line.
pub(crate) fn debug_image(funcs: &[DebugFunc<u32>], debug: &common::ProgramDebug, cie: Option<CommonInformationEntry>) -> Result<Option<DebugImage>, String> {
    let funcs = described(funcs, debug);
    if funcs.is_empty() {
        return Ok(None);
    }
    let mut sections = Vec::new();
    build(&funcs, debug, cie, |k, _| Address::Symbol { symbol: k, addend: 0 })?.for_each(|id, s| -> Result<(), String> {
        if s.data.slice().is_empty() {
            return Ok(());
        }
        let mut data = s.data.slice().to_vec();
        let mut addresses = Vec::new();
        for r in &s.relocs {
            match r.target {
                // A section's offsets are its own: with every section at 0
                // in the file's address space, an offset into one is the
                // plain number.
                RelocationTarget::Section(_) => {
                    let bytes = (r.addend as u64).to_le_bytes();
                    let n = usize::from(r.size);
                    data[r.offset..r.offset + n].copy_from_slice(&bytes[..n]);
                }
                RelocationTarget::Symbol(k) if r.size == 8 => addresses.push((r.offset as u32, k as u32, r.addend as u64)),
                RelocationTarget::Symbol(_) => return Err(format!("DWARF: {} has an address of {} bytes", id.name(), r.size)),
            }
        }
        sections.push(DebugSection { name: id.name().to_string(), data, addresses });
        Ok(())
    })?;
    Ok(Some(DebugImage { funcs: funcs.iter().map(|f| (f.at, f.name.clone(), f.len)).collect(), sections }))
}

impl DebugImage {
    /// An in-memory ELF object describing the code for a debugger
    /// ([`crate::gdb_jit`]), with each function at `at` of its number: the
    /// DWARF, and a `.text` section (no bytes, at the code's address) over
    /// all of it.
    ///
    /// GDB reads it as LLVM's JIT registers its objects: a relocatable file
    /// whose sections sit at their load addresses, so the DWARF's addresses
    /// are the code's own and nothing needs relocating.
    pub(crate) fn object(self, at: impl Fn(u32) -> u64) -> Result<Vec<u8>, String> {
        use cranelift_object::object::write::{Symbol, SymbolSection};
        use cranelift_object::object::{SymbolFlags, SymbolKind, SymbolScope};
        let at: Vec<u64> = self.funcs.iter().map(|f| at(f.0)).collect();
        let (arch, endian) = host_arch()?;
        let mut obj = Object::new(BinaryFormat::Elf, arch, endian);
        let lo = at.iter().copied().min().unwrap_or(0);
        let hi = at.iter().zip(&self.funcs).map(|(at, f)| at + u64::from(f.2)).max().unwrap_or(0);
        // No bytes: a `NOBITS` section with `.text`'s flags (`append_bss` is
        // only for uninitialized sections).
        let text = obj.add_section(Vec::new(), b".text".to_vec(), SectionKind::UninitializedData);
        let section = obj.section_mut(text);
        section.append_bss(hi - lo, 16);
        {
            use cranelift_object::object::elf::{SHF_ALLOC, SHF_EXECINSTR, SHT_NOBITS};
            section.flags = cranelift_object::object::SectionFlags::Elf { sh_type: SHT_NOBITS, sh_flags: SHF_ALLOC | SHF_EXECINSTR };
        }
        for (at, (_, name, len)) in at.iter().zip(&self.funcs) {
            obj.add_symbol(Symbol {
                name: name.clone().into_bytes(),
                value: at - lo,
                size: u64::from(*len),
                kind: SymbolKind::Text,
                scope: SymbolScope::Compilation,
                weak: false,
                section: SymbolSection::Section(text),
                flags: SymbolFlags::None,
            });
        }
        for mut s in self.sections {
            for (offset, k, addend) in s.addresses {
                let f = at.get(k as usize).ok_or("DWARF: an address of no function")?;
                let offset = offset as usize;
                s.data.get_mut(offset..offset + 8).ok_or("DWARF: an address past its section")?.copy_from_slice(&(f + addend).to_le_bytes());
            }
            let sid = obj.add_section(Vec::new(), s.name.into_bytes(), SectionKind::Debug);
            obj.set_section_data(sid, s.data, 1);
        }
        let mut bytes = obj.write().map_err(|e| format!("DWARF: {e}"))?;
        place_nobits(&mut bytes, b".text", lo)?;
        Ok(bytes)
    }
}

/// The host's architecture and byte order, for [`DebugImage::object`].
fn host_arch() -> Result<(cranelift_object::object::Architecture, cranelift_object::object::Endianness), String> {
    use cranelift_object::object::{Architecture, Endianness};
    let arch = if cfg!(target_arch = "x86_64") {
        Architecture::X86_64
    } else if cfg!(target_arch = "aarch64") {
        Architecture::Aarch64
    } else if cfg!(target_arch = "riscv64") {
        Architecture::Riscv64
    } else if cfg!(target_arch = "s390x") {
        Architecture::S390x
    } else {
        return Err("DWARF: no JIT debug image for this architecture".to_string());
    };
    let endian = if cfg!(target_endian = "little") { Endianness::Little } else { Endianness::Big };
    Ok((arch, endian))
}

/// Place the section `name` of the 64-bit ELF `elf` at `addr` (`sh_addr`,
/// which the writer leaves at 0) and make it hold no bytes in the file
/// (`SHT_NOBITS`): the code is in memory, not in the object.
fn place_nobits(elf: &mut [u8], name: &[u8], addr: u64) -> Result<(), String> {
    let big = elf.get(5) == Some(&2);
    let rd = |b: &[u8], at: usize, n: usize| -> Option<u64> {
        let s = b.get(at..at + n)?;
        let mut v = 0u64;
        for i in 0..n {
            let byte = if big { s[i] } else { s[n - 1 - i] };
            v = (v << 8) | u64::from(byte);
        }
        Some(v)
    };
    let bad = || "DWARF: the JIT debug image is not a 64-bit ELF file".to_string();
    if elf.get(..5) != Some(b"\x7fELF\x02") {
        return Err(bad());
    }
    let shoff = rd(elf, 0x28, 8).ok_or_else(bad)? as usize;
    let shentsize = rd(elf, 0x3a, 2).ok_or_else(bad)? as usize;
    let shnum = rd(elf, 0x3c, 2).ok_or_else(bad)? as usize;
    let shstrndx = rd(elf, 0x3e, 2).ok_or_else(bad)? as usize;
    let header = |i: usize| shoff + i * shentsize;
    let strtab = rd(elf, header(shstrndx) + 0x18, 8).ok_or_else(bad)? as usize;
    for i in 0..shnum {
        let at = strtab + rd(elf, header(i), 4).ok_or_else(bad)? as usize;
        if elf.get(at..at + name.len() + 1).is_some_and(|n| &n[..name.len()] == name && n[name.len()] == 0) {
            const SHT_NOBITS: u32 = 8;
            let kind = if big { SHT_NOBITS.to_be_bytes() } else { SHT_NOBITS.to_le_bytes() };
            elf.get_mut(header(i) + 4..header(i) + 8).ok_or_else(bad)?.copy_from_slice(&kind);
            let bytes = if big { addr.to_be_bytes() } else { addr.to_le_bytes() };
            elf.get_mut(header(i) + 0x10..header(i) + 0x18).ok_or_else(bad)?.copy_from_slice(&bytes);
            return Ok(());
        }
    }
    Err(format!("DWARF: the JIT debug image has no {}", String::from_utf8_lossy(name)))
}

/// `at` moved on by `n` bytes.
fn offset(at: Address, n: u32) -> Address {
    match at {
        Address::Constant(a) => Address::Constant(a + u64::from(n)),
        Address::Symbol { symbol, addend } => Address::Symbol { symbol, addend: addend + i64::from(n) },
    }
}

/// The DWARF location of a value at `place`.
fn var_expr(place: VarAt) -> Expression {
    let mut e = Expression::new();
    match place {
        VarAt::Reg(r) => e.op_reg(gimli::Register(r)),
        VarAt::Cfa(off) => {
            e.op(gimli::DW_OP_call_frame_cfa);
            e.op_consts(off);
            e.op(gimli::DW_OP_plus);
        }
    }
    e
}

/// The type entries of a unit, each made once.
#[derive(Default)]
struct Types {
    made: std::collections::HashMap<(u8, String), UnitEntryId>,
}

impl Types {
    /// The type of `local`: a base type for a scalar, a pointer to a
    /// structure of the type's name for a heap reference (the fields are
    /// not described), a word of the type's name otherwise.
    fn of(&mut self, unit: &mut gimli::write::Unit, root: UnitEntryId, local: &common::DebugLocal) -> UnitEntryId {
        use common::var_kind;
        let key = (local.kind, local.ty.clone());
        if let Some(&id) = self.made.get(&key) {
            return id;
        }
        let name = AttributeValue::String(local.ty.clone().into_bytes());
        let base = |unit: &mut gimli::write::Unit, enc: gimli::DwAte, size: u64| {
            let id = unit.add(root, gimli::DW_TAG_base_type);
            let die = unit.get_mut(id);
            die.set(gimli::DW_AT_name, name.clone());
            die.set(gimli::DW_AT_encoding, AttributeValue::Encoding(enc));
            die.set(gimli::DW_AT_byte_size, AttributeValue::Udata(size));
            id
        };
        let id = match local.kind {
            var_kind::INT => base(unit, gimli::DW_ATE_signed, 8),
            var_kind::FLOAT => base(unit, gimli::DW_ATE_float, 8),
            var_kind::BOOL => base(unit, gimli::DW_ATE_boolean, 1),
            var_kind::BYTE => base(unit, gimli::DW_ATE_unsigned_char, 1),
            var_kind::REF => {
                let object = unit.add(root, gimli::DW_TAG_structure_type);
                let die = unit.get_mut(object);
                die.set(gimli::DW_AT_name, name.clone());
                die.set(gimli::DW_AT_declaration, AttributeValue::Flag(true));
                let id = unit.add(root, gimli::DW_TAG_pointer_type);
                let die = unit.get_mut(id);
                die.set(gimli::DW_AT_type, AttributeValue::UnitRef(object));
                die.set(gimli::DW_AT_byte_size, AttributeValue::Udata(8));
                id
            }
            _ => base(unit, gimli::DW_ATE_unsigned, 8),
        };
        self.made.insert(key, id);
        id
    }
}

/// `loc`'s line and column, when the program kept them.
fn line_of(debug: &common::ProgramDebug, loc: common::DebugLoc) -> Option<common::DebugLine> {
    let (_, line) = debug.line_of(loc)?;
    (line.line > 0).then_some(line)
}
