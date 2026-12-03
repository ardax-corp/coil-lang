//! DWARF for an AOT object (docs/internals/embedding.md, phase 6): one
//! compile unit with a subprogram and a line table sequence per compiled
//! function, so a native debugger or profiler shows Coil function names and
//! source lines in a host that links the object (`coil package --emit`), or
//! in an executable linked with `--strip-symbols none`.

use cranelift_object::object::write::{Object, Relocation as ObjReloc, SectionId as ObjSectionId, SymbolId};
use cranelift_object::object::{BinaryFormat, RelocationEncoding, RelocationFlags, RelocationKind, SectionKind};
use gimli::write::{
    Address, AttributeValue, DwarfUnit, EndianVec, FileId, LineProgram, LineString, Range, RangeList, RelocateWriter, Relocation, RelocationTarget, Sections,
};
use gimli::{Encoding, Format, LineEncoding, RunTimeEndian, SectionId};

/// One compiled function: its symbol, name, code size and `(start, end,
/// loc)` source ranges.
pub(crate) struct DebugFunc {
    pub(crate) symbol: SymbolId,
    pub(crate) name: String,
    pub(crate) len: u32,
    pub(crate) lines: Vec<(u32, u32, common::DebugLoc)>,
}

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

/// Add the debug sections for `funcs` to `obj`. Nothing when no function
/// has a line (a program compiled at `-g0`).
pub(crate) fn write(obj: &mut Object, funcs: &[DebugFunc], debug: &common::ProgramDebug) -> Result<(), String> {
    let funcs: Vec<&DebugFunc> = funcs.iter().filter(|f| f.lines.iter().any(|l| line_of(debug, l.2).is_some())).collect();
    if funcs.is_empty() || debug.source_files.is_empty() {
        return Ok(());
    }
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
    let mut ranges = Vec::new();
    for (k, f) in funcs.iter().enumerate() {
        let at = Address::Symbol { symbol: k, addend: 0 };
        ranges.push(Range::StartLength { begin: at, length: u64::from(f.len) });
        let lp = &mut dwarf.unit.line_program;
        lp.begin_sequence(Some(at));
        let mut first = None;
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
        lp.end_sequence(u64::from(f.len));

        let die = dwarf.unit.add(root, gimli::DW_TAG_subprogram);
        let die = dwarf.unit.get_mut(die);
        die.set(gimli::DW_AT_name, AttributeValue::String(f.name.clone().into_bytes()));
        die.set(gimli::DW_AT_external, AttributeValue::Flag(true));
        die.set(gimli::DW_AT_low_pc, AttributeValue::Address(at));
        die.set(gimli::DW_AT_high_pc, AttributeValue::Udata(u64::from(f.len)));
        if let Some((file, line)) = first {
            die.set(gimli::DW_AT_decl_file, AttributeValue::FileIndex(Some(file)));
            die.set(gimli::DW_AT_decl_line, AttributeValue::Udata(u64::from(line)));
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
                RelocationTarget::Symbol(k) => pending.push((r, funcs[k].symbol, RelocationKind::Absolute)),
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

/// `loc`'s line and column, when the program kept them.
fn line_of(debug: &common::ProgramDebug, loc: common::DebugLoc) -> Option<common::DebugLine> {
    let (_, line) = debug.line_of(loc)?;
    (line.line > 0).then_some(line)
}
