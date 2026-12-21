//! Native 64-bit text profile. Borrow argv and literals for the process lifetime.
//! A join transfers exactly one allocation to its unique success edge.
use super::*;
mod blocks;
mod boxed;
mod channel;
mod child;
mod file;
mod image;
mod loader;
mod keyed;
mod output;
mod product;
mod origins;
mod managed;
mod frame;
mod native_image;
mod native_owner;
mod read;
mod result;
mod snapshot;
mod structured;
mod stream;
use MirInst::*;
use cranelift_object::ObjectModule;
use std::string::String as Text;

use std::collections::BTreeMap;
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Kind {
    Word,
    Key(Label),
    WorkRows,
    Fieldless(u32),
    DynamicTag,
    Inline(structured::Shape),
    RecordRows(u32),
    BlockList,
    Indexed { key: u32, optional: bool },
    ScalarPair,
    Structured(structured::Shape),
    Float,
    NativeOwner,
    Text,
    Method(i64, Label),
    Table,
    Bytes,
    Owned,
    Vector,
    VectorResult,
    RowGroup(usize),
    NativeImage(u32),
    ProcTable([u32;2]),
    TextResult,
    ScalarTextResult,
    TwoTextResult,
    TextBoolResult,
    TextProduct(product::Layout),
    PairRows,
    RecordIdentity(usize),
    ReturnedRecord(u32),
    ErrorOnly,
    Rows,
    IndependentRows,
    Tagged,
    OwnedTagged,
    Pair,
    TextPair,
    FallibleScalar,
    FallibleTextRecord,
    FallibleWord,
    OptionalRecord,
    OptionalText,
    Record(u32),
    Exclusive(u32),
    Presence,
    Stream,
    Output(i64,Label,Label),
    Writer,
    Reader,
    ByteResult,
    Packed,
    Words,
    FileText,
    IoStatus,
    Child,
    ExitCode,
}
pub(super) struct Pool<'a> {
    startup: &'a Startup,
    pub owns: bool,
    pub checked_index: bool,
    pub sync_output: bool,
    pub retry_output: bool,
    pub children: bool,
    pub process_text: bool,
    pub metadata: bool,
    pub blocks: bool,
    pub directory: bool,
    pub wall_time: bool,
    pub linux_gnu_x64: bool,
    pub string_hash: bool,
    pub float_text: bool,
    pub mkdir: bool,
    pub files: bool,
    pub fallible: BTreeSet<u32>,
    pub ordinary: BTreeSet<u32>,
    pub strings: &'a [Text],
    pub values: Vec<Text>,

    imports: &'a [&'a str],
    slots: &'a [[u32; 3]],
    abi: crate::CAbi,
    indexed: BTreeSet<u32>,
    shapes: BTreeMap<u32, Vec<managed::Field>>,
    active: BTreeSet<u32>,
    provisional: BTreeMap<u32, (Vec<Kind>, Kind)>,
    folded: BTreeMap<u32, Vec<(usize, i64)>>,
    signatures: BTreeMap<Text, MirExternSig>,
    null_args: BTreeMap<Text, BTreeSet<usize>>,
    pub returns: bootstrap_native::Returns,
    // Parameter positions proved to append owned strings, through a
    // caller-owned place. Cached calls must satisfy the same preconditions.
    independent_results: BTreeSet<u32>,
    row_writers: BTreeMap<u32, Vec<usize>>,
    row_appends: BTreeMap<u32, Vec<usize>>,
    row_sources: BTreeMap<u32, BTreeSet<usize>>,
    pub functions: BTreeMap<u32, (Vec<Kind>, Kind, MirFunc)>,
    pub failure: Text,
}
pub(super) fn host(i: &MirInst, name: &str) -> bool {
    matches!(i,HostInvoke{native_id,..} if Some(*native_id as usize)==common::host_native_id(name))
}
pub(super) fn uses_args(f: &MirFunc) -> bool {
    f.blocks
        .iter()
        .any(|b| b.insts.iter().any(|i| host(i, "env_args")))
}
// These operations borrow paths and return Result<unit, IoError>.
// Only status-consuming callers can use the scalar adapter.
fn path_status(i: &MirInst, linux_gnu_x64: bool) -> Option<(usize, &'static str)> {
    if host(i, "fs_rename") {
        Some((2, "rf_rename"))
    } else if host(i, "fs_remove_file") {
        Some((1, "rf_unlink"))
    } else if linux_gnu_x64 && host(i, "fs_remove_dir_all") {
        Some((1, "rf_remove_tree"))
    } else if linux_gnu_x64 && host(i, "fs_symlink") {
        Some((2, "rf_symlink"))
    } else {
        None
    }
}

fn fresh(types: &mut Vec<MirTy>) -> ValueId {
    let v = ValueId(types.len() as u32);
    types.push(MirTy::I64);
    v
}
fn constant(types: &mut Vec<MirTy>, out: &mut Vec<MirInst>, n: i64) -> ValueId {
    let dest = fresh(types);
    out.push(Const {
        dest,
        c: MirConst::I64(n),
    });
    dest
}
fn specialize_words(f: &mut MirFunc, facts: &[(usize, i64)]) -> Option<()> {
    let mut defs = Vec::new();
    for &(index, n) in facts {
        let param = *f.params.get(index)?;
        if f.types[param.index()] != MirTy::I64 {
            return None;
        }
        let dest = fresh(&mut f.types);
        f.map_values(|v| if v == param { dest } else { v });
        defs.push(Const {
            dest,
            c: MirConst::I64(n),
        });
    }
    f.blocks[f.entry.index()].insts.splice(0..0, defs);
    native_mir::sccp(f);
    f.verify().ok()?;
    f.verify_dominance().ok()?;
    Some(())
}

fn returns(b: &MirBlock, v: ValueId) -> bool {
    matches!(b.term,Some(Terminator::Return{lo:Some(x),hi:None,ref more}) if more.is_empty() && x==v)
}
pub(super) fn spawns(f: &MirFunc) -> bool {
    f.blocks
        .iter()
        .any(|b| b.insts.iter().any(|i| host(i, "thread_spawn")))
}
impl<'a> Pool<'a> {
    fn index_message(values: &mut Vec<Text>, name: &str, loc: Option<&str>) -> Option<i64> {
        Self::trap_message(values, name, loc, "index out of bounds")
    }
    fn trap_message(values: &mut Vec<Text>, name: &str, loc: Option<&str>, message:&str) -> Option<i64> {
        let mut line = common::panic_header(message, loc);
        if let Some(loc) = loc {
            line.push_str(&format!("\n  in {name} at {loc}"));
        }
        if line.contains('\0') {
            return None;
        }
        let key = values.len() as i64;
        values.push(line);
        Some(key)
    }

    pub(super) fn new(
        startup: &'a Startup,
        strings: &'a [Text],

        imports: &'a [&'a str],
        slots: &'a [[u32; 3]],
        abi: crate::CAbi,
    ) -> Self {
        Self {
            startup,
            owns: false,
            checked_index: false,
            sync_output: false,
            retry_output: false,
            children: false,
            process_text: false,
            metadata: false,
            directory: false,
            wall_time: false,
            blocks: false,
            linux_gnu_x64: false,
            string_hash: false,
            float_text: false,
            mkdir: false,
            files: false,
            fallible: BTreeSet::new(),
            ordinary:BTreeSet::new(),
            strings,

            imports,
            slots,
            abi,
            values: startup.literals.clone(),
            indexed: BTreeSet::new(),
            shapes: BTreeMap::new(),
            active: BTreeSet::new(),
            provisional: BTreeMap::new(),
            folded: BTreeMap::new(),
            // Parameter positions proved to append owned strings, through a
            // caller-owned place. Cached calls must satisfy the same preconditions.
            independent_results: BTreeSet::new(),
            row_writers: BTreeMap::new(),
            row_appends: BTreeMap::new(),
            row_sources: BTreeMap::new(),
            functions: BTreeMap::new(),
            signatures: BTreeMap::new(),
            null_args: BTreeMap::new(),
            returns: BTreeMap::new(),
            failure: Text::new(),
        }
    }
    pub(super) fn function(
        &mut self,
        target: Label,
        mut params: Vec<Kind>,
        facts: Vec<(usize, i64)>,
        bodies: &[NativeBody],
    ) -> Option<Kind> {
        // Share a read-only receiver signature across mutable and immutable
        // callers only when every direct use is a projection. Field access
        // is then verified under the weaker shared permission below.
        if params.iter().any(|k| matches!(k, Kind::Exclusive(_))) {
            let f = &bodies.iter().find(|w| w.entry == Some(target))?.mir;
            for (&id, kind) in f.params.iter().zip(&mut params) {
                if let Kind::Exclusive(key) = *kind
                    && f.blocks.iter().all(|b| {
                        b.term.as_ref().is_some_and(|t| !t.uses().any(|v| v == id))
                            && b.insts.iter().all(|i| {
                                matches!(i, ProductLoad { .. }) || !i.operands().contains(&id)
                            })
                    })
                {
                    *kind = Kind::Record(key);
                }
            }
        }
        if let Some((prior, result, _)) = self.functions.get(&target.0) {
            if self
                .folded
                .get(&target.0)
                .is_some_and(|required| !required.iter().all(|fact| facts.contains(fact)))
            {
                self.failure = format!(
                    "conflicting constant arguments to specialized helper {}",
                    target.0
                );
                return None;
            }
            if prior != &params {
                self.failure.push_str(&format!(
                    ": incompatible argument ownership {params:?}, previously {prior:?}"
                ));
                return None;
            }
            return Some(*result);
        }
        // Close a cycle only on the exact signature already being
        // checked. Treat this edge as fallible even before its body is
        // known so cleanup cannot assume an unverified no-unwind call.
        if let Some((prior, result)) = self.provisional.get(&target.0) {
            if prior != &params {
                return None;
            }
            self.fallible.insert(target.0);
            return Some(*result);
        }
        if self.active.len() >= 64 || !self.active.insert(target.0) {
            return None;
        }
        let mut f = bodies.iter().find(|w| w.entry == Some(target))?.mir.clone();
        for (position, kind) in params.iter().enumerate() {
            if *kind == Kind::DynamicTag {
                let input = *f.params.get(position)?;
                boxed::dynamic_tag(&mut f, input)?;
            }
            if let Kind::Fieldless(tag) = kind {
                let input = *f.params.get(position)?;
                boxed::specialize_tag(&mut f, input, *tag)?;
            }
        }
        // A dictionary guard can have an unreachable panic edge. Keep the
        // ordinary ABI and let the compiler prove dead edges from call-site
        // literals. Every subsequent use of this body must agree with them.
        if !facts.is_empty()
            && !params.contains(&Kind::BlockList)
            && !f.blocks.iter().any(|b| {
                b.insts
                    .iter()
                    .any(|i| host(i, "string_slice_bytes") || host(i, "string_byte_at"))
            })
            && f.cleanup.is_none()
            && f.blocks
                .iter()
                .any(|b| b.insts.iter().any(|i| matches!(i, Panic { .. })))
        {
            specialize_words(&mut f, &facts)?;
            self.folded.insert(target.0, facts);
        }
        self.startup.registry.receiver(target, &mut f)?;
        let deferred=cleanup::normal_edges(&mut f)?;
        let outer = std::mem::take(&mut self.owns);
        let table=if self.startup.vulkan_loader && params==[Kind::Word] && f.ret_ty==Some(MirTy::HeapRef) && f.blocks.iter().any(|b| b.insts.iter().any(|i| matches!(i,ExternCall{sig,..} if sig.ret==common::tag::PTR))) {
            let mut probe=f.clone();
            loader::table(&mut probe,self.strings).inspect(|_|{f=probe;})
        }else{None};
        let result = if let Some((slots,[create,destroy]))=table {
            f.ret_ty=Some(MirTy::Bool);
            if self.prepare(&mut f,bodies,&params,Some(target))?!=Kind::Word{return None}
            let Some(Terminator::Return{hi,more,..})=&mut f.blocks.last_mut()?.term else{return None};
            *hi=Some(create);
            more.push(destroy);
            f.set_wide_result(&[MirTy::Bool,MirTy::I64,MirTy::I64]);
            Kind::ProcTable(slots)
        }else if let [Kind::Method(abi,method),Kind::Text]=params.as_slice(){
            self.failure=format!("{}: unverified dictionary method",f.name);
            output::specialize_method(&mut f,*abi,*method,bodies)?;
            product::distribute_default(&mut f,&self.startup.registry)?;
            self.prepare(&mut f,bodies,&[Kind::Text,Kind::Text],Some(target))?
        }else if let [kind @ Kind::Output(..),Kind::Bytes]=params.as_slice(){
            self.failure=format!("{}: unsupported stream interface",f.name);
            if !self.sync_output || !self.checked_index{return None}
            self.retry_output=true;
            output::writer(&mut f,*kind,bodies)?;
            self.file_body(&mut f,bodies,&params)?;
            Kind::IoStatus
        } else if params == [Kind::Reader] {
            self.failure = format!("{}: unsupported reader", f.name);
            read::lower(&mut f, bodies, &mut self.failure)?;
            Kind::ByteResult
        } else if matches!(params.first(), Some(Kind::Writer))
            || (!stream::needed(&f) && (params == [Kind::Text, Kind::Bytes] || params == [Kind::Text])
                && f.blocks
                    .iter()
                    .flat_map(|b| &b.insts)
                    .any(|i| host(i, "open")))
        {
            self.failure = format!("{}: unsupported file or descriptor lifetime", f.name);
            if !self.sync_output || !self.checked_index {
                return None;
            }
            self.files = true;
            self.file_body(&mut f, bodies, &params)?;
            if params == [Kind::Text] {
                Kind::ByteResult
            } else {
                Kind::IoStatus
            }
        } else {
            self.prepare(&mut f, bodies, &params, Some(target))?
        };
        self.failure = format!(
            "{}: unsupported native instruction after ownership lowering",
            f.name
        );
        specialize(&mut f, bodies, &[], true, true)?;
        if cleanup::ordinary(&f,&self.ordinary){self.ordinary.insert(target.0);}else if deferred{return None}
        if !cleanup::no_unwind(&f, &self.fallible) {
            if self.owns {
                self.failure = format!(
                    "{}: potentially unwinding operation in owning frame",
                    f.name
                );
                return None;
            }
            self.fallible.insert(target.0);
        }
        self.owns = outer;
        if let Some((prior, expected)) = self.provisional.remove(&target.0)
            && (expected != result || prior != params)
        {
            return None;
        }
        self.active.remove(&target.0);
        self.functions.insert(target.0, (params, result, f));
        Some(result)
    }

    // An empty pointer vector has no observable element representation.
    // Recover a *known* read-only layout through wrappers that only add
    // default arguments. Never reinterpret a populated prefix, synthesize a
    // writable place, or specialize a wrapper on the absence of elements.
    fn empty_contract(&self, mut target: Label, mut arg: usize, bodies: &[NativeBody]) -> Option<Kind> {
        let mut seen = BTreeSet::new();
        while seen.insert(target.0) {
            if let Some((inputs, _, _)) = self.functions.get(&target.0) {
                if self.row_writers.contains_key(&target.0) || self.row_appends.contains_key(&target.0) {
                    return None;
                }
                return inputs.get(arg).copied().filter(|k| matches!(k, Kind::Rows | Kind::PairRows));
            }
            let f = &bodies.iter().find(|b| b.entry == Some(target))?.mir;
            let [block] = f.blocks.as_slice() else { return None };
            let (Call { dest, target: next, args, .. }, prefix) = block.insts.split_last()? else { return None };
            if !returns(block, *dest) || !prefix.iter().all(|i|
                matches!(i, Call { target, args, .. } if args.is_empty() && empty_view(*target,bodies) == Some(Kind::Vector))) {
                return None;
            }
            let source = f.params.get(arg)?;
            if args.iter().filter(|v| *v == source).count() != 1 { return None; }
            arg = args.iter().position(|v| v == source)?;
            target = *next;
        }
        None
    }

    fn literal(
        &mut self,
        types: &mut Vec<MirTy>,
        out: &mut Vec<MirInst>,
        dest: ValueId,
        idx: u32,
    ) -> Option<()> {
        let s = self.strings.get(idx as usize)?;
        if s.contains('\0') {
            return None;
        }
        let i = constant(types, out, self.values.len() as i64);
        self.values.push(s.clone());
        out.push(direct(dest, "rf_literal", &[i]));
        Some(())
    }
    pub(super) fn worker(&mut self, f: &MirFunc) -> Option<MirFunc> {
        let [arg] = f.params.as_slice() else {
            return None;
        };
        let [b] = f.blocks.as_slice() else {
            return None;
        };
        let [
            String { dest: lit, idx },
            HostInvoke {
                dest,
                dest_hi: None,
                native_id: common::STRING_CONCAT_ID,
                args,
                ..
            },
        ] = b.insts.as_slice()
        else {
            return None;
        };
        if f.cleanup.is_some()
            || f.types[arg.index()] != MirTy::HeapRef
            || f.ret_ty != Some(MirTy::HeapRef)
            || !returns(b, *dest)
            || !(args.as_slice() == [*lit, *arg] || args.as_slice() == [*arg, *lit])
        {
            return None;
        }
        let mut w = f.clone();
        w.types.fill(MirTy::I64);
        w.ret_ty = Some(MirTy::I64);
        let out = &mut w.blocks[0].insts;
        out.clear();
        self.literal(&mut w.types, out, *lit, *idx)?;
        out.push(direct(*dest, "coil_bootstrap_rf_concat", args));
        Some(w)
    }

    pub(super) fn prepare(
        &mut self,
        f: &mut MirFunc,
        bodies: &[NativeBody],
        params: &[Kind],
        label: Option<Label>,
    ) -> Option<Kind> {
        let helper = label.is_some();
        let early_output=if stream::needed(f) {
            self.failure=format!("{}: unsupported descriptor or buffer lifetime",f.name);
            if !self.linux_gnu_x64 || !self.sync_output || !self.checked_index {return None;}
            self.files=true;
            Some(output::resolve(f,bodies)?)
        } else { None };
        let mut reason="open mode or result";
        let stream=stream::plan(f,bodies,self.strings,&mut reason).or_else(|| {
            self.failure=format!("{}: unsupported reader {reason}",f.name);
            None
        })?;
        // Every reachable body in this profile must run outside task
        // scopes. Never admit a scope alongside synchronous task::sleep.
        if f.blocks.iter().flat_map(|b|&b.insts).any(|i|host(i,"task_scope_open") || host(i,"task_spawn")) {
            self.failure=format!("{}: structured tasks require a scheduler", f.name);
            return None
        }
        let mut frames=if self.checked_index && self.linux_gnu_x64 && self.sync_output {
            frame::prepare(f,bodies,&self.startup.registry)?
        }else{BTreeMap::new()};
        if helper && self.checked_index && f.ret_ty==Some(MirTy::HeapRef) {
            // A pure identity on a newly packed variadic array returns
            // the same allocation. Leave ownership at the original return.
            for block in &mut f.blocks {
                if let [..,Alloc{dest:raw,kind:MirAllocKind::Array,kinds:2,..},
                    GcBarrier{object,dest:view,kind:MirGcKind::Safepoint},
                    Call{dest,target,args,dest_hi:None,dest_more}]=block.insts.as_slice()
                    && raw==object && args.as_slice()==[*view] && dest_more.is_empty() && returns(block,*dest)
                    && let Some(callee)=bodies.iter().find(|w|w.entry==Some(*target)).map(|w|&w.mir)
                    && let ([param],[body])=(callee.params.as_slice(),callee.blocks.as_slice())
                    && body.insts.is_empty() && returns(body,*param) && callee.cleanup.is_none()
                    && callee.ty(*param)==MirTy::HeapRef && callee.ret_ty==Some(MirTy::HeapRef)
                {
                    block.term=Some(Terminator::Return{lo:Some(*view),hi:None,more:vec![]});
                    block.insts.pop();
                }
            }
        }
        let keys = keyed::resolve(f, params)?;
        let row_algorithm = params.iter().any(|k| matches!(k,Kind::Key(_) | Kind::WorkRows))
            || params.contains(&Kind::Rows) && keyed::reserves(f,bodies);
        if row_algorithm && keys.is_empty() { native_mir::destprop(f); }
        if row_algorithm && !self.checked_index {return None}
        let outputs=match early_output { Some(m)=>m, None=>output::resolve(f,bodies)? };

        if f.cleanup.is_some()
            || f.params.len() != params.len()
            || (f.ret_hi_ty.is_some()
                && (!helper || f.ret_hi_ty != Some(MirTy::I64) || f.ret_ty != Some(MirTy::I64)))
            || !f.ret_more_tys.is_empty()
            || (helper && spawns(f))
        {
            return None;
        }
        // Let the ordinary scalar-word proof see a forwarded pair, but
        // require the exact callee to prove BOTH lanes before accepting it.
        // No call-site facts are added to the compiled MIR.
        let mut pending_pairs = BTreeSet::new();
        let scalar_pair = helper
            && params.iter().all(|k| *k == Kind::Word)
            && (scalar_return_pair(f) || {
                if f.ret_hi_ty == Some(MirTy::I64) {
                    for block in &f.blocks {
                        if let (
                            Some(Call {
                                dest,
                                dest_hi: Some(tag),
                                dest_more,
                                ..
                            }),
                            Some(Terminator::Return {
                                lo: Some(lo),
                                hi: Some(hi),
                                more,
                            }),
                        ) = (block.insts.last(), &block.term)
                            && dest == lo
                            && tag == hi
                            && dest_more.is_empty()
                            && more.is_empty()
                        {
                            pending_pairs.insert((*dest, *tag));
                        }
                    }
                }
                if pending_pairs.is_empty() {
                    false
                } else {
                    let mut proof = f.clone();
                    for &(lo, hi) in &pending_pairs {
                        proof.scalar_words.extend([lo, hi]);
                    }
                    scalar_return_pair(&proof)
                }
            });
        if !scalar_pair {
            pending_pairs.clear();
        }
        let disposing = params == [Kind::NativeOwner];
        let can_start = self.checked_index && self.startup.allow_children;
        let mut launch = None;
        if can_start
            && helper
            && f.blocks
                .iter()
                .flat_map(|b| &b.insts)
                .any(|i| host(i, "process_spawn"))
        {
            self.failure = format!("{}: unsupported child owner or release", f.name);
            launch = Some(child::start(f, &self.startup.registry, bodies)?);
        }
        result::simplify_process_options(f, bodies);
        if self.checked_index { product::distribute(f)?; }
        if self.checked_index {
            boxed::simplify(f, bodies);
            // Nested retry/probe loops forward one receiver through multiple
            // backedges. Fold only compiler-proven trivial merges before
            // counting exclusive uses and checking field updates.
            // This also applies to a receiver obtained from an optional
            // or fallible projection before the loop.
            if (params
                .iter()
                .any(|p| matches!(p, Kind::Exclusive(_) | Kind::Record(_) | Kind::Inline(_)))
                || f.blocks.iter().flat_map(|b| &b.insts).any(|i|matches!(i,
                    Cast{kind:MirCastKind::Word,to:MirTy::HeapRef,src,..} if matches!(f.ty(*src),MirTy::NicheOpt | MirTy::NicheRes))))
                && f.blocks.iter().flat_map(|b| &b.insts).any(|i| {
                    matches!(
                        i,
                        Phi {
                            ty: MirTy::HeapRef,
                            ..
                        } | StoreIndex { .. }
                    )
                })
            {
                native_mir::destprop(f);
            }
        }
        let mut views = Views::default();
        let mut channel_calls = BTreeSet::new();
        if !self.startup.channels.is_empty() {
            self.failure = format!(
                "{}: unsupported channel ownership or blocking operation",
                f.name
            );
            channel_calls = channel::lower(self, f, bodies, &mut views)?;
        }
        self.failure = format!("{}: unsupported object lifetime", f.name);
        self.startup.buffers.lower(f, bodies)?;
        let atomic_calls = self.startup.buffers.lower_atomics(f, bodies)?;
        let shape = if helper && self.checked_index {
            structured::hint(f, bodies, 6).map(|mut s| {
                // An array merge returned on the success edge is a hint
                // only. Publication below proves ownership and every return.
                if s.form == structured::Form::Text && f.blocks.iter().any(|b|matches!(b.insts.last(),
                    Some(Cast{dest,src,to:MirTy::NicheRes,kind:MirCastKind::Word}) if returns(b,*dest)
                        && matches!(f.def_of(*src),Some((_,GcBarrier{object,..}))
                            if matches!(f.def_of(*object),Some((_,Cow{unique:true,field:None,..})))))) {
                    s.form = structured::Form::Words;
                }
                if s.form == structured::Form::Text && structured::returns_rows(f, bodies) {
                    s.form = structured::Form::Rows;
                }
                if s.form == structured::Form::Text
                    && let Some(key) = snapshot::empty_result(f, bodies, &self.startup.registry)
                {
                    s.form = structured::Form::Snapshot(key);
                }
                s
            })
        } else {
            None
        };
        if let (Some(label), Some(s)) = (label, shape)
            && s.form == structured::Form::Integer
            && !self.folded.contains_key(&label.0)
            && params
                .iter()
                .all(|k| matches!(k, Kind::Exclusive(_) | Kind::Word))
        {
            self.provisional
                .insert(label.0, (params.to_vec(), Kind::Structured(s)));
        }
        // A recursive scalar enum call may forward an owned error.
        // function() validates both the complete argument list and the
        // result after all reachable returns have been lowered.
        if let Some(label) = label
            && shape.is_none()
            && f.ret_ty == Some(MirTy::I64)
            && f.ret_hi_ty == Some(MirTy::I64)
            && !self.folded.contains_key(&label.0)
            && params
                .iter()
                .any(|k| matches!(k, Kind::Inline(s) if s.is_variant()))
            && params
                .iter()
                .all(|k| matches!(k, Kind::Inline(_) | Kind::Text | Kind::Word))
            && f.blocks
                .iter()
                .flat_map(|b| &b.insts)
                .any(|i| matches!(i,Call{target,..} if *target==label))
        {
            self.provisional
                .insert(label.0, (params.to_vec(), Kind::OwnedTagged));
        }
        let native_output = (helper && self.checked_index && shape.is_none() && params.iter().all(|k| *k==Kind::Word))
            .then(||native_image::output(f,bodies,&self.startup.layouts)).flatten();
        let mut mutations=BTreeMap::new();
        let mut native_projections=native_image::Projections::default();
        let rows_output = shape
            .filter(|s| matches!(s.form,structured::Form::Rows|structured::Form::Words))
            .map(|_| fresh(&mut f.types));
        let snapshot_output = match shape.map(|s| s.form) {
            Some(structured::Form::Snapshot(key)) => Some((key, fresh(&mut f.types))),
            _ => None,
        };
        let mut payloads = structured::State::for_body(f);
        let record_plan = if helper && shape.is_none() {
            result::lower(f, &self.startup.registry)
        } else {
            None
        };
        let mut moves = BTreeMap::<BlockId, (ValueId, ValueId)>::new();
        let mut scalar_fields = BTreeSet::new();
        let mut text_fields = BTreeSet::new();
        let mut message_fields = BTreeSet::new();
        let mut text_tables_read = BTreeSet::new();
        self.failure = format!("{}: unsupported finalizer or ownership flow", f.name);
        self.owns |= self.startup.registry.lower(
            f,
            matches!(
                shape.map(|s| s.form),
                Some(structured::Form::ScalarRecord(_))
            ),
        )?;
        self.failure = format!("{}: unsupported projected object or result", f.name);
        let mut result = None;
        let mut streams = BTreeSet::new();
        let mut tables = BTreeSet::new();
        let mut text_tables = BTreeSet::new();
        let mut bindings = BTreeMap::new();
        let mut proc_names = BTreeMap::new();
        let mut global_procs = BTreeSet::new();
        let mut instance_procs = BTreeMap::new();
        let mut table_loads=BTreeSet::new();
        let mut cells = BTreeMap::new();
        let mut pending = BTreeMap::new();
        let mut constants = BTreeMap::new();
        let mut empty = BTreeSet::new();
        let mut empty_rows = BTreeSet::new();
        let mut variants = BTreeMap::new();
        let mut records = BTreeMap::new();
        let mut flat_return = None;

        // Loop headers can precede the call in traversal order. Account
        // for incoming words only after validating the exact success edge.
        let mut integer_edges = Vec::new();
        let mut uses = vec![0; f.types.len()];
        let mut product_reads = vec![0usize; f.types.len()];
        let mut product_loans = BTreeSet::new();
        let mut reads = vec![0usize; f.types.len()];
        let mut preds = vec![0; f.blocks.len()];
        for b in &f.blocks {
            let term = b.term.as_ref()?;
            for v in b.insts.iter().flat_map(|i| i.operands()).chain(term.uses()) {
                uses[v.index()] += 1;
            }
            // A pinned indexed string may be read by another verified
            // helper or compared directly, never carried round a phi.
            for i in &b.insts {
                if matches!(i, StrEq { strings: true, .. } | ArrayLen { .. } | Call { .. }) {
                    for v in i.operands() {
                        product_reads[v.index()] += 1;
                    }
                }
                if matches!(i, StrEq { strings: true, .. } | Call { .. }) {
                    for v in i.operands() {
                        reads[v.index()] += 1;
                    }
                }
            }
            for t in term.successors() {
                preds[t.index()] += 1;
            }
        }
        // A checked ? may put the product cast on a forwarding edge and
        // destructure in its sole successor. Keep both reads adjacent to
        // the cast for the same ownership proof as a direct match. Nothing
        // executes between them and the control-flow graph is unchanged.
        for i in 0..f.blocks.len() {
            let (prefix, suffix) = f.blocks.split_at_mut(i + 1);
            let b = &mut prefix[i];
            let Some(Terminator::Jump { dest: next }) = b.term else {
                continue;
            };
            if next.index() <= i || preds[next.index()] != 1 {
                continue;
            }
            let [
                Cast {
                    dest,
                    src,
                    kind: MirCastKind::Word,
                    to: MirTy::HeapRef,
                },
            ] = b.insts.as_slice()
            else {
                continue;
            };
            if f.types[src.index()] != MirTy::NicheRes || uses[dest.index()] != 2 {
                continue;
            }
            let successor = &mut suffix[next.index() - i - 1];
            if matches!(successor.insts.as_slice(),[
                ProductLoad{object:a,slot:0,..},ProductLoad{object:c,slot:1,..},..
            ] if a==dest && c==dest)
            {
                b.insts.extend(successor.insts.drain(..2));
            }
        }
        let mut pending_options = result::fold_projections(f, bodies, &uses, &preds);
        // A single tail call can transfer the validated private result ABI
        // unchanged. Only accept it after the callee proves that ABI below.
        let tail_optional = shape.is_none()
            && helper
            && f.ret_ty == Some(MirTy::NicheOpt)
            && f.blocks.iter().filter(|b|matches!(b.term,Some(Terminator::Return{..}))).count()==1
            && f.blocks.iter().any(|b|matches!(b.insts.last(),Some(Call{dest,..}) if returns(b,*dest) && uses[dest.index()]==1));
        let mut tail_transfer = false;
        let mut tail_kind = Kind::OptionalText;
        let mut text_payloads = BTreeSet::new();
        let indexed_output = if helper && self.checked_index && shape.is_none() {
            snapshot::destination(self, f, params)
        } else {
            None
        };
        let mut published = BTreeSet::new();
        // A successful Result can name the original numerical record
        // argument. Return zero and recover that argument only on the
        // checked success edge. No frame pointer crosses the return ABI.
        let mut identities = BTreeMap::new();
        let mut identity_reads = BTreeMap::new();
        let mut option_reads = BTreeMap::new();
        // A backedge spanning the call could invalidate a prior
        // projection by executing the same destination a second time.
        let backedges: Vec<_> = f
            .blocks
            .iter()
            .flat_map(|b| {
                let end = b.id.index();
                b.term
                    .iter()
                    .flat_map(|term| term.successors())
                    .filter_map(move |next| (next.index() <= end).then_some(next.index()..=end))
            })
            .collect();
        let pair_result = indexed_output.is_none()
            && shape.is_none()
            && helper
            && !tail_optional
            && f.ret_ty == Some(MirTy::NicheOpt);
        let text_pair = if pair_result {
            self.failure = format!("{}: unsupported optional payload or ownership", f.name);
            pairs::returns(f, &self.startup.registry, &uses)?
        } else {
            false
        };
        let niche_result = shape.is_none() && helper && f.ret_ty == Some(MirTy::NicheRes);
        let direct_returns: BTreeMap<_, _> = f
            .blocks
            .iter()
            .filter_map(|b| match &b.term {
                Some(Terminator::Return {
                    lo: Some(v),
                    hi: None,
                    more,
                }) if more.is_empty() && b.insts.is_empty() => Some((b.id, *v)),
                _ => None,
            })
            .collect();
        let mut forwards_text_result = false;
        let mut forwards_tuple = false;
        let terminal_blocks: BTreeSet<_> = f
            .blocks
            .iter()
            .filter(|b| matches!(b.term, Some(Terminator::Return { .. })))
            .map(|b| b.id)
            .collect();
        let mut checked_numbers = BTreeSet::new();
        // The same low word carries the error allocation on the other edge.
        // Only pass it as a scalar where the tag-zero branch dominates.
        let mut number_edges = BTreeMap::new();
        let dominators = native_mir::Dominators::new(f, &f.preds());
        let mut repeated_records = BTreeSet::new();
        let mut short_loans = BTreeSet::new();
        let mut scalar_results = BTreeMap::new();
        let mut pair_layout = None;
        let mut bool_projections = BTreeSet::new();
        let mut text_projections = BTreeSet::new();
        let mut scalar_projections = BTreeMap::new();
        let mut text_returns = BTreeSet::new();
        let mut discard_errors = BTreeMap::new();
        let mut ok_flags = BTreeMap::new();
        let mut ok_texts = BTreeMap::new();
        let mut ok_returns = BTreeSet::new();
        let mut err_returns = BTreeSet::new();
        let mut directory_errors = BTreeMap::new();
        let mut dynamic_tags = BTreeSet::new();
        // Two uses can mean a discarded error OR an ignored success
        // followed by error propagation. Require the actual edge projection.
        let view_projections: BTreeMap<_, _> = f
            .blocks
            .iter()
            .filter_map(|b| match b.insts.first()? {
                Cast {
                    kind: MirCastKind::Word,
                    to: MirTy::HeapRef,
                    src,
                    ..
                } => Some((b.id, *src)),
                _ => None,
            })
            .collect();
        let mut ok_views = BTreeMap::new();
        // Two independent caller watches and one scalar return. A product
        // address never escapes and a failing second copy drains the first.
        let mut pair_rows=product::Rows::default();
        let mut product_output = None;
        let mut product_layout = None;
        let mut product_returns = BTreeSet::new();
        let mut products = BTreeMap::<ValueId, (product::Layout, Vec<ValueId>, usize)>::new();
        let mut group_output = Vec::new();
        let mut group_fields = Vec::new();
        let mut origins = origins::Origins::default();
        for (position, (&param, kind)) in f.params.iter().zip(params).enumerate() {
            if *kind == Kind::Rows { origins.input(param, position); }
        }
        let mut groups = BTreeMap::<ValueId, Vec<ValueId>>::new();
        let mut projections_left = BTreeMap::<ValueId, (usize, Vec<Option<ValueId>>)>::new();
        // An empty pointer array feeding one or more vector phis
        // needs a resettable view even if the append is in a later block.
        let row_inputs: BTreeSet<_> = f
            .blocks
            .iter()
            .flat_map(|b| b.insts.iter())
            .filter_map(|i| match i {
                Phi {
                    ty: MirTy::HeapRef,
                    args,
                    ..
                } => Some(args),
                _ => None,
            })
            .flatten()
            .map(|(_, v)| *v)
            .collect();
        let mut ok_bytes = BTreeMap::new();
        let mut opaque_errors = BTreeSet::new();
        let mut invalid_blocks = BTreeSet::new();
        let mut converted = BTreeSet::new();
        let mut err_texts = BTreeMap::new();
        let mut slice_ok = BTreeMap::new();
        let mut slice_error = BTreeSet::new();
        let mut merged = BTreeSet::new();
        let mut edge_owners = BTreeSet::new();
        let mut copy_literal = BTreeSet::new();
        let mut static_text = BTreeSet::new();
        // Returning an element outlives its view. Normalize all borrowed
        // text return arms to an owning copy before closing local views.
        let returns_element = helper
            && f.ret_ty == Some(MirTy::HeapRef)
            && f.blocks
                .iter()
                .any(|b| matches!(b.insts.last(),Some(Index{dest,..}) if returns(b,*dest)));
        // A HeapRef return alone does not prove text. A literal return
        // establishes the type and the ordinary return path clones the
        // indexed element before its pinned backing can be released.
        let text_element = returns_element
            && f.blocks
                .iter()
                .any(|b| matches!(b.insts.last(), Some(String{dest,..}) if returns(b,*dest)));
        let replacement = if helper && self.checked_index {
            text_replacement(f, &uses)
        } else {
            None
        };
        let mut indexed_calls = BTreeMap::new();
        // Only transfer out of a temporary input when every possible
        // returned element owns its bytes. A pass-through, borrowed push
        // or vector parameter conservatively removes that guarantee.
        // Row inputs stay read-only through the alias fixed point. A builder
        // can return an independent view if every push owns its element and
        // none of the returned views aliases those inputs.
        let rebuild = helper && self.checked_index && f.ret_ty==Some(MirTy::HeapRef)
            && params.contains(&Kind::Rows) && !params.contains(&Kind::Vector);
        // Distinguish dependence on an input vector from borrowing the
        // caller's temporary text. A forwarded prefix pins its backing but
        // must not store any of the separate borrowed string arguments.
        let mut owns_added_rows = true;
        // Only whole, watched text results can be kept across an
        // append. A projected field has a different source lifetime.
        let mut watched_text = BTreeSet::new();
        let mut independent = rebuild || !params
            .iter()
            .any(|k| matches!(k, Kind::Vector | Kind::Rows));
        // A sole use can still be separated from its producer by a
        // conditional probe. Watch the temporary on all intervening exits.
        let borrow_inputs: BTreeMap<_,_> = f.blocks.iter().flat_map(|block| {
            block.insts.iter()
                .filter(|i| matches!(i, Call { .. } | StrEq { strings: true, .. }))
                .flat_map(|i| i.operands())
                .map(move |v| (v, block.id))
        }).collect();
        // A loop-local owner used only as a concatenation operand can
        // stay in one frame slot until replacement. No phi or retained
        // borrow can observe the old bytes after the next iteration.
        let concat_inputs: BTreeSet<_> = f.blocks.iter().flat_map(|b| &b.insts)
            .filter(|i| host(i,"string_concat"))
            .flat_map(|i|i.operands()).collect();
        let mut returned_views = BTreeSet::new();
        let mut lane_ids = BTreeSet::new();
        let mut slices = BTreeSet::new();
        let mut error_watches = BTreeMap::new();
        let mut watched_results = BTreeMap::new();
        // Values carried around a loop can outlive a result slot's next
        // invocation. Include aliases defined later than their consuming phi.
        let carried: BTreeSet<_> = f
            .blocks
            .iter()
            .flat_map(|b| {
                b.insts
                    .iter()
                    .filter_map(move |i| match i {
                        Phi { args, dest, .. }
                            if args.iter().any(|(pred, _)| pred.index() >= b.id.index()) =>
                        {
                            Some(args.iter().map(|(_, v)| (*dest, *v)))
                        }
                        _ => None,
                    })
                    .flatten()
            })
            .collect();
        // A returned loop phi can forward an earlier merge through a
        // later loop. Its backedge may reference a watched concatenation
        // defined after the header. Stage all borrowed text phis in this
        // case and only return a copy from a verified snapshot.
        let pair_builder = helper && self.checked_index && f.ret_ty==Some(MirTy::HeapRef)
            && f.blocks.iter().any(|b|b.insts.windows(3).any(|w|matches!(w,
                [Alloc{kind:MirAllocKind::Enum{tag:common::PRODUCT_TAG},elems,..},GcBarrier{..},ArrayPush{..}] if elems.len()==2)));
        let loop_result = helper
            && self.checked_index
            && f.ret_ty == Some(MirTy::HeapRef)
            && f.blocks.iter().any(|b| {
                matches!(b.term,
                Some(Terminator::Return {lo:Some(v), hi:None,ref more})
                if more.is_empty() && carried.iter().any(|(dest,_)| *dest == v) && text_seed(f, params, v))
            });
        // A final concatenation can consume a loop accumulator without
        // returning the phi itself. Its incoming watched allocation will
        // be replaced on the next iteration, so stage it like a returned phi.
        let accumulators: BTreeSet<_> = carried.iter().filter_map(|&(dest, src)| {
            (helper && self.checked_index && text_seed(f, params, dest)
                && matches!(f.def_inst(src), Some(i) if host(i,"string_concat")))
                .then_some(dest)
        }).collect();
        let mut snapshots = BTreeSet::new();
        let slicing = helper
            && self.checked_index
            && f.ret_ty == Some(MirTy::HeapRef)
            && f.blocks
                .iter()
                .any(|b| b.insts.iter().any(|i| host(i, "string_slice_bytes")));
        if slicing {
            for b in &f.blocks {
                if let [
                    ..,
                    call @ HostInvoke {
                        dest,
                        layout: 2,
                        dest_hi: None,
                        ..
                    },
                    Const {
                        dest: one,
                        c: MirConst::I64(1),
                    },
                    Bin {
                        dest: tag,
                        op: MirBinOp::BitAnd,
                        ty: MirTy::I64,
                        lhs,
                        rhs,
                    },
                    Const {
                        dest: zero,
                        c: MirConst::I64(0),
                    },
                    Cmp {
                        dest: test,
                        op: MirCmpOp::Ne,
                        ty: MirTy::I64,
                        lhs: x,
                        rhs: y,
                    },
                ] = b.insts.as_slice()
                    && host(call, "string_slice_bytes")
                    && dest == lhs
                    && one == rhs
                    && x == tag
                    && y == zero
                    && uses[dest.index()] == 2
                    && uses[tag.index()] == 1
                    && let Some(Terminator::Br {
                        cond,
                        taken,
                        not_taken,
                    }) = b.term
                    && cond == *test
                    && preds[taken.index()] == 1
                    && preds[not_taken.index()] == 1
                {
                    let error = &f.blocks[taken.index()];
                    if matches!(
                        error.insts.as_slice(),
                        [String { .. }, Panic { explicit: true, .. }]
                    ) {
                        slice_error.insert(taken);
                    } else {
                        // Normalize the two incoming ownership states before the
                        // join. A successful slice transfers directly. Materialize
                        // the literal only on the other edge.
                        let success = &f.blocks[not_taken.index()];
                        let [String { dest: literal, .. }] = error.insts.as_slice() else {
                            return None;
                        };
                        let [
                            Cast {
                                dest: owner,
                                src,
                                kind: MirCastKind::Word,
                                to: MirTy::HeapRef,
                            },
                        ] = success.insts.as_slice()
                        else {
                            return None;
                        };
                        let (
                            Some(Terminator::Jump { dest: a }),
                            Some(Terminator::Jump { dest: z }),
                        ) = (&success.term, &error.term)
                        else {
                            return None;
                        };
                        if a != z
                            || a.index() <= taken.index().max(not_taken.index())
                            || src != dest
                            || preds[a.index()] != 2
                            || uses[literal.index()] != 1
                            || uses[owner.index()] != 1
                        {
                            return None;
                        }
                        let Some(Phi {
                            dest: joined,
                            ty: MirTy::HeapRef,
                            args,
                        }) = f.blocks[a.index()].insts.first()
                        else {
                            return None;
                        };
                        if args.len() != 2
                            || !args.contains(&(taken, *literal))
                            || !args.contains(&(not_taken, *owner))
                            || uses[joined.index()] != 1
                        {
                            return None;
                        }
                        edge_owners.insert(*owner);
                        copy_literal.insert(*literal);
                        merged.insert(*joined);
                    }
                    slice_ok.insert(not_taken, *dest);
                }
            }
        }
        let mut pairs = BTreeMap::new();
        let mut unpack = BTreeMap::<BlockId, (ValueId, [ValueId; 2])>::new();
        let mut fields = BTreeMap::<ValueId, ([ValueId; 2], usize)>::new();
        // Only the compiler's checked-index edge may report a bounds error.
        // Require its sole predecessor to test the actual sentinel.
        let mut bounds = BTreeSet::new();
        for b in &f.blocks {
            if let [
                ..,
                read @ HostInvoke { dest, .. },
                Const {
                    dest: zero,
                    c: MirConst::I64(0),
                },
                Cmp {
                    dest: test,
                    op: MirCmpOp::Lt,
                    ty: MirTy::I64,
                    lhs,
                    rhs,
                },
            ] = b.insts.as_slice()
                && host(read, "string_byte_at")
                && dest == lhs
                && zero == rhs
                && let Some(Terminator::Br { cond, taken, .. }) = b.term
                && cond == *test
                && preds[taken.index()] == 1
            {
                bounds.insert(taken);
            }
        }
        // Error payloads are managed IoError values. Accept only a count
        // consumed by a phi on the successful jump. Never synthesize an error.
        for b in &f.blocks {
            for i in &b.insts {
                if !host(i, "write_from") {
                    continue;
                }
                let HostInvoke { dest, .. } = i else {
                    return None;
                };
                let Some(Terminator::Br { taken, .. }) = b.term else {
                    return None;
                };
                let ok = &f.blocks[taken.index()];
                let Some(Terminator::Jump { dest: join }) = ok.term else {
                    return None;
                };
                if uses[dest.index()] != 1
                    || preds[taken.index()] != 1
                    || !ok.insts.is_empty()
                    || !f.blocks[join.index()].insts.iter().any(
                        |p| matches!(p,Phi{args,ty:MirTy::I64,..} if args.contains(&(taken,*dest))),
                    )
                {
                    return None;
                }
                self.retry_output = true;
            }
        }
        let mut borrowed = BTreeSet::new();
        // The compiler uses WORD_SCALAR for untraced 64-bit elements.
        // Never let these enter text borrowing or string adoption.
        let mut scalars = BTreeSet::new();
        let mut check_scalars = BTreeSet::new();
        let mut arrays = BTreeSet::new();
        // Only locally reserved text buffers can be passed as mutable work
        // space. Check every phi predecessor, including the late backedges.
        let mut scratch_rows=BTreeSet::new();
        let mut scratch_sources=BTreeSet::new();
        let mut unique = BTreeSet::new();
        let mut check_vectors = vec![];
        let mut local = LocalRows::default();
        let mut vacant = BTreeMap::new();
        // A scalar success object has no address in the private ABI. Keep
        // its SSA payload available to dominated field reads, and account
        // for every use so an alias, store or escape cannot slip through.
        let mut scalar_reads = BTreeMap::new();
        let mut transferable = BTreeMap::new();
        let mut delayed_push = BTreeSet::new();
        let mut borrowed_writes = BTreeSet::new();
        local.escape.extend(f.params.iter().copied());
        let mut check_text = vec![];
        let merged_text: BTreeSet<_> = f
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter_map(|i| match i {
                Phi {
                    ty: MirTy::HeapRef,
                    args,
                    ..
                } => Some(args),
                _ => None,
            })
            .flatten()
            .map(|(_, v)| *v)
            .collect();

        // Immutable byte views borrow the text storage. Pass the length as
        // a trailing word so indexing inside loops never rescans a string.
        // Protect temporary inputs as they are evaluated. A later argument
        // can fail before the constructor itself begins.
        let mut ctor_inputs = BTreeSet::new();
        let product_plan = if helper && self.checked_index {
            product::Plan::analyze(f, &uses, &mut ctor_inputs)
        } else {
            product::Plan::default()
        };
        let mut dynamic_constructors = BTreeMap::new();
        let mut constructors:BTreeMap<_,_> = frames.iter().map(|(dest,plan)|(*dest,plan.fields.clone())).collect();
        for b in &f.blocks {
            for i in &b.insts {
                if let Call {
                    target,
                    args,
                    dest,
                    dest_hi: None,
                    dest_more,
                } = i
                    && self.checked_index
                    && dest_more.is_empty()
                    && f.ty(*dest) == MirTy::HeapRef
                    && args.iter().all(|v| f.ty(*v) == MirTy::HeapRef)
                    && let Some(callee) = bodies.iter().find(|w| w.entry == Some(*target))
                    && let Some(shape) = managed::constructor(
                        &callee.mir,
                        bodies,
                        &self.startup.registry,
                        &vec![Kind::Text; args.len()],
                    )
                {
                    // Slots cannot be reused while a previous field is borrowed.
                    let mut pending: Vec<_> = b.term.as_ref()?.successors().collect();
                    let mut seen = BTreeSet::new();
                    while let Some(next) = pending.pop() {
                        if next == b.id {
                            if !args.is_empty()
                                || !shape.iter().all(|item| {
                                    matches!(
                                        item,
                                        managed::Field::Scalar(_) | managed::Field::ZeroWords(_)
                                    )
                                })
                            {
                                return None;
                            }
                            dynamic_constructors.insert(*dest, target.0);
                            break;
                        }
                        if seen.insert(next) {
                            pending.extend(f.blocks[next.index()].term.as_ref()?.successors());
                        }
                    }
                    constructors.insert(*dest, shape);
                    ctor_inputs.extend(args.iter().copied());
                }
            }
        }
        self.failure = format!("{}: unsupported record vector alias or escape", f.name);
        let mut record_rows = managed::record_rows(f, &dynamic_constructors, &mut self.failure)?;
        let mut owners = BTreeMap::<ValueId, (Label, usize)>::new();
        let mut copied_images = BTreeSet::new();
        let allocation = if params.contains(&Kind::BlockList) {
            if params != [Kind::BlockList, Kind::Word, Kind::Word] {
                return None;
            }
            Some(blocks::allocation(f, f.params[0])?)
        } else {
            None
        };
        let mut objects = BTreeMap::new();
        let mut exclusive = BTreeSet::new();
        let mut projections = BTreeSet::new();
        let mut copyable_text = BTreeSet::new();
        let mut bytes = BTreeMap::new();
        let mut packed = BTreeSet::new();
        let mut check_packed = BTreeSet::new();
        let mut fresh_packed = BTreeSet::new();
        let mut writable = BTreeSet::new();
        let mut mutable_words = BTreeSet::new();
        for (v, kind) in f.params.clone().into_iter().zip(params) {
            match (kind, f.types[v.index()]) {
                (Kind::Record(key) | Kind::Exclusive(key), MirTy::HeapRef) => {
                    if matches!(kind, Kind::Exclusive(_)) {
                        exclusive.insert(v);
                    }
                    objects.insert(v, (*key, uses[v.index()]));
                }
                (Kind::BlockList, MirTy::HeapRef) => {
                    f.types[v.index()] = MirTy::I64;
                }
                (Kind::RecordRows(key), MirTy::HeapRef) => {
                    // The caller owns the records. A read-only callee may
                    // inspect elements but never store or forward the view.
                    for b in &f.blocks {
                        if b.term.as_ref()?.uses().any(|id| id == v)
                            || b.insts.iter().any(|i| {
                                i.operands().contains(&v)
                                    && !matches!(i,Index{array,..}|ArrayLen{array,..} if *array==v)
                            })
                        {
                            return None;
                        }
                    }
                    record_rows.insert(v, *key);
                    arrays.insert(v);
                }
                (Kind::Inline(layout), MirTy::HeapRef) => {
                    payloads.inline_input(v, f, uses[v.index()], *layout)
                }
                (Kind::Fieldless(_), MirTy::HeapRef) if uses[v.index()] == 0 => {
                    f.types[v.index()] = MirTy::I64;
                }
                (Kind::Presence, MirTy::NicheOpt) => {
                    // A predicate helper only receives the presence bit.
                    if uses[v.index()] != 1
                        || !f.blocks.iter().any(|b| {
                            b.insts
                                .iter()
                                .any(|i| matches!(i,Unary{op:MirUnaryOp::Not,src,..} if *src==v))
                        })
                    {
                        return None;
                    }
                    f.types[v.index()] = MirTy::I64;
                }
                (Kind::Key(_), MirTy::HeapRef) => (),
                (Kind::Stream, MirTy::HeapRef) => {
                    streams.insert(v);
                }
                (Kind::PairRows, MirTy::HeapRef) => {
                    pair_rows.ids.insert(v);
                    pair_rows.sources.insert(v);
                    arrays.insert(v);
                    local.managed.insert(v);
                    local.inputs.insert(v);
                    local.escape.remove(&v);
                }
                (Kind::WorkRows,MirTy::HeapRef) if row_algorithm && f.ret_ty==Some(MirTy::I64) => {
                    arrays.insert(v);
                    local.escape.remove(&v);
                    local.managed.insert(v);
                }
                (Kind::Rows, MirTy::HeapRef) => {
                    arrays.insert(v);
                    local.escape.remove(&v);
                    local.managed.insert(v);
                    local.inputs.insert(v);
                }
                (Kind::Words, MirTy::HeapRef) => {
                    scalars.insert(v);
                }
                (Kind::Packed, MirTy::HeapRef) => {
                    packed.insert(v);
                }
                (Kind::Vector, MirTy::HeapRef) => {
                    local.escape.remove(&v);
                    arrays.insert(v);
                }
                (Kind::Table, MirTy::HeapRef) => {
                    tables.insert(v);
                }
                (Kind::Bytes, MirTy::HeapRef) => {
                    let len = fresh(&mut f.types);
                    f.params.push(len);
                    bytes.insert(v, len);
                }
                (Kind::Text, MirTy::HeapRef) => {
                    borrowed.insert(v);
                }
                (Kind::NativeOwner, MirTy::I64)
                | (Kind::DynamicTag, MirTy::I64)
                | (Kind::Word, MirTy::I64 | MirTy::Bool)
                | (Kind::Float, MirTy::F64) => (),
                _ => return None,
            }
        }

        let mut errors = BTreeMap::new();
        let mut ignored = BTreeMap::new();
        // The low lane of a tagged call can be a boolean on its
        // single-entry success edge and an owned pointer on failure.
        let bool_casts: BTreeMap<_, _> = f
            .blocks
            .iter()
            .filter_map(|b| match b.insts.first()? {
                Cast {
                    src,
                    kind: MirCastKind::Word,
                    to: MirTy::Bool,
                    ..
                } => Some((b.id, *src)),
                _ => None,
            })
            .collect();
        let casts: BTreeMap<_, _> = f
            .blocks
            .iter()
            .filter_map(|b| match b.insts.first() {
                Some(Cast {
                    src,
                    to: MirTy::HeapRef,
                    ..
                }) => Some((b.id, *src)),
                _ => None,
            })
            .collect();
        // Destination propagation may erase an unused reinterpretation
        // of the low word on the error edge of ?. Prove the exact same
        // return directly and keep ownership of the original error.
        let forwarded_errors: BTreeMap<_, _> = f
            .blocks
            .iter()
            .filter_map(|b| {
                let [
                    Const {
                        dest: tag,
                        c: MirConst::I64(1),
                    },
                ] = b.insts.as_slice()
                else {
                    return None;
                };
                let Terminator::Return {
                    lo: Some(payload),
                    hi: Some(hi),
                    more,
                } = b.term.as_ref()?
                else {
                    return None;
                };
                (tag == hi && more.is_empty()).then_some((b.id, *payload))
            })
            .collect();
        let mut error_words = BTreeSet::new();
        let mut forwarded = BTreeSet::new();
        let mut processes = if can_start {
            child::plan(f, bodies, &preds, &uses)?
        } else {
            child::Plan::default()
        };
        let mut tail_errors = BTreeMap::new();
        let mut borrowed_tail = None;
        let single_block = f.blocks.len() == 1;
        let mut process_returns = BTreeMap::new();
        let mut scalar_success = BTreeMap::new();
        let mut io_returns = BTreeMap::new();
        let forwarded_io=output::forwarded(f);
        let mut owning_errors = false;
        let mut borrowed_errors = Vec::new();
        let mut borrowed_text = Vec::new();
        // In an acyclic body, a parameter returned on an earlier branch
        // can still be consumed on the other branch. Collect uses before
        // rewriting any blocks. A loop needs a fresh SSA operand instead.
        let mut last_row_call = BTreeSet::new();
        let mut observed = uses.clone();
        let mut success_moves = BTreeMap::new();
        for b in &f.blocks {
            for i in &b.insts {
                if let ClearWord { dest, value } = i && uses[dest.index()] == 0 {
                    observed[value.index()] = observed[value.index()].checked_sub(1)?;
                }
            }
            if let [Cast { dest, src, to: MirTy::NicheRes, kind: MirCastKind::Word }] = b.insts.as_slice()
                && preds[b.id.index()] == 1 && returns(b,*dest) && uses[src.index()] == 1 {
                success_moves.insert(b.id,*src);
            }
        }
        if backedges.is_empty() && params.contains(&Kind::Rows) {
            let mut live = vec![BTreeSet::new(); f.blocks.len()];
            for b in f.blocks.iter().rev() {
                let term = b.term.as_ref()?;
                let mut after: BTreeSet<_> = term.uses().collect();
                for edge in term.successors() {
                    after.extend(live[edge.index()].iter().copied());
                }
                for inst in b.insts.iter().rev() {
                    if let Call { dest, args, .. } = inst {
                        for a in args {
                            if f.params.contains(a) && !after.contains(a) {
                                last_row_call.insert((*dest, *a));
                            }
                        }
                    }
                    after.extend(inst.operands());
                }
                after.retain(|a| f.params.contains(a));
                live[b.id.index()] = after;
            }
        }
        let mut successes = std::collections::BTreeMap::new();
        let successors:BTreeMap<_,_>=f.blocks.iter().filter(|b|self.startup.vulkan_loader && b.insts.iter().any(|i|matches!(i,ExternCall{sig,..} if sig.symbol.is_empty()))).map(|b|(b.id,b.insts.clone())).collect();
        let factories=constructors.keys().copied().collect::<BTreeSet<_>>();
        for (bid, b) in f.blocks.iter_mut().enumerate() {
            let old = std::mem::take(&mut b.insts);
            // Keep the analysis linear even for long argument lists.
            let pushes: BTreeSet<_> = old.windows(2).filter_map(|pair| {
                let [keep @ HostInvoke { dest, args, dest_hi: None, .. },
                     ArrayPush { value, owned: None, .. }] = pair else { return None; };
                let [src] = args.as_slice() else { return None; };
                (host(keep, "string_keep") && dest == value && uses[dest.index()] == 1)
                    .then_some(*src)
            }).collect();
            let mut body = &old[..];
            if let Some((v, h)) = processes.failures.remove(&b.id) {
                body = &[];
                b.insts.push(Const {
                    dest: v,
                    c: MirConst::I64(-1),
                });
                b.insts.push(Const {
                    dest: h,
                    c: MirConst::I64(1),
                });
                process_returns.insert(v, h);
            }
            if let Some((dst, raw)) = scalar_success.remove(&b.id) {
                if matches!(old.first(), Some(Phi { .. })) {
                    return None;
                }
                b.insts.push(cleanup::copy(dst, raw));
            }
            let out = &mut b.insts;
            let mut owned = BTreeSet::new();
            let mut protected = vec![];
            if let Some(raw) = ignored.remove(&b.id) {
                if matches!(body.first(), Some(Phi { .. })) {
                    return None;
                }
                out.push(direct(
                    fresh(&mut f.types),
                    "coil_bootstrap_rf_drop",
                    &[raw],
                ));
            }
            if let Some(value) = discard_errors.remove(&b.id) {
                // Even an ignored string error carries an allocation. Drop it
                // only on the error edge, before any early return or next call.
                if matches!(body.first(), Some(Phi { .. })) {
                    return None;
                }
                let one = constant(&mut f.types, out, 1);
                let text = fresh(&mut f.types);
                out.push(Bin {
                    dest: text,
                    op: MirBinOp::Xor,
                    ty: MirTy::I64,
                    lhs: value,
                    rhs: one,
                });
                out.push(direct(
                    fresh(&mut f.types),
                    "coil_bootstrap_rf_drop",
                    &[text],
                ));
            }
            if let Some(value) = ok_flags.remove(&b.id) {
                let [
                    Cast {
                        dest,
                        src,
                        kind: MirCastKind::Word,
                        to: MirTy::Bool,
                    },
                    tail @ ..,
                ] = body
                else {
                    return None;
                };
                if value != *src {
                    return None;
                }
                let zero = constant(&mut f.types, out, 0);
                out.push(Cmp {
                    dest: *dest,
                    op: MirCmpOp::Ne,
                    ty: MirTy::I64,
                    lhs: value,
                    rhs: zero,
                });
                body = tail;
            }
            if let Some(value) = ok_texts.remove(&b.id) {
                // The sole success edge owns this allocation. Retain it through
                // the same cleanup frame as a checked slice, including exit.
                let [
                    Cast {
                        dest,
                        src,
                        kind: MirCastKind::Word,
                        to: MirTy::HeapRef,
                    },
                    tail @ ..,
                ] = body
                else {
                    return None;
                };
                if *src != value {
                    return None;
                }
                let slot = views.watch_slot(&mut f.types);
                out.push(direct(
                    fresh(&mut f.types),
                    "coil_bootstrap_rf_replace",
                    &[slot, value],
                ));
                if let Some(word) = scalar_projections.remove(&value) {
                    // Unbox only on the checked success edge. Neither the
                    // product nor a pointer to the callee frame may escape.
                    let [
                        ProductLoad {
                            object: a,
                            slot: 0,
                            dest: number,
                        },
                        ProductLoad {
                            object: c,
                            slot: 1,
                            dest: text,
                        },
                        more @ ..,
                    ] = tail
                    else {
                        return None;
                    };
                    // The tagged lane always carries text. Restore source
                    // order for a trailing Boolean before exposing either field.
                    if bool_projections.remove(&value) {
                        if a != dest || c != dest || uses[dest.index()] != 2
                            || f.types[number.index()] != MirTy::HeapRef
                            || f.types[text.index()] != MirTy::Bool { return None; }
                        out.push(cleanup::copy(*number, value));
                        borrowed.insert(*number);
                        slices.insert(*number);
                        copyable_text.insert(*number);
                        projections.insert(*number);
                        let zero = constant(&mut f.types, out, 0);
                        out.push(Cmp { dest: *text, op: MirCmpOp::Ne, ty: MirTy::I64, lhs: word, rhs: zero });
                    } else {
                        if a != dest
                            || c != dest
                            || uses[dest.index()] != 2
                            || f.types[number.index()]
                                != if text_projections.contains(&value) {
                                    MirTy::HeapRef
                                } else {
                                    MirTy::I64
                                }
                            || f.types[text.index()] != MirTy::HeapRef
                        {
                            return None;
                        }
                        if text_projections.remove(&value) {
                            let first = views.watch_slot(&mut f.types);
                            out.push(direct(
                                fresh(&mut f.types),
                                "coil_bootstrap_rf_replace",
                                &[first, word],
                            ));
                            borrowed.insert(*number);
                            slices.insert(*number);
                            copyable_text.insert(*number);
                            projections.insert(*number);
                        }
                        out.push(cleanup::copy(*number, word));
                        out.push(cleanup::copy(*text, value));
                        borrowed.insert(*text);
                        slices.insert(*text);
                        copyable_text.insert(*text);
                        projections.insert(*text);
                    }
                    body = more;
                } else {
                    out.push(cleanup::copy(*dest, value));
                    if tail.is_empty()
                        && f.ret_ty == Some(MirTy::HeapRef)
                        && f.ret_hi_ty.is_none()
                        && matches!(&b.term,Some(Terminator::Return{lo:Some(v),..}) if v==dest)
                    {
                        watched_results.insert(*dest, slot);
                    }
                    borrowed.insert(*dest);
                    slices.insert(*dest);
                    copyable_text.insert(*dest);
                    body = tail;
                }
            }
            if invalid_blocks.remove(&b.id) {
                let [
                    Alloc {
                        dest: raw,
                        kind: MirAllocKind::Enum { tag: 4 },
                        elems,
                        kinds: 0,
                    },
                    GcBarrier {
                        object,
                        dest: err,
                        kind: MirGcKind::Safepoint,
                    },
                    Const {
                        dest: one,
                        c: MirConst::I64(1),
                    },
                    Bin {
                        dest,
                        op: MirBinOp::BitOr,
                        lhs,
                        rhs,
                        ty: MirTy::NicheRes,
                    },
                ] = body
                else {
                    return None;
                };
                if !elems.is_empty()
                    || raw != object
                    || err != lhs
                    || one != rhs
                    || [raw, err, one, dest].iter().any(|v| uses[v.index()] != 1)
                    || !matches!(b.term,Some(Terminator::Return{lo:Some(v),..}) if v==*dest)
                {
                    return None;
                }
                f.types[dest.index()] = MirTy::I64;
                out.push(Const {
                    dest: *dest,
                    c: MirConst::I64(1),
                });
                opaque_errors.insert(*dest);
                body = &[];
            }
            if let Some(value) = ok_bytes.remove(&b.id) {
                let [
                    Cast {
                        dest,
                        src,
                        kind: MirCastKind::Word,
                        to: MirTy::HeapRef,
                    },
                    tail @ ..,
                ] = body
                else {
                    return None;
                };
                if *src != value {
                    return None;
                }
                let len = fresh(&mut f.types);
                out.push(direct(len, "rf_view_length", &[value]));
                out.push(direct(*dest, "rf_items", &[value]));
                bytes.insert(*dest, len);
                body = tail;
            }
            if let Some(value) = ok_views.remove(&b.id) {
                let [
                    Cast {
                        dest,
                        src,
                        kind: MirCastKind::Word,
                        to: MirTy::HeapRef,
                    },
                    tail @ ..,
                ] = body
                else {
                    return None;
                };
                if *src != value {
                    return None;
                }
                if let Some(slots) = groups.remove(&value) {
                    // Every field already has a registered caller view. Unused
                    // fields close with the frame. Account for every actual
                    // use, so no raw product address can escape.
                    let remaining = uses[dest.index()];
                    if remaining > slots.len() {return None}
                    projections_left.insert(*dest, (remaining, slots.into_iter().map(Some).collect()));
                } else {
                    arrays.insert(*dest);
                    local.managed.insert(*dest);
                    origins.define(*dest, [value]);
                    out.push(cleanup::copy(*dest, value));
                }
                body = tail;
            }
            if let Some(value) = directory_errors.remove(&b.id) {
                let [
                    Const {
                        dest: one,
                        c: MirConst::I64(1),
                    },
                    Bin {
                        op: MirBinOp::Xor,
                        lhs,
                        rhs,
                        dest: raw,
                        ty: MirTy::NicheRes,
                    },
                    Cast {
                        kind: MirCastKind::Word,
                        src,
                        dest,
                        to: MirTy::HeapRef,
                    },
                    tail @ ..,
                ] = body
                else {
                    return None;
                };
                if *lhs != value
                    || rhs != one
                    || src != raw
                    || uses[one.index()] != 1
                    || uses[raw.index()] != 1
                    || uses[dest.index()] != 1
                {
                    return None;
                }
                let mask = constant(&mut f.types, out, -1);
                f.types[dest.index()] = MirTy::I64;
                out.push(Bin {
                    op: MirBinOp::Xor,
                    lhs: value,
                    rhs: mask,
                    dest: *dest,
                    ty: MirTy::I64,
                });
                dynamic_tags.insert(*dest);
                body = tail;
            }
            if let Some(value) = err_texts.remove(&b.id) {
                let [
                    Const {
                        dest: one,
                        c: MirConst::I64(1),
                    },
                    Bin {
                        dest: raw,
                        op: MirBinOp::Xor,
                        ty: MirTy::NicheRes,
                        lhs,
                        rhs,
                    },
                    Cast {
                        dest,
                        src,
                        kind: MirCastKind::Word,
                        to,
                    },
                    tail @ ..,
                ] = body
                else {
                    return None;
                };
                if *lhs != value || rhs != one || src != raw || uses[raw.index()] != 1 {
                    return None;
                }
                out.push(body[0].clone());
                out.push(Bin {
                    dest: *dest,
                    op: MirBinOp::Xor,
                    ty: MirTy::I64,
                    lhs: value,
                    rhs: *one,
                });
                match to {
                    MirTy::HeapRef => {
                        let slot = views.watch_slot(&mut f.types);
                        out.push(direct(
                            fresh(&mut f.types),
                            "coil_bootstrap_rf_replace",
                            &[slot, *dest],
                        ));
                        borrowed.insert(*dest);
                        slices.insert(*dest);
                    }
                    // A ? edge retags the same owner as a wide error.
                    // No call, mutation or other use before the return.
                    MirTy::I64
                        if helper && f.ret_hi_ty == Some(MirTy::I64) && uses[dest.index()] == 1 =>
                    {
                        let [
                            Const {
                                dest: tag,
                                c: MirConst::I64(1),
                            },
                        ] = tail
                        else {
                            return None;
                        };
                        if !matches!(&b.term,Some(Terminator::Return{lo:Some(v),hi:Some(t),..}) if v==dest && t==tag)
                        {
                            return None;
                        }
                        error_words.insert(*dest);
                        forwarded.insert(*dest);
                    }
                    _ => return None,
                }
                body = tail;
            }
            if let Some(value) = slice_ok.remove(&b.id) {
                let [
                    Cast {
                        dest,
                        src,
                        kind: MirCastKind::Word,
                        to: MirTy::HeapRef,
                    },
                ] = body
                else {
                    return None;
                };
                if value != *src || uses[dest.index()] != 1 {
                    return None;
                }
                if !edge_owners.remove(dest) {
                    if !matches!(&b.term,Some(Terminator::Return{lo:Some(v),..}) if v==dest) {
                        return None;
                    }
                    owned.insert(*dest);
                }
                out.push(cleanup::copy(*dest, value));
                body = &[];
            }
            let mut captures = vec![];
            let mut commits = vec![];
            if let Some((id, words)) = unpack.remove(&b.id) {
                let [
                    Cast {
                        dest,
                        src,
                        to: MirTy::HeapRef,
                        kind: MirCastKind::Word,
                    },
                    tail @ ..,
                ] = body
                else {
                    return None;
                };
                if id != *src {
                    return None;
                }
                if text_payloads.remove(&id) {
                    out.push(cleanup::copy(*dest, words[1]));
                    borrowed.insert(*dest);
                    slices.insert(*dest);
                } else {
                    fields.insert(*dest, (words, uses[dest.index()]));
                }
                body = tail;
            }
            if let Some((payload, owning)) = errors.remove(&BlockId(bid as u32)) {
                let [
                    Cast {
                        dest,
                        src,
                        kind: MirCastKind::Word,
                        to: MirTy::HeapRef,
                    },
                    tail @ ..,
                ] = body
                else {
                    return None;
                };
                let forward = matches!(tail,[Const{dest:tag,c:MirConst::I64(1)}]
                    if matches!(&b.term,Some(Terminator::Return{lo:Some(v),hi:Some(t),..}) if *v==payload && t==tag));
                if forward {
                    if uses[dest.index()] != 0 || f.ret_hi_ty != Some(MirTy::I64) {
                        return None;
                    }
                    error_words.insert(payload);
                    if owning {
                        forwarded.insert(payload);
                    }
                } else if owning {
                    let slot = views.watch_slot(&mut f.types);
                    out.push(direct(
                        fresh(&mut f.types),
                        "coil_bootstrap_rf_replace",
                        &[slot, payload],
                    ));
                    slices.insert(*dest);
                }
                if *src != payload {
                    return None;
                }
                borrowed.insert(*dest);
                out.push(Bin {
                    dest: *dest,
                    op: MirBinOp::BitOr,
                    ty: MirTy::I64,
                    lhs: payload,
                    rhs: payload,
                });
                body = tail;
            }
            if let Some((v, join)) = successes.remove(&BlockId(bid as u32)) {
                let [
                    Cast {
                        dest,
                        src,
                        kind: MirCastKind::Word,
                        to: MirTy::HeapRef,
                    },
                    ..,
                ] = body
                else {
                    return None;
                };
                if *src != v {
                    return None;
                }
                if join {
                    if uses[dest.index()] != 1 {
                        return None;
                    }
                    owned.insert(*dest);
                    out.push(Bin {
                        dest: *dest,
                        op: MirBinOp::BitOr,
                        ty: MirTy::I64,
                        lhs: v,
                        rhs: v,
                    });
                } else {
                    arrays.insert(*dest);
                    out.push(direct(*dest, "rf_count", &[v]));
                }
                body = &body[1..];
            }
            let mut loans=image::Loans::default();
            let mut writing = None;
            let mut text_update = None;
            let mut update_watch = None;
            while let Some((i, rest)) = body.split_first() {
                self.failure = format!(
                    "{} block {bid}: {}",
                    f.name,
                    format!("{i:?}").split_whitespace().next()?
                );
                if let HostInvoke { native_id, .. } = i
                    && let Some(h) = common::HOST_NATIVES.iter().find(|h| h.id == *native_id)
                {
                    self.failure.push(' ');
                    self.failure.push_str(h.name);
                }
                if stream.open.is_some() {
                    let mut handled=true;
                    match i {
                        HostInvoke{dest,args,..} if Some(*dest)==stream.open => {
                            if !borrowed.contains(&args[0]) || !owned.is_empty() {return None;}
                            let zero=constant(&mut f.types,out,0);
                            let guard=fresh(&mut f.types);
                            f.types[dest.index()]=MirTy::I64;
                            out.push(direct(guard,"rf_record",&[zero,zero]));
                            out.push(direct(*dest,"rf_reader_open",&[args[0],guard]));
                            let Some(Terminator::Br{cond,..})=b.term else{return None};
                            out.push(Cmp{dest:cond,op:MirCmpOp::Lt,ty:MirTy::I64,lhs:*dest,rhs:zero});
                            if let Some(failed)=stream.failed {directory_errors.insert(failed,*dest);}
                            break;
                        }
                        Cast{dest,src,..} if stream.handles.contains(dest) => out.push(cleanup::copy(*dest,*src)),
                        HostInvoke{dest,args,..} if host(i,"read") => {
                            if !packed.contains(&args[1]) || !owned.is_empty(){return None;}
                            let ptr=fresh(&mut f.types);
                            let len=fresh(&mut f.types);
                            out.push(direct(ptr,"rf_items",&[args[1]]));
                            out.push(direct(len,"rf_view_length",&[args[1]]));
                            out.push(direct(*dest,"rf_reader_read",&[args[0],ptr,len]));
                        }
                        HostInvoke{dest,args,..} if host(i,"close") && stream.handles.contains(&args[0]) =>
                            out.push(direct(*dest,"rf_reader_close",args)),
                        MatchPayload{dest,scrutinee,..} if stream.values.contains(dest) =>
                            out.push(cleanup::copy(*dest,*scrutinee)),
                        MatchPayload{dest,scrutinee,..} if stream.errors.contains(dest) => {
                            let mask=constant(&mut f.types,out,-1);
                            out.push(Bin{dest:*dest,op:MirBinOp::Xor,ty:MirTy::I64,lhs:*scrutinee,rhs:mask});
                            dynamic_tags.insert(*dest);
                        }
                        _=>handled=false,
                    }
                    if handled{body=rest;continue;}
                }
                if let Phi {
                    ty: MirTy::I64,
                    args,
                    ..
                } = i
                {
                    integer_edges.extend(args.iter().copied());
                }
                if matches!(i, Cmp { ty: MirTy::I64, .. } | Bin { ty: MirTy::I64, .. }) {
                    for v in i.operands() {
                        if payloads.integer(v) {
                            payloads.integer_use(v, b.id)?;
                        }
                    }
                }
                if let ProductLoad{dest,..}=i && table_loads.remove(dest) {
                    body=rest;
                    continue;
                }
                if let Call{target,args,dest,dest_hi:None,dest_more}=i
                    && let [owner,record]=args.as_slice()
                    && loans.contains(record) && dest_more.is_empty()
                    && let Some((_,left))=owners.get_mut(owner)
                    && let Some((allocate,native))=blocks::copy_plan(self,bodies,*target)
                {
                    if f.types[dest.index()]!=MirTy::I64 || !owned.is_empty() {return None}
                    *left=left.checked_sub(1)?;
                    copied_images.insert(*record);
                    loans.pack(*record,&self.startup.layouts,native,&mut f.types,out)?;
                    if loans.pending() || self.function(allocate,vec![Kind::BlockList,Kind::Word,Kind::Word],vec![],bodies)?!=Kind::Word{return None;}
                    let n=constant(&mut f.types,out,i64::from(native.size));
                    let a=constant(&mut f.types,out,i64::from(native.align));
                    out.push(Call{target:allocate,args:vec![*owner,n,a],dest:*dest,dest_hi:None,dest_more:vec![]});
                    out.push(direct(fresh(&mut f.types),"memcpy",&[*dest,*record,n]));
                    body=rest;
                    continue;
                }
                if loans.pending() && !matches!(i, Const{..}|String{..}|ArrayLen{..}|LoadStatic{..}|ClearWord{..}
                     |HeapFieldStore{..}|Alloc{kind:MirAllocKind::Array,..}|Cow{..}|GcBarrier{..}|ExternCall{..})
                     && (instance_procs.is_empty() || !matches!(i,Bin{..}|ProductLoad{..}))
                     && !matches!(i,Call{dest,..} if constructors.contains_key(dest)) {return None}
                // Only read-only projections may observe frame-owned records.
                // In particular they cannot become writable places or enter
                // a vector that could outlive this frame.
                if i.operands().iter().any(|v| repeated_records.contains(v))
                    && !matches!(i, ProductLoad { .. } | Call { .. })
                    && !matches!(i,ArrayPush{array,value,..} if record_rows.contains_key(array) && dynamic_constructors.contains_key(value))
                {
                    return None;
                }
                if let Alloc {dest: raw,..} = i
                    && let [GcBarrier {dest,object,..}] = rest
                    && object == raw
                    && let Some((layout,texts,scalar)) = product_plan.fields(*dest)
                {
                    if product_layout.replace(layout).is_some_and(|old| old != layout) { return None; }
                    let slots = product_output.get_or_insert_with(|| (0..layout.text_count()).map(|_| fresh(&mut f.types)).collect::<Vec<_>>());
                    for (text,slot) in texts.into_iter().zip(slots.iter().copied()) {
                        if !borrowed.contains(&text) {return None}
                        let copy=fresh(&mut f.types);
                        clone_text(&mut f.types,out,text,copy);
                        out.push(direct(fresh(&mut f.types),"coil_bootstrap_rf_replace",&[slot,copy]));
                    }
                    match layout {
                        product::Layout::TextTextBool => out.push(Cast{dest:*dest,kind:MirCastKind::Word,to:MirTy::I64,src:scalar}),
                        product::Layout::IntText => out.push(cleanup::copy(*dest,scalar)),
                    }
                    f.types[dest.index()]=MirTy::I64;
                    product_returns.insert(*dest);
                    break;
                }
                // A run of keeps immediately consumed by a returned product
                // can defer copying pinned rows to the staged return transfer.
                // No mutation or call can intervene before finish clones them.
                if self.checked_index && host(i,"string_keep")
                    && let HostInvoke{dest,args,dest_hi:None,..}=i
                    && let [src]=args.as_slice()
                    && borrowed.contains(src) && copyable_text.contains(src)
                    && uses[dest.index()]==1
                    && let [keeps @ .., product @ Alloc{kind:MirAllocKind::Enum{tag:common::PRODUCT_TAG},elems,..},
                        GcBarrier{dest:id,object,..},Cast{dest:result,src:value,to:MirTy::NicheRes,kind:MirCastKind::Word}]=rest
                    && shape.is_some_and(|s|s.matching(product))
                    && *object==product.dest() && value==id && elems.contains(dest)
                    && keeps.iter().all(|j|matches!(j,HostInvoke{..}) && host(j,"string_keep"))
                    && matches!(b.term,Some(Terminator::Return{lo:Some(v),..}) if v==*result)
                {
                    borrowed.insert(*dest);
                    out.push(cleanup::copy(*dest,*src));
                    body=rest;
                    continue;
                }
                // A kept projection stays borrowed only until the immediate
                // pair push. The push copies both lanes into owned backing.
                if pair_builder && host(i,"string_keep")
                    && let HostInvoke{dest, args,dest_hi:None,..}=i
                    && let [src]=args.as_slice()
                    && borrowed.contains(src) && uses[dest.index()]==1
                    && let [Alloc{kind:MirAllocKind::Enum{tag:common::PRODUCT_TAG},elems,..},
                        GcBarrier{..},ArrayPush{..},..]=rest
                    && elems.len()==2 && elems.contains(dest)
                {
                    borrowed.insert(*dest);
                    slices.insert(*dest);
                    out.push(cleanup::copy(*dest,*src));
                    body=rest;
                    continue;
                }
                if pair_builder
                    && let Alloc{dest:raw,kind:MirAllocKind::Enum{tag:common::PRODUCT_TAG},elems,kinds}=i
                    && let [a,c]=elems.as_slice()
                    && let [GcBarrier{dest:pair,object,kind:MirGcKind::Safepoint},
                        ArrayPush{dest:push,array,value,owned:None},
                        GcBarrier{dest:v,object:obj,kind:MirGcKind::Safepoint},tail @ ..]=rest {
                    if *kinds!=common::pack_word_kinds([common::WORD_POINTER;2]) || object!=raw || value!=pair || obj!=push
                        || [raw,pair,push].iter().any(|v|uses[v.index()]!=1)
                        || !arrays.contains(array) || !borrowed.contains(a) || !borrowed.contains(c) || !owned.is_empty(){return None}
                    pair_rows.ids.extend([*array,*v]);
                    pair_rows.sources.insert(*v);
                    pair_rows.read(*array);
                    arrays.insert(*v);
                    local.managed.extend([*v,*array]);
                    local.edges.push((*v,*array));
                    local.writes.insert(*array);
                    product::append(&mut f.types,out,&mut views,*array,[*a,*c],*v);
                    body=tail;
                    continue;
                }
                // A successful product of owned text vectors never exposes the
                // product pointer. Publish one retained view per field before
                // closing the frame. The ordinary tagged error path is unchanged.
                if niche_result && self.checked_index
                    && let Alloc{dest:raw,kind:MirAllocKind::Enum{tag:common::PRODUCT_TAG},elems,kinds}=i
                    && let [GcBarrier{dest:product,object,kind:MirGcKind::Safepoint},
                        Cast{dest:res,src,to:MirTy::NicheRes,kind:MirCastKind::Word}]=rest
                    && (2..=common::PACKED_KIND_WORDS).contains(&elems.len())
                    && *kinds==common::pack_word_kinds(std::iter::repeat_n(common::WORD_POINTER,elems.len()))
                    && elems.iter().all(|v|arrays.contains(v) && !record_rows.contains_key(v))
                {
                    if !group_output.is_empty() || raw!=object || product!=src
                        || [raw,product,res].iter().any(|v|uses[v.index()]!=1)
                        || !matches!(b.term,Some(Terminator::Return{lo:Some(v),hi:None,ref more}) if v==*res && more.is_empty())
                        || !owned.is_empty() || !protected.is_empty() {return None}
                    for value in elems {
                        let slot=fresh(&mut f.types);
                        group_output.push(slot);
                        group_fields.push(*value);
                        out.push(direct(fresh(&mut f.types),"rf_copy_view",&[slot,*value]));
                    }
                    f.types[res.index()]=MirTy::I64;
                    out.push(cleanup::copy(*res,group_output[0]));
                    ok_returns.insert(*res);
                    break;
                }
                // A success arm can pass the whole payload of an optional
                // text pair directly into Result. Its lanes are watched by
                // the caller of the optional producer. Only forward a single
                // use through an unambiguous return before either can change.
                if let Cast { dest, src, kind: MirCastKind::Word, to: MirTy::NicheRes } = i
                    && niche_result && self.checked_index && rest.is_empty()
                    && let Some((words, count)) = fields.get_mut(src)
                    && lane_ids.contains(&words[0]) && *count == 1 && uses[src.index()] == 1
                    && uses[dest.index()] == 1 && matches!(&b.term,Some(Terminator::Return{lo:Some(v),hi:None,more}) if v==dest && more.is_empty())
                    && !backedges.iter().any(|edge| edge.contains(&bid))
                {
                    if pair_layout.replace(Kind::TwoTextResult).is_some_and(|old| old != Kind::TwoTextResult)
                        || !protected.is_empty() || !owned.is_empty() { return None; }
                    *count = 0;
                    f.types[dest.index()] = MirTy::I64;
                    clone_text(&mut f.types, out, words[1], *dest);
                    let first = complete_text_pair(&mut f.types, out, words[0], *dest);
                    text_returns.insert(*dest);
                    scalar_results.insert(*dest, first);
                    break;
                }
                // A leading keep may refer to a watched field. Preserve
                // that borrow only until the adjacent checked pair copy.
                if niche_result && self.checked_index && host(i, "string_keep")
                    && let HostInvoke { dest, args, dest_hi: None, .. } = i
                    && let [v] = args.as_slice()
                    && borrowed.contains(v) && uses[dest.index()] == 1
                    && let [second @ HostInvoke {dest: kept, ..},
                        Alloc { kind: MirAllocKind::Enum {tag:common::PRODUCT_TAG}, elems, .. },
                        GcBarrier { .. }, Cast { to: MirTy::NicheRes, .. }] = rest
                    && host(second, "string_keep") && elems.as_slice() == [*dest, *kept]
                {
                    borrowed.insert(*dest);
                    out.push(cleanup::copy(*dest,*v));
                    body=rest;
                    continue;
                }
                // Return a fallible pair ending in text in the tagged text
                // convention plus one scalar or owned text lane. The keep belongs to
                // this exact tuple. Clone before releasing any frame watch.
                if niche_result
                    && self.checked_index
                    && host(i, "string_keep")
                    && let HostInvoke {
                        dest: kept,
                        args,
                        dest_hi: None,
                        ..
                    } = i
                    && let [text] = args.as_slice()
                    && let [
                        Alloc {
                            dest: raw,
                            kind:
                                MirAllocKind::Enum {
                                    tag: common::PRODUCT_TAG,
                                },
                            elems,
                            kinds,
                        },
                        GcBarrier {
                            dest: product,
                            object,
                            kind: MirGcKind::Safepoint,
                        },
                        Cast {
                            dest: res,
                            src,
                            to: MirTy::NicheRes,
                            kind: MirCastKind::Word,
                        },
                    ] = rest
                    && let [number, message] = elems.as_slice()
                {
                    let pair = *kinds
                        == common::pack_word_kinds([common::WORD_POINTER, common::WORD_POINTER]);
                    let trailing_bool = *kinds == common::pack_word_kinds([common::WORD_POINTER, common::WORD_SCALAR])
                        && f.types[message.index()] == MirTy::Bool;
                    let layout = if pair { Kind::TwoTextResult } else if trailing_bool {
                        Kind::TextBoolResult
                    } else { Kind::ScalarTextResult };
                    if pair_layout.replace(layout).is_some_and(|old| old != layout)
                        || !protected.is_empty()
                        || (!pair && !trailing_bool
                            && *kinds
                                != common::pack_word_kinds([
                                    common::WORD_SCALAR,
                                    common::WORD_POINTER,
                                ]))
                        || kept != if trailing_bool { number } else { message }
                        || raw != object
                        || product != src
                        || [kept, raw, product, res]
                            .iter()
                            .any(|v| uses[v.index()] != 1)
                        || !matches!(b.term,Some(Terminator::Return{lo:Some(v),hi:None,ref more}) if v==*res && more.is_empty())
                    {
                        return None;
                    }
                    if pair {
                        // Pin the second owner across the first copy. An
                        // allocation failure must drain both the pending
                        // result and all active source views.
                        if !borrowed.contains(number)
                            || f.types[number.index()] != MirTy::HeapRef
                            || f.types[text.index()] != MirTy::HeapRef
                        {
                            return None;
                        }
                        f.types[res.index()] = MirTy::I64;
                        if borrowed.contains(text) {
                            clone_text(&mut f.types, out, *text, *res);
                        } else if owned.remove(text) && uses[text.index()] == 1 {
                            out.push(cleanup::copy(*res, *text));
                        } else {
                            return None;
                        }
                        if !owned.is_empty() {
                            return None;
                        }
                        let first = complete_text_pair(&mut f.types, out, *number, *res);
                        text_returns.insert(*res);
                        scalar_results.insert(*res, first);
                        break;
                    }
                    if !borrowed.contains(text) || !owned.is_empty() {
                        return None;
                    }
                    if trailing_bool {
                        let flag = fresh(&mut f.types);
                        out.push(Cast { dest: flag, kind: MirCastKind::Word, to: MirTy::I64, src: *message });
                        f.types[res.index()] = MirTy::I64;
                        clone_text(&mut f.types, out, *text, *res);
                        text_returns.insert(*res);
                        scalar_results.insert(*res, flag);
                        break;
                    }
                    if payloads.integer(*number) {
                        payloads.integer_use(*number, b.id)?;
                    } else if f.types[number.index()] != MirTy::I64
                        && !checked_numbers.contains(number)
                    {
                        return None;
                    }
                    f.types[res.index()] = MirTy::I64;
                    clone_text(&mut f.types, out, *text, *res);
                    text_returns.insert(*res);
                    scalar_results.insert(*res, *number);
                    break;
                }
                // A linear successful text may move into the immediately
                // following append. The normal append path arms its own
                // watch before growing or allocating an ownership link.
                if let HostInvoke {
                    args,
                    dest,
                    dest_hi: None,
                    ..
                } = i
                    && host(i, "string_keep")
                    && let [text] = args.as_slice()
                    && let Some(&(next, slot)) = transferable.get(text)
                    && next == b.id
                    && (body.len() == old.len() || delayed_push.remove(text))
                    && uses[dest.index()] == 1
                    && owned.is_empty()
                    && matches!(rest.first(),Some(ArrayPush{value,..}) if value==dest)
                {
                    out.push(direct(*dest, "coil_bootstrap_rf_move_text", &[slot]));
                    owned.insert(*dest);
                    body = rest;
                    continue;
                }
                // A pinned row or watched result can outlive its source after
                // append. Copy before growth and let the usual watched
                // append own both the new allocation and its failure edge.
                if let HostInvoke {
                    args,
                    dest,
                    dest_hi: None,
                    ..
                } = i
                    && self.checked_index
                    && host(i, "string_keep")
                    && let [text] = args.as_slice()
                    && slices.contains(text)
                    && copyable_text.contains(text)
                    && borrowed.contains(text)
                    && uses[dest.index()] == 1
                    && owned.is_empty()
                    && matches!(rest.first(),Some(ArrayPush{value,array,owned:None,..})
                        if value==dest && arrays.contains(array))
                {
                    let zero = constant(&mut f.types, out, 0);
                    let end = constant(&mut f.types, out, i64::MAX);
                    let tmp = fresh(&mut f.types);
                    out.push(direct(tmp, "coil_bootstrap_rf_slice", &[*text, zero, end]));
                    out.push(direct(*dest, "rf_require", &[tmp]));
                    owned.insert(*dest);
                    body = rest;
                    continue;
                }
                // update_text rebuilds the row before releasing its old prefix.
                // A keep immediately consumed by that store needs no extra copy.
                if let HostInvoke {
                    args,
                    dest,
                    dest_hi: None,
                    ..
                } = i
                    && self.checked_index
                    && host(i, "string_keep")
                    && let [v] = args.as_slice()
                    && (borrowed.contains(v) || owned.contains(v) && uses[v.index()] == 1)
                    && uses[dest.index()] == 1
                    && let Some(StoreIndex {
                        value,
                        array,
                        scalar: false,
                        owned: None,
                        ..
                    }) = rest.first()
                    && value == dest
                    && arrays.contains(array)
                    && local.managed.contains(array)
                {
                    // The replacement copies each element and can fail before
                    // publication. Root an owned source through the checked
                    // update, including its bounds and allocation exits.
                    if owned.remove(v) {
                        let slot = views.watch_slot(&mut f.types);
                        out.push(direct(fresh(&mut f.types), "coil_bootstrap_rf_replace", &[slot, *v]));
                        update_watch = Some(slot);
                    }
                    text_update = Some((*dest, *v));
                    body = rest;
                    continue;
                }
                if let StoreIndex {
                    value,
                    array,
                    scalar: false,
                    owned: None,
                    ..
                } = i
                    && self.checked_index
                    && arrays.contains(array)
                    && local.managed.contains(array)
                    && writing.is_none()
                    && (borrowed.contains(value)
                        || matches!(text_update,Some((kept,_)) if kept==*value))
                {
                    local.writes.insert(*array);
                    writing = Some(*array);
                    text_update.get_or_insert((*value, *value));
                }
                if let ExternCall { sig, .. } = i {
                    self.failure.push_str(" to ");
                    self.failure.push_str(if sig.symbol.is_empty() {"unverified indirect target or signature"}else{&sig.symbol});
                }
                // A watched message may feed mutually exclusive error exits.
                // The cast is the text lane of a tagged return. Take the
                // watch on the returning edge only. Normal exits still drain it.
                if let Cast{dest,src,kind:MirCastKind::Word,to:MirTy::I64}=i
                    && let Some(slot)=error_watches.get(src)
                    && uses[dest.index()]==1
                    && let [Const{dest:tag,c:MirConst::I64(1)}]=rest
                    && matches!(&b.term,Some(Terminator::Return{lo:Some(v),hi:Some(t),more})
                        if v==dest && t==tag && more.is_empty())
                {
                    error_words.insert(*dest);
                    forwarded.insert(*dest);
                    out.push(direct(*dest,"coil_bootstrap_rf_move_text",&[*slot]));
                    body=rest;
                    continue;
                }
                // Scalar replacement may reconstruct an untagged array
                // solely for a dynamic subscript. Keep the original owners
                // live through the checked read. Only a watched copy of the
                // selected string can leave this instruction sequence.
                if let Alloc { dest, kind: MirAllocKind::Array, elems, kinds: 0 } = i
                    && self.checked_index && !elems.is_empty() && owned.is_empty()
                    && elems.iter().all(|v| borrowed.contains(v))
                    && let [GcBarrier { object, dest: view, kind: MirGcKind::Safepoint },
                        Index { dest: value, array, index, .. }, tail @ ..] = rest
                    && object == dest && array == view
                    && uses[dest.index()] == 1 && uses[view.index()] == 1
                    && f.types[value.index()] == MirTy::HeapRef
                {
                    let slot = views.slot(&mut f.types);
                    let zero = constant(&mut f.types, out, 0);
                    let mut prefix = zero;
                    for &v in elems {
                        let next = fresh(&mut f.types);
                        out.push(direct(next, "coil_bootstrap_rf_append", &[slot, prefix, v, zero]));
                        prefix = next;
                    }
                    let selected = fresh(&mut f.types);
                    out.push(direct(selected, "rf_arg", &[prefix, *index]));
                    clone_text(&mut f.types, out, selected, *value);
                    let owner = views.watch_slot(&mut f.types);
                    out.push(direct(fresh(&mut f.types), "coil_bootstrap_rf_replace", &[owner, *value]));
                    borrowed.insert(*value);
                    slices.insert(*value);
                    copyable_text.insert(*value);
                    body = tail;
                    continue;
                }
                if helper && self.checked_index && f.ret_ty == Some(MirTy::HeapRef)
                    && f.ret_hi_ty.is_none() && terminal_blocks.len()==1 && shape.is_none()
                    && let Some(record)=managed::Returned::inspect(i,rest,&uses,&f.types,&self.startup.registry)
                    && record.consumed==rest.len() && uses[record.value.index()]==record.fields.len()+1
                    && matches!(&b.term,Some(Terminator::Return{lo:Some(v),hi:None,more}) if *v==record.value && more.is_empty())
                {
                    if !protected.is_empty() || flat_return.is_some() {return None;}
                    let key=label?.0;
                    let slots=record.publish(&mut f.types,out,&borrowed,&mut owned,None)?;
                    if self.shapes.insert(key,record.fields).is_some(){return None;}
                    flat_return=Some((record.value,key,slots));
                    break;
                }
                // Reconstruct a flat record from pinned projections. Publish
                // into independent local watches before allowing the source
                // to expire. A repeated site would reuse its frame too soon.
                if self.checked_index && matches!(i, Alloc{kind:MirAllocKind::Object{..},..})
                    && !backedges.iter().any(|edge| edge.contains(&bid))
                    && let Some(record)=managed::Returned::inspect(i,rest,&uses,&f.types,&self.startup.registry)
                    && record.sources.iter().any(|v| projections.contains(v))
                    && protected.is_empty() && owned.is_empty()
                    && record.fields.iter().zip(&record.sources).all(|(field,v)|
                        !matches!(field,managed::Field::Text) || borrowed.contains(v))
                {
                    let key = (0..=u32::MAX).rev().find(|k| {
                        !self.shapes.contains_key(k) && !bodies.iter().any(|b| b.entry == Some(Label(*k)))
                    })?;
                    record.publish(&mut f.types,out,&borrowed,&mut owned,Some(&mut views))?;
                    objects.insert(record.value,(key,uses[record.value.index()].checked_sub(record.fields.len())?));
                    self.shapes.insert(key,record.fields);
                    body=&rest[record.consumed..];
                    continue;
                }
                // A replacement at the same static call site invalidates its
                // previous borrows. No escapes, back edges or stores.
                if i.operands().iter().any(|v| slices.contains(v)) {
                    match i {
                        Cow{src,field:None,..} if row_algorithm && borrowed.contains(src)=>(),
                        Phi { args, dest, .. }
                            if self.checked_index
                                || args.iter().all(|(pred, _)| pred.index() < bid) =>
                        {
                            slices.insert(*dest);
                        }
                        Cast {
                            to: MirTy::NicheRes,
                            ..
                        }
                        | Bin {
                            ty: MirTy::NicheRes,
                            ..
                        } if niche_result && rest.is_empty() => (),
                        StoreIndex { array, .. }
                            if writing == Some(*array) && text_update.is_some() => {}
                        ArrayPush{array,value,owned:None,..} if self.checked_index
                            && arrays.contains(array) && !slices.contains(array) && borrowed.contains(value)
                            && slices.contains(value) && owned.is_empty() => (),
                        // Keep the lifetime through an adjacent, single-use
                        // keep. ArrayPush below clones a watched value before
                        // growth, so neither the duplicate path nor the next
                        // iteration can invalidate the appended text.
                        HostInvoke { dest, args, dest_hi: None, .. }
                            if self.checked_index && host(i, "string_keep")
                                && matches!(args.as_slice(), [v] if borrowed.contains(v) && watched_text.contains(v))
                                && uses[dest.index()] == 1
                                && matches!(rest.first(), Some(ArrayPush { value, owned: None, .. }) if value == dest) => {
                            slices.insert(*dest);
                        }
                        HostInvoke {dest,..} if product_plan.keeps(*dest) => (),
                        ArrayLen { .. } | StrEq { .. } | ClearWord { .. } | Call { .. } => (),
                        // A watched text stays pinned during the synchronous
                        // borrow. Never expose a slice as a writable pointer,
                        // or let a returned C string alias the watched slot.
                        ExternCall { sig, args, .. }
                            if self.checked_index
                                && sig.ret != common::tag::STRING
                                && args.len() == sig.params.len() + 3
                                && args.iter().enumerate().all(|(n, v)| {
                                    !slices.contains(v)
                                        || (n >= 3
                                            && borrowed.contains(v)
                                            && common::decode_tag_operand(sig.params[n - 3])
                                                == (common::tag::STRING, 0))
                                }) => {}
                        HostInvoke { .. }
                            if (launch == Some(i.dest()) && host(i, "process_spawn"))
                                || host(i, "to_bytes")
                                || host(i, "string_byte_at")
                                || host(i, "string_concat")
                                || host(i, "hash_string")
                                || host(i, "string_compare")
                                || host(i, "fs_create_dir_all")
                                || host(i, "fs_list_dir")
                                || (self.linux_gnu_x64 && host(i, "fs_realpath"))
                                || path_status(i, self.linux_gnu_x64).is_some()
                                || ["fs_exists", "fs_is_file", "fs_is_dir", "fs_is_symlink"]
                                    .iter()
                                    .any(|name| host(i, name)) => {}
                        _ => return None,
                    }
                }
                match i {
                    Call{dest,target,args,dest_hi:None,dest_more}
                        if self.checked_index && dest_more.is_empty()
                        && f.types[dest.index()]==MirTy::HeapRef
                        && let [src]=args.as_slice() && f.types[src.index()]==MirTy::I64
                        && let Some((id,n))=bodies.iter().find(|w| w.entry==Some(*target))
                            .and_then(|w|native_image::readback(self,&w.mir))=>{
                        let z=constant(&mut f.types,out,0);
                        let count=constant(&mut f.types,out,n);
                        out.push(direct(*dest,"rf_record",&vec![z;(n as usize).div_ceil(8)]));
                        out.push(direct(fresh(&mut f.types),"memcpy",&[*dest,*src,count]));
                        native_projections.register(*dest,id,uses[dest.index()]);
                    }
                    Call{dest,..} if native_output.is_some_and(|(v,_)|v==*dest)=>{}
                    Call{dest,target,args,dest_hi:None,dest_more}
                        if self.checked_index && args.is_empty() && dest_more.is_empty()
                        && f.types[dest.index()]==MirTy::HeapRef
                        && let Some((id,left))=native_image::mutation(rest,*dest,uses[dest.index()])=>{
                        let ctor=&bodies.iter().find(|w|w.entry==Some(*target))?.mir;
                        let header=native_image::factory(ctor,&self.startup.layouts,id,true)?;
                        loans.initialized(*dest,header,&mut f.types,out);
                        mutations.insert(*dest,(id,left));
                    }
                    ProductLoad{dest,object,slot} if native_projections.has(object)=>{
                        native_projections.load(&self.startup.layouts,*object,*slot as usize,*dest,&mut f.types,out,
                            uses[dest.index()],&mut views,&mut scalars)?;
                    }
                    Cast{kind:MirCastKind::Word,src,dest,to:MirTy::HeapRef} if payloads.variant_result(*src)=>{
                        payloads.variant_success(*src,*dest,b.id,uses[dest.index()])?;
                    }
                    Bin{op:MirBinOp::Xor,ty:MirTy::NicheRes,lhs,rhs,dest} if (payloads.variant_result(*lhs) || payloads.mapped_error(*lhs)) && matches!(rest.first(),Some(Cast{to:MirTy::I64,..}))=>{
                        let [Cast{kind:MirCastKind::Word,to:MirTy::I64,src,dest:word},
                            Const{dest:tag,c:MirConst::I64(1)}]=rest else{return None};
                        if src!=dest || constants.get(rhs)!=Some(&1) || uses[dest.index()]!=1
                            || !matches!(&b.term,Some(Terminator::Return{lo:Some(v),hi:Some(h),more})
                                if v==word && h==tag && more.is_empty()){return None;}
                        let slot=payloads.error_slot(*lhs,b.id)?;
                        out.push(direct(*word,"coil_bootstrap_rf_move_text",&[slot]));
                        error_words.insert(*word);
                        forwarded.insert(*word);
                        body=&rest[1..];
                        continue;
                    }
                    Bin{op:MirBinOp::Xor,ty:MirTy::NicheRes,lhs,rhs,dest} if payloads.niche(*lhs)=>{
                        // A niche failure can propagate directly to a two-lane
                        // integer Result. Keep the raw alias private to the final
                        // checked cast. finish validates the tag and field layout.
                        if let [Cast{kind:MirCastKind::Word,to:MirTy::I64,src,dest:word},
                                Const{dest:tag,c:MirConst::I64(1)}]=rest
                            && shape.is_some_and(|s|s.form==structured::Form::Integer)
                            && constants.get(rhs)==Some(&1) && src==dest && uses[dest.index()]==1
                            && matches!(&b.term,Some(Terminator::Return{lo:Some(v),hi:Some(h),more})
                                if v==word && h==tag && more.is_empty())
                        {
                            payloads.alias(*lhs,*dest,b.id,&uses)?;
                            body=rest;
                            continue;
                        }
                        let [Cast{kind:MirCastKind::Word,to:MirTy::HeapRef,src,dest:alias},tail @ ..]=rest else{return None;};
                        if constants.get(rhs)!=Some(&1)||src!=dest||uses[dest.index()]!=1{return None;}
                        if payloads.variant_result(*lhs) {
                            let word=payloads.borrow_error(*lhs,b.id)?;
                            borrowed.insert(*alias);
                            slices.insert(*alias);
                            projections.insert(*alias);
                            out.push(cleanup::copy(*alias,word));
                        } else if payloads.mapped_error(*lhs) {
                            payloads.alias(*lhs,*alias,b.id,&uses)?;
                            if uses[alias.index()]!=1{return None}
                            let (word,true)=payloads.project(*alias,0,MirTy::HeapRef)? else{return None};
                            borrowed.insert(*alias);
                            slices.insert(*alias);
                            projections.insert(*alias);
                            out.push(cleanup::copy(*alias,word));
                        } else {payloads.alias(*lhs,*alias,b.id,&uses)?;}
                        body=tail;
                        continue;
                    }
                    Alloc{kind:MirAllocKind::Object{nfields:1,..},..}
                        if let Some(structured::Form::ScalarRecord(ty))=shape.map(|s|s.form) && rest.len()==3=>{
                        if payloads.scalar_return(i,rest,&self.startup.registry,&uses,&f.types,b.id)?!=ty{return None;}
                        break;
                    }
                    // The success lane carries a float as its exact bits.
                    // The same lane is a managed error on the other edge.
                    Cast{kind:MirCastKind::Word,src,dest,to:MirTy::F64}
                        if payloads.integer(*src) && f.types[dest.index()]==MirTy::F64 => {
                        payloads.integer_use(*src,b.id)?;
                        f.types[src.index()]=MirTy::I64;
                        out.push(i.clone());
                    }
                    Cast{kind:MirCastKind::Word,src,dest,to:MirTy::I64}
                        if f.types[src.index()]==MirTy::F64 && shape.is_some_and(|s|s.form==structured::Form::Integer)
                        && uses[dest.index()]==1 && matches!(rest,[Const{dest:tag,c:MirConst::I64(0)}]
                            if matches!(&b.term,Some(Terminator::Return{lo:Some(v),hi:Some(h),more})
                             if v==dest && h==tag && more.is_empty())) => {
                        out.push(i.clone());
                    }
                    Cast{kind:MirCastKind::Word,src,dest,to:MirTy::HeapRef} if payloads.is_scalar(*src)=>{
                        let projection=payloads.scalar_projection(*src,b.id)?;
                        if payloads.words(*src){
                            scalars.insert(*dest);
                            out.push(cleanup::copy(*dest,projection.0));
                        }else if payloads.rows(*src){
                            arrays.insert(*dest);
                            local.managed.insert(*dest);
                            local.inputs.insert(*dest);
                            out.push(cleanup::copy(*dest,projection.0));
                        }else if let Some(key)=payloads.snapshot(*src){
                            if projection.1!=MirTy::HeapRef{return None}
                            if let Some((outer,ptr))=snapshot_output
                                && shape?.mapped() && outer==key
                                && let [Cow{src:input,dest:raw,unique:false,field:None},
                                    GcBarrier{object,dest:copy,kind:MirGcKind::Safepoint},
                                    Cast{dest:tag,src:v,to:MirTy::NicheRes,kind:MirCastKind::Word}]=rest
                                && input==dest && object==raw && v==copy
                                && [dest,raw,copy,tag].iter().all(|x| uses[x.index()]==1)
                                && matches!(b.term,Some(Terminator::Return{lo:Some(x),..}) if x==*tag) {
                                payloads.publish(*tag,ptr);
                                break;
                            }
                            objects.insert(*dest,(key,uses[dest.index()]));
                            out.push(cleanup::copy(*dest,projection.0));
                        }else{
                            scalar_reads.insert(*dest,(projection,uses[dest.index()]));
                        }
                    }
                    ProductLoad{object,slot,dest} if projections_left.contains_key(object)=>{
                        let (remaining, fields) = projections_left.get_mut(object)?;
                        let value = fields.get_mut(*slot as usize)?.take()?;
                        *remaining = remaining.checked_sub(1)?;
                        arrays.insert(*dest);
                        local.managed.insert(*dest);
                        out.push(cleanup::copy(*dest,value));
                    }
                    ProductLoad{object,slot:0,dest:field} if scalar_reads.contains_key(object)=>{
                        let &mut ((value,ty),ref mut remaining)=scalar_reads.get_mut(object)?;
                        *remaining=remaining.checked_sub(1)?;
                        if ty!=f.types[field.index()]{return None;}
                        if ty==MirTy::Bool{
                            let zero=constant(&mut f.types,out,0);
                            out.push(Cmp{dest:*field,op:MirCmpOp::Ne,ty:MirTy::I64,lhs:value,rhs:zero});
                        }else{out.push(cleanup::copy(*field,value));}
                    }
                    Cast{kind:MirCastKind::Word,src,dest,to:MirTy::HeapRef} if payloads.niche(*src)=>{
                        let (text,slot)=payloads.success(*src,b.id)?;
                        if uses[dest.index()]==1 && rest.is_empty()
                            && let Some(Terminator::Jump{dest:next})=b.term
                            && preds[next.index()]==1 && next.index()>bid {
                            transferable.insert(*dest,(next,slot));
                        }
                        borrowed.insert(*dest);
                        slices.insert(*dest);
                        projections.insert(*dest);
                        out.push(cleanup::copy(*dest,text));
                    }
                    Cast{dest,src,kind:MirCastKind::Word,to:MirTy::NicheRes}
                        if let Some(slot)=rows_output && match shape?.form {
                            structured::Form::Rows=>arrays.contains(src),
                            structured::Form::Words=>scalars.contains(src),
                            _=>false
                        }
                        && !record_rows.contains_key(src) && independent && borrowed_writes.is_empty()
                        && rest.is_empty() && uses[dest.index()]==1
                        && matches!(b.term,Some(Terminator::Return{lo:Some(v),hi:None,ref more}) if v==*dest && more.is_empty())=>{
                        out.push(direct(fresh(&mut f.types),"rf_copy_view",&[slot,*src]));
                        payloads.publish(*dest,slot);
                    }
                    Cast{dest,src,kind:MirCastKind::Word,to:MirTy::NicheRes}
                        if let Some((key,slot))=snapshot_output && objects.contains_key(src)
                        && snapshot::vacant(self.shapes.get(&key)?) && rest.is_empty()
                        && uses[dest.index()]==1 && matches!(b.term,Some(Terminator::Return{lo:Some(v),..}) if v==*dest)=>{
                        let (actual,left)=objects.get_mut(src)?;
                        if *actual!=key{return None}
                        *left=left.checked_sub(1)?;
                        payloads.publish(*dest,slot);
                    }
                    Bin{op:MirBinOp::BitOr,ty:MirTy::NicheRes,dest,..}|Cast{kind:MirCastKind::Word,to:MirTy::NicheRes,dest,..}
                        if shape.is_some_and(|s|matches!(s.form,structured::Form::Text|structured::Form::ScalarRecord(_)|structured::Form::Snapshot(_)|structured::Form::Rows|structured::Form::VariantText))&&rest.is_empty()&&uses[dest.index()]==1=>{
                        out.push(i.clone());
                    }
                    Phi { dest, ty: MirTy::HeapRef, args }
                        if args.iter().any(|(_, v)| payloads.variant(*v)) => {
                        payloads.reserve_merge(*dest, args, uses[dest.index()], &mut f.types)?;
                        out.push(i.clone());
                    }
                    ClearWord { dest, value } if payloads.variant(*value) && uses[dest.index()] == 0 => {
                        payloads.variant_words(*value)?;
                    }
                    Phi{dest,ty:MirTy::MaybeObj,args}
                        if shape.is_some_and(|s|s.form==structured::Form::VariantText)
                        && args.iter().all(|(_,v)|checked_numbers.contains(v)||constants.contains_key(v))=>{
                        checked_numbers.insert(*dest);
                        f.types[dest.index()]=MirTy::I64;
                        out.push(Phi{dest:*dest,ty:MirTy::I64,args:args.clone()});
                    }
                    Alloc{..} if shape.is_some_and(|s|s.matching(i)) || structured::Shape::local_variant(i)=>{
                        if let Alloc{kind:MirAllocKind::Enum{..},elems,..}=i {
                            for v in elems{
                                if f.types[v.index()]==MirTy::MaybeObj && checked_numbers.contains(v){
                                    f.types[v.index()]=MirTy::I64;
                                }
                            }
                        }
                        let count=payloads.construct(i,rest,&mut f.types,out,&uses,&self.startup.registry)?;
                        body=&rest[count..];
                        continue;
                    }
                    Unary{op:MirUnaryOp::Not,src,dest} if payloads.contains(src)=>{
                        payloads.test(*src,*dest,b.term.as_ref()?,&preds)?;
                        out.push(i.clone());
                    }
                    Cast{kind:MirCastKind::Word,src,dest,to:MirTy::HeapRef} if payloads.contains(src)=>{
                        payloads.alias(*src,*dest,b.id,&uses)?;
                    }
                    Cow{src,dest,unique:false,field:None} if payloads.contains(src)=>{
                        let [GcBarrier{dest:v,object,kind:MirGcKind::Safepoint},tail @ ..]=rest else{return None;};
                        if object!=dest || uses[dest.index()]!=1 || uses[src.index()]!=1 || uses[v.index()]!=1 {return None;}
                        payloads.alias(*src,*v,b.id,&uses)?;
                        body=tail;
                        continue;
                    }
                    MatchPayload{scrutinee,dest,index} if payloads.variant(*scrutinee)
                        && !matches!(b.term,Some(Terminator::JumpIfMatch{..}))=>{
                        if f.types[dest.index()]!=MirTy::I64{return None}
                        let fields=payloads.variant_words(*scrutinee)?;
                        out.push(cleanup::copy(*dest,*fields.get(*index as usize+1)?));
                    }
                    MatchPayload{scrutinee,..} if payloads.contains(scrutinee)=>{
                        let mut texts=Vec::new();payloads.match_fields(body,b.term.as_mut()?,&mut f.types,out,&mut texts)?;for text in texts {borrowed.insert(text);slices.insert(text);projections.insert(text);}
                        break;
                    }
                    ProductLoad{object,slot,dest} if payloads.contains(object)=>{
                        let (v,text)=payloads.project(*object,*slot as usize,f.types[dest.index()])?;
                        if text {borrowed.insert(*dest);slices.insert(*dest);projections.insert(*dest);}
                        out.push(cleanup::copy(*dest,v));
                    }
                    Cast{kind:MirCastKind::Word,src,to:MirTy::NicheOpt|MirTy::I64,dest}
                        if shape.is_some() && payloads.contains(src) && uses[dest.index()]==1=>{
                        out.push(i.clone());
                    }
                    HostInvoke { dest, args, .. }
                        if launch == Some(*dest) && host(i, "process_spawn") =>
                    {
                        let [program, argv, env, removed, dir, flags] = args.as_slice() else {
                            return None;
                        };
                        if !borrowed.contains(program)
                            || !borrowed.contains(dir)
                            || ![argv, env, removed].iter().all(|v| arrays.contains(v))
                            || f.types[flags.index()] != MirTy::I64
                            || !owned.is_empty()
                        {
                            return None;
                        }
                        self.children = true;
                        out.push(direct(*dest, "rf_child_start", args));
                    }
                    Cast { dest, src, .. } if processes.handles.contains(dest) => {
                        f.types[dest.index()] = MirTy::I64;
                        out.push(cleanup::copy(*dest, *src));
                    }
                    Call{target,dest,dest_hi:None,args,dest_more}
                        if self.startup.allow_blocks && self.checked_index && self.sync_output
                        // The view is opened at entry but only marked when the
                        // constructor executes. A backedge could reuse a live slot.
                        && !backedges.iter().any(|edge|edge.contains(&bid))
                        && args.is_empty() && dest_more.is_empty()
                        && let Some(reset)=blocks::factory(self,bodies,*target)=>{
                        self.blocks=true;
                        let slot=views.slot(&mut f.types);
                        f.types[dest.index()]=MirTy::I64;
                        out.push(direct(*dest,"rf_mark_blocks",&[slot]));
                        owners.insert(*dest,(reset,uses[dest.index()]));
                    }
                    KeepAlive{value,dest} if owners.contains_key(value)=>{
                        let (_,n)=owners.get_mut(value)?;
                        *n=n.checked_sub(1)?;
                        if uses[dest.index()]!=0 || !rest.is_empty() || !matches!(b.term,Some(Terminator::Return{..})){return None}
                        out.push(direct(fresh(&mut f.types),"coil_bootstrap_rf_clear_blocks",&[*value]));
                    }
                    Call{target,dest,dest_hi:None,args,dest_more}
                        if let [owner]=args.as_slice()
                        && let Some((reset,n))=owners.get_mut(owner) && *target==*reset && dest_more.is_empty()=>{
                        *n=n.checked_sub(1)?;
                        if uses[dest.index()]!=0{return None}
                        out.push(direct(*dest,"coil_bootstrap_rf_clear_blocks",&[*owner]));
                    }
                    KeepAlive{value,dest} if allocation.is_some() && *value==f.params[0] && uses[dest.index()]==0=>{}
                    Cow{src,unique:true,field:Some(0),..} if allocation.is_some() && *src==f.params[0]=>{
                        let ptr=allocation?;
                        let z=constant(&mut f.types,out,0);
                        out.push(direct(fresh(&mut f.types),"coil_bootstrap_rf_append",&[*src,*src,ptr,z]));
                        out.push(direct(fresh(&mut f.types),"rf_commit_block",&[ptr]));
                        break;
                    }
                    KeepAlive { value, .. } if processes.handles.contains(value) => {}
                    Call {
                        dest,
                        dest_hi: Some(hi),
                        ..
                    } if processes.waits.contains_key(dest) => {
                        let handle = processes.waits.remove(dest)?;
                        let raw = result::scalar_success(
                            *dest,
                            *hi,
                            rest,
                            b.term.as_ref()?,
                            &preds,
                            &uses,
                            bid,
                            &mut f.types,
                            &mut process_returns,
                            &mut scalar_success,
                        )?;
                        out.push(direct(raw, "rf_child_wait", &[handle]));
                        out.push(direct(*hi, "rf_child_failed", &[raw]));
                    }
                    HostInvoke { dest, dest_hi: None, layout: 2, args, .. }
                        if host(i, "from_bytes") && self.sync_output && self.checked_index
                            && uses[dest.index()] == 1 =>
                    {
                        let [data] = args.as_slice() else { return None };
                        let [Call { dest: opt, target, args: input, dest_hi: None, dest_more },
                            Unary { dest: test, op: MirUnaryOp::Not, src }] = rest else { return None };
                        let Some(Terminator::Br { cond, taken, not_taken }) = b.term else { return None };
                        if !dest_more.is_empty() || input.as_slice() != [*dest] || src != opt
                            || cond != *test || uses[opt.index()] != 2 || taken == not_taken
                            || preds[not_taken.index()] != 1 || not_taken.index() <= bid {
                            return None;
                        }
                        result::projects_ok(bodies, *target)?;
                        let (ptr,len) = byte_range(*data,&packed,&bytes,&mut f.types,out)?;
                        self.process_text = true;
                        self.files = true;
                        f.types[opt.index()] = MirTy::I64;
                        out.push(direct(*opt, "coil_bootstrap_rf_from_bytes", &[ptr, len]));
                        let invalid = constant(&mut f.types, out, 1);
                        out.push(Cmp { dest: *test, op: MirCmpOp::Eq, ty: MirTy::I64,
                            lhs: *opt, rhs: invalid });
                        ok_texts.insert(not_taken, *opt);
                        break;
                    }
                    HostInvoke {
                        dest,
                        dest_hi: None,
                        layout: 2,
                        args,
                        ..
                    } if host(i, "from_bytes")
                        && (niche_result || shape.is_some_and(|s|matches!(s.form,structured::Form::Text|structured::Form::Integer))
                            || helper && shape.is_none() && f.ret_ty==Some(MirTy::HeapRef)
                                && f.ret_hi_ty.is_none() && self.checked_index)
                        && self.sync_output
                        && uses[dest.index()] == 2 =>
                    {
                        let [data] = args.as_slice() else { return None };
                        let ok = channel::success(rest, b.term.as_ref()?, *dest, &preds)?;
                        let Some(Terminator::Br { taken, .. }) = b.term else {
                            return None;
                        };
                        let plain = direct_returns.get(&ok)!=Some(dest) && self.checked_index
                            || !niche_result && shape.is_none_or(|s|s.form==structured::Form::Integer);
                        if (!plain && direct_returns.get(&ok) != Some(dest))
                            || (plain && (ok.index()<=bid || !owned.is_empty()))
                            || preds[taken.index()] != 1
                            || taken.index() <= bid
                        {
                            return None;
                        }
                        if plain {
                            // The success projection moves into a watched
                            // string slot. On invalid UTF-8 the ordinary
                            // source fallback still executes.
                            ok_texts.insert(ok,*dest);
                        } else if niche_result {
                            invalid_blocks.insert(taken);
                            converted.insert(*dest);
                        }else{
                            // The success successor is an empty direct return.
                            // Invalid UTF-8 has already freed the temporary copy.
                            payloads.converted.insert(*dest);
                        }
                        let (ptr,len) = byte_range(*data,&packed,&bytes,&mut f.types,out)?;
                        self.process_text = true;
                        self.files = true;
                        f.types[dest.index()] = MirTy::I64;
                        out.push(direct(
                            *dest,
                            "coil_bootstrap_rf_from_bytes",
                            &[ptr,len],
                        ));
                    }
                    Cast { dest, src, kind: MirCastKind::Word, to: MirTy::NicheRes }
                        if niche_result && self.checked_index && (borrowed.contains(src) || owned.contains(src))
                            && rest.is_empty() && uses[dest.index()] == 1
                            && matches!(&b.term,Some(Terminator::Return{lo:Some(v),..}) if v==dest) =>
                    {
                        // Result payloads must be independent of the closing frame
                        // and aligned even when the incoming text was a literal.
                        let transfer = owned.remove(src);
                        if !owned.is_empty() || !protected.is_empty() { return None; }
                        text_returns.insert(*dest);
                        f.types[dest.index()] = MirTy::I64;
                        if transfer {
                            if uses[src.index()]!=1{return None}
                            out.push(cleanup::copy(*dest,*src));
                        } else {
                            clone_text(&mut f.types, out, *src, *dest);
                        }
                    }
                    Cast {
                        dest,
                        src,
                        kind: MirCastKind::Word,
                        to: MirTy::NicheRes,
                    } if niche_result && self.checked_index && objects.contains_key(src)
                        && (rest.is_empty() || matches!(rest,[KeepAlive{value,..}] if owners.contains_key(value)))
                        && uses[dest.index()] == 1
                        && matches!(&b.term,Some(Terminator::Return{lo:Some(v),hi:None,more}) if v==dest && more.is_empty()) =>
                    {
                        let position=f.params.iter().position(|v|v==src)?;
                        let Kind::Record(key)=params[position] else{return None};
                        let (layout,left)=objects.get_mut(src)?;
                        if *layout!=key || !self.shapes.get(&key)?.iter().all(|field|matches!(field,managed::Field::Number(_))) {return None}
                        *left=left.checked_sub(1)?;
                        identities.insert(*dest,position);
                        ok_returns.insert(*dest);
                        f.types[dest.index()]=MirTy::I64;
                        out.push(Const{dest:*dest,c:MirConst::I64(0)});
                    }
                    Cast {dest,src,kind:MirCastKind::Word,to:MirTy::NicheRes}
                    if niche_result
                        && arrays.contains(src)
                        && rest.is_empty()
                        && uses[dest.index()] == 1
                        && matches!(&b.term,Some(Terminator::Return{lo:Some(v),..}) if v==dest) =>
                    {
                        ok_returns.insert(*dest);
                        origins.define(*dest, [*src]);
                        f.types[dest.index()] = MirTy::I64;
                        out.push(cleanup::copy(*dest, *src));
                    }
                    Bin {
                        dest,
                        op: MirBinOp::BitOr,
                        ty: MirTy::NicheRes,
                        lhs,
                        rhs,
                    } if niche_result
                        && constants.get(rhs) == Some(&1)
                        // Preserve the trailing native owner release. Its own
                        // lowering verifies a terminal, unused keep.
                        && (rest.is_empty() || matches!(rest,[KeepAlive{value,..}] if owners.contains_key(value)))
                        && uses[dest.index()] == 1
                        && matches!(&b.term,Some(Terminator::Return{lo:Some(v),..}) if v==dest) =>
                    {
                        // Only owning, aligned allocations can carry the error tag.
                        let text = if owned.remove(lhs) && uses[lhs.index()] == 1 {
                            *lhs
                        } else if borrowed.contains(lhs) {
                            let zero = constant(&mut f.types, out, 0);
                            let end = constant(&mut f.types, out, i64::MAX);
                            let tmp = fresh(&mut f.types);
                            out.push(direct(tmp, "coil_bootstrap_rf_slice", &[*lhs, zero, end]));
                            let ptr = fresh(&mut f.types);
                            out.push(direct(ptr, "rf_require", &[tmp]));
                            ptr
                        } else {
                            return None;
                        };
                        err_returns.insert(*dest);
                        f.types[dest.index()] = MirTy::I64;
                        out.push(Bin {
                            dest: *dest,
                            op: MirBinOp::BitOr,
                            ty: MirTy::I64,
                            lhs: text,
                            rhs: *rhs,
                        });
                    }
                    HostInvoke{dest,dest_hi:None,layout:0,args,..}
                        if self.linux_gnu_x64 && self.sync_output && host(i,"task_sleep")
                        && matches!(args.as_slice(),[ms] if f.types[ms.index()]==MirTy::I64)
                        && f.types[dest.index()]==MirTy::I64 && uses[dest.index()]==0 =>{
                        self.wall_time=true;
                        out.push(direct(*dest,"rf_sleep_ms",args));
                    }
                    HostInvoke{dest,dest_hi:None,layout:0,args,..}
                        if self.linux_gnu_x64 && self.sync_output && host(i,"tty_is_tty")
                        && matches!(args.as_slice(),[stream] if streams.contains(stream))
                        && f.types[dest.index()]==MirTy::Bool =>{
                        out.push(direct(*dest,"rf_is_tty",args));
                    }
                    HostInvoke{dest,dest_hi:None,layout:0,args,..}
                        if self.linux_gnu_x64 && (host(i,"clock_wall_nanos") || host(i,"clock_mono_nanos")) && args.is_empty()
                        && f.types[dest.index()]==MirTy::I64 =>{
                        self.wall_time=true;
                        let zero=constant(&mut f.types,out,0);
                        let clock=if host(i,"clock_mono_nanos") {"rf_mono_nanos"} else {"rf_wall_nanos"};
                        out.push(direct_with_word(*dest,clock,&[],zero));
                    }
                    HostInvoke{dest,dest_hi:None,layout:2,args,..} if host(i,"fs_list_dir")=>{
                        let [path]=args.as_slice() else{return None};
                        let Some(Terminator::Br{cond,taken,not_taken})=b.term else{return None};
                        if !self.linux_gnu_x64 || !self.checked_index || !self.sync_output || !owned.is_empty()
                            || !borrowed.contains(path) || taken==not_taken
                            || preds[not_taken.index()]!=1 || not_taken.index()<=bid {return None}
                        let id=if let [Call{dest:id,target,args:params,dest_hi:None,dest_more}, Unary{dest:test,op:MirUnaryOp::Not,src}]=rest {
                            if !dest_more.is_empty() || params.as_slice()!=[*dest] || src!=id || *test!=cond || uses[dest.index()]!=1 || uses[id.index()]!=2{return None}
                            result::projects_ok(bodies,*target)?;
                            id
                        }else{
                            channel::success(rest,b.term.as_ref()?,*dest,&preds)?;
                            if uses[dest.index()]==3 && preds[taken.index()]==1 && taken.index()>bid {
                                directory_errors.insert(taken,*dest);
                            }else if uses[dest.index()]!=2{return None}
                            dest
                        };
                        self.process_text=true;
                        self.directory=true;
                        let slot=views.slot(&mut f.types);
                        let watch=views.watch_slot(&mut f.types);
                        f.types[id.index()]=MirTy::I64;
                        out.push(direct(*id,"coil_bootstrap_rf_directory",&[*path,slot,watch]));
                        let zero=constant(&mut f.types,out,0);
                        out.push(Cmp{dest:cond,op:MirCmpOp::Lt,ty:MirTy::I64,lhs:*id,rhs:zero});
                        ok_views.insert(not_taken,*id);
                        break;
                    }
                    HostInvoke {dest,dest_hi:None,layout:1,args,..}
                        if path_status(i, self.linux_gnu_x64).is_some() => {
                        let (arity, symbol) = path_status(i, self.linux_gnu_x64)?;
                        // These operations borrow their paths. Only a discarded
                        // result or an immediate status test can omit IoError.
                        if !self.checked_index || matches!(self.abi, crate::CAbi::Win64)
                            || args.len()!=arity || (uses[dest.index()]!=0 &&
                                !(uses[dest.index()]==1 &&
                                  matches!((rest,&b.term),
                                    ([Unary{dest:test,src,op:MirUnaryOp::Not}],Some(Terminator::Br{cond,..}))
                                    if src==dest && test==cond))) {return None;}
                        self.metadata=true;
                        f.types[dest.index()]=MirTy::Bool;
                        out.push(direct(*dest,symbol,args));
                        for v in args {
                            if owned.remove(v) {
                                out.push(direct(fresh(&mut f.types),"coil_bootstrap_rf_drop",&[*v]));
                            } else if !borrowed.contains(v) {return None;}
                        }
                    }
                    HostInvoke {
                        dest,
                        dest_hi: None,
                        layout: 1,
                        args,
                        ..
                    } if host(i, "fs_create_dir_all") => {
                        let [path] = args.as_slice() else { return None };
                        let [
                            Unary {
                                dest: test,
                                src,
                                op: MirUnaryOp::Not,
                            },
                        ] = rest
                        else {
                            return None;
                        };
                        if matches!(self.abi, crate::CAbi::Win64)
                            || !self.checked_index
                            || !borrowed.contains(path)
                            || uses[dest.index()] != 1
                            || src != dest
                            || !matches!(b.term,Some(Terminator::Br{cond,..}) if cond==*test)
                        {
                            return None;
                        }
                        self.mkdir = true;
                        f.types[dest.index()] = MirTy::Bool;
                        out.push(direct(*dest, "coil_bootstrap_rf_mkdir_all", args));
                    }
                    HostInvoke {
                        dest,
                        dest_hi: Some(tag),
                        layout: 3,
                        args,
                        ..
                    } if ["fs_exists", "fs_is_file", "fs_is_dir", "fs_is_symlink"]
                        .iter()
                        .any(|name| host(i, name)) =>
                    {
                        // Only the bool success edge can observe the payload.
                        // Do not fabricate an IoError for a typed error match.
                        let [path] = args.as_slice() else { return None };
                        let mode = ["fs_exists", "fs_is_file", "fs_is_dir", "fs_is_symlink"]
                            .iter().position(|name| host(i, name))?;
                        if matches!(self.abi,crate::CAbi::Win64)||!self.checked_index||!borrowed.contains(path)
                            ||uses[tag.index()]!=1||uses[dest.index()]!=1{return None;}
                        let mode=constant(&mut f.types,out,mode as i64);
                        self.metadata=true;
                        out.push(direct(*dest,"rf_metadata",&[*path,mode]));
                        out.push(direct(*tag,"rf_metadata_error",&[*dest]));
                        if let [Call{target,args:input,dest:v,dest_hi:Some(present),dest_more},tail @ ..]=rest{
                            if input.as_slice()!=[*dest,*tag]||!dest_more.is_empty()
                                || f.types[v.index()]!=MirTy::Bool || f.types[present.index()]!=MirTy::I64{return None;}
                            result::projects_bool(bodies,*target)?;
                            let one=constant(&mut f.types,out,1);
                            out.push(Cmp{dest:*v,op:MirCmpOp::Eq,ty:MirTy::I64,lhs:*dest,rhs:one});
                            out.push(Bin{dest:*present,op:MirBinOp::Xor,ty:MirTy::I64,lhs:*tag,rhs:one});
                            body=tail;
                            continue;
                        }
                        let [
                            Const {
                                dest: zero,
                                c: MirConst::I64(0),
                            },
                            Cmp {
                                dest: test,
                                op: MirCmpOp::Eq,
                                ty: MirTy::I64,
                                lhs,
                                rhs,
                            },
                        ] = rest
                        else {
                            return None;
                        };
                        let Some(Terminator::Br {
                            cond,
                            taken,
                            not_taken,
                        }) = &b.term
                        else {
                            return None;
                        };
                        if (lhs,rhs,cond)!=(tag,zero,test)||taken==not_taken||taken.index()<=bid||preds[taken.index()]!=1{return None;}
                        ok_flags.insert(*taken, *dest);
                    }
                    HostInvoke { dest, args, .. } if slicing && host(i, "string_slice_bytes") => {
                        if !slice_ok.values().any(|v| v == dest)
                            || args.len() != 3
                            || !borrowed.contains(&args[0])
                        {
                            return None;
                        }
                        let tmp = fresh(&mut f.types);
                        out.push(direct(tmp, "coil_bootstrap_rf_slice", args));
                        out.push(direct(*dest, "rf_require", &[tmp]));
                    }
                    HostInvoke {
                        dest,
                        dest_hi: None,
                        layout: 2,
                        args,
                        ..
                    } if host(i, "env_args")
                        || host(i, "thread_join")
                        || (self.linux_gnu_x64 && host(i, "fs_realpath"))
                        || host(i, "env_cwd")
                        || host(i, "env_var")
                        || (niche_result && host(i, "string_slice_bytes")) =>
                    {
                        let join = host(i, "thread_join");
                        f.types[dest.index()] = MirTy::I64;
                        let [
                            Const {
                                dest: one,
                                c: MirConst::I64(1),
                            },
                            Bin {
                                dest: bit,
                                op: MirBinOp::BitAnd,
                                lhs,
                                rhs,
                                ..
                            },
                            Const {
                                dest: zero,
                                c: MirConst::I64(0),
                            },
                            Cmp {
                                dest: test,
                                op: MirCmpOp::Ne,
                                lhs: x,
                                rhs: y,
                                ..
                            },
                        ] = rest
                        else {
                            return None;
                        };
                        let Terminator::Br {
                            cond, not_taken, ..
                        } = b.term.as_ref()?
                        else {
                            return None;
                        };
                        if uses[dest.index()] != 2
                            || (lhs, rhs, x, y, cond) != (dest, one, bit, zero, test)
                            || preds[not_taken.index()] != 1
                        {
                            return None;
                        }
                        if !join && !host(i, "env_args") {
                            // The host error is opaque here. Exactly two uses permit
                            // the tag test and a success payload only. A caller
                            // inspecting the error must use a richer ABI.
                            let Terminator::Br { taken, .. } = b.term.as_ref()? else {
                                return None;
                            };
                            if !self.checked_index || taken == not_taken || not_taken.index() <= bid
                            {
                                return None;
                            }
                            if host(i, "string_slice_bytes") {
                                let [text, start, end] = args.as_slice() else {
                                    return None;
                                };
                                if !borrowed.contains(text)
                                    || f.types[start.index()] != MirTy::I64
                                    || f.types[end.index()] != MirTy::I64
                                {
                                    return None;
                                }
                                let tmp = fresh(&mut f.types);
                                out.push(direct(tmp, "coil_bootstrap_rf_slice", args));
                                out.push(direct(*dest, "rf_require", &[tmp]));
                            } else {
                                let (symbol, key) = match args.as_slice() {
                                    [path] if host(i, "fs_realpath") && borrowed.contains(path) => {
                                        self.metadata = true;
                                        ("rf_realpath", *path)
                                    }
                                    [] if host(i, "env_cwd") => {
                                        ("rf_cwd", constant(&mut f.types, out, 0))
                                    }
                                    [key] if host(i, "env_var") && borrowed.contains(key) => {
                                        ("rf_var", *key)
                                    }
                                    _ => return None,
                                };
                                self.process_text = true;
                                out.push(direct(*dest, symbol, &[key]));
                            }
                            if niche_result && direct_returns.get(not_taken) == Some(dest) {
                                text_returns.insert(*dest);
                            } else {
                                ok_texts.insert(*not_taken, *dest);
                            }
                            body = rest;
                            continue;
                        }
                        successes.insert(*not_taken, (*dest, join));
                        if join {
                            let mut wait = i.clone();
                            if let HostInvoke { dest_hi, .. } = &mut wait {
                                *dest_hi = Some(fresh(&mut f.types));
                            }
                            out.push(wait);
                        } else if args.is_empty() {
                            out.push(Const {
                                dest: *dest,
                                c: MirConst::I64(0),
                            });
                        } else {
                            return None;
                        }
                    }
                    Const {
                        dest,
                        c: MirConst::I64(n),
                    } => {
                        constants.insert(*dest, *n);
                        out.push(i.clone());
                    }
                    Alloc {dest,kind:MirAllocKind::Enum{tag},elems,kinds:0}
                        if elems.is_empty() && self.checked_index
                        && let [GcBarrier{object,dest:v,kind:MirGcKind::Safepoint},
                            Call{args,..},..]=rest && object==dest && args.contains(v)
                        && uses[dest.index()]==1 && uses[v.index()]==1 => {
                        variants.insert(*v,*tag);
                        out.push(Const{dest:*v,c:MirConst::I64(i64::from(*tag))});
                        body=&rest[1..];
                        continue;
                    }
                    Alloc {
                        dest,
                        kind: MirAllocKind::Array,
                        elems,
                        kinds,
                    } if elems.is_empty() => {
                        let [
                            GcBarrier {
                                object, dest: v, ..
                            },
                            tail @ ..,
                        ] = rest
                        else {
                            return None;
                        };
                        if dest != object || uses[dest.index()] != 1 {return None;}
                        if (*kinds == common::PackedKinds::from(common::WORD_BYTE)
                            || *kinds == common::PackedKinds::from(common::WORD_SCALAR))
                            && row_inputs.contains(v) && self.checked_index {
                            let slot=views.slot(&mut f.types);
                            let zero=constant(&mut f.types,out,0);
                            out.push(direct(*v,"rf_copy_view",&[slot,zero]));
                            if *kinds == common::PackedKinds::from(common::WORD_BYTE) {
                                packed.insert(*v);
                            } else {
                                scalars.insert(*v);
                            }
                            body=tail;
                            continue;
                        }
                        if *kinds == common::PackedKinds::from(common::WORD_POINTER) {
                            if row_inputs.contains(v) && self.checked_index {
                                let slot=views.slot(&mut f.types);
                                let zero=constant(&mut f.types,out,0);
                                out.push(direct(*v,"rf_copy_view",&[slot,zero]));
                                arrays.insert(*v);
                                body=tail;
                                continue;
                            }
                            empty_rows.insert(*v);
                        }
                        if uses[v.index()]!=1{return None}
                        empty.insert(*v);
                        body = tail;
                        continue;
                    }
                    Alloc {
                        kind: MirAllocKind::Object { type_id, .. }, elems, ..
                    } if self.checked_index && b.id == f.entry && preds[bid] == 0
                        && !common::is_record_type_id(*type_id) && elems.is_empty()
                        && !self.startup.registry.has_drop(*type_id) && !objects.is_empty() =>
                    {
                        let frame = managed::NestedFrame {
                            uses: &uses, objects: &mut objects, packed: &packed,
                            constants: &constants, params: &f.params,
                        };
                        let (parent, shape) = managed::nested(frame, i, rest, &mut f.types, out)?;
                        let count = shape.len();
                        // Inline frames have no constructor label. Keep keys disjoint
                        // from every real entry and previously reserved frame.
                        let key = (0..=u32::MAX).rev().find(|k| {
                            !self.shapes.contains_key(k) && !bodies.iter().any(|b| b.entry == Some(Label(*k)))
                        })?;
                        self.shapes.insert(key, shape);
                        // nested() consumed each fresh child exactly once. Only
                        // this stack frame can lend the new parent's places.
                        exclusive.insert(parent);
                        objects.insert(parent, (key, uses[parent.index()].checked_sub(count)?));
                        body = &rest[count + 1..];
                        continue;
                    }
                    Alloc {
                        dest,
                        kind: MirAllocKind::Object { type_id, nfields },
                        elems,
                        ..
                    } if common::is_record_type_id(*type_id) && elems.is_empty() => {
                        let [
                            GcBarrier {
                                object, dest: v, ..
                            },
                            tail @ ..,
                        ] = rest
                        else {
                            return None;
                        };
                        let n = *nfields as usize;
                        if dest != object || uses[dest.index()] != 1 || uses[v.index()] != n + 1 {
                            return None;
                        }
                        let stores = tail.get(..n)?;
                        for (k, i) in stores.iter().enumerate() {
                            if !matches!(i,HeapFieldStore{object,index,owned:None,dest,..} if object==v && *index as usize==k && uses[dest.index()]==0)
                            {
                                return None;
                            }
                        }
                        records.insert(*v, stores.to_vec());
                        body = &tail[n..];
                        continue;
                    }
                    HeapFieldStore{object,value,index,dest,scalar,owned:None} if loans.contains(object)=>{
                        if uses[dest.index()]!=0 || (*scalar && f.types[value.index()]!=MirTy::I64){return None}
                        loans.store(*object,*index as usize,*value,*scalar,
                            old.iter().any(|i|matches!(i,String{dest,..} if dest==value)),
                            arrays.contains(value) && !record_rows.contains_key(value))?;
                    }
                    Alloc{dest,kind:MirAllocKind::Array,elems,kinds:2}
                        if elems.len()==1 && loans.contains(&elems[0])=>{
                        let [GcBarrier{object,dest:v,kind:MirGcKind::Safepoint},tail @ ..]=rest else{return None};
                        if object!=dest || uses[dest.index()]!=1 || uses[v.index()]!=1{return None}
                        loans.child(elems[0],*v)?;
                        body=tail;
                        continue;
                    }
                    // Literal text and integer vectors both own just the
                    // backing. Text must come from static storage and is
                    // transferred directly into the caller's result view.
                    Alloc{dest,kind:MirAllocKind::Array,elems,kinds}
                        if self.checked_index && (
                            (*kinds==1 && elems.len()>1
                             && elems.iter().all(|v|constants.contains_key(v) && f.types[v.index()]==MirTy::I64))
                            || (*kinds==2 && helper && !elems.is_empty()
                                && elems.iter().all(|v| old.iter().any(|i|matches!(i,String{dest,..} if dest==v)))
                                && matches!(rest,[GcBarrier{dest:a,..}]
                                    if matches!(&b.term,Some(Terminator::Return{lo:Some(v),hi:None,more}) if v==a && more.is_empty()))))=>{
                        let [GcBarrier{object,dest:a,kind:MirGcKind::Safepoint},tail @ ..]=rest else{return None};
                        if object!=dest || uses[dest.index()]!=1 || !owned.is_empty(){return None;}
                        let slot=views.slot(&mut f.types);
                        let zero=constant(&mut f.types,out,0);
                        let mut view=zero;
                        for value in elems {
                            let next=fresh(&mut f.types);
                            out.push(direct(next,"coil_bootstrap_rf_append",&[slot,view,*value,zero]));
                            view=next;
                        }
                        out.push(cleanup::copy(*a,view));
                        if *kinds==1 {scalars.insert(*a);}else{arrays.insert(*a);}
                        body=tail;
                        continue;
                    }
                    // An exclusive one-element FFI out vector is a stack
                    // cell for this frame. Its only consumers are matching
                    // pointer arguments and checked length/index reads.
                    Alloc {
                        dest,
                        kind: MirAllocKind::Array,
                        elems,
                        kinds,
                    } if matches!(kinds, 1 | 3) => {
                        let [init] = elems.as_slice() else {
                            return None;
                        };
                        let [
                            GcBarrier {
                                object, dest: a, ..
                            },
                            tail @ ..,
                        ] = rest
                        else {
                            return None;
                        };
                        if object != dest
                            || uses[dest.index()] != 1
                            || uses[a.index()] != 2
                            // A one-word in/out cell can start with a live
                            // integer. Keep byte cells zero-initialized.
                            || !(constants.get(init) == Some(&0)
                                || (*kinds == 1 && f.types[init.index()] == MirTy::I64))
                        {
                            return None;
                        }
                        let width = if *kinds == 1 { 0 } else { 1 };
                        // A fresh exclusive cell can flow directly to the
                        // native call when destprop removes the initial Cow.
                        if matches!(tail.iter().find(|i| !matches!(i, LoadStatic { .. } | Const { .. })),
                            Some(ExternCall { args, .. }) if args.get(3..)?.contains(a))
                        {
                            cells.insert(*a, width);
                            out.push(direct(*a, "rf_out_cell", &[*init]));
                        } else {
                            pending.insert(*a, (*init, width));
                        }
                        body = tail;
                        continue;
                    }
                    // A string byte view is borrowed. Materialize independent
                    // backing for a value argument that needs a writable Vec.
                    // A borrowed byte slice copied into an immediately
                    // exclusive value needs one detached view, not an alias
                    // of the caller's file or text storage.
                    // An unused element pin still checks the subscript. The
                    // following read pins the backing before any replacement.
                    CowIndex{array,index,dest} if row_algorithm && arrays.contains(array)=>{
                        let [GcBarrier{object,dest:v,kind:MirGcKind::Safepoint},tail @ ..]=rest else{return None};
                        if object!=dest || uses[dest.index()]!=1 || uses[v.index()]!=0 {return None}
                        let loc=f.op_locs.get(dest).or_else(||f.value_locs.get(dest)).and_then(|l|self.startup.debug.location(*l));
                        let msg=constant(&mut f.types,out,Self::index_message(&mut self.values,&f.name,loc.as_deref())?);
                        out.push(direct(*v,"rf_view_word",&[*array,*index,msg]));
                        body=tail;
                        continue;
                    }
                    Cow{src,dest,field:None,..} if row_algorithm && borrowed.contains(src)=>{
                        let [GcBarrier{object,dest:v,kind:MirGcKind::Safepoint},tail @ ..]=rest else{return None};
                        if dest!=object || uses[dest.index()]!=1{return None}
                        borrowed.insert(*v);
                        if copyable_text.contains(src){copyable_text.insert(*v);}
                        if slices.contains(src){slices.insert(*v);}
                        out.push(cleanup::copy(*v,*src));
                        body=tail;
                        continue;
                    }
                    Cow { src, dest, unique:false, field:None }
                        if self.checked_index && bytes.contains_key(src) => {
                        let [GcBarrier{object,dest:copy,..},
                            Cow{src:input,dest:raw,unique:true,field:None},
                            GcBarrier{object:owner,dest:v,..},tail @ ..]=rest else{return None};
                        if object!=dest || input!=copy || owner!=raw || !owned.is_empty()
                            || [dest,copy,raw].iter().any(|id|uses[id.index()]!=1){return None;}
                        let slot=views.slot(&mut f.types);
                        out.push(direct(*v,"coil_bootstrap_rf_copy_bytes",&[slot,*src,bytes[src]]));
                        packed.insert(*v);
                        body=tail;
                        continue;
                    }
                    Cow { src, dest, unique: true, field: None }
                        if self.checked_index && bytes.contains_key(src)
                            && matches!(rest, [GcBarrier { .. }, Call { .. }, ..]) =>
                    {
                        let [GcBarrier { object, dest: v, .. }, Call { args, .. }, ..] = rest
                        else { return None };
                        if object != dest || uses[dest.index()] != 1 || uses[v.index()] != 1
                            || !args.contains(v) || !owned.is_empty() {
                            return None;
                        }
                        let slot = views.slot(&mut f.types);
                        out.push(direct(*v, "coil_bootstrap_rf_copy_bytes", &[slot, *src, bytes[src]]));
                        packed.insert(*v);
                        body = &rest[1..];
                        continue;
                    }
                    // A nonexclusive copy pins the backing. Append forks any
                    // initialized tail, and no mutable FFI borrow is inferred.
                    Cow { src, dest, unique: false, field: None } if packed.contains(src) || scalars.contains(src) => {
                        let [GcBarrier { object, dest: v, .. }, tail @ ..] = rest else { return None };
                        if object != dest || uses[dest.index()] != 1 { return None; }
                        let slot = views.slot(&mut f.types);
                        out.push(direct(*v, "rf_copy_view", &[slot, *src]));
                        if packed.contains(src) {packed.insert(*v);} else {scalars.insert(*v);}
                        body = tail;
                        continue;
                    }
                    Cow { src, dest, unique: true, field: None }
                        if packed.contains(src) && !fresh_packed.contains(src)
                            && matches!(rest, [GcBarrier { .. }, next, ..] if !matches!(next, ClearWord { .. })) =>
                    {
                        let [GcBarrier { object, dest: v, .. }, tail @ ..] = rest else { return None };
                        if object != dest || uses[dest.index()] != 1 || !owned.is_empty() { return None; }
                        let slot = views.slot(&mut f.types);
                        let ptr = fresh(&mut f.types);
                        let len = fresh(&mut f.types);
                        out.push(direct(ptr, "rf_items", &[*src]));
                        out.push(direct(len, "rf_view_length", &[*src]));
                        out.push(direct(*v, "coil_bootstrap_rf_copy_bytes", &[slot, ptr, len]));
                        packed.insert(*v);
                        body = tail;
                        continue;
                    }
                    Cow {
                        src,
                        dest,
                        field: None,
                        unique: write,
                    } if arrays.contains(src) => {
                        let [
                            GcBarrier {
                                object, dest: v, ..
                            },
                            tail @ ..,
                        ] = rest
                        else {
                            return None;
                        };
                        if dest != object || uses[dest.index()] != 1 {
                            return None;
                        }
                        arrays.insert(*v);
                        local.edges.push((*src, *v));
                        if local.merged.contains(src) { local.merged.insert(*v); }
                        origins.define(*v, [*src]);
                        if row_algorithm && local.managed.contains(src) {local.managed.insert(*v);}
                        if *write {
                            unique.insert(*v);
                        }
                        let slot = views.slot(&mut f.types);
                        out.push(direct(*v, "rf_copy_view", &[slot, *src]));
                        body = tail;
                        continue;
                    }
                    // Count lifetime markers even when a later phi first
                    // identifies the empty predecessor as a pair vector.
                    KeepAlive {dest,value} | ClearWord {dest,value} if arrays.contains(value) => {
                        if uses[dest.index()] != 0 {return None}
                        pair_rows.read(*value);
                    }
                    ClearWord { dest, value }
                        if borrowed.contains(value) || copied_images.remove(value) =>
                    {
                        if uses[dest.index()] != 0 {
                            return None;
                        }
                    }
                    HostInvoke {
                        dest,
                        args,
                        dest_hi: None,
                        ..
                    } if host(i, "string_keep") && args.len() == 1 && owned.contains(&args[0]) => {
                        if !matches!(rest.first(),Some(ArrayPush{value,..}) if value==dest)
                            || uses[dest.index()] != 1
                        {
                            return None;
                        }
                        owned.remove(&args[0]);
                        owned.insert(*dest);
                        out.push(Bin {
                            dest: *dest,
                            op: MirBinOp::BitOr,
                            ty: MirTy::I64,
                            lhs: args[0],
                            rhs: args[0],
                        });
                    }
                    HostInvoke {
                        dest,
                        args,
                        dest_hi: None,
                        ..
                    } if host(i, "string_keep")
                        && args.len() == 1
                        && borrowed.contains(&args[0]) =>
                    {
                        borrowed.insert(*dest);
                        out.push(Bin {
                            dest: *dest,
                            op: MirBinOp::BitOr,
                            ty: MirTy::I64,
                            lhs: args[0],
                            rhs: args[0],
                        });
                    }
                    ArrayPush{array,value,dest,owned:None} if record_rows.contains_key(array) && arrays.contains(array)=>{
                        let [GcBarrier{dest:v,object,kind:MirGcKind::Safepoint},tail @ ..]=rest else{return None};
                        let (key,left)=objects.get_mut(value)?;
                        if *object!=*dest || uses[dest.index()]!=1 || uses[value.index()]!=1 || Some(&*key)!=record_rows.get(array)
                            || !owned.is_empty() {return None;}
                        *left=left.checked_sub(1)?;
                        let slot=views.slot(&mut f.types);
                        let word=constant(&mut f.types,out,0);
                        out.push(direct(*v,"coil_bootstrap_rf_append",&[slot,*array,*value,word]));
                        arrays.insert(*v);
                        body=tail;
                        continue;
                    }
                    ArrayPush {
                        array,
                        dest,
                        value,
                        owned: None,
                    } if arrays.contains(array)
                        && (borrowed.contains(value) || owned.contains(value)) =>
                    {
                        let [
                            GcBarrier {
                                object, dest: v, ..
                            },
                            tail @ ..,
                        ] = rest
                        else {
                            return None;
                        };
                        if object != dest || uses[dest.index()] != 1 {
                            return None;
                        }
                        // A read-only loop can carry a watched value to a later
                        // conditional push without an explicit keep. At the push
                        // the new prefix needs its own reference before growth.
                        let copy;
                        let value=if slices.contains(value) || (rebuild && borrowed.contains(value)) {
                            copy=fresh(&mut f.types);
                            clone_text(&mut f.types,out,*value,copy);
                            owned.insert(copy);
                            &copy
                        } else {value};
                        let slot = views.slot(&mut f.types);
                        arrays.insert(*v);
                        local.edges.push((*v, *array));
                        if local.merged.contains(array) { local.merged.insert(*v); }
                        if scratch_rows.contains(array){scratch_rows.insert(*v);}
                        if local.managed.contains(array) || owned.contains(value) {local.managed.insert(*v);}
                        local.writes.insert(*array);
                        let adopt = owned.remove(value);
                        // rf_literal points at immutable program storage. A
                        // prefix can outlive this frame without adopting or
                        // subsequently freeing the literal itself.
                        let stable = adopt || static_text.contains(value);
                        if stable { origins.define(*v, [*array]); } else { borrowed_writes.insert(*array); }
                        independent &= stable;
                        if adopt {
                            local.managed.insert(*array);
                            watch(&mut f.types, out, *value);
                        }
                        if !owned.is_empty() {
                            return None;
                        }
                        let next = fresh(&mut f.types);
                        let unpacked = constant(&mut f.types, out, 0);
                        out.push(direct(
                            next,
                            "coil_bootstrap_rf_append",
                            &[slot, *array, *value, unpacked],
                        ));
                        if adopt {
                            out.push(direct(
                                fresh(&mut f.types),
                                "coil_bootstrap_rf_adopt",
                                &[next, *value],
                            ));
                            out.push(direct(fresh(&mut f.types), "rf_disarm", &[*value]));
                        }
                        out.push(direct(*v, "rf_publish", &[next, *array]));
                        body = tail;
                        continue;
                    }
                    Cow{src,dest,unique:true,field:None} if cells.contains_key(src)=>{
                        let [GcBarrier{object,dest:v,..},ClearWord{value,..},tail @ ..]=rest else{return None};
                        if object!=dest || src!=value || uses[dest.index()]!=1 || !matches!(cells[src],4|8){return None;}
                        let width=cells.remove(src)?;
                        cells.insert(*v,width);
                        out.push(cleanup::copy(*v,*src));
                        body=tail;
                        continue;
                    }
                    Cow {
                        src,
                        dest,
                        unique: true,
                        field: None,
                    } => {
                        let [
                            GcBarrier {
                                object, dest: v, ..
                            },
                            ClearWord { value, .. },
                            tail @ ..,
                        ] = rest
                        else {
                            return None;
                        };
                        // A mutable native word slice borrows only the detached
                        // view. Retain before detaching so snapshots keep their
                        // original backing, including across repeated calls.
                        if scalars.contains(src) && matches!(tail,[LoadStatic{..},..]) {
                            if src!=value || object!=dest || uses[dest.index()]!=1 || !owned.is_empty() || f.params.contains(src) {return None}
                            let Some(ExternCall{sig,args,..})=tail.iter().find(|i|!matches!(i,LoadStatic{..}|Const{..})) else{return None};
                            if args.get(3..)?.iter().filter(|a|*a==v).count()!=1 || sig.ret==common::tag::STRING {return None}
                            let slot=views.slot(&mut f.types);
                            out.push(direct(fresh(&mut f.types),"rf_copy_view",&[slot,*src]));
                            out.push(direct(*v,"coil_bootstrap_rf_detach_words",&[slot]));
                            scalars.insert(*v);
                            mutable_words.insert(*v);
                            body=tail;
                            continue;
                        }
                        // Only a fresh result (no packed input or shared caller
                        // backing) with the compiler's unique mutable place.
                        // Keep the view, projecting its data only for the call.
                        if fresh_packed.remove(src) && matches!(tail, [LoadStatic { .. }, ..]) {
                            // Argument constants may follow the import slots.
                            // No user code can run before the synchronous borrow.
                            let [LoadStatic { .. }, LoadStatic { .. }, LoadStatic { .. }, setup @ ..] = tail
                                else {return None};
                            let Some(ExternCall {args,..})=setup.iter().find(|i|!matches!(i,Const{..}))
                                else {return None};
                            if src != value
                                || object != dest
                                || uses[dest.index()] != 1
                                || !args.get(3..)?.contains(v)
                                || !matches!(uses[src.index()], 2 | 3)
                            {
                                return None;
                            }
                            packed.insert(*v);
                            writable.insert(*v);
                            out.push(cleanup::copy(*v, *src));
                            body = tail;
                            continue;
                        }
                        if src != value
                            || object != dest
                            || uses[dest.index()] != 1
                            || (!packed.contains(src) && uses[src.index()] != 2)
                        {
                            return None;
                        }
                        if packed.contains(src) {
                            // The old place is dead. Other value copies have
                            // their own view and retain their previous prefix.
                            packed.insert(*v);
                            let slot = views.slot(&mut f.types);
                            out.push(direct(*v, "rf_forward", &[slot, *src]));
                        } else if let Some((key, left)) = objects.remove(src) {
                            if left != 2 || f.params.contains(src) {
                                return None;
                            }
                            objects.insert(*v, (key, uses[v.index()]));
                            exclusive.insert(*v);
                            out.push(cleanup::copy(*v, *src));
                        } else if let Some((init, width)) = pending.remove(src) {
                            cells.insert(*v, width);
                            out.push(direct(*v, "rf_out_cell", &[init]));
                        } else {
                            bytes.insert(*v, *bytes.get(src)?);
                            out.push(Bin {
                                dest: *v,
                                op: MirBinOp::BitOr,
                                ty: MirTy::I64,
                                lhs: *src,
                                rhs: *src,
                            });
                        }
                        body = tail;
                        continue;
                    }
                    ArrayLen { dest, array } if cells.contains_key(array) => out.push(Const {
                        dest: *dest,
                        c: MirConst::I64(1),
                    }),
                    Index {
                        dest, array, index, ..
                    } if cells.contains_key(array) => {
                        if cells[array] == 0 {
                            return None;
                        }
                        let width = constant(&mut f.types, out, cells[array]);
                        out.push(direct(*dest, "rf_out_read", &[*array, *index, width]));
                    }
                    HostInvoke {
                        dest,
                        dest_hi: None,
                        args,
                        ..
                    } if host(i, "to_bytes")
                        && !matches!(
                            rest,
                            [Cow { .. }, GcBarrier { .. }, HostInvoke { .. }, ..]
                        ) =>
                    {
                        let [s] = args.as_slice() else { return None };
                        if !borrowed.contains(s) {
                            return None;
                        }
                        let len = fresh(&mut f.types);
                        out.push(direct(len, "strlen", &[*s]));
                        out.push(Bin {
                            dest: *dest,
                            op: MirBinOp::BitOr,
                            ty: MirTy::I64,
                            lhs: *s,
                            rhs: *s,
                        });
                        bytes.insert(*dest, len);
                    }
                    Phi {
                        dest,
                        ty: MirTy::HeapRef,
                        args,
                    } if args.iter().any(|(_, v)| bytes.contains_key(v)) => {
                        // Only loop-invariant views. A different incoming
                        // pointer would require a matching length phi.
                        let src = args.iter().find(|(_, v)| v != dest)?.1;
                        if !args.iter().all(|(_, v)| *v == src || v == dest) {
                            return None;
                        }
                        bytes.insert(*dest, *bytes.get(&src)?);
                        out.push(Phi {
                            dest: *dest,
                            ty: MirTy::I64,
                            args: args.clone(),
                        });
                    }
                    Index {
                        dest, array, index, ..
                    } if bytes.contains_key(array) => {
                        out.push(direct(*dest, "rf_byte", &[*array, bytes[array], *index]));
                    }
                    ArrayLen { dest, array } if bytes.contains_key(array) => {
                        let len = bytes[array];
                        out.push(Bin {
                            dest: *dest,
                            op: MirBinOp::BitOr,
                            ty: MirTy::I64,
                            lhs: len,
                            rhs: len,
                        });
                    }
                    Call {
                        dest,
                        target,
                        args,
                        dest_hi: None,
                        dest_more,
                    } if self.checked_index
                        && args.len() == 1
                        && dest_more.is_empty()
                        && f.types[args[0].index()] == MirTy::I64
                        && (capacity_view(*target, bodies, common::WORD_BYTE)
                            || row_algorithm && capacity_view(*target,bodies,common::WORD_POINTER)) =>
                    {
                        if !owned.is_empty() {
                            return None;
                        }
                        let slot = views.slot(&mut f.types);
                        if row_algorithm && capacity_view(*target,bodies,common::WORD_POINTER) {
                            arrays.insert(*dest);
                            local.managed.insert(*dest);
                            scratch_rows.insert(*dest);
                            out.push(direct(*dest,"coil_bootstrap_rf_reserve_words",&[slot,args[0]]));
                            body=rest;
                            continue;
                        }
                        packed.insert(*dest);
                        out.push(direct(
                            *dest,
                            "coil_bootstrap_rf_byte_view",
                            &[slot, args[0]],
                        ));
                    }
                    ArrayPush {
                        dest,
                        array,
                        value,
                        owned: None,
                    } if packed.contains(array) || scalars.contains(array) => {
                        let [
                            GcBarrier {
                                object,
                                dest: v,
                                kind: MirGcKind::Safepoint,
                            },
                            tail @ ..,
                        ] = rest
                        else {
                            return None;
                        };
                        if object != dest
                            || uses[dest.index()] != 1
                            || !(f.types[value.index()] == MirTy::I64
                                || packed.contains(array) && f.types[value.index()] == MirTy::Bool
                                || scalars.contains(array) && f.types[value.index()] == MirTy::F64)
                            || !owned.is_empty()
                        {
                            return None;
                        }
                        let slot = views.slot(&mut f.types);
                        let flag = constant(&mut f.types, out, i64::from(packed.contains(array)));
                        let next = fresh(&mut f.types);
                        out.push(direct(
                            next,
                            "coil_bootstrap_rf_append",
                            &[slot, *array, *value, flag],
                        ));
                        out.push(direct(*v, "rf_publish", &[next, *array]));
                        if packed.contains(array) { packed.insert(*v); } else { scalars.insert(*v); }
                        body = tail;
                        continue;
                    }
                    ArrayLen { dest, array } if packed.contains(array) || scalars.contains(array) => {
                        out.push(direct(*dest, "rf_view_length", &[*array]));
                    }
                    StoreIndex {dest,array,index,owned:None,..} |
                    Index {
                        dest, array, index, ..
                    } if writing==Some(*array) || packed.contains(array) && matches!(f.types[dest.index()], MirTy::I64 | MirTy::Bool)
                        || scalars.contains(array) && matches!(f.types[dest.index()], MirTy::I64 | MirTy::F64)
                        || text_tables_read.remove(array) => {
                        if f.types[dest.index()]==MirTy::HeapRef {
                            borrowed.insert(*dest);
                            slices.insert(*dest);
                        }
                        if !owned.is_empty() {
                            return None;
                        }
                        let loc = f
                            .op_locs
                            .get(dest)
                            .or_else(|| f.value_locs.get(dest))
                            .and_then(|l| self.startup.debug.location(*l));
                        let id = Self::index_message(&mut self.values,&f.name,loc.as_deref())?;
                        let key = constant(&mut f.types, out, id);
                        let msg = fresh(&mut f.types);
                        out.push(direct(msg, "rf_literal", &[key]));
                        if let StoreIndex{value,scalar,..}=i {
                            if writing.take()!=Some(*array) || uses[dest.index()]!=0 {return None;}
                            if let Some((kept,src))=text_update.take() {
                                if *value!=kept || *scalar {return None;}
                                let scratch=views.slot(&mut f.types);
                                out.push(direct(*dest,"coil_bootstrap_rf_update_text",&[*array,*index,src,msg,scratch]));
                                if let Some(slot) = update_watch.take() {
                                    let zero = constant(&mut f.types, out, 0);
                                    out.push(direct(fresh(&mut f.types), "coil_bootstrap_rf_replace", &[slot, zero]));
                                }
                            } else {
                                if !*scalar || f.types[value.index()]!=MirTy::I64 {return None;}
                                out.push(direct(*dest,"coil_bootstrap_rf_update_word",&[*array,*index,*value,msg]));
                            }
                            body=rest;
                            continue;
                        }
                        let read = if packed.contains(array) { "rf_view_byte" } else { "rf_view_word" };
                        out.push(direct(*dest, read, &[*array, *index, msg]));
                    }
                    Call{dest,args,dest_hi:None,dest_more,..}
                        if args.is_empty() && dest_more.is_empty() && constructors.contains_key(dest)
                        && image::Loans::factory(rest,*dest,uses[dest.index()],|target|blocks::copy_plan(self,bodies,target).is_some())=>{
                        loans.start(self,*dest,constructors.remove(dest)?,&mut f.types,out)?;
                    }
                    // A native image can exceed the managed kind mask. Only a
                    // fully scalar factory and a checked synchronous consumer
                    // can use the wider limit (256 bytes of 32-bit lanes).
                    Call{dest,target,args,dest_hi:None,dest_more}
                        if self.checked_index && args.is_empty() && dest_more.is_empty()
                        && f.types[dest.index()]==MirTy::HeapRef
                        && let Some(fields)=bodies.iter().find(|w|w.entry==Some(*target)).and_then(|w|record::constants(&w.mir,64))
                        && fields.len()>common::PACKED_KIND_WORDS
                        && fields.iter().all(|(ty,_)|*ty==MirTy::I64)
                        && image::Loans::factory(rest,*dest,uses[dest.index()],|target|blocks::copy_plan(self,bodies,target).is_some())=>{
                        let fields=fields.into_iter().map(|(_,n)|managed::Field::Scalar(n)).collect();
                        loans.start(self,*dest,fields,&mut f.types,out)?;
                    }
                    Call{dest,target,args,dest_hi:None,dest_more}
                        if self.checked_index && args.is_empty() && dest_more.is_empty()
                        && f.types[dest.index()]==MirTy::HeapRef
                        && let Some(fields)=bodies.iter().find(|w|w.entry==Some(*target)).and_then(|w|record::constants(&w.mir,32))=>{
                        // Only a local immutable loan is allowed. No stack
                        // pointer may be returned or reach an extern as-is.
                        let mut words=vec![constant(&mut f.types,out,fields.len() as i64),constant(&mut f.types,out,1)];
                        let mut layout=Vec::new();
                        for (ty,n) in fields {
                            words.push(constant(&mut f.types,out,n));
                            layout.push(managed::Field::Number(ty));
                        }
                        out.push(direct(*dest,"rf_record",&words));
                        self.shapes.insert(target.0,layout);
                        objects.insert(*dest,(target.0,uses[dest.index()]));
                    }
                    // Zero denotes a view with no backing allocation.
                    Call {
                        dest,
                        target,
                        args,
                        dest_hi: None,
                        dest_more,
                    } if args.is_empty() && dest_more.is_empty() && let Some(kind) = empty_view(*target, bodies) => {
                        match kind {
                            Kind::Words => scalars.insert(*dest),
                            Kind::Packed => packed.insert(*dest),
                            Kind::Vector => arrays.insert(*dest),
                            _ => return None,
                        };
                        if kind == Kind::Vector {
                            pair_rows.empty.insert(*dest);
                            origins.define(*dest, []);
                            vacant.insert(*dest,(b.id,out.len()));
                            out.push(Const {dest: *dest, c: MirConst::I64(0)});
                        } else {
                            // An empty mutable argument still needs a caller
                            // place. Reset it on every visit to a loop site.
                            let slot = views.slot(&mut f.types);
                            let zero = constant(&mut f.types, out, 0);
                            out.push(direct(*dest, "rf_copy_view", &[slot, zero]));
                        }
                    }
                    Phi {
                        dest,
                        ty: MirTy::HeapRef,
                        args,
                    } if args.iter().any(|(_,v)| arrays.contains(v)||packed.contains(v)||scalars.contains(v))=>{
                        if args.iter().any(|(_,v)| scalars.contains(v)) {
                            scalars.insert(*dest);
                            check_scalars.extend(args.iter().map(|(_, v)| *v));
                        } else if args.iter().any(|(_,v)| packed.contains(v)){
                            packed.insert(*dest);
                            check_packed.extend(args.iter().map(|(_,v)|*v));
                        }else{
                            arrays.insert(*dest);
                            if args.iter().any(|(_,v)|scratch_rows.contains(v)){
                                scratch_rows.insert(*dest);
                                scratch_sources.extend(args.iter().map(|(_,v)|*v));
                            }
                            pair_rows.phis.insert(*dest,args.iter().map(|(_,v)|*v).collect());
                            if args.iter().any(|(_,v)|pair_rows.ids.contains(v)){pair_rows.ids.insert(*dest);}
                            // Publish known row ownership before visiting any indexed
                            // borrow in the loop body. The fixed point still checks
                            // late backedges and rejects newly discovered escapes.
                            if args.iter().any(|(_, v)| local.managed.contains(v)) {
                                local.managed.insert(*dest);
                            }
                            local.merged.insert(*dest);
                            local.edges.extend(args.iter().map(|(_, v)| (*dest, *v)));
                            origins.define(*dest, args.iter().map(|(_, v)| *v));
                            check_vectors.extend(args.iter().map(|(_, v)| *v));
                        }
                        let raw = fresh(&mut f.types);
                        out.push(Phi {
                            dest: raw,
                            ty: MirTy::I64,
                            args: args.clone(),
                        });
                        // Phi assignments are simultaneous, even for a loop swapping views.
                        let tmp = views.slot(&mut f.types);
                        let slot = views.slot(&mut f.types);
                        captures.push(direct(fresh(&mut f.types), "rf_forward", &[tmp, raw]));
                        commits.push(direct(*dest, "rf_forward", &[slot, tmp]));
                    }
                    ArrayLen{dest,array} if pair_rows.ids.contains(array)=>{
                        pair_rows.read(*array);
                        let n=fresh(&mut f.types);
                        out.push(direct(n,"rf_view_length",&[*array]));
                        let one=constant(&mut f.types,out,1);
                        out.push(Bin{dest:*dest,op:MirBinOp::Shr,ty:MirTy::I64,lhs:n,rhs:one});
                    }
                    Index{dest,array,index,..} if pair_rows.ids.contains(array)=>{
                        let [ProductLoad{dest:a,object:first,slot:0},ProductLoad{dest:c,object:second,slot:1},tail @ ..]=rest else{return None};
                        if uses[dest.index()]!=2 || first!=dest || second!=dest || f.types[a.index()]!=MirTy::HeapRef || f.types[c.index()]!=MirTy::HeapRef{return None}
                        pair_rows.read(*array);
                        let loc=f.op_locs.get(dest).or_else(||f.value_locs.get(dest)).and_then(|l|self.startup.debug.location(*l));
                        let id=constant(&mut f.types,out,Self::index_message(&mut self.values,&f.name,loc.as_deref())?);
                        let msg=fresh(&mut f.types);
                        out.push(direct(msg,"rf_literal",&[id]));
                        let base=fresh(&mut f.types);
                        out.push(direct(base,"coil_bootstrap_rf_pair_offset",&[*array,*index,msg]));
                        let one=constant(&mut f.types,out,1);
                        let at=fresh(&mut f.types);
                        out.push(Bin{dest:at,op:MirBinOp::Add,ty:MirTy::I64,lhs:base,rhs:one});
                        let slot=views.slot(&mut f.types);
                        out.push(direct(fresh(&mut f.types),"rf_copy_view",&[slot,*array]));
                        for (text,pos) in [(*a,base),(*c,at)] {
                            out.push(direct(text,"rf_arg",&[slot,pos]));
                            borrowed.insert(text);
                            slices.insert(text);
                            copyable_text.insert(text);
                            projections.insert(text);
                        }
                        body=tail;
                        continue;
                    }
                    // Check an immediately consumed divisor at the original
                    // remainder location. Cranelift still emits the srem.
                    ArrayLen { dest, array } if self.checked_index && arrays.contains(array)
                        && let Some(Bin{dest:op,op:MirBinOp::Rem,ty:MirTy::I64,rhs,..})=rest.first()
                        && rhs==dest && uses[dest.index()]==1 =>{
                        let loc=f.op_locs.get(op).or_else(||f.value_locs.get(op)).and_then(|l|self.startup.debug.location(*l));
                        let error=common::int_arith::IntTrap::DivByZero.message();
                        let id=constant(&mut f.types,out,Self::trap_message(&mut self.values,&f.name,loc.as_deref(),error)?);
                        let message=fresh(&mut f.types);
                        out.push(direct(message,"rf_literal",&[id]));
                        out.push(direct(*dest,"rf_checked_length",&[*array,message]));
                    }
                    ArrayLen { dest, array } if arrays.contains(array) => {
                        out.push(direct(*dest, "rf_view_length", &[*array]))
                    }
                    Index{dest,array,index,..} if let Some(key)=record_rows.get(array) && arrays.contains(array)=>{
                        let loc=f.op_locs.get(dest).or_else(||f.value_locs.get(dest)).and_then(|l|self.startup.debug.location(*l));
                        let id=constant(&mut f.types,out,Self::index_message(&mut self.values,&f.name,loc.as_deref())?);
                        let msg=fresh(&mut f.types);
                        out.push(direct(msg,"rf_literal",&[id]));
                        out.push(direct(*dest,"rf_view_word",&[*array,*index,msg]));
                        objects.insert(*dest,(*key,uses[dest.index()]));
                        repeated_records.insert(*dest);
                    }
                    Index {
                        dest, array, index, ..
                    } if arrays.contains(array) => {
                        borrowed.insert(*dest);
                        if uses[dest.index()] != 1
                            || !matches!(rest,[HostInvoke{args,..},Cow{..},GcBarrier{..},HostInvoke{..},..] if host(&rest[0],"to_bytes") && args.as_slice()==[*dest])
                        {
                            let next = rest.iter().find(|i| !matches!(i, Const { .. }));
                            if uses[dest.index()] == 1
                                && matches!(next,Some(Call{args,..}) if args.contains(dest))
                            {
                                indexed_calls.insert(*dest, *array);
                            } else if uses[dest.index()] == 1
                                && matches!(rest.iter().find(|i|!matches!(i,Const{..}|String{..})),
                                Some(HostInvoke{native_id:common::STRING_CONCAT_ID,args,..}) if args.contains(dest))
                                || (uses[dest.index()] == 1 && matches!(rest.first(),
                                    Some(StrEq { strings: true, lhs, rhs, .. }) if dest == lhs || dest == rhs))
                            {
                                // Equality and concatenation consume the borrow before any mutation.
                            } else if !(returns_element
                                && rest.is_empty()
                                && matches!(&b.term,Some(Terminator::Return{lo:Some(v),..}) if v==dest))
                            {
                                // A phi can acquire an owned prefix on a later backedge.
                                // Its projection must already have a live owner when
                                // lowering the first visit, before LocalRows::closed.
                                if self.checked_index && (local.managed.contains(array)
                                    || local.merged.contains(array)) {
                                    // Pin the chain before the source can be replaced.
                                    // The borrow obeys the same no-store, no-return
                                    // and no-backedge rules as a watched text slice.
                                    let slot = views.slot(&mut f.types);
                                    let pin = fresh(&mut f.types);
                                    out.push(direct(pin, "rf_copy_view", &[slot, *array]));
                                    slices.insert(*dest);
                                    copyable_text.insert(*dest);
                                } else {
                                    local.escape.insert(*array);
                                }
                            }
                        }
                        out.push(direct(*dest, "rf_arg", &[*array, *index]));
                    }
                    // Display of a proven borrowed string preserves its bytes and
                    // lifetime. No allocation or managed read barrier is needed.
                    Stringify {dest,src,tag:Some(tag)} if self.startup.gnu_decimal
                        && ((*tag==common::ValueTag::Float as u32 && f.types[src.index()]==MirTy::F64) || (*tag==common::ValueTag::Int as u32 && f.types[src.index()]==MirTy::I64)) => {
                        let [GcBarrier{dest:text,object,kind:MirGcKind::Safepoint},tail @ ..]=rest else{return None};
                        if object!=dest || uses[dest.index()]!=1 || !owned.is_empty() {
                            return None;
                        }
                        // The word ABI carries all signed or binary64 bits.
                        // Only the copied, Coil-owned string can leave this frame.
                        self.float_text=true;
                        let zero=constant(&mut f.types,out,0);
                        let storage=fresh(&mut f.types);
                        out.push(direct(storage,"rf_record",&[zero;4]));
                        let rendered=fresh(&mut f.types);
                        out.push(direct(rendered,if f.types[src.index()]==MirTy::I64 {"rf_i64_text"}else{"rf_f64_text"},&[storage,*src]));
                        clone_text(&mut f.types,out,rendered,*text);
                        owned.insert(*text);
                        body=tail;
                        continue;
                    }
                    Stringify {
                        dest,
                        src,
                        tag: None,
                    } if borrowed.contains(src) => {
                        let [
                            GcBarrier {
                                dest: v, object, ..
                            },
                            tail @ ..,
                        ] = rest
                        else {
                            return None;
                        };
                        if object != dest || uses[dest.index()] != 1 {
                            return None;
                        }
                        borrowed.insert(*v);
                        out.push(Bin {
                            dest: *v,
                            op: MirBinOp::BitOr,
                            ty: MirTy::I64,
                            lhs: *src,
                            rhs: *src,
                        });
                        body = tail;
                        continue;
                    }
                    ArrayLen { dest, array } if owned.remove(array) => {
                        if uses[array.index()] != 1 {
                            return None;
                        }
                        out.push(direct(*dest, "strlen", &[*array]));
                        out.push(direct(
                            fresh(&mut f.types),
                            "coil_bootstrap_rf_drop",
                            &[*array],
                        ));
                    }
                    ArrayLen { dest, array } if borrowed.contains(array) => {
                        out.push(direct(*dest, "strlen", &[*array]));
                    }
                    HostInvoke {
                        dest,
                        dest_hi: None,
                        args,
                        ..
                    } if host(i, "string_byte_at") && self.checked_index => {
                        let [s, _] = args.as_slice() else { return None };
                        if !borrowed.contains(s) {
                            return None;
                        }
                        out.push(direct(*dest, "coil_bootstrap_rf_string_byte", args));
                    }
                    // Retain the original branch, source location and panic edge.
                    // Requires uses caller blame and is a different operation.
                    // No catches, worker scopes, cleanup pads or finalizers here.
                    Panic {
                        dest,
                        msg,
                        explicit: true,
                    } if self.checked_index => {
                        let (lit,idx)=match old.as_slice(){
                            [String{dest,idx},Panic{..}] =>(dest,idx),
                            [String{dest,idx},KeepAlive{value,..},Panic{..}] if allocation.is_some() && *value==f.params[0] =>(dest,idx),
                            _=>return None,
                        };
                        let message = self.strings.get(*idx as usize)?;
                        if lit != msg
                            || uses[msg.index()] != 1
                            || !(bounds.contains(&b.id) && message == "index out of bounds"
                                || slice_error.contains(&b.id)
                                || message.starts_with("contract violated: ensures ")
                                // Plain user panics use callee blame, just like ensures.
                                // Keep compiler sentinels and caller-blamed contracts gated.
                                || (!message.starts_with("contract violated:")
                                    && message != "index out of bounds"))
                            || !matches!(b.term, Some(Terminator::Unreachable))
                        {
                            return None;
                        }
                        let loc = f
                            .op_locs
                            .get(dest)
                            .or_else(|| f.value_locs.get(dest))
                            .and_then(|l| self.startup.debug.location(*l));
                        let line = common::panic_header(message, loc.as_deref());
                        if line.contains('\0') {
                            return None;
                        }
                        *self.values.last_mut()? = line;
                        f.types[dest.index()] = MirTy::I64;
                        out.push(direct(*dest, "rf_report_panic", &[*msg]));
                    }
                    Panic { .. } => return None,
                    String { dest, idx } if copy_literal.remove(dest) => {
                        let ptr = fresh(&mut f.types);
                        self.literal(&mut f.types, out, ptr, *idx)?;
                        let start = constant(&mut f.types, out, 0);
                        let end = constant(&mut f.types, out, i64::MAX);
                        let tmp = fresh(&mut f.types);
                        out.push(direct(tmp, "coil_bootstrap_rf_slice", &[ptr, start, end]));
                        out.push(direct(*dest, "rf_require", &[tmp]));
                    }
                    Phi { dest, args, .. } if merged.remove(dest) => {
                        // Only infallible view bookkeeping may precede the
                        // single keep/push that roots the selected allocation.
                        let mut tail = rest;
                        if let [
                            Cow {
                                src, field: None, ..
                            },
                            GcBarrier { .. },
                            ClearWord { .. },
                            more @ ..,
                        ] = tail
                            && arrays.contains(src)
                        {
                            tail = more;
                        }
                        let [keep @ HostInvoke { args: inputs, .. }, ArrayPush { .. }, ..] = tail
                        else {
                            return None;
                        };
                        if !host(keep, "string_keep") || inputs.as_slice() != [*dest] {
                            return None;
                        }
                        owned.insert(*dest);
                        out.push(Phi {
                            dest: *dest,
                            ty: MirTy::I64,
                            args: args.clone(),
                        });
                    }
                    String { dest, idx } => {
                        if self.startup.vulkan_loader {
                            proc_names.insert(*dest, *idx);
                        }

                        borrowed.insert(*dest);
                        static_text.insert(*dest);
                        self.literal(&mut f.types, out, *dest, *idx)?;
                    }
                    LoadStatic { dest, slot }
                        if self.startup.text.contains_key(slot)
                            && f.types[dest.index()] == MirTy::HeapRef =>
                    {
                        self.literal(&mut f.types, out, *dest, self.startup.text[slot])?;
                        borrowed.insert(*dest);
                    }
                    LoadStatic { dest, slot }
                        if self.startup.scalars.contains_key(slot)
                            && matches!(
                                f.types[dest.index()],
                                MirTy::I64 | MirTy::Bool | MirTy::F64
                            ) =>
                    {
                        let key = constant(&mut f.types, out, i64::from(*slot));
                        out.push(direct(*dest, "rf_get_word", &[key]));
                    }
                    StoreStatic { dest, slot, value }
                        if self.startup.scalars.contains_key(slot)
                            && matches!(
                                f.types[value.index()],
                                MirTy::I64 | MirTy::Bool | MirTy::F64
                            ) =>
                    {
                        let key = constant(&mut f.types, out, i64::from(*slot));
                        out.push(direct(*dest, "rf_set_word", &[key, *value]));
                    }
                    Index {
                        dest, array, index, ..
                    } if tables.contains(array) && f.types[dest.index()] == MirTy::I64 => {
                        let scalar = constant(&mut f.types, out, -1);
                        out.push(direct(*dest, "rf_lane", &[*array, *index, scalar]));
                    }
                    LoadStatic { dest, slot } if self.startup.groups.contains_key(slot) => {
                        let [
                            ProductLoad {
                                dest: vec,
                                object,
                                slot: field,
                            },
                            ArrayLen { dest: len, array },
                            tail @ ..,
                        ] = rest
                        else {
                            return None;
                        };
                        if object != dest
                            || vec != array
                            || uses[vec.index()] != 1
                            || uses[dest.index()] != 1
                            || !self.startup.groups[slot].contains(field)
                        {
                            return None;
                        }
                        out.push(Const {
                            dest: *len,
                            c: MirConst::I64(0),
                        });
                        body = tail;
                        continue;
                    }
                    LoadStatic { dest, slot } if self.startup.text_tables.contains(slot) => {
                        let key = constant(&mut f.types, out, i64::from(*slot));
                        out.push(direct(*dest, "rf_table", &[key]));
                        text_tables.insert(*dest);
                    }
                    Index {
                        dest, array, index, ..
                    } if text_tables.contains(array) && f.types[dest.index()] == MirTy::HeapRef => {
                        let key = fresh(&mut f.types);
                        let scalar = constant(&mut f.types, out, -1);
                        out.push(direct(key, "rf_lane", &[*array, *index, scalar]));
                        out.push(direct(*dest, "rf_literal", &[key]));
                        borrowed.insert(*dest);
                    }
                    LoadStatic { dest, slot } if self.startup.tables.contains_key(slot) => {
                        let key = constant(&mut f.types, out, i64::from(*slot));
                        out.push(direct(*dest, "rf_table", &[key]));
                        tables.insert(*dest);
                    }
                    LoadStatic { dest, slot }
                        if !self.imports.is_empty() && uses[dest.index()] == 1 =>
                    {
                        bindings.insert(*dest, *slot);
                        out.push(Const {
                            dest: *dest,
                            c: MirConst::I64(0),
                        });
                        f.types[dest.index()] = MirTy::I64;
                    }
                    ExternCall { dest, .. }
                        if atomic_calls.contains(dest) || channel_calls.contains(dest) =>
                    {
                        out.push(i.clone())
                    }
                    ExternCall { sig, args, dest } if sig.symbol.is_empty() => {
                        if let Some(op)=instance_procs.remove(args.get(2)?) {
                            loader::signature(op,sig)?;
                            let mut inputs=args.clone();
                            let addr=fresh(&mut f.types);
                            out.push(direct(addr,"rf_require",&[args[2]]));
                            inputs[2]=addr;
                            if constants.get(&args[5])!=Some(&0){return None}
                            if op==loader::Command::Create {
                                let (_,id)=common::decode_tag_operand(sig.params[1]);
                                loans.pack(args[4],&self.startup.layouts,sig.struct_layout(id)?,&mut f.types,out)?;
                                if !matches!(cells.get(&args[6]),Some(0|8)){return None}
                                cells.insert(args[6],8);
                            }
                            let call=crate::direct_extern(sig,self.abi)?;
                            let (params,rets)=crate::c_shape(&call,sig.params.len());
                            if call.image.is_some() || params.len()!=sig.params.len() || params.iter().any(|p|p.value_type!=I64) || rets.len()>1{return None}
                            self.returns.insert(format!(":{}",sig.ret),rets.first().map(|t|(*t,true)));
                            out.push(ExternCall{dest:*dest,sig:sig.clone(),args:inputs});
                            body=rest;
                            continue;
                        }
                        // Global commands obtained with VK_NULL_HANDLE live as
                        // long as the linked loader. No instance or device
                        // dispatch and no pointer supplied by an integer cast.
                        let [_, _, addr, cell] = args.as_slice() else {return None};
                        if !global_procs.remove(addr) || sig.variadic.is_some()
                            || !sig.structs.is_empty() || sig.ret!=common::tag::INT32
                            || sig.params!=[common::encode_tag_operand(common::tag::INTS,common::tag::UINT32)]
                            || !matches!(cells.get(cell),Some(0|4))
                        {return None}
                        cells.insert(*cell,4);
                        let call=crate::direct_extern(sig,self.abi)?;
                        let (params,rets)=crate::c_shape(&call,1);
                        if call.image.is_some() || params.len()!=1 || params[0].value_type!=I64
                            || rets!=[cranelift_codegen::ir::types::I32] {return None}
                        self.returns.insert(format!(":{}",sig.ret),Some((rets[0],true)));
                        let checked=fresh(&mut f.types);
                        out.push(direct(checked,"rf_require",&[*addr]));
                        let mut inputs=args.clone();
                        inputs[2]=checked;
                        out.push(ExternCall{dest:*dest,sig:sig.clone(),args:inputs});
                    }
                    ExternCall { sig, args, dest } => {
                        let symbol = sig.symbol.as_str();

                        use common::tag;
                        // The generated SDK declares the same lookup as ptr
                        // and int for its null probe. Normalize only this
                        // verified loader declaration on the 64-bit ABI.
                        let mut binding;
                        let sig=if sig.ret==tag::PTR {
                            let [_,_,_,instance,name]=args.as_slice() else{return None};
                            if !self.startup.vulkan_loader || symbol!="vkGetInstanceProcAddr"
                                || sig.params!=[tag::INT,tag::STRING] || !sig.structs.is_empty()
                                || uses[dest.index()]!=1 || constants.get(instance)!=Some(&0)
                                || self.strings.get(*proc_names.get(name)? as usize)?!="vkEnumerateInstanceVersion"
                            {return None}
                            global_procs.insert(*dest);
                            binding=sig.clone();
                            binding.ret=tag::INT;
                            &binding
                        }else{sig};
                        if args.len() != sig.params.len() + 3
                            || self.imports.is_empty()
                            || symbol.starts_with("rf_")
                            || symbol.starts_with("coil_bootstrap_")
                            || matches!(
                                symbol,
                                "malloc"
                                    | "free"
                                    | "memcpy"
                                    | "strlen"
                                    | "main"
                                    | "wmain"
                                    | "GetProcessHeap"
                                    | "HeapAlloc"
                                    | "HeapFree"
                                    | "putchar"
                                    | "getchar"
                            )
                            || sig.variadic.is_some()
                            || !matches!(
                                sig.ret,
                                tag::INT | tag::VOID | tag::BOOL | tag::INT32 | tag::UINT32 | tag::STRING
                            )
                        {
                            return None;
                        }
                        // Two-pass C enumeration may declare a literal null
                        // output pointer as a machine word on the count call.
                        // Only coalesce that lane with a supported typed output pointer.
                        let nulls:BTreeSet<_>=args[3..].iter().enumerate().filter_map(|(k,v)|
                            (constants.get(v)==Some(&0)).then_some(k)).collect();
                        let prior=self.signatures.entry(symbol.into()).or_insert_with(||sig.as_ref().clone());
                        let known=self.null_args.entry(symbol.into()).or_insert_with(||nulls.clone());
                        if *prior!=**sig {
                            if prior.ret!=sig.ret || prior.params.len()!=sig.params.len(){return None;}
                            let mut merged=prior.clone();
                            for (k,(&a,&b)) in prior.params.iter().zip(&sig.params).enumerate(){
                                if a==b{continue}
                                match (common::decode_tag_operand(a),common::decode_tag_operand(b)){
                                    ((tag::INT,0),(tag::INTS,tag::UINT64)) if known.contains(&k)=>merged.params[k]=b,
                                    ((tag::INTS,tag::UINT64),(tag::INT,0)) if nulls.contains(&k)=>(),
                                    ((tag::INT,0),(tag::STRUCTS,_)) if known.contains(&k)=>{
                                        merged.params[k]=b;
                                        merged.structs=sig.structs.clone();
                                    }
                                    ((tag::STRUCTS,_),(tag::INT,0)) if nulls.contains(&k)=>(),
                                    _=>return None,
                                }
                            }
                            if merged!=*prior && merged!=**sig{return None;}
                            if merged==*prior && !sig.structs.is_empty() && prior.structs!=sig.structs{return None;}
                            *prior=merged;
                        }
                        known.retain(|k|nulls.contains(k));
                        let slots = [
                            bindings.remove(&args[0])?,
                            bindings.remove(&args[1])?,
                            bindings.remove(&args[2])?,
                        ];
                        if !self
                            .imports
                            .iter()
                            .zip(self.slots)
                            .any(|(name, keys)| *name == symbol && *keys == slots)
                        {
                            return None;
                        }
                        let mut native_args = args.clone();
                        let mut image=None;
                        let mut temporary_text = Vec::new();
                        for (k, (&enc, v)) in sig.params.iter().zip(&args[3..]).enumerate() {
                            match common::decode_tag_operand(enc) {
                                (tag::INT | tag::INT32, 0) if f.types[v.index()] == MirTy::I64 => (),
                                (tag::STRING, 0) if borrowed.contains(v) => (),
                                // Keep a unique temporary alive through the synchronous C borrow.
                                // A returned string might alias the argument.
                                (tag::STRING, 0) if self.checked_index
                                    && sig.ret != tag::STRING && uses[v.index()] == 1
                                    && owned.remove(v) => temporary_text.push(*v),
                                (tag::CONST_BYTES, 0) if bytes.contains_key(v) => (),
                                (tag::STRUCTS,id) if unique.contains(v) && record_rows.contains_key(v) && sig.ret!=tag::STRING=>{
                                    let fields=self.shapes.get(record_rows.get(v)?)?;
                                    let spec=managed::image_plan(&self.startup.layouts,id,sig.struct_layout(id)?,fields)?;
                                    let inputs:Vec<_>=spec.into_iter().map(|n|constant(&mut f.types,out,n)).collect();
                                    let plan=fresh(&mut f.types);
                                    out.push(direct(plan,"rf_record",&inputs));
                                    let slot=views.slot(&mut f.types);
                                    let zero=constant(&mut f.types,out,0);
                                    let ptr=fresh(&mut f.types);
                                    out.push(direct(ptr,"coil_bootstrap_rf_struct_image",&[slot,*v,plan,zero]));
                                    native_args[k+3]=ptr;
                                    image=Some((slot,*v,plan));
                                }
                                (tag::CONST_BYTES,0) if packed.contains(v) && sig.ret!=tag::STRING=>{
                                    let ptr=fresh(&mut f.types);
                                    let zero=constant(&mut f.types,out,0);
                                    let scratch=fresh(&mut f.types);
                                    out.push(direct(scratch,"rf_out_cell",&[zero]));
                                    out.push(direct(ptr,"rf_writable",&[*v,scratch]));
                                    native_args[k+3]=ptr;
                                }
                                (tag::INTS,tag::UINT64) if mutable_words.remove(v) => {
                                    let ptr=fresh(&mut f.types);
                                    let zero=constant(&mut f.types,out,0);
                                    let scratch=fresh(&mut f.types);
                                    out.push(direct(scratch,"rf_out_cell",&[zero]));
                                    out.push(direct(ptr,"rf_writable",&[*v,scratch]));
                                    native_args[k+3]=ptr;
                                }
                                (tag::BYTES, 0) if writable.remove(v) => {
                                    let ptr = fresh(&mut f.types);
                                    let zero = constant(&mut f.types, out, 0);
                                    let scratch = fresh(&mut f.types);
                                    out.push(direct(scratch, "rf_out_cell", &[zero]));
                                    out.push(direct(ptr, "rf_writable", &[*v, scratch]));
                                    native_args[k + 3] = ptr;
                                }
                                (tag::BYTES | tag::CONST_BYTES, 0) if cells.get(v) == Some(&1) => {}
                                (tag::INTS, ty @ (tag::UINT32 | tag::UINT64))
                                    if cells.get(v).is_some_and(|n| *n==0 || *n==if ty==tag::UINT32 {4}else{8}) =>
                                {
                                    cells.insert(*v, if ty == tag::UINT32 { 4 } else { 8 });
                                }
                                (tag::STRUCT_MUT,id) if native_output==Some((*v,id))=>{}
                                (tag::STRUCT_MUT,id) if mutations.contains_key(v)=>{
                                    let (expected,left)=mutations.remove(v)?;
                                    if expected!=id{return None}
                                    loans.pack(*v,&self.startup.layouts,sig.struct_layout(id)?,&mut f.types,out)?;
                                    native_projections.register(*v,id,left);
                                }
                                (tag::STRUCT_REF, id) if loans.contains(v) && sig.ret!=tag::STRING=>{
                                    loans.pack(*v,&self.startup.layouts,sig.struct_layout(id)?,&mut f.types,out)?;
                                }
                                (tag::STRUCT_REF, id) => {
                                    let layout = self.startup.layouts.get(id as usize)?;
                                    let values = record::pack(
                                        layout,
                                        &records.remove(v)?,
                                        &constants,
                                        &empty,
                                    )?;
                                    let inputs: Vec<_> = values
                                        .into_iter()
                                        .map(|n| constant(&mut f.types, out, n))
                                        .collect();
                                    out.push(direct(*v, "rf_record", &inputs));
                                }
                                _ => return None,
                            }
                        }
                        if loans.pending() && !(!instance_procs.is_empty() && self.startup.validation_callback && symbol=="ms_gfx_validation_callback" && sig.params.is_empty() && sig.ret==tag::INT){return None}
                        let call = crate::direct_extern(sig, self.abi)?;
                        let (params, rets) = crate::c_shape(&call, sig.params.len());
                        if call.image.is_some()
                            || params.len() != sig.params.len()
                            || params.iter().any(|p| p.value_type != I64)
                            || rets.len() > 1
                        {
                            return None;
                        }
                        self.returns.insert(
                            symbol.to_string(),
                            rets.first().map(|ty| (*ty, sig.ret == tag::INT32)),
                        );
                        if sig.ret == tag::STRING {
                            // Only project a borrowed C string into a live text value.
                            // A discarded return has no supported ownership contract.
                            if uses[dest.index()] == 0
                                || !self.sync_output
                                || !self.checked_index
                                || !owned.is_empty()
                                || f.types[dest.index()] != MirTy::HeapRef
                            {
                                return None;
                            }
                            self.process_text = true;
                            let raw = fresh(&mut f.types);
                            out.push(ExternCall {
                                dest: raw,
                                sig: sig.clone(),
                                args: native_args,
                            });
                            let copy = fresh(&mut f.types);
                            out.push(direct(copy, "rf_copy_cstr", &[raw]));
                            out.push(direct(*dest, "rf_require", &[copy]));
                            let slot = views.watch_slot(&mut f.types);
                            out.push(direct(
                                fresh(&mut f.types),
                                "coil_bootstrap_rf_replace",
                                &[slot, *dest],
                            ));
                            // Transfer the copy, never the foreign pointer. A
                            // discarded result still fails the check above.
                            if helper && uses[dest.index()] == 1 && rest.is_empty() && f.ret_ty == Some(MirTy::HeapRef)
                                && f.ret_hi_ty.is_none()
                                && matches!(&b.term, Some(Terminator::Return {
                                    lo: Some(v), hi: None, more
                                }) if v == dest && more.is_empty())
                            {
                                watched_results.insert(*dest, slot);
                            }
                            borrowed.insert(*dest);
                            // The watch owns a snapshot, never the native buffer.
                            copyable_text.insert(*dest);
                            slices.insert(*dest);
                        } else {
                            out.push(ExternCall {
                                dest: *dest,
                                sig: sig.clone(),
                                args: native_args,
                            });
                            if let Some((slot,rows,plan))=image{
                                let one=constant(&mut f.types,out,1);
                                out.push(direct(fresh(&mut f.types),"coil_bootstrap_rf_struct_image",&[slot,rows,plan,one]));
                            }
                            if allocation==Some(*dest){
                                out.push(direct(fresh(&mut f.types),"rf_pending_block",&[*dest]));
                            }
                            for v in temporary_text.into_iter().rev() {
                                out.push(direct(fresh(&mut f.types), "coil_bootstrap_rf_drop", &[v]));
                            }
                        }
                    }
                    ArrayLen { dest, array }
                        if tables.contains(array) || text_tables.contains(array) =>
                    {
                        out.push(direct(*dest, "rf_length", &[*array]))
                    }
                    LaneIndex {
                        dest,
                        dest_hi,
                        dest_more,
                        array,
                        index,
                        shape,
                    } if tables.contains(array)
                        && *shape == MirLaneShape::default()
                        && dest_more.is_empty() =>
                    {
                        for (n, v) in [*dest, *dest_hi].into_iter().enumerate() {
                            let lane = constant(&mut f.types, out, n as i64);
                            out.push(direct(v, "rf_lane", &[*array, *index, lane]));
                        }
                    }
                    Phi {
                        dest,
                        ty: MirTy::HeapRef,
                        args,
                    } if args.iter().any(|(_, v)| tables.contains(v))
                        && args.iter().all(|(_, v)| v == dest || tables.contains(v)) =>
                    {
                        tables.insert(*dest);
                        out.push(Phi {
                            dest: *dest,
                            ty: MirTy::I64,
                            args: args.clone(),
                        });
                    }
                    Phi {
                        dest,
                        ty: MirTy::HeapRef,
                        args,
                    } if args.iter().any(|(_, v)| objects.contains_key(v)) => {
                        // Forward only a single invariant record. Preserve its access mode.
                        let input = args.iter().find(|(_, v)| v != dest)?.1;
                        if args.iter().any(|(_, v)| *v != input && v != dest)
                        {
                            return None;
                        }
                        let (key, left) = objects.get_mut(&input)?;
                        let n = args.iter().filter(|(_, v)| *v == input).count();
                        *left = left.checked_sub(n)?;
                        let key = *key;
                        objects.insert(
                            *dest,
                            (key, uses[dest.index()].checked_sub(args.len() - n)?),
                        );
                        if exclusive.contains(&input){exclusive.insert(*dest);}
                        out.push(Phi {
                            dest: *dest,
                            ty: MirTy::I64,
                            args: args.clone(),
                        });
                    }
                    HeapFieldStore {object,value,index,dest,scalar:false,owned:None}
                        if exclusive.contains(object) && scalars.contains(value) => {
                        let (key,left)=objects.get_mut(object)?;
                        if !matches!(self.shapes.get(key)?.get(*index as usize)?,managed::Field::Data(Kind::Words,_))
                            || uses[dest.index()]!=0 || uses[value.index()]!=1 {return None;}
                        *left=left.checked_sub(1)?;
                        let at=constant(&mut f.types,out,*index as i64);
                        let lane=constant(&mut f.types,out,-1);
                        let slot=fresh(&mut f.types);
                        out.push(direct(slot,"rf_lane",&[*object,at,lane]));
                        out.push(direct(*dest,"rf_copy_view",&[slot,*value]));
                    }
                    // Numerical extern records have identity semantics.
                    // Only verified integer lanes of an original caller
                    // record can be written by this borrowed result path.
                    HeapFieldStore { object, value, index, dest, scalar:true, owned:None }
                        if niche_result && f.params.contains(object) && objects.contains_key(object)
                        && !exclusive.contains(object) => {
                        let (key,left)=objects.get_mut(object)?;
                        if !matches!(self.shapes.get(key)?.get(*index as usize)?,managed::Field::Number(MirTy::I64))
                            || uses[dest.index()]!=0 || f.types[value.index()]!=MirTy::I64 {return None}
                        *left=left.checked_sub(1)?;
                        let at=constant(&mut f.types,out,*index as i64);
                        out.push(direct(*dest,"rf_set_lane",&[*object,at,*value]));
                    }
                    HeapFieldStore { object, value, index, dest, scalar:true, owned:None }
                        if exclusive.contains(object) => {
                        let (key, left) = objects.get_mut(object)?;
                        if payloads.integer(*value) {
                            payloads.integer_use(*value,b.id)?;
                        } else if f.types[value.index()]!=MirTy::I64 {
                            return None;
                        }
                        if !matches!(self.shapes.get(key)?.get(*index as usize)?, managed::Field::Scalar(_)|managed::Field::Bound(_,Kind::Word))
                            || uses[dest.index()] != 0 {
                            return None;
                        }
                        *left = left.checked_sub(1)?;
                        let at = constant(&mut f.types, out, *index as i64);
                        out.push(direct(*dest, "rf_set_lane", &[*object, at, *value]));
                    }
                    Cow { src, dest, unique:true, field: Some(index) } if exclusive.contains(src) => {
                        let (key, left) = objects.get_mut(src)?;
                        let shape = self.shapes.get(key)?;
                        let field = shape.get(*index as usize)?;
                        if !matches!(field, managed::Field::Empty) {
                            let [GcBarrier{object:raw,dest:unused,kind:MirGcKind::Safepoint},
                                ProductLoad{object,slot,dest:place},tail @ ..] = rest else { return None };
                            if raw != dest || object != src || *slot as usize != *index as usize ||
                                uses[dest.index()] != 1 || uses[unused.index()] != 0 || uses[place.index()] != 1 {
                                return None;
                            }
                            *left = left.checked_sub(2)?;
                            let at = constant(&mut f.types,out,*slot as i64);
                            let lane = constant(&mut f.types,out,-1);
                            out.push(direct(*place,"rf_lane",&[*src,at,lane]));
                            let mut remaining = tail;
                            while let Some((i @ (Const{..}|String{..}|Bin{ty:MirTy::I64,op:MirBinOp::Add|MirBinOp::Sub|MirBinOp::Mul,..}), next)) = remaining.split_first() {
                                if !matches!(field, managed::Field::Nested(_)) {
                                    if !matches!(i,Const{..}) { return None; }
                                    out.push(i.clone());
                                }
                                remaining=next;
                            }
                            match field {
                                managed::Field::Nested(child) => {
                                    // The MIR reprojects the same path after
                                    // establishing uniqueness. Only constants
                                    // may intervene before a single word write.
                                    if let [Cow{src:receiver,dest:inner,unique:true,field:Some(field)},
                                            GcBarrier{object:guard,dest:dead,kind:MirGcKind::Safepoint},after @ ..] = tail {
                                        if receiver!=place || guard!=inner || uses[inner.index()]!=1
                                            || uses[dead.index()]!=0 || !self.checked_index || writing.is_some()
                                            {return None;}
                                        let layout=self.shapes.get(child)?.get(*field as usize)?;
                                        let mut next=after;
                                        while let Some((c@Const{..},rest))=next.split_first() {
                                            out.push(c.clone());
                                            next=rest;
                                        }
                                        let [ProductLoad{dest:again,object:parent,slot:outer},
                                             ProductLoad{dest:vector,object:owner,slot:which},
                                             remaining_store @ ..]=next else{return None;};
                                        let mut store=remaining_store;
                                        while let Some((c@Const{..},rest))=store.split_first() {
                                            out.push(c.clone());
                                            store=rest;
                                        }
                                        if matches!(layout,managed::Field::Empty) {
                                            let [keep@HostInvoke{dest:kept,dest_hi:None,args,..},next @ ..]=store else{return None};
                                            let [text]=args.as_slice() else{return None};
                                            if !host(keep,"string_keep") || !borrowed.contains(text)
                                                || uses[kept.index()]!=1 {return None;}
                                            text_update=Some((*kept,*text));
                                            store=next;
                                        } else if !matches!(layout,managed::Field::Data(Kind::Words,_)){return None;}
                                        let Some(StoreIndex{array,owned:None,..})=store.first() else{return None;};
                                        if parent!=src || outer!=slot || owner!=again || array!=vector ||
                                            *which as usize!=*field as usize || uses[again.index()]!=1
                                            || uses[vector.index()]!=1 {return None;}
                                        *left=left.checked_sub(1)?;
                                        let at=constant(&mut f.types,out,*which as i64);
                                        out.push(direct(*vector,"rf_lane",&[*place,at,lane]));
                                        writing=Some(*vector);
                                        body=store;
                                        continue;
                                    }
                                    // One direct receiver use. No other call, mutation
                                    // or escaping alias between projection and transfer.
                                    if !matches!(remaining.first(),Some(Call{args,..}) if args.first()==Some(place)) {
                                        return None;
                                    }
                                    objects.insert(*place,(*child,1));
                                    exclusive.insert(*place);
                                    body=tail;
                                }
                                managed::Field::Data(layout,_) if !shape.iter().any(|f| matches!(f,managed::Field::Nested(_))) => {
                                    if *layout==Kind::Words && self.checked_index && writing.is_none()
                                        && matches!(remaining.iter().find(|i| !matches!(i,ProductLoad{..}|Index{..})),
                                            Some(StoreIndex{array,scalar:true,owned:None,..}) if array==place) {
                                        writing=Some(*place);
                                        body=remaining;
                                        continue;
                                    }
                                    let [ArrayPush{dest:pushed,array,value,owned:None},
                                        GcBarrier{object:result,dest:last,kind:MirGcKind::Safepoint},next @ ..] = remaining else {return None};
                                    if place!=array || result!=pushed || uses[pushed.index()]!=1 || uses[last.index()]!=0
                                        || !owned.is_empty() || !matches!((layout,f.types[value.index()]),
                                            (Kind::Packed, MirTy::Bool | MirTy::I64) | (Kind::Words, MirTy::I64 | MirTy::F64)) {
                                        return None;
                                    }
                                    let flag=constant(&mut f.types,out,i64::from(*layout==Kind::Packed));
                                    out.push(direct(*pushed,"coil_bootstrap_rf_append",&[*place,*place,*value,flag]));
                                    body=next;
                                }
                                _ => return None,
                            }
                            continue;
                        }
                        // The array belongs to the unique receiver. The old field
                        // is never observed as an independent, mutable alias.
                        let [
                            GcBarrier {
                                object: raw,
                                dest: unused,
                                kind: MirGcKind::Safepoint,
                            },
                            ProductLoad {
                                object,
                                slot,
                                dest: array,
                            },
                            keep @ HostInvoke {
                                dest: kept,
                                dest_hi: None,
                                args,
                                ..
                            },
                            ArrayPush {
                                dest: pushed,
                                array: a,
                                value,
                                owned: None,
                            },
                            GcBarrier {
                                object: result,
                                dest: last,
                                kind: MirGcKind::Safepoint,
                            },
                            tail @ ..,
                        ] = rest
                        else {
                            return None;
                        };
                        let [text] = args.as_slice() else {
                            return None;
                        };
                        let (key, left) = objects.get_mut(src)?;
                        if raw != dest
                            || object != src
                            || *slot as usize != *index as usize
                            || a != array
                            || kept != value
                            || result != pushed
                            || !matches!(
                                self.shapes.get(key)?.get(*slot as usize)?,
                                managed::Field::Empty
                            )
                            || !host(keep, "string_keep")
                            || !borrowed.contains(text)
                            || !owned.is_empty()
                            || [dest, array, kept, pushed]
                                .iter()
                                .any(|v| uses[v.index()] != 1)
                            || uses[unused.index()] != 0
                            || uses[last.index()] != 0
                        {
                            return None;
                        }
                        *left = left.checked_sub(2)?;
                        let at = constant(&mut f.types, out, *slot as i64);
                        let lane = constant(&mut f.types, out, -1);
                        out.push(direct(*array, "rf_lane", &[*src, at, lane]));
                        let zero = constant(&mut f.types, out, 0);
                        let end = constant(&mut f.types, out, i64::MAX);
                        let tmp = fresh(&mut f.types);
                        out.push(direct(tmp, "coil_bootstrap_rf_slice", &[*text, zero, end]));
                        out.push(direct(*kept, "rf_require", &[tmp]));
                        watch(&mut f.types, out, *kept);
                        out.push(direct(
                            *pushed,
                            "coil_bootstrap_rf_append",
                            &[*array, *array, *kept, zero],
                        ));
                        out.push(direct(*last, "coil_bootstrap_rf_adopt", &[*pushed, *kept]));
                        out.push(direct(fresh(&mut f.types), "rf_disarm", &[*kept]));
                        body = tail;
                        continue;
                    }
                    Cow {src,dest,field:None,unique:false}
                        if let Some(&(key,_))=objects.get(src) && self.indexed.contains(&key)
                        && let [GcBarrier{object,dest:copy,kind:MirGcKind::Safepoint},tail @ ..]=rest
                        && object==dest && uses[dest.index()]==1=>{
                        let (_,left)=objects.get_mut(src)?;
                        *left=left.checked_sub(1)?;
                        objects.insert(*copy,(key,uses[copy.index()]));
                        out.push(cleanup::copy(*copy,*src));
                        body=tail;
                        continue;
                    }
                    Unary{op:MirUnaryOp::Not,src,dest} if option_reads.contains_key(src)=>{
                        let zero=constant(&mut f.types,out,0);
                        out.push(Cmp{dest:*dest,lhs:*src,rhs:zero,op:MirCmpOp::Eq,ty:MirTy::I64});
                    }
                    Cast{dest,src,to:MirTy::HeapRef,kind:MirCastKind::Word} if identity_reads.contains_key(src)=>{
                        let (edge,source,key)=identity_reads.remove(src)?;
                        if edge!=b.id{return None}
                        objects.insert(*dest,(key,uses[dest.index()]));
                        out.push(cleanup::copy(*dest,source));
                    }
                    Cast{dest,src,to:MirTy::HeapRef,kind:MirCastKind::Word} if option_reads.contains_key(src)=>{
                        let (edge,key)=option_reads.remove(src)?;
                        if edge!=b.id{return None}
                        objects.insert(*dest,(key,uses[dest.index()]));
                        out.push(cleanup::copy(*dest,*src));
                    }
                    Cast{dest,src,to:MirTy::NicheOpt,kind:MirCastKind::Word}
                        if let Some(frame)=indexed_output && frame.optional && rest.is_empty()
                        && matches!(b.term,Some(Terminator::Return{lo:Some(v),..}) if v==*dest)
                        && uses[dest.index()]==1=>{
                        let value=if constants.get(src)==Some(&0){*src}else{
                            let (key,left)=objects.get_mut(src)?;
                            if *key!=frame.key{return None}
                            *left=left.checked_sub(1)?;
                            frame.retain(self,&mut f.types,out,*src)?;
                            frame.slot
                        };
                        f.types[dest.index()]=MirTy::I64;
                        out.push(cleanup::copy(*dest,value));
                        published.insert(*dest);
                    }
                    ProductLoad{object,slot:0,dest} if let Some(frame)=indexed_output && !frame.optional
                        && let [Cow{src,dest:raw,unique:false,field:None},GcBarrier{dest:copy,object:obj,kind:MirGcKind::Safepoint},
                            Call{target,args,dest:record,dest_hi:None,dest_more}]=rest
                        && target.0==frame.key && args.len()==2 && args[0]==*copy && src==dest && raw==obj
                        && dest_more.is_empty() && matches!(b.term,Some(Terminator::Return{lo:Some(v),..}) if v==*record)=>{
                        if ![*dest,*raw,*copy,*record].iter().all(|id|uses[id.index()]==1) || f.types[args[1].index()]!=MirTy::I64{return None}
                        let (owner,left)=objects.get_mut(object)?;
                        if *owner!=frame.key{return None}
                        *left=left.checked_sub(1)?;
                        let managed::Field::Nested(child)=*self.shapes.get(owner)?.first()? else{return None};
                        let at=constant(&mut f.types,out,0);
                        let lane=constant(&mut f.types,out,-1);
                        out.push(direct(*dest,"rf_lane",&[*object,at,lane]));
                        let factory=&bodies.iter().find(|w|w.entry==Some(*target))?.mir;
                        snapshot::Publication{factory,child,source:*dest,index:args[1],target:frame.slot,key:frame.key}.emit(self,&mut f.types,out)?;
                        published.insert(*record);
                        out.push(cleanup::copy(*record,frame.slot));
                        break;
                    }
                    ProductLoad {object,slot,dest} if let Some((key,ptr))=snapshot_output
                        && let [Cow{src,dest:raw,unique:false,field:None},GcBarrier{dest:copy,object:obj,kind:MirGcKind::Safepoint},
                                Call{target,args,dest:record,dest_hi:None,dest_more},Cast{src:wrapped,dest:tag,kind:MirCastKind::Word,to:MirTy::NicheRes}]=rest
                        && target.0==key && args.len()==2 && args[0]==*copy && src==dest && raw==obj && wrapped==record
                        && dest_more.is_empty() && matches!(b.term,Some(Terminator::Return{lo:Some(v),hi:None,..}) if v==*tag) => {
                        if ![*dest,*raw,*copy,*record,*tag].iter().all(|id|uses[id.index()]==1) || !owned.is_empty(){return None}
                        let (owner,left)=objects.get_mut(object)?;
                        *left=left.checked_sub(1)?;
                        let managed::Field::Nested(child)=*self.shapes.get(owner)?.get(*slot as usize)? else{return None};
                        let index=args[1];
                        if payloads.integer(index){payloads.integer_use(index,b.id)?;}
                        else if f.types[index.index()]!=MirTy::I64{return None}
                        let at=constant(&mut f.types,out,*slot as i64);
                        let lane=constant(&mut f.types,out,-1);
                        out.push(direct(*dest,"rf_lane",&[*object,at,lane]));
                        let factory=&bodies.iter().find(|w|w.entry==Some(*target))?.mir;
                        snapshot::Publication{factory,child,source:*dest,index,target:ptr,key}.emit(self,&mut f.types,out)?;
                        self.indexed.insert(key);
                        payloads.publish(*tag,ptr);
                        break;
                    }
                    ProductLoad { object, slot, dest } if objects.contains_key(object) => {
                        let (key, left) = objects.get_mut(object)?;
                        *left = left.checked_sub(1)?;
                        match (
                            self.shapes.get(key)?.get(*slot as usize)?,
                            f.types[dest.index()],
                        ) {
                            (
                                managed::Field::Input(_) | managed::Field::Literal(_) | managed::Field::Text,
                                MirTy::HeapRef,
                            ) => {
                                borrowed.insert(*dest);
                                slices.insert(*dest);
                                // A record projection is valid until its owner changes.
                                // Copy at the immediately following keep, before
                                // any other user or replacement can intervene.
                                if uses[dest.index()] == 1
                                    && let [keep @ HostInvoke { dest: saved, args, dest_hi: None, .. },
                                        ArrayPush { value, owned: None, .. }, ..] = rest
                                    && host(keep, "string_keep") && args.as_slice() == [*dest]
                                    && saved == value && uses[saved.index()] == 1
                                {
                                    copyable_text.insert(*dest);
                                }
                                projections.insert(*dest);
                            }
                            (managed::Field::Nested(key),MirTy::HeapRef)
                                if uses[dest.index()]==1 && (matches!(rest.iter().find(|i| !matches!(i, Const{..}) && !matches!(i,ProductLoad{object:other,..} if other==object)),
                                    Some(Call{args,..}) if args.contains(dest))
                                    || matches!(rest.first(),Some(ProductLoad {object,..}) if object==dest)) =>
                            {
                                objects.insert(*dest,(*key,1));
                            }
                            (managed::Field::Bound(_,Kind::Stream),MirTy::HeapRef)=>{streams.insert(*dest);}
                            (managed::Field::Bound(_,Kind::Rows),MirTy::HeapRef) if uses[dest.index()]==1=>{
                                arrays.insert(*dest);
                                local.managed.insert(*dest);
                                local.inputs.insert(*dest);
                            }
                            (managed::Field::Scalar(_)|managed::Field::Bound(_,Kind::Word), MirTy::I64 | MirTy::Bool) => (),
                            (managed::Field::Number(expected),ty) if *expected==ty => (),
                            (managed::Field::ZeroWords(_), MirTy::HeapRef)
                                if uses[dest.index()]==1 && matches!(rest.first(),Some(Call{args,..}) if args.as_slice()==[*dest])=>{
                                short_loans.insert(*dest);
                                scalars.insert(*dest);
                            }
                            (managed::Field::ZeroWords(_), MirTy::HeapRef)
                                if uses[dest.index()]==1 && matches!(rest.iter().find(|i| !matches!(i,Const{..})),
                                     Some(ArrayLen{array,..}|Index{array,..}) if array==dest)=>{
                                scalars.insert(*dest);
                            }
                            (managed::Field::Data(layout, _), MirTy::HeapRef)
                                if uses[dest.index()] == 1 && (
                                    // Index arithmetic cannot rebind the projected field.
                                    // Stop before any store, call or other effect.
                                    matches!(rest.iter().find(|i| !matches!(i,Const{..}|ProductLoad{..}|
                                        Bin{op:MirBinOp::Add|MirBinOp::Sub|MirBinOp::Mul,ty:MirTy::I64,..})),
                                        Some(ArrayLen{array,..} | Index{array,..}) if array == dest)
                                    || matches!(layout,Kind::Packed|Kind::Words) && matches!(rest.first(),
                                        Some(Cow{src,unique:false,field:None,..}) if src==dest)) =>
                            {
                                match layout {
                                    Kind::Words => scalars.insert(*dest),
                                    Kind::Packed => packed.insert(*dest),
                                    _ => return None,
                                };
                            }
                            (managed::Field::Empty, MirTy::HeapRef)
                                if self.checked_index && uses[dest.index()]==1
                                && matches!(rest.first(),Some(Index{array,dest:v,..})
                                    if array==dest && f.types[v.index()]==MirTy::HeapRef
                                    && ((reads[v.index()]>0 && reads[v.index()]==uses[v.index()])
                                    || (text_element && rest.len()==1 && uses[v.index()]==1 &&
                                        matches!(b.term,Some(Terminator::Return{lo:Some(x),hi:None,ref more}) if x==*v && more.is_empty())))) => {
                                // Pin the initialized prefix including its ownership
                                // chain for the lifetime of this indexed borrow.
                                let at=constant(&mut f.types,out,*slot as i64);
                                let lane=constant(&mut f.types,out,-1);
                                let source=fresh(&mut f.types);
                                out.push(direct(source,"rf_lane",&[*object,at,lane]));
                                let slot=views.slot(&mut f.types);
                                out.push(direct(*dest,"rf_copy_view",&[slot,source]));
                                text_tables_read.insert(*dest);
                                body=rest;
                                continue;
                            }
                            (managed::Field::Vacant, MirTy::HeapRef)
                                if uses[dest.index()]==1 && matches!(rest.first(), Some(ArrayLen{array,..}) if array==dest)=>{
                                arrays.insert(*dest);
                            }
                            (managed::Field::Empty, MirTy::HeapRef)
                                if uses[dest.index()] == 1
                                    && (matches!(rest.first(), Some(ArrayLen{array,..}) if array==dest)|| rest.iter().any(|i|launch==Some(i.dest())&&host(i,"process_spawn")&&i.operands().contains(dest))) =>
                            {
                                arrays.insert(*dest);
                            }
                            _ => return None,
                        }
                        let at = constant(&mut f.types, out, *slot as i64);
                        let lane = constant(&mut f.types, out, -1);
                        out.push(direct(*dest, "rf_lane", &[*object, at, lane]));
                    }
                    ProductLoad { object, slot, dest } if products.contains_key(object) => {
                        let (layout,slots,left)=products.get_mut(object)?;
                        *left=left.checked_sub(1)?;
                        match (*slot,f.types[dest.index()]) {
                            (0, MirTy::I64) if *layout == product::Layout::IntText => out.push(cleanup::copy(*dest,*object)),
                            (_, MirTy::HeapRef) => {
                                let lane = layout.text_lane(*slot as usize)?;
                                out.push(direct(*dest,"coil_bootstrap_rf_borrow_text",&[slots[lane]]));
                                borrowed.insert(*dest);
                                slices.insert(*dest);
                                projections.insert(*dest);
                                copyable_text.insert(*dest);
                            }
                            (2, MirTy::Bool) if *layout == product::Layout::TextTextBool => {let zero=constant(&mut f.types,out,0); out.push(Cmp{dest:*dest,op:MirCmpOp::Ne,ty:MirTy::I64,lhs:*object,rhs:zero});}
                            _=>return None,
                        }
                    }
                    ProductLoad { object, slot, dest } if fields.contains_key(object) => {
                        let (words, count): &mut ([ValueId; 2], usize) = fields.get_mut(object)?;
                        if text_fields.contains(&words[0]) {
                            if *slot != 0 || f.types[dest.index()] != MirTy::HeapRef {
                                return None;
                            }
                            *count = count.checked_sub(1)?;
                            slices.insert(*dest);
                            borrowed.insert(*dest);
                            out.push(cleanup::copy(*dest, words[1]));
                            body = rest;
                            continue;
                        }
                        if scalar_fields.contains(&words[0]) && *slot != 0 {
                            return None;
                        }
                        if scalar_fields.contains(&words[0]) && f.types[dest.index()] == MirTy::Bool {
                            *count = count.checked_sub(1)?;
                            let zero = constant(&mut f.types, out, 0);
                            out.push(Cmp { dest: *dest, op: MirCmpOp::Ne, ty: MirTy::I64, lhs: words[0], rhs: zero });
                            body = rest;
                            continue;
                        }
                        if message_fields.contains(&words[0]) && *slot != 1 {
                            return None;
                        }
                        if lane_ids.contains(&words[0]) || message_fields.contains(&words[0]) {
                            if f.types[dest.index()] != MirTy::HeapRef {
                                return None;
                            }
                            slices.insert(*dest);
                            borrowed.insert(*dest);
                        } else if f.types[dest.index()] != MirTy::I64 {
                            return None;
                        }
                        *count = count.checked_sub(1)?;
                        out.push(cleanup::copy(*dest, *words.get(*slot as usize)?));
                    }
                    Unary {
                        op: MirUnaryOp::Not,
                        src,
                        dest,
                    } if pairs.contains_key(src) => {
                        let words = pairs.remove(src)?;
                        if uses[src.index()] == 2 {
                            let Some(Terminator::Br {
                                cond, not_taken, ..
                            }) = b.term
                            else {
                                return None;
                            };
                            if cond != *dest
                                || preds[not_taken.index()] != 1
                                || unpack.insert(not_taken, (*src, words)).is_some()
                            {
                                return None;
                            }
                        } else if uses[src.index()] != 1 {
                            return None;
                        }
                        out.push(i.clone());
                    }
                    Call {
                        dest,
                        target,
                        args,
                        dest_hi,
                        dest_more,
                    } if dest_more.is_empty() => {
                        if let Some(callee) = bodies.iter().find(|w| w.entry == Some(*target)) {
                            self.failure.push_str(" to ");
                            self.failure.push_str(&callee.name);
                        }
                        let mut indexed = vec![];
                        let mut inline_args=Vec::new();
                        // Materialize a writable place only for a new empty
                        // vector whose first use is this unaliased argument.
                        let mut candidates=BTreeMap::new();
                        for (j,a) in args.iter().enumerate(){
                            if let Some((block,pos))=vacant.remove(a)
                                && block==b.id && !local.escape.contains(a)
                                && args.iter().filter(|v|*v==a).count()==1
                                && out.get(pos+1..)?.iter().all(|i|!i.operands().contains(a)){
                                candidates.insert(j,pos);
                            }
                        }
                        for a in args {
                            if let Some(array) = indexed_calls.remove(a) {
                                indexed.push(array);
                            }
                            if local.managed.contains(a) && unique.contains(a) && observed[a.index()] != 1 {
                                return None;
                            }
                        }
                        let mut kinds = vec![];
                        let mut consumed = vec![];
                        for v in args {
                            if empty.remove(v) {
                                if !empty_rows.remove(v) { return None; }
                                // Empty vector literals take the same caller-owned
                                // place as Vec::new. Never pass a null writable slot.
                                let slot=views.slot(&mut f.types);
                                let zero=constant(&mut f.types,out,0);
                                out.push(direct(*v,"rf_copy_view",&[slot,zero]));
                                arrays.insert(*v);
                            }
                            if f.types[v.index()] == MirTy::MaybeObj
                                && number_edges.get(v).is_some_and(|&ok|dominators.dominates(ok,b.id))
                            {
                                let callee=&bodies.iter().find(|w|w.entry==Some(*target))?.mir;
                                if callee.ty(*callee.params.get(kinds.len())?)!=MirTy::I64{return None}
                                kinds.push(Kind::Word);
                                continue;
                            }
                            if let Some(&target)=keys.get(v){ kinds.push(Kind::Key(target));continue;}
                            if dynamic_tags.remove(v){kinds.push(Kind::DynamicTag);continue;}
                            if let Some(tag)=variants.remove(v) {
                                kinds.push(Kind::Fieldless(tag));
                                continue;
                            }
                            kinds.push(if let Some((_,left))=owners.get_mut(v){
                                *left=left.checked_sub(1)?;
                                Kind::BlockList
                            }else if let Some(layout)=payloads.inline_shape(*v){
                                inline_args.push((kinds.len(),payloads.inline_fields(*v)?));
                                Kind::Inline(layout)
                            }else if payloads.contains(v){
                                payloads.integer_use(*v,b.id)?;
                                Kind::Word
                            }else if let Some((key, left)) = objects.get_mut(v) {
                                *left = left.checked_sub(1)?;
                                if exclusive.contains(v) {
                                    Kind::Exclusive(*key)
                                } else {
                                    Kind::Record(*key)
                                }
                            } else if pairs.remove(v).is_some() {
                                if uses[v.index()] != 1 {
                                    return None;
                                }
                                Kind::Presence
                            } else if let Some(key)=record_rows.get(v) {
                                Kind::RecordRows(*key)
                            } else if streams.contains(v) {
                                Kind::Stream
                            } else if pair_rows.ids.contains(v) {
                                pair_rows.read(*v);
                                Kind::PairRows
                            } else if local.managed.contains(v) {
                                Kind::Rows
                            } else if scalars.contains(v) {
                                Kind::Words
                            } else if packed.contains(v) {
                                Kind::Packed
                            } else if arrays.contains(v) {
                                Kind::Vector
                            } else if bytes.contains_key(v) {
                                Kind::Bytes
                            } else if tables.contains(v) {
                                Kind::Table
                            } else if borrowed.contains(v) {
                                Kind::Text
                            } else if owned.remove(v) {
                                consumed.push(*v);
                                Kind::Text
                            } else if matches!(f.types[v.index()], MirTy::I64 | MirTy::Bool) {
                                Kind::Word
                            } else if f.types[v.index()] == MirTy::F64 {
                                Kind::Float
                            } else {
                                return None;
                            });
                        }
                        // A text argument may be short-lived only when all input
                        // vectors are checked as immutable and the result proves
                        // that it owns the copies. Normalize empty and backed
                        // vector arguments before consulting the function cache.
                        let row_call = self.checked_index && matches!(f.types[dest.index()], MirTy::HeapRef | MirTy::NicheRes | MirTy::Bool)
                            && kinds.contains(&Kind::Text)
                            && kinds.iter().any(|k| matches!(k,Kind::Vector|Kind::Rows))
                            && kinds.iter().all(|k| matches!(k,Kind::Vector|Kind::Rows|Kind::Text|Kind::Word));
                        if row_call {
                            for k in &mut kinds { if *k==Kind::Vector { *k=Kind::Rows; } }
                        }
                        // A read-only status helper can receive either borrowed rows or
                        // rows with managed backing. Use the stricter view proof for both:
                        // pin indexed owners, copy kept strings, reject stores and aliases.
                        if kinds.iter().any(|k|matches!(k,Kind::Key(_))) || args.iter().any(|v|scratch_rows.contains(v))
                            || kinds==[Kind::Vector] && keyed::reserves(&bodies.iter().find(|w|w.entry==Some(*target))?.mir,bodies) {
                            for (k,a) in kinds.iter_mut().zip(args) {
                                if *k==Kind::Vector { *k=Kind::Rows; }
                                if *k==Kind::Rows && scratch_rows.contains(a) {
                                    if args.iter().filter(|v|*v==a).count()!=1 {return None}
                                    *k=Kind::WorkRows;
                                }
                            }
                        }
                        if kinds.contains(&Kind::Vector) {
                            let f = &bodies.iter().find(|b| b.entry == Some(*target))?.mir;
                            if matches!((f.ret_ty,f.ret_hi_ty),
                                (Some(MirTy::I64),Some(MirTy::I64)) | (Some(MirTy::Bool),None))
                                && reads_only(f, &kinds)
                            {
                                for kind in &mut kinds {
                                    if *kind == Kind::Vector {
                                        *kind = Kind::Rows;
                                    }
                                }
                            }
                        }
                        for (&j, &pos) in &candidates {
                            if kinds[j] == Kind::Vector && uses[args[j].index()] == 1
                                && matches!(&out[pos], Const { dest, c: MirConst::I64(0) } if *dest == args[j])
                                && let Some(k) = self.empty_contract(*target, j, bodies)
                            {
                                kinds[j] = k;
                            }
                        }
                        // A fresh empty input must get its established element
                        // layout first (it might stand for pairs, not strings).
                        // A multi-input builder must then check all views as
                        // potentially owned, even on an initially empty prefix.
                        let combines_rows = self.checked_index && f.types[dest.index()] == MirTy::HeapRef
                            && kinds.len() >= 2 && kinds.iter().all(|k| matches!(k, Kind::Vector | Kind::Rows))
                            && bodies.iter().find(|b| b.entry == Some(*target))?.mir.blocks.iter()
                                .any(|b| b.insts.iter().any(|i| matches!(i, ArrayPush { .. })));
                        if combines_rows {
                            kinds.fill(Kind::Rows);
                        }
                        // A backedge may reveal a managed input only after the
                        // call. The Rows contract already forbids escaping or
                        // mutating it. Record every other potential escape.
                        for (a, kind) in args.iter().zip(&kinds) {
                            if !local.managed.contains(a) && !matches!(kind,Kind::Rows|Kind::PairRows) {
                                local.escape.insert(*a);
                            }
                        }
                        let row_result = self.checked_index && dest_hi.is_some()
                            && kinds.contains(&Kind::Rows)
                            && kinds.iter().all(|k|matches!(k,Kind::Rows|Kind::Text|Kind::Word));
                        // A temporary argument cannot be retained by a caller-visible vector.
                        if !consumed.is_empty()
                            && (text_pair
                                || !row_result && !row_call && kinds.iter().any(|k| matches!(k, Kind::Vector | Kind::Rows)))
                        {
                            return None;
                        }
                        if let Some(shape) = constructors.remove(dest) {
                            if !frames.contains_key(dest) && kinds.iter().any(|k| *k != Kind::Text) {
                                return None;
                            }
                            // A complete constructor copies indexed text before any mutation.
                            if !owned.is_empty() {
                                return None;
                            }
                            for v in &consumed {
                                watch(&mut f.types, out, *v);
                            }
                            for field in &shape {
                                if let managed::Field::Data(layout, Some((init, _))) = field
                                    && self.function(*init, vec![Kind::Word], vec![], bodies)? != *layout
                                {
                                    return None;
                                }
                            }
                            if dynamic_constructors.contains_key(dest) {
                                managed::repeated(&shape, &mut f.types, out, &mut views, *dest)?;
                                repeated_records.insert(*dest);
                            } else {
                                let actual;
                                let args=if let Some(plan)=frames.remove(dest) {
                                    actual=plan.arguments(self,bodies,&kinds,args,&mut f.types,out,&mut views)?;
                                    exclusive.insert(*dest);
                                    &actual
                                }else{args};
                                managed::construct(
                                    self,
                                    &shape,
                                    &mut f.types,
                                    out,
                                    &mut views,
                                    *dest,
                                    args,
                                )?;
                            }
                            for v in consumed.into_iter().rev() {
                                out.push(direct(fresh(&mut f.types), "rf_unwatch", &[v]));
                            }
                            self.shapes.insert(target.0, shape);
                            objects.insert(*dest, (target.0, uses[dest.index()]));
                            // These slots drain through rf_exit. Only user drop hooks need the no-unwind proof.
                            body = rest;
                            continue;
                        }
                        let facts = args
                            .iter()
                            .enumerate()
                            .filter_map(|(i, v)| constants.get(v).map(|n| (i, *n)))
                            .collect();
                        let has_slice = args.iter().any(|v| slices.contains(v));
                        // Rows inputs cannot be written through aliases (LocalRows::closed).
                        // Require an owned diagnostic or a scalar on the way back.
                        let row_status=(has_slice || !consumed.is_empty()) && !row_call && row_result;
                        if has_slice && !row_status && !row_call && kinds.iter().any(|k| matches!(k, Kind::Vector | Kind::Rows))
                        {
                            // Allow read-only searches. Neither a store nor another
                            // call may capture the borrow in a caller-visible vector.
                            let callee = &bodies.iter().find(|w| w.entry == Some(*target))?.mir;
                            if !reads_only(callee, &kinds) && (callee.ret_ty != Some(MirTy::Bool)
                                || !callee.blocks.iter().flat_map(|b| &b.insts).all(|i| {
                                    matches!(
                                        i,
                                        Const { .. }
                                            | Phi { .. }
                                            | ArrayLen { .. }
                                            | Index { .. }
                                            | StrEq { .. }
                                            | Cmp { .. }
                                            | Bin { .. }
                                            | Unary { .. }
                                    )
                                }))
                            {
                                return None;
                            }
                        }
                        let may_store =
                            kinds.iter().any(|k| matches!(k, Kind::Vector | Kind::Rows));
                        let mut guard = None;
                        if self.checked_index && self.startup.sdl_owner
                            && let [p] = args.as_slice()
                            && kinds == [Kind::Word]
                            && native_owner::disposer(&bodies.iter().find(|w| w.entry == Some(*target))?.mir, bodies).is_some()
                        {
                            let previous = old.len().checked_sub(body.len())?.checked_sub(1)?;
                            if constants.get(p) != Some(&0)
                                && (uses[p.index()] != 1 || !native_owner::acquired(&old[previous], *p)) {
                                self.failure.push_str(" requires a direct owned SDL pointer or null");
                                return None;
                            }
                            kinds[0] = Kind::NativeOwner;
                            guard = Some(*p);
                        }
                        let caller = self.failure.clone();
                        let passes_record = kinds
                            .iter()
                            .any(|k| matches!(k, Kind::Record(_) | Kind::Exclusive(_)));
                        let immediate = args.iter().any(|a| short_loans.remove(a));
                        let short_loan = immediate || args.iter().any(|v| repeated_records.contains(v));
                        // A repeated, independently rooted snapshot can be the
                        // receiver of another retained lookup. Do not extend
                        // the single-call loan from a reused scratch slot.
                        let nested_key = match kinds.as_slice() {
                            [Kind::Record(key), Kind::Text | Kind::Word]
                                if !immediate && repeated_records.contains(&args[0])
                                    && backedges.iter().any(|edge| edge.contains(&bid)) => Some(*key),
                            _ => None,
                        };
                        if short_loan && !kinds.iter().all(|kind| matches!(kind,Kind::Record(_)|Kind::Text|Kind::Word|Kind::Words)){return None;}
                        let borrows_records=kinds.iter().any(|k|matches!(k,Kind::RecordRows(_)) || matches!(k,Kind::Inline(s) if !s.is_variant()));
                        let mut packed_output=None;
                        if let Some(&kind @ Kind::Method(..))=outputs.get(dest) {
                            if kinds != [Kind::Text, Kind::Text] {return None}
                            kinds[0]=kind;
                        }else if let Some(&kind)=outputs.get(dest) {
                            if kinds==[Kind::Stream,Kind::Packed] {
                                let ptr=fresh(&mut f.types);
                                let len=fresh(&mut f.types);
                                out.push(direct(ptr,"rf_items",&[args[1]]));
                                out.push(direct(len,"rf_view_length",&[args[1]]));
                                packed_output=Some((ptr,len));
                            } else if kinds!=[Kind::Stream,Kind::Bytes]{return None}
                            kinds=vec![kind,Kind::Bytes];
                        }
                        // Direct stream monomorphization can share the same
                        // write_all body as an open file. Pass a tagged writer
                        // capability, keeping the source retry loop unchanged.
                        let stream_writer = self.linux_gnu_x64 && self.sync_output
                            && self.checked_index && kinds == [Kind::Stream, Kind::Bytes];
                        if stream_writer {
                            kinds[0] = Kind::Writer;
                            self.retry_output = true;
                        }
                        // A typed predicate can only observe a pinned row.
                        // Check every vector parameter against the existing
                        // read-only proof before allowing an indexed loan.
                        let row_predicate = !indexed.is_empty()
                            && f.types[dest.index()] == MirTy::Bool
                            && kinds.iter().all(|k| matches!(k, Kind::Rows | Kind::Text | Kind::Word))
                            && (!kinds.contains(&Kind::Rows)
                                || reads_only(&bodies.iter().find(|b| b.entry == Some(*target))?.mir, &kinds));
                        let row_and_text = kinds.len() == 2 && kinds.contains(&Kind::Rows)
                            && kinds.contains(&Kind::Text);
                        let borrows_product = args.iter().any(|a| product_loans.contains(a));
                        if borrows_product && !kinds.iter().all(|k| matches!(k, Kind::Word | Kind::Text)) {
                            return None;
                        }
                        // An owned tagged error has no borrow of its receiver.
                        // Keep any writable or nested receiver on the stricter path.
                        let read_only_record = passes_record && kinds.iter().all(|kind| match kind {
                            Kind::Record(key) => self.shapes.get(key).is_some_and(|fields|
                                fields.iter().all(|f| matches!(f, managed::Field::Text | managed::Field::Number(_)))),
                            Kind::Word | Kind::Text => true,
                            _ => false,
                        });
                        let returned = self.function(*target, kinds, facts, bodies)?;
                        if borrows_product && !matches!(returned, Kind::Word | Kind::Owned | Kind::OwnedTagged | Kind::TextResult) {
                            return None;
                        }
                        self.failure = format!("{caller}: cannot forward {returned:?} (temporary={}, slice={has_slice}, rows={row_call})", !consumed.is_empty());
                        if row_status && !matches!(returned,Kind::OwnedTagged|Kind::ScalarPair) {return None}
                        let owns_added = matches!(returned, Kind::VectorResult | Kind::Rows) && self.row_appends.contains_key(&target.0);
                        if !owns_added && args.iter().any(|a| local.managed.contains(a) && unique.contains(a)) { return None; }
                        // row_call normalized vectors to immutable Rows. A
                        // predicate cannot publish a writer. TextResult lanes
                        // own their text. Pin the indexed argument below.
                        let may_store = may_store && !(row_call && matches!(returned, Kind::TextResult | Kind::Word));
                        if row_call && !owns_added && (has_slice || !consumed.is_empty())
                            && !matches!(returned, Kind::Owned | Kind::IndependentRows | Kind::ScalarTextResult | Kind::TextResult | Kind::Word) {
                            return None;
                        }
                        if borrows_records && !matches!(returned,Kind::IndependentRows|Kind::Word|Kind::Owned){return None;}
                        if short_loan && !matches!(returned,Kind::Word | Kind::Owned | Kind::TextResult)
                            && !matches!(returned, Kind::Indexed { key, optional: false } if nested_key == Some(key)) {
                            return None;
                        }
                        if pending_options.remove(dest) && !matches!(returned,Kind::Tagged|Kind::OwnedTagged){return None;}
                        if returned==Kind::ScalarPair {
                            pending_pairs.remove(&(*dest,(*dest_hi)?));
                        }
                        if let Some(writes) = self.row_appends.get(&target.0) {
                            for &j in writes {
                                let a = args[j];
                                if args.iter().filter(|v| **v == a).count() != 1 { return None; }
                                if let Some(&pos) = candidates.get(&j) {
                                    let zero = fresh(&mut f.types);
                                    let slot = views.slot(&mut f.types);
                                    if !matches!(&out[pos], Const {dest,c:MirConst::I64(0)} if *dest==a) { return None; }
                                    out[pos] = Const {dest:zero,c:MirConst::I64(0)};
                                    out.push(direct(a,"rf_copy_view",&[slot,zero]));
                                } else if !(unique.contains(&a) && observed[a.index()] == 1)
                                    && (!local.managed.contains(&a) || (uses[a.index()] != 1 && !last_row_call.contains(&(*dest, a)))) {
                                    self.failure = format!("{caller}: writable row argument {j} needs an owned caller place ({} uses)",uses[a.index()]);
                                    return None;
                                }
                                local.managed.insert(a);
                                local.writes.insert(a);
                            }
                        }
                        if let Some(writes)=self.row_writers.get(&target.0){
                            for j in writes{
                                self.failure=format!("{} block {bid}: writable text vector needs a fresh caller place", f.name);
                                let pos=*candidates.get(j)?;
                                let a=args[*j];
                                let zero=fresh(&mut f.types);
                                let slot=views.slot(&mut f.types);
                                if !matches!(&out[pos],Const{dest,c:MirConst::I64(0)} if *dest==a){return None;}
                                out[pos]=Const{dest:zero,c:MirConst::I64(0)};
                                out.push(direct(a,"rf_copy_view",&[slot,zero]));
                                local.escape.remove(&a);
                                local.managed.insert(a);
                            }
                        }
                        if passes_record && !short_loan && !(read_only_record && returned==Kind::OwnedTagged) && !matches!(returned, Kind::RecordIdentity(_) | Kind::Indexed{..} | Kind::Structured(_) | Kind::Word | Kind::Owned|Kind::Child|Kind::ExitCode) {
                            return None;
                        }
                        self.failure = format!(
                            "{caller}: {returned:?} result use count {}",
                            uses[dest.index()]
                        );
                        let detached_rows=returned==Kind::VectorResult && !may_store && self.independent_results.contains(&target.0);
                        if detached_rows || returned == Kind::IndependentRows {
                            origins.define(*dest, []);
                        } else if matches!(returned, Kind::VectorResult | Kind::Rows)
                            && let Some(sources) = self.row_sources.get(&target.0) {
                            origins.define(*dest, sources.iter().map(|&index| args[index]));
                        }
                        owns_added_rows &= owns_added || detached_rows ||
                            !matches!(returned, Kind::Vector | Kind::Rows | Kind::VectorResult);
                        independent &= detached_rows ||
                            !matches!(returned, Kind::Vector | Kind::Rows | Kind::VectorResult);
                        // A private enum result copies every error before frame
                        // cleanup. Pin an indexed source through that copy.
                        let copies_error=shape.is_some_and(|s|s.form==structured::Form::VariantText)
                            && returned==Kind::Tagged && !backedges.iter().any(|edge|edge.contains(&bid));
                        // A unary synchronous status call cannot retain the indexed
                        // row in its result or in another argument. Keep the backing
                        // view pinned through every partial write and wait.
                        let sync_borrow = self.sync_output && returned == Kind::IoStatus && args.len() == 1;
                        // The checked single-writer proof excludes borrowed
                        // pushes. Keep the source prefix alive through every
                        // comparison, copy and possible destination growth.
                        let copied_row = row_and_text && returned == Kind::Rows && owns_added;
                        if copied_row || !may_store && (copies_error || sync_borrow || row_predicate && returned == Kind::Word || matches!(returned, Kind::OwnedTagged | Kind::TextResult | Kind::IndependentRows | Kind::ScalarTextResult | Kind::TwoTextResult | Kind::TextBoolResult) || matches!(returned,Kind::Structured(s) if s.form==structured::Form::Integer)) {
                            // The verified wide result transfers watched owners,
                            // never the indexed borrow. Pin the prefix across
                            // the call even if a receiver field gets replaced.
                            for array in indexed {
                                let pin=views.slot(&mut f.types);
                                out.push(direct(fresh(&mut f.types),"rf_copy_view",&[pin,array]));
                            }
                        } else if may_store || returned != Kind::Owned {
                            local.escape.extend(indexed);
                        }
                        // The callee must return a static literal on every
                        // returning edge. No argument can own that storage.
                        let literal_result = returned==Kind::Text && !may_store &&
                            bodies.iter().find(|w|w.entry==Some(*target))?.mir.blocks.iter().all(|block| {
                                match block.term {
                                    Some(Terminator::Return{lo:Some(v),hi:None,..}) =>
                                        block.insts.iter().any(|i|matches!(i,String{dest,..} if *dest==v)),
                                    Some(Terminator::Return{..})=>false,
                                    _=>true,
                                }
                            });
                        // Optional scalar pairs carry no reference back into the input.
                        if has_slice && (may_store || returned!=Kind::Pair) && returned!=Kind::ErrorOnly && !detached_rows && !owns_added && !literal_result
                            // VariantText copies the error before returning and
                            // its success lanes contain only integer values.
                            && (may_store || !matches!(returned, Kind::Structured(s)
                                if matches!(s.form, structured::Form::Raw | structured::Form::VariantText)))
                            && !matches!(
                                returned,
                                Kind::Word
                                    | Kind::ScalarTextResult
                                    | Kind::TwoTextResult | Kind::TextBoolResult
                                    | Kind::TextResult
                                    | Kind::TextProduct(_)
                                    | Kind::PairRows
                                    | Kind::TextPair
                                    | Kind::IndependentRows
                                    | Kind::Owned
                                    | Kind::OwnedTagged
                                    | Kind::Tagged
                                    | Kind::IoStatus
                                    | Kind::ByteResult
                                    | Kind::FileText
                            )
                        {
                            return None;
                        }
                        if (matches!(returned, Kind::Structured(s) if s.form==structured::Form::Integer) || matches!(returned, Kind::ScalarPair | Kind::Tagged | Kind::OwnedTagged | Kind::IoStatus|Kind::ExitCode|Kind::FallibleWord))
                            != dest_hi.is_some()
                        {
                            return None;
                        }
                        let mut ignored_edge = None;
                        let mut file_projection=None;
                        match returned {
                            Kind::NativeImage(id) if consumed.is_empty() && f.types[dest.index()]==MirTy::HeapRef => {
                                native_projections.register(*dest,id,uses[dest.index()]);
                            }
                            Kind::ProcTable(slots)=>{
                                let [instance]=args.as_slice() else{return None};
                                let [ProductLoad{dest:flag,object,slot:0}]=rest else{return None};
                                let Some(Terminator::Br{cond,taken,..})=b.term else{return None};
                                if *flag!=cond || object!=dest || uses[dest.index()]!=2 || preds[taken.index()]!=1
                                    || taken.index()<=bid || dest_hi.is_some() || !dest_more.is_empty(){return None}
                                self.failure=format!("{} block {bid}: dispatch table requires a guarded call on the same instance",f.name);
                                let (op,addr)=loader::consumer(&old[..old.len()-2],successors.get(&taken)?,(*dest,*instance),slots,&uses,&factories,&self.startup.layouts)?;
                                let spare=fresh(&mut f.types);
                                let (create,destroy)=if op==loader::Command::Create{(addr,spare)}else{(spare,addr)};
                                f.types[addr.index()]=MirTy::I64;
                                instance_procs.insert(addr,op);
                                table_loads.insert(addr);
                                out.push(Call{dest:*flag,dest_hi:Some(create),dest_more:vec![destroy],target:*target,args:args.clone()});
                                break;
                            }
                            Kind::FileText if self.checked_index && f.types[dest.index()]==MirTy::NicheRes
                                && uses[dest.index()]==1=>{
                                // The error is opaque. Only eliminate an immediate,
                                // verified .ok() that discards it on the error edge.
                                let [Call{dest:id,target,args:params,dest_hi:None,dest_more},Unary{dest:test,op:MirUnaryOp::Not,src}]=rest else{return None};
                                let Some(Terminator::Br{cond,taken,not_taken})=b.term else{return None};
                                if !dest_more.is_empty() || params.as_slice()!=[*dest] || src!=id || *test!=cond ||
                                   uses[id.index()]!=2 || taken==not_taken || preds[not_taken.index()]!=1 || not_taken.index()<=bid{return None}
                                result::projects_ok(bodies,*target)?;
                                f.types[dest.index()]=MirTy::I64;
                                f.types[id.index()]=MirTy::I64;
                                ok_texts.insert(not_taken,*id);
                                file_projection=Some((*id,*test));
                            }
                            Kind::FileText
                                if f.types[dest.index()] == MirTy::NicheRes
                                    && uses[dest.index()] == 2 =>
                            {
                                let next = channel::success(rest, b.term.as_ref()?, *dest, &preds)?;
                                if niche_result && direct_returns.get(&next) == Some(dest) {
                                    // Only the success arm is representation-compatible.
                                    // The file error stays opaque and must be remapped.
                                    let Some(Terminator::Br { taken, .. }) = b.term else { return None };
                                    if taken == next || next.index() <= bid { return None; }
                                    text_returns.insert(*dest);
                                } else {
                                    ok_texts.insert(next, *dest);
                                }
                                f.types[dest.index()] = MirTy::I64;
                            }
                            Kind::ByteResult
                                if f.types[dest.index()] == MirTy::NicheRes
                                    && matches!(uses[dest.index()], 2 | 3) =>
                            {
                                if uses[dest.index()] == 3 {
                                    let Some(Terminator::Br { taken, .. }) = b.term else {
                                        return None;
                                    };
                                    if !niche_result
                                        || direct_returns.get(&taken) != Some(dest)
                                        || preds[taken.index()] != 1
                                    {
                                        return None;
                                    }
                                    opaque_errors.insert(*dest);
                                }
                                let next = channel::success(rest, b.term.as_ref()?, *dest, &preds)?;
                                ok_bytes.insert(next, *dest);
                                f.types[dest.index()] = MirTy::I64;
                            }
                            Kind::Child => {
                                if !owned.is_empty() || !consumed.is_empty() {
                                    return None;
                                }
                                if !processes.starts.remove(dest) {
                                    if !helper
                                        || !niche_result
                                        || !rest.is_empty()
                                        || uses[dest.index()] != 1
                                        || !matches!(b.term,Some(Terminator::Return{lo:Some(v),hi:None,..})if v==*dest)
                                    {
                                        return None;
                                    }
                                    launch = Some(*dest);
                                }
                                f.types[dest.index()] = MirTy::I64;
                            }
                            Kind::ExitCode => {}
                            // The verified writer returns only two scalar lanes. Keep
                            // the call and argument drops even if neither lane is read.
                            Kind::IoStatus if uses[dest.index()] == 0 && uses[(*dest_hi)?.index()] == 0 => {}
                            Kind::IoStatus => {
                                let hi = (*dest_hi)?;
                                if rest.is_empty()
                                    && matches!(&b.term,Some(Terminator::Return{lo:Some(v),hi:Some(tag),more}) if v==dest && *tag==hi && more.is_empty())
                                    && uses[dest.index()] == 1
                                    && uses[hi.index()] == 1
                                {
                                    io_returns.insert(*dest, hi);
                                } else {
                                    // No host error payload crosses into general text code.
                                    if let Some(tag)=forwarded_io.get(dest) && uses[dest.index()]==1{io_returns.insert(*dest,*tag);}
                                    let [
                                        Const {
                                            dest: zero,
                                            c: MirConst::I64(0),
                                        },
                                        Cmp {
                                            dest: test,
                                            op: MirCmpOp::Eq,
                                            ty: MirTy::I64,
                                            lhs,
                                            rhs,
                                        },
                                    ] = rest
                                    else {
                                        return None;
                                    };
                                    if *lhs != hi
                                        || rhs != zero
                                        || uses[dest.index()] != usize::from(io_returns.contains_key(dest))
                                        || uses[hi.index()] != 1
                                        || (uses[test.index()] != 0 && !matches!(b.term,Some(Terminator::Br{cond,..}) if cond==*test))
                                    {
                                        return None;
                                    }
                                }
                            }
                            // Forward both words together when the caller returns
                            // them immediately, without creating a second owner.
                            Kind::OwnedTagged
                                if rest.is_empty()
                                    && helper
                                    && uses[dest.index()] == 1
                                    && uses[(*dest_hi)?.index()] == 1
                                    && matches!(&b.term,Some(Terminator::Return{lo:Some(v),hi:Some(h),more})if v==dest&&Some(*h)==*dest_hi&&more.is_empty()) =>
                            {
                                tail_errors.insert(*dest, (*dest_hi)?);
                            }
                            // A transparent wrapper can forward a borrowed
                            // error if all its sources outlive the frame. No
                            // mixed ownership or temporary views in this case.
                            Kind::Tagged if helper && single_block && !has_slice && consumed.is_empty()
                                && rest.is_empty() && uses[dest.index()]==1 && uses[(*dest_hi)?.index()]==1
                                && args.iter().all(|v| f.params.contains(v) || constants.contains_key(v))
                                && params.iter().all(|p| matches!(p, Kind::Word|Kind::Text))
                                && matches!(b.term,Some(Terminator::Return{lo:Some(v),hi:Some(h),ref more})
                                    if v==*dest && Some(h)==*dest_hi && more.is_empty()) => {
                                borrowed_tail=Some((*dest,(*dest_hi)?));
                                pending_pairs.remove(&(*dest,(*dest_hi)?));
                            }
                            // Owned errors are independent of the consumed arguments.
                            Kind::Tagged | Kind::OwnedTagged => {
                                let hi = (*dest_hi)?;
                                let [
                                    Const {
                                        dest: expected,
                                        c: MirConst::I64(tag @ (0 | 1)),
                                    },
                                    Cmp {
                                        dest: test,
                                        op: MirCmpOp::Eq,
                                        ty: MirTy::I64,
                                        lhs,
                                        rhs,
                                    },
                                ] = rest
                                else {
                                    return None;
                                };
                                let Some(Terminator::Br {
                                    cond, not_taken, taken
                                }) = &b.term
                                else {
                                    return None;
                                };
                                // Compare against either Result discriminant.
                                // Only the error successor may observe the owner.
                                let (taken,not_taken) = if *tag == 1 {
                                    (not_taken,taken)
                                } else { (taken,not_taken) };
                                if *lhs != hi
                                    || rhs != expected
                                    || cond != test
                                    || preds[not_taken.index()] != 1
                                    || uses[hi.index()] != 1
                                {
                                    return None;
                                }
                                if bool_casts.get(taken)==Some(dest) {
                                    if taken==not_taken || taken.index()<=bid || preds[taken.index()]!=1 {return None}
                                    ok_flags.insert(*taken,*dest);
                                }
                                if forwarded_errors.get(not_taken)==Some(dest) && not_taken.index()>bid
                                    && f.ret_hi_ty==Some(MirTy::I64) && returned==Kind::OwnedTagged {
                                    error_words.insert(*dest);
                                    forwarded.insert(*dest);
                                    if taken != not_taken && preds[taken.index()] == 1 {
                                        number_edges.insert(*dest, *taken);
                                    }
                                    checked_numbers.insert(*dest);
                                }else if casts.get(not_taken) == Some(dest) {
                                    // The raw low word is an integer only after the
                                    // error edge has left this function.
                                    if terminal_blocks.contains(not_taken) {
                                        if taken != not_taken && preds[taken.index()]==1 {number_edges.insert(*dest,*taken);}
                                        checked_numbers.insert(*dest);
                                    }
                                    // A borrowed error may alias a view released
                                    // after this call. Only the checked scalar success
                                    // projection below can discard such a payload.
                                    if (has_slice || !consumed.is_empty()) && returned == Kind::Tagged {
                                        return None;
                                    }
                                    errors
                                        .insert(*not_taken, (*dest, returned == Kind::OwnedTagged));
                                } else {
                                    if not_taken.index() <= bid {
                                        return None;
                                    }
                                    ignored_edge = Some(*not_taken);
                                }
                            }
                            Kind::FallibleWord => (),
                            Kind::FallibleScalar | Kind::FallibleTextRecord if f.types[dest.index()] == MirTy::NicheRes => {}
                            Kind::OptionalRecord | Kind::OptionalText
                                if f.types[dest.index()] == MirTy::NicheOpt => {}
                            Kind::Pair | Kind::TextPair
                                if f.types[dest.index()] == MirTy::NicheOpt => {}
                            Kind::ReturnedRecord(_) | Kind::TextProduct(_) | Kind::Word | Kind::ScalarPair | Kind::Structured(_) | Kind::Indexed{..} => (),
                            Kind::Float if f.types[dest.index()]==MirTy::F64 => (),
                            Kind::ErrorOnly if niche_result && !may_store && rest.is_empty()
                                && f.types[dest.index()]==MirTy::NicheRes && uses[dest.index()]==1
                                && matches!(&b.term,Some(Terminator::Return{lo:Some(v),hi:None,more}) if v==dest && more.is_empty())=>{
                                f.types[dest.index()]=MirTy::I64;
                                err_returns.insert(*dest);
                            }
                            // An immediate return of both arms transfers the
                            // same owner and tag. No unpack or second drop.
                            Kind::TextResult | Kind::VectorResult | Kind::ScalarTextResult | Kind::TwoTextResult | Kind::TextBoolResult
                                if niche_result
                                    && consumed.is_empty()
                                    && rest.is_empty()
                                    && uses[dest.index()] == 1
                                    && matches!(&b.term,Some(Terminator::Return{lo:Some(v),hi:None,more}) if v==dest && more.is_empty())
                                    && f.types[dest.index()] == MirTy::NicheRes =>
                            {
                                f.types[dest.index()] = MirTy::I64;
                                if returned==Kind::VectorResult {
                                    ok_returns.insert(*dest);
                                    views.forwarded.insert(*dest);
                                } else if matches!(returned,Kind::ScalarTextResult | Kind::TwoTextResult | Kind::TextBoolResult) {

                                    if dest_hi.is_some() || pair_layout.replace(returned).is_some_and(|old| old!=returned) {return None}
                                    text_returns.insert(*dest);
                                    scalar_results.insert(*dest,fresh(&mut f.types));
                                    forwards_tuple=true;
                                } else {
                                    text_returns.insert(*dest);
                                    forwards_text_result = true;
                                }
                            }
                            // TextResult owns either payload independently. Consumed
                            // temporary arguments stay watched until the call returns.
                            Kind::RecordIdentity(_) | Kind::RowGroup(_) | Kind::VectorResult | Kind::TextResult | Kind::ScalarTextResult | Kind::TwoTextResult | Kind::TextBoolResult
                                if (consumed.is_empty() || matches!(returned,Kind::TextResult | Kind::TwoTextResult | Kind::TextBoolResult | Kind::ScalarTextResult) || detached_rows || owns_added)
                                    && self.checked_index
                                    && f.types[dest.index()] == MirTy::NicheRes =>
                            {
                                let [
                                    Const {
                                        dest: one,
                                        c: MirConst::I64(1),
                                    },
                                    Bin {
                                        dest: bit,
                                        op: MirBinOp::BitAnd,
                                        ty: MirTy::I64,
                                        lhs,
                                        rhs,
                                    },
                                    Const {
                                        dest: zero,
                                        c: MirConst::I64(0),
                                    },
                                    Cmp {
                                        dest: test,
                                        op: MirCmpOp::Ne,
                                        ty: MirTy::I64,
                                        lhs: x,
                                        rhs: y,
                                    },
                                ] = rest
                                else {
                                    return None;
                                };
                                let Some(Terminator::Br {
                                    cond,
                                    taken,
                                    not_taken,
                                }) = &b.term
                                else {
                                    return None;
                                };
                                if !matches!(uses[dest.index()], 2 | 3)
                                    || (lhs, rhs, x, y, cond) != (dest, one, bit, zero, test)
                                    || preds[taken.index()] != 1
                                    || preds[not_taken.index()] != 1
                                    || taken == not_taken
                                {
                                    return None;
                                }
                                f.types[dest.index()] = MirTy::I64;
                                if let Kind::RecordIdentity(position)=returned {
                                    if not_taken.index()<=bid || taken.index()<=bid
                                        || backedges.iter().any(|edge|edge.contains(&bid))
                                        || view_projections.get(not_taken)!=Some(dest) {return None}
                                    let source=*args.get(position)?;
                                    let (key,_)=*objects.get(&source)?;
                                    identity_reads.insert(*dest,(*not_taken,source,key));
                                } else if let Kind::RowGroup(width)=returned {
                                    if uses[dest.index()]!=3
                                        || taken.index()<=bid || not_taken.index()<=bid
                                        // Each success replaces initialized caller views.
                                        // A loop phi retains the selected prefix before
                                        // the next call. On a repeated error only admit
                                        // direct propagation, never a delayed projection.
                                        || (backedges.iter().any(|edge|edge.contains(&bid))
                                            && !(niche_result && direct_returns.get(taken)==Some(dest))) {return None}
                                    groups.insert(*dest,(0..width).map(|_|views.slot(&mut f.types)).collect());
                                    ok_views.insert(*not_taken,*dest);
                                } else if matches!(returned,Kind::ScalarTextResult | Kind::TwoTextResult | Kind::TextBoolResult) {
                                    if returned==Kind::TwoTextResult {text_projections.insert(*dest);}
                                    if returned==Kind::TextBoolResult {bool_projections.insert(*dest);}
                                    let word=fresh(&mut f.types);
                                    scalar_projections.insert(*dest,word);
                                    ok_texts.insert(*not_taken,*dest);
                                } else if returned == Kind::TextResult {
                                    if niche_result && direct_returns.get(not_taken)==Some(dest)
                                        && uses[dest.index()]==2 && not_taken.index()>bid
                                    {
                                        // A direct success return transfers the same tagged
                                        // allocation. The other edge alone drops its error.
                                        text_returns.insert(*dest);
                                        forwards_text_result=true;
                                    } else {
                                        ok_texts.insert(*not_taken, *dest);
                                    }
                                } else if uses[dest.index()]==2 && view_projections.get(not_taken)!=Some(dest) {
                                    // The view stays in its caller-owned slot for cleanup.
                                    // err_texts verifies the only remaining use is a
                                    // checked projection in this single-pass error arm.
                                    if taken.index()<=bid || backedges.iter().any(|edge|edge.contains(&bid)){return None}
                                } else {
                                    ok_views.insert(*not_taken, *dest);
                                }
                                if uses[dest.index()] == 2 && (returned!=Kind::VectorResult || view_projections.get(not_taken)==Some(dest)) {
                                    discard_errors.insert(*taken, *dest);
                                } else if niche_result && matches!(returned,Kind::RowGroup(_) | Kind::VectorResult | Kind::TextResult | Kind::ScalarTextResult | Kind::TwoTextResult | Kind::TextBoolResult)
                                    && direct_returns.get(taken) == Some(dest) && taken.index() > bid {
                                    // The error arm of ? returns the tagged allocation intact.
                                    err_returns.insert(*dest);
                                } else {
                                    err_texts.insert(*taken, *dest);
                                }
                            }
                            Kind::PairRows if consumed.is_empty() && !backedges.iter().any(|e|e.contains(&bid))=>{
                                pair_rows.ids.insert(*dest);
                                pair_rows.sources.insert(*dest);
                                arrays.insert(*dest);
                                local.managed.insert(*dest);
                            }
                            Kind::Rows | Kind::IndependentRows
                                if consumed.is_empty() || returned == Kind::IndependentRows || owns_added =>
                            {
                                arrays.insert(*dest);
                                local.managed.insert(*dest);
                            }
                            Kind::Words if consumed.is_empty() => { scalars.insert(*dest); }
                            Kind::Packed if consumed.is_empty() => {
                                packed.insert(*dest);
                                if !args.iter().any(|v| packed.contains(v)) {
                                        fresh_packed.insert(*dest);
                                    }
                            }
                            Kind::Vector if consumed.is_empty() => {
                                arrays.insert(*dest);
                            }
                            Kind::Text if consumed.is_empty() || literal_result => {
                                borrowed.insert(*dest);
                            }
                            Kind::Owned
                                if uses[dest.index()] == 1
                                    || (self.checked_index
                                        && !text_pair
                                        && uses[dest.index()] > 1) =>
                            {
                                owned.insert(*dest);
                            }
                            _ => return None,
                        }
                        let mut call = i.clone();
                        if let Kind::ReturnedRecord(key)=returned {
                            if dest_hi.is_some() || backedges.iter().any(|edge|edge.contains(&bid))
                                || f.types[dest.index()]!=MirTy::HeapRef {return None;}
                            let Call{args,..}=&mut call else{return None};
                            args.extend(managed::destination(self.shapes.get(&key)?,&mut f.types,out,&mut views));
                            objects.insert(*dest,(key,uses[dest.index()]));
                        }
                        if let Kind::TextProduct(layout) = returned {
                            if dest_hi.is_some() || f.types[dest.index()] != MirTy::HeapRef { return None; }
                            // The caller slots are replaced at the next visit.
                            // Require immediate projection and only synchronous
                            // reads of the borrowed text. No phi or re-publication.
                            if backedges.iter().any(|edge| edge.contains(&bid)) {
                                let n = uses[dest.index()];
                                if n == 0 { return None; }
                                for inst in rest.get(..n)? {
                                    let ProductLoad { object, slot, dest: v } = inst else { return None; };
                                    if object != dest { return None; }
                                    if layout.text_lane(*slot as usize).is_some() {
                                        if uses[v.index()] != product_reads[v.index()] { return None; }
                                        product_loans.insert(*v);
                                    }
                                }
                            }
                            let Call{args,..}=&mut call else{return None};
                            let slots=if helper && rest.is_empty() && uses[dest.index()]==1
                                && f.ret_ty==Some(MirTy::HeapRef) && f.ret_hi_ty.is_none()
                                && matches!(&b.term,Some(Terminator::Return{lo:Some(v),hi:None,more}) if v==dest && more.is_empty()) {
                                product_returns.insert(*dest);
                                if product_layout.replace(layout).is_some_and(|old| old != layout) { return None; }
                                product_output.get_or_insert_with(|| (0..layout.text_count()).map(|_| fresh(&mut f.types)).collect()).clone()
                            } else {
                                let slots: Vec<_> = (0..layout.text_count()).map(|_| views.watch_slot(&mut f.types)).collect();
                                products.insert(*dest,(layout,slots.clone(),uses[dest.index()]));
                                slots
                            };
                            args.extend(slots);
                        }
                        if let Some(word)=scalar_projections.get(dest).or_else(||scalar_results.get(dest)){let Call{dest_hi,..}=&mut call else{return None};*dest_hi=Some(*word);}
                        if let Call{args,..}=&mut call{
                            for (pos,fields) in inline_args{
                                args[pos]=fields[0];
                                args.extend_from_slice(&fields[1..]);
                            }
                        }
                        if let Some(edge) = ignored_edge && uses[dest.index()] == 0 {
                            // No scalar projection needs to dominate the success
                            // join. The verified, private error edge still owns
                            // the low word on failure and must drain it once.
                            if returned == Kind::OwnedTagged {
                                let raw = fresh(&mut f.types);
                                let Call { dest: result, .. } = &mut call else { return None };
                                *result = raw;
                                ignored.insert(edge, raw);
                            }
                        } else if returned == Kind::ExitCode || ignored_edge.is_some() {
                            let raw = result::scalar_success(
                                *dest,
                                (*dest_hi)?,
                                rest,
                                b.term.as_ref()?,
                                &preds,
                                &uses,
                                bid,
                                &mut f.types,
                                &mut process_returns,
                                &mut scalar_success,
                            )?;
                            if let Some(edge) = ignored_edge
                                && returned == Kind::OwnedTagged
                            {
                                ignored.insert(edge, raw);
                            }
                            let Call { dest: result, .. } = &mut call else {
                                return None;
                            };
                            *result = raw;
                        }
                        if let Call { args: actual, .. } = &mut call {
                            for (position,a) in actual.iter_mut().enumerate() {
                                // MIR passes a packed place directly when its
                                // owner is unique. A preceding Cow already
                                // detached any value copy from the source.
                                if packed_output.is_some() && position == 1 {continue;}
                                if self.row_writers.get(&target.0).is_some_and(|w|w.contains(&position))
                                    || self.row_appends.get(&target.0).is_some_and(|w|w.contains(&position))
                                    || unique.contains(a) || packed.contains(a) || scalars.contains(a) {
                                    let place = fresh(&mut f.types);
                                    out.push(direct(
                                        place,
                                        "rf_place",
                                        &[views.slot(&mut f.types), *a],
                                    ));
                                    *a = place;
                                }
                            }
                            if stream_writer {
                                let writer = fresh(&mut f.types);
                                out.push(direct(writer, "rf_stream_writer", &[actual[0]]));
                                actual[0] = writer;
                            }
                            if let Some((ptr,len))=packed_output {
                                actual[1]=ptr;
                                actual.push(len);
                            }else{actual.extend(args.iter().filter_map(|v| bytes.get(v).copied()));}
                            if let Kind::NativeImage(id)=returned {
                                let z=constant(&mut f.types,out,0);
                                let ptr=fresh(&mut f.types);
                                let words=self.startup.layouts.get(id as usize)?.size.div_ceil(8) as usize;
                                out.push(direct(ptr,"rf_record",&vec![z;words]));
                                actual.push(ptr);
                            }
                            if let Some(slots)=groups.get(dest){actual.extend_from_slice(slots);}
                            if matches!(
                                returned,
                                Kind::Words | Kind::Packed | Kind::Vector
                                    | Kind::Rows
                                    | Kind::PairRows
                                    | Kind::IndependentRows
                                    | Kind::VectorResult
                                    | Kind::ByteResult
                            ) {
                                if views.forwarded.contains(dest) {
                                    actual.push(*views.output.get_or_insert_with(||fresh(&mut f.types)));
                                } else {
                                    actual.push(views.slot(&mut f.types));
                                }
                            }
                        }
                        if let Kind::Indexed{key,optional}=returned {
                            let repeated=backedges.iter().any(|edge| edge.contains(&bid));
                            let ptr=if repeated {
                                if optional {return None}
                                if uses[dest.index()]==1 && matches!(rest.first(),Some(Call{args,..}) if args.contains(dest)){
                                    short_loans.insert(*dest);
                                    snapshot::reserve(self,key,&mut f.types,out,&mut views)?
                                }else{
                                    repeated_records.insert(*dest);
                                    snapshot::repeated(self,key,&mut f.types,out,&mut views)?
                                }
                            }else{snapshot::reserve(self,key,&mut f.types,out,&mut views)?};
                            let Call{args,..}=&mut call else{return None};
                            args.push(ptr);
                            if optional{
                                let [Unary{op:MirUnaryOp::Not,src,dest:test}]=rest else{return None};
                                let Some(Terminator::Br{cond,not_taken,taken})=b.term else{return None};
                                if src!=dest || *test!=cond || uses[dest.index()]!=2 || preds[not_taken.index()]!=1
                                    || not_taken==taken || not_taken.index()<=bid || f.types[dest.index()]!=MirTy::NicheOpt{return None}
                                f.types[dest.index()]=MirTy::I64;
                                option_reads.insert(*dest,(not_taken,key));
                            }else{
                                if f.types[dest.index()]!=MirTy::HeapRef{return None}
                                objects.insert(*dest,(key,uses[dest.index()]));
                            }
                        }
                        let mut transfers = vec![];
                        if let Kind::Structured(layout)=returned{
                            if matches!(layout.form,structured::Form::Rows|structured::Form::Words) {
                                if backedges.iter().any(|edge|edge.contains(&bid)) || rest.is_empty(){return None}
                                let Call{args,..}=&mut call else{return None};
                                args.push(views.slot(&mut f.types));
                            }
                            if let structured::Form::Snapshot(key)=layout.form{
                                let ptr=if let Some((outer,ptr))=snapshot_output{
                                    if outer!=key {return None}
                                    if shape?.mapped() && !rest.is_empty(){
                                        if b.id!=f.entry || preds[bid]!=0{return None}
                                    } else if !rest.is_empty() || !matches!(b.term,Some(Terminator::Return{lo:Some(v),..}) if v==*dest){return None}
                                    ptr
                                }else{
                                    // A second execution could invalidate a prior projection.
                                    if b.id!=f.entry || preds[bid]!=0{return None}
                                    snapshot::reserve(self,key,&mut f.types,out,&mut views)?
                                };
                                let Call{args,..}=&mut call else{return None};
                                args.push(ptr);
                            }
                            payloads.receive(layout,&mut call,&mut f.types,&mut transfers,&mut views,&uses)?;
                            if payloads.niche(*dest){payloads.niche_test(*dest,rest,b.term.as_ref()?,&preds)?;}
                            if layout.form==structured::Form::Integer{
                                payloads.integer_test(*dest,rest,b.term.as_ref()?,&preds,&uses,&direct_returns)?;
                            }
                        }
                        if matches!(
                            returned,
                            Kind::Pair
                                | Kind::TextPair
                                | Kind::OptionalRecord | Kind::OptionalText
                                | Kind::FallibleScalar | Kind::FallibleTextRecord | Kind::FallibleWord
                        ) {
                            let Call {
                                dest: lo,
                                dest_hi,
                                dest_more,
                                ..
                            } = &mut call
                            else {
                                return None;
                            };
                            let wide = returned == Kind::FallibleWord;
                            let tag = dest_hi.unwrap_or(*dest);
                            let first = if wide {
                                // Accept an ignored integer payload only. The original
                                // error use was removed by the verified forwarding plan.
                                if uses[dest.index()] != 0 || !matches!(b.term, Some(Terminator::Br { .. })) {
                                    return None;
                                }
                                result::scalar_success(
                                    *dest, tag, rest, b.term.as_ref()?, &preds, &uses, bid,
                                    &mut f.types, &mut process_returns, &mut scalar_success,
                                )?
                            } else {
                                fresh(&mut f.types)
                            };
                            let words = [first, fresh(&mut f.types)];
                            *lo = first;
                            *dest_hi = Some(words[1]);
                            if matches!(returned, Kind::FallibleScalar | Kind::FallibleTextRecord | Kind::FallibleWord) {
                                let Some(Terminator::Br { taken, not_taken, .. }) = b.term else {
                                    return None;
                                };
                                // The wide tag tests success, whereas a niche bit tests failure.
                                let (ok, error) = if wide {
                                    (taken, not_taken)
                                } else {
                                    (channel::success(rest, b.term.as_ref()?, *dest, &preds)?, taken)
                                };
                                if ok.index() <= bid || error.index() <= bid || preds[error.index()] != 1 {
                                    return None;
                                }
                                let flag = fresh(&mut f.types);
                                f.types[flag.index()] = MirTy::Bool;
                                dest_more.push(flag);
                                f.types[tag.index()] = MirTy::I64;
                                transfers.push(Cast {
                                    dest: tag,
                                    src: flag,
                                    kind: MirCastKind::Word,
                                    to: MirTy::I64,
                                });
                                let slot = views.watch_slot(&mut f.types);
                                transfers.push(direct(
                                    fresh(&mut f.types),
                                    "coil_bootstrap_rf_replace",
                                    &[slot, words[1]],
                                ));
                                let forwarding = record_plan
                                    .as_ref()
                                    .is_some_and(|p| p.forward.get(&error) == Some(dest));
                                if forwarding {
                                    moves.insert(error, (words[0], slot));
                                }
                                // The only other admissible use is the immediate success cast.
                                match uses[dest.index()] {
                                    0 if wide && forwarding => {}
                                    1 => {}
                                    2 => {
                                        if returned == Kind::FallibleTextRecord {
                                            text_fields.insert(words[0]);
                                        } else {
                                            scalar_fields.insert(words[0]);
                                        }
                                        unpack.insert(ok, (*dest, words));
                                    }
                                    _ => return None,
                                }
                            } else {
                                dest_more.push(*dest);
                                if tail_optional && rest.is_empty() && matches!(returned,Kind::OptionalText|Kind::Pair) && matches!(b.term,Some(Terminator::Return{lo:Some(v),..}) if v==*dest){
                                    tail_kind=returned;
                                    let Some(Terminator::Return{lo,hi,more})=&mut b.term else{return None};
                                    *lo=Some(words[0]);*hi=Some(words[1]);more.push(*dest);
                                    f.types[dest.index()]=MirTy::Bool;
                                    tail_transfer=true;
                                }else if matches!(returned,Kind::OptionalRecord|Kind::OptionalText) {
                                    if returned==Kind::OptionalText && uses[dest.index()]==2{text_payloads.insert(*dest);}
                                    message_fields.insert(words[0]);
                                    let slot = views.watch_slot(&mut f.types);
                                    transfers.push(direct(
                                        fresh(&mut f.types),
                                        "coil_bootstrap_rf_replace",
                                        &[slot, words[1]],
                                    ));
                                    // A unit-result ? branches on !failed. Only
                                    // its exclusive false edge may take the message.
                                    if let [
                                        Unary {
                                            op: MirUnaryOp::Not,
                                            src,
                                            dest: test,
                                        },
                                    ] = rest
                                        && src == dest
                                        && let Some(Terminator::Br {
                                            cond, not_taken, ..
                                        }) = &b.term
                                        && test == cond
                                        && record_plan
                                            .as_ref()
                                            .is_some_and(|p| p.forward.get(not_taken) == Some(dest))
                                    {
                                        if preds[not_taken.index()] != 1
                                            || not_taken.index() <= bid
                                            || uses[dest.index()] != 1
                                            || uses[test.index()] != 1
                                        {
                                            return None;
                                        }
                                        moves.insert(*not_taken, (words[0], slot));
                                    }
                                }
                                if returned == Kind::TextPair {
                                    if !self.checked_index {
                                        return None;
                                    }
                                    lane_ids.insert(words[0]);
                                    for word in words {
                                        let slot = views.watch_slot(&mut f.types);
                                        transfers.push(direct(
                                            fresh(&mut f.types),
                                            "coil_bootstrap_rf_replace",
                                            &[slot, word],
                                        ));
                                    }
                                }
                                if !tail_transfer {pairs.insert(*dest, words);}
                                f.types[dest.index()] = MirTy::Bool;
                            }
                        }
                        // A synchronous helper may exit before the caller resumes.
                        // Root consumed string temporaries for that path.
                        for v in &consumed {
                            watch(&mut f.types, out, *v);
                        }
                        if let Some(p) = guard {
                            if returned != Kind::Owned { return None; }
                            out.push(direct(fresh(&mut f.types), "rf_arm_native", &[p]));
                        }
                        out.push(call);
                        if let Some(p) = guard {
                            out.push(direct(fresh(&mut f.types), "rf_disarm_native", &[p]));
                        }
                        out.extend(transfers);
                        // Share the checked pair lifetime for repeated reads of
                        // one owner. Only a proven replacement cycle can carry
                        // the borrow over a back edge.
                        // A new key evaluation may allocate while its peer is
                        // still live. Keep each site in a separate frame slot.
                        // A helper result can wait behind other fallible
                        // pushes in this block. Arm it immediately, then
                        // move it only into its unique adjacent keep/push.
                        if self.checked_index && returned == Kind::Owned && !text_pair
                            && uses[dest.index()] == 1 && pushes.contains(dest)
                            && !rest.first().is_some_and(|i| host(i, "string_keep") && i.operands().contains(dest))
                        {
                            if !owned.remove(dest) { return None; }
                            let slot = views.watch_slot(&mut f.types);
                            out.push(direct(fresh(&mut f.types), "coil_bootstrap_rf_replace", &[slot, *dest]));
                            transferable.insert(*dest, (b.id, slot));
                            delayed_push.insert(*dest);
                        } else if (row_algorithm && keys.values().any(|v| v==target) || Some(*dest) == replacement
                            || ctor_inputs.contains(dest)
                            || (self.checked_index && !text_pair && uses[dest.index()] == 1
                                && borrow_inputs.get(dest).is_some_and(|id| id.index() > bid)
                                && !backedges.iter().any(|edge|edge.contains(&bid)))
                            // A bytes view borrows the returned allocation.
                            // Keep it alive through the caller's view frame.
                            || (self.checked_index && !text_pair && uses[dest.index()]==1
                                && matches!(rest.first(),Some(next@HostInvoke{args,..})
                                    if host(next,"to_bytes") && args.as_slice()==[*dest]))
                            // Borrow the selected helper result at the phi,
                            // under the existing loop and snapshot checks.
                            || (self.checked_index && !text_pair && merged_text.contains(dest))
                            || (self.checked_index && !text_pair && uses[dest.index()]==1 && concat_inputs.contains(dest))
                            // A one-predecessor success block can move a
                            // helper's result through an otherwise empty edge.
                            || (niche_result && rest.is_empty() && matches!(&b.term,
                                Some(Terminator::Jump { dest: next }) if next.index() > bid && success_moves.get(next) == Some(dest)))
                            || (disposing && direct_returns.values().any(|v| v == dest))
                            || uses[dest.index()] > 1)
                            && returned == Kind::Owned
                        {
                            if Some(*dest) != replacement {
                                watched_text.insert(*dest);
                                slices.insert(*dest);
                            }
                            if !owned.remove(dest) {
                                return None;
                            }
                            let slot = views.watch_slot(&mut f.types);
                            if Some(*dest) != replacement
                                && f.ret_ty == Some(MirTy::HeapRef)
                                && f.ret_hi_ty.is_none()
                            {
                                watched_results.insert(*dest, slot);
                            }
                            out.push(direct(
                                fresh(&mut f.types),
                                "coil_bootstrap_rf_replace",
                                &[slot, *dest],
                            ));
                            borrowed.insert(*dest);
                        }
                        if text_pair && returned == Kind::Owned {
                            protected.push(*dest);
                            watch(&mut f.types, out, *dest);
                        }
                        for v in consumed.into_iter().rev() {
                            out.push(direct(fresh(&mut f.types), "rf_unwatch", &[v]));
                        }
                        if let Some((id,test))=file_projection{
                            out.push(cleanup::copy(id,*dest));
                            let one=constant(&mut f.types,out,1);
                            let bit=fresh(&mut f.types);
                            out.push(Bin{dest:bit,op:MirBinOp::BitAnd,ty:MirTy::I64,lhs:id,rhs:one});
                            out.push(Cmp{dest:test,op:MirCmpOp::Eq,ty:MirTy::I64,lhs:bit,rhs:one});
                            break;
                        }
                    }
                    HostInvoke {
                        dest,
                        dest_hi: None,
                        native_id: common::STRING_CONCAT_ID,
                        args,
                        ..
                    } if args.len() == 2 && uses[dest.index()] > 0 => {
                        let tmp = fresh(&mut f.types);
                        out.push(direct(tmp, "coil_bootstrap_rf_concat", args));
                        for v in args {
                            if owned.remove(v) {
                                out.push(direct(
                                    fresh(&mut f.types),
                                    "coil_bootstrap_rf_drop",
                                    &[*v],
                                ));
                            } else if !borrowed.contains(v) {
                                return None;
                            }
                        }
                        // Earlier argument expressions can still own temporary
                        // strings. A failed concatenation exits before the call
                        // would normally arm their cleanup watches.
                        let pending:Vec<_>=owned.iter().copied().filter(|v| !protected.contains(v)).collect();
                        for v in &pending {watch(&mut f.types,out,*v);}
                        out.push(direct(*dest, "rf_require", &[tmp]));
                        for v in pending.into_iter().rev() {
                            out.push(direct(fresh(&mut f.types),"rf_disarm",&[v]));
                        }
                        if uses[dest.index()] > 1
                            || ctor_inputs.contains(dest)
                            || (self.checked_index && !text_pair && uses[dest.index()] == 1
                                && borrow_inputs.get(dest).is_some_and(|id| id.index() > bid)
                                && !backedges.iter().any(|edge|edge.contains(&bid)))
                            // A bytes view borrows the returned allocation.
                            // Keep it alive through the caller's view frame.
                            || (self.checked_index && !text_pair && uses[dest.index()]==1
                                && matches!(rest.first(),Some(next@HostInvoke{args,..})
                                    if host(next,"to_bytes") && args.as_slice()==[*dest]))
                            || merged_text.contains(dest)
                        {
                            if !self.checked_index || text_pair {
                                return None;
                            }
                            let slot = views.watch_slot(&mut f.types);
                            out.push(direct(
                                fresh(&mut f.types),
                                "coil_bootstrap_rf_replace",
                                &[slot, *dest],
                            ));
                            if helper && f.ret_ty == Some(MirTy::I64)
                                && f.ret_hi_ty == Some(MirTy::I64)
                                && !backedges.iter().any(|edge|edge.contains(&bid))
                            {
                                error_watches.insert(*dest, slot);
                            }
                            watched_text.insert(*dest);
                            copyable_text.insert(*dest);
                            // The watch owns the concatenation through any
                            // conditional probes. A direct return of that SSA
                            // value moves the owner, leaving other exits armed.
                            if helper && f.ret_ty == Some(MirTy::HeapRef)
                                && f.ret_hi_ty.is_none()
                                && direct_returns.values().any(|v| v == dest)
                                && !backedges.iter().any(|edge|edge.contains(&bid))
                            {
                                watched_results.insert(*dest, slot);
                            }
                            borrowed.insert(*dest);
                            slices.insert(*dest);
                        } else {
                            owned.insert(*dest);
                        }
                    }
                    HostInvoke {dest,args,dest_hi:None,..} if host(i,"hash_string") && !matches!(self.abi,crate::CAbi::Win64) => {
                        let [key]=args.as_slice() else{return None;};
                        if !borrowed.contains(key) {return None;}
                        self.string_hash=true;
                        out.push(direct(*dest,"coil_bootstrap_rf_hash",&[*key]));
                    }
                    HostInvoke {dest, args, dest_hi:None, layout:0,..}
                        if host(i,"string_compare") && args.len()==2 &&
                        args.iter().all(|v|borrowed.contains(v)) => {
                        out.push(direct(*dest,"rf_compare",args));
                    }
                    StrEq {
                        dest,
                        lhs,
                        rhs,
                        ne,
                        strings: true,
                    } if (borrowed.contains(lhs) || owned.contains(lhs))
                        && (borrowed.contains(rhs) || owned.contains(rhs)) =>
                    {
                        let eq = if *ne {
                            let tmp = fresh(&mut f.types);
                            f.types[tmp.index()] = MirTy::Bool;
                            tmp
                        } else {
                            *dest
                        };
                        out.push(direct(eq, "rf_equal", &[*lhs, *rhs]));
                        for v in [lhs, rhs] {
                            if owned.remove(v) {
                                if uses[v.index()] != 1 {
                                    return None;
                                }
                                out.push(direct(
                                    fresh(&mut f.types),
                                    "coil_bootstrap_rf_drop",
                                    &[*v],
                                ));
                            }
                        }
                        if *ne {
                            out.push(Unary {
                                dest: *dest,
                                op: MirUnaryOp::Not,
                                src: eq,
                            });
                        }
                    }
                    Phi {
                        dest,
                        ty: MirTy::HeapRef,
                        args,
                    } if args.iter().any(|(_, v)| borrowed.contains(v)) => {
                        // Acyclic selection of a watched slice or parameter
                        // stays live through a later return. Neither branch
                        // can revisit its watch slot before the return copy.
                        if helper && self.checked_index && f.ret_ty == Some(MirTy::HeapRef)
                            && backedges.is_empty() && slices.contains(dest)
                            && args.iter().all(|(_,v)| borrowed.contains(v)
                                && (copyable_text.contains(v) || f.params.contains(v))) {
                            projections.insert(*dest);
                        }
                        // On a direct return, clone the selected watched bytes
                        // before either predecessor owner is drained. No phi
                        // can retain this pointer into a later iteration.
                        if helper && self.checked_index && f.ret_ty==Some(MirTy::HeapRef)
                            && uses[dest.index()]==1 && rest.is_empty()
                            && matches!(b.term,Some(Terminator::Return{lo:Some(v),hi:None,ref more}) if v==*dest && more.is_empty())
                            && args.iter().all(|(p,v)|p.index()<bid && borrowed.contains(v) && copyable_text.contains(v)){
                            projections.insert(*dest);
                        }
                        check_text.extend(args.iter().map(|(_, v)| *v));
                        borrowed.insert(*dest);
                        let snapshot = (niche_result || returns_element || loop_result || pair_builder || accumulators.contains(dest) || slices.contains(dest)) && self.checked_index
                            && args.iter().any(|(pred, _)| pred.index() >= bid);
                        let raw = if snapshot { fresh(&mut f.types) } else { *dest };
                        out.push(Phi { dest: raw, ty: MirTy::I64, args: args.clone() });
                        if snapshot {
                            snapshots.insert(*dest);
                            slices.insert(*dest);
                            // Stage all new owners before releasing any previous
                            // iteration. A later failed copy drains staged values too.
                            let staged = views.watch_slot(&mut f.types);
                            let current = views.watch_slot(&mut f.types);
                            let copy = fresh(&mut f.types);
                            clone_text(&mut f.types, &mut captures, raw, copy);
                            captures.push(direct(fresh(&mut f.types),
                                "coil_bootstrap_rf_replace", &[staged, copy]));
                            commits.push(direct(*dest, "coil_bootstrap_rf_move_text", &[staged]));
                            commits.push(direct(fresh(&mut f.types),
                                "coil_bootstrap_rf_replace", &[current, *dest]));
                        }
                    }
                    HostInvoke { dest, args, .. } if host(i, "to_bytes") => {
                        let [s] = args.as_slice() else { return None };
                        let [
                            Cow {
                                dest: copy,
                                src,
                                field: None,
                                ..
                            },
                            GcBarrier {
                                dest: buf, object, ..
                            },
                            HostInvoke {
                                dest: fd,
                                args: empty,
                                ..
                            },
                            HostInvoke {
                                dest: n,
                                dest_hi: Some(tag),
                                args: write,
                                ..
                            },
                            tail @ ..,
                        ] = rest
                        else {
                            return None;
                        };
                        if !host(&rest[2], "stdout")
                            || !host(&rest[3], "write")
                            || !empty.is_empty()
                            || src != dest
                            || object != copy
                            || write.as_slice() != [*fd, *buf]
                            || [dest, copy, buf, fd].iter().any(|v| uses[v.index()] != 1)
                            || uses[n.index()] != 0
                            || uses[tag.index()] != 0
                        {
                            return None;
                        }
                        let take = owned.remove(s);
                        if !take && !borrowed.contains(s) {
                            return None;
                        }
                        let flag = constant(&mut f.types, out, i64::from(take));
                        out.push(direct(*n, "coil_bootstrap_rf_output", &[*s, flag]));
                        body = tail;
                        continue;
                    }
                    HostInvoke {
                        dest,
                        args,
                        dest_hi: None,
                        ..
                    } if self.sync_output
                        && args.is_empty()
                        && (host(i, "stdout") || host(i, "stderr")) =>
                    {
                        streams.insert(*dest);
                        out.push(Const {
                            dest: *dest,
                            c: MirConst::I64(if host(i, "stdout") { 1 } else { 2 }),
                        });
                    }
                    Phi {
                        dest,
                        args,
                        ty: MirTy::HeapRef,
                    } if args.iter().any(|(_, v)| streams.contains(v))
                        && args.iter().all(|(_, v)| v == dest || streams.contains(v)) =>
                    {
                        streams.insert(*dest);
                        out.push(Phi {
                            dest: *dest,
                            args: args.clone(),
                            ty: MirTy::I64,
                        });
                    }
                    HostInvoke {
                        dest,
                        args,
                        dest_hi: Some(tag),
                        layout: 3,
                        ..
                    } if host(i, "write_from") => {
                        let [stream, buf, off] = args.as_slice() else {
                            return None;
                        };
                        let [
                            Const {
                                dest: zero,
                                c: MirConst::I64(0),
                            },
                            Cmp {
                                dest: test,
                                op: MirCmpOp::Eq,
                                lhs,
                                rhs,
                                ..
                            },
                        ] = rest
                        else {
                            return None;
                        };
                        let Some(Terminator::Br { cond, .. }) = &b.term else {
                            return None;
                        };
                        if !streams.contains(stream)
                            || uses[tag.index()] != 1
                            || *tag != *lhs
                            || zero != rhs
                            || test != cond
                        {
                            return None;
                        }
                        out.push(direct(
                            *dest,
                            "rf_write_from",
                            &[*stream, *buf, *bytes.get(buf)?, *off],
                        ));
                        out.push(direct(*tag, "rf_write_failed", &[*dest]));
                    }
                    HostInvoke {
                        dest,
                        args,
                        dest_hi: None,
                        layout: 1,
                        ..
                    } if host(i, "await_writable")
                        && args.len() == 1
                        && streams.contains(&args[0]) =>
                    {
                        let [
                            Unary {
                                dest: test,
                                src,
                                op: MirUnaryOp::Not,
                            },
                        ] = rest
                        else {
                            return None;
                        };
                        if src != dest
                            || uses[dest.index()] != 1
                            || !matches!(b.term,Some(Terminator::Br{cond,..}) if cond==*test)
                        {
                            return None;
                        }
                        out.push(direct(*dest, "rf_wait_output", args));
                    }
                    HostInvoke { dest, args, .. }
                        // Sequential helper exits drain the same cleanup frames on Windows,
                        // independently of support for retrying terminal output.
                        if (!helper || self.sync_output || self.checked_index)
                            && owned.is_empty()
                            && host(i, "env_exit")
                            && args.len() == 1 =>
                    {
                        out.push(direct(*dest, "rf_exit", args))
                    }
                    HostInvoke { args, .. }
                        if host(i, "thread_spawn") && borrowed.contains(args.get(1)?) =>
                    {
                        out.push(i.clone())
                    }
                    Cast {
                        dest,
                        kind: MirCastKind::Word,
                        to: MirTy::I64,
                        src,
                    } if f.ret_hi_ty == Some(MirTy::I64)
                        && owned.contains(src)
                        && uses[src.index()] == 1
                        && uses[dest.index()] == 1
                        && matches!(rest,[Const{dest:tag,c:MirConst::I64(1)}] if matches!(&b.term,Some(Terminator::Return{lo:Some(v),hi:Some(t),..}) if v==dest && t==tag)) =>
                    {
                        owned.remove(src);
                        error_words.insert(*dest);
                        forwarded.insert(*dest);
                        out.push(cleanup::copy(*dest, *src));
                    }
                    Cast {
                        dest,
                        kind: MirCastKind::Word,
                        to: MirTy::I64,
                        src,
                    } if f.ret_hi_ty.is_some()
                        && borrowed.contains(src)
                        && uses[dest.index()] == 1 =>
                    {
                        error_words.insert(*dest);
                        out.push(Bin {
                            dest: *dest,
                            op: MirBinOp::BitOr,
                            ty: MirTy::I64,
                            lhs: *src,
                            rhs: *src,
                        });
                    }
                    LoadStatic { .. } | Call { .. } => return None,
                    HostInvoke { .. } if !scalar(i) => return None,
                    _ => out.push(i.clone()),
                }
                body = rest;
            }
            if loans.pending(){return None}
            if writing.is_some() {
                return None;
            }
            let at = out.iter().take_while(|i| matches!(i, Phi { .. })).count();
            out.splice(at..at, captures.into_iter().chain(commits));
            if let Some(layout) = shape
                && let Some(term @ Terminator::Return { .. }) = &mut b.term
            {
                self.failure = format!(
                    "{} block {bid}: unsupported structured payload transfer",
                    f.name
                );
                if !protected.is_empty() {
                    return None;
                }
                payloads.finish(
                    layout,
                    term,
                    &mut f.types,
                    out,
                    structured::ReturnFrame {
                        block: b.id,
                        borrowed: &borrowed,
                        owned: &mut owned,
                        views: &mut views,
                        constants: &constants,
                    },
                )?;
                result = Some(Kind::Structured(layout));
            } else if let Some(Terminator::Return {
                lo: Some(v), hi, ..
            }) = &mut b.term
            {
                self.failure = format!(
                    "{} block {bid}: unsupported return {:?}, tag {:?}, prior {result:?}",
                    f.name,
                    f.types[v.index()],
                    hi.and_then(|t| constants.get(&t))
                );
                // A ? edge can keep the same owned text error even when
                // its success type changes. Move the watched allocation
                // only on the proven failure edge, then restore its tag.
                if niche_result && (payloads.mapped_error(*v) || payloads.variant_result(*v)) {
                    if hi.is_some() || !owned.is_empty() || !protected.is_empty() {
                        return None;
                    }
                    let slot = payloads.error_slot(*v, b.id)?;
                    let text = fresh(&mut f.types);
                    out.push(direct(text, "coil_bootstrap_rf_move_text", &[slot]));
                    let tag = constant(&mut f.types, out, 1);
                    *v = fresh(&mut f.types);
                    out.push(Bin {
                        dest: *v,
                        op: MirBinOp::BitOr,
                        ty: MirTy::I64,
                        lhs: text,
                        rhs: tag,
                    });
                    err_returns.insert(*v);
                }
                let kind = if product_returns.remove(v) {
                    Kind::TextProduct(product_layout?)
                } else if let Some(frame) = indexed_output {
                    if hi.is_some() || !owned.is_empty() || !protected.is_empty() {
                        return None;
                    }
                    if !published.remove(v) {
                        if frame.optional {
                            return None;
                        }
                        let (key, left) = objects.get_mut(v)?;
                        if *key != frame.key {
                            return None;
                        }
                        *left = left.checked_sub(1)?;
                        frame.retain(self, &mut f.types, out, *v)?;
                        *v = frame.slot;
                    }
                    Kind::Indexed {
                        key: frame.key,
                        optional: frame.optional,
                    }
                } else if let Some((slot,id))=native_output && *v==slot { Kind::NativeImage(id)
                } else if launch == Some(*v) {
                    Kind::Child
                } else if hi.is_some_and(|tag| borrowed_tail == Some((*v, tag))) {
                    Kind::Tagged
                } else if tail_errors.get(v).is_some_and(|t| Some(t) == hi.as_ref()) {
                    owning_errors = true;
                    Kind::Tagged
                } else if process_returns
                    .get(v)
                    .is_some_and(|x| Some(x) == hi.as_ref())
                {
                    Kind::ExitCode
                } else if tail_transfer {
                    tail_kind
                } else if let Some(plan) = &record_plan {
                    let message = hi.as_mut()?;
                    if plan.forward.contains_key(&b.id) {
                        let (first, slot) = moves.remove(&b.id)?;
                        out.push(cleanup::copy(*v, first));
                        out.push(direct(*message, "coil_bootstrap_rf_move_text", &[slot]));
                    } else if plan.text_owners.contains(&b.id) {
                        if owned.contains(message) && uses[message.index()] == 1 {
                            owned.remove(message);
                        } else if borrowed.contains(message) {
                            let zero = constant(&mut f.types, out, 0);
                            let end = constant(&mut f.types, out, i64::MAX);
                            let tmp = fresh(&mut f.types);
                            out.push(direct(
                                tmp,
                                "coil_bootstrap_rf_slice",
                                &[*message, zero, end],
                            ));
                            *message = fresh(&mut f.types);
                            out.push(direct(*message, "rf_require", &[tmp]));
                        } else {
                            return None;
                        }
                    }
                    plan.kind
                } else if let Some((object,key,_))=&flat_return && object==v {
                    Kind::ReturnedRecord(*key)
                } else if io_returns.contains_key(v) && io_returns.get(v) == hi.as_ref() {
                    Kind::IoStatus
                } else if let Some(slot) = watched_results.get(v) {
                    // A direct SSA return still denotes the last owner in this
                    // slot. Leave it armed throughout the postcondition and
                    // move only on success. Phi aliases cannot transfer it.
                    let result = fresh(&mut f.types);
                    out.push(direct(result, "coil_bootstrap_rf_move_text", &[*slot]));
                    *v = result;
                    Kind::Owned
                } else if projections.contains(v)
                    || (returns_element && slices.contains(v) && borrowed.contains(v))
                    || (loop_result && snapshots.contains(v) && borrowed.contains(v))
                {
                    let source = *v;
                    *v = fresh(&mut f.types);
                    clone_text(&mut f.types, out, source, *v);
                    Kind::Owned
                } else if slices.contains(v) {
                    return None;
                } else if niche_result {
                    if let Some(pos)=identities.remove(v) {
                        Kind::RecordIdentity(pos)
                    } else if converted.contains(v) || opaque_errors.contains(v) {
                        Kind::FileText
                    } else if text_returns.contains(v) {
                        Kind::TextResult
                    } else if err_returns.contains(v) {
                        // Error representation is identical for either payload.
                        if !owned.is_empty() || !protected.is_empty() {
                            return None;
                        }
                        continue;
                    } else if ok_returns.contains(v) {
                        if group_output.is_empty(){Kind::VectorResult}else{Kind::RowGroup(group_output.len())}
                    } else {
                        return None;
                    }
                } else if text_pair {
                    let second = (*hi)?;
                    if second != *v {
                        if protected.as_slice() != [*v, second]
                            || !owned.remove(v)
                            || !owned.remove(&second)
                        {
                            return None;
                        }
                        for x in protected.drain(..).rev() {
                            out.push(direct(fresh(&mut f.types), "rf_disarm", &[x]));
                        }
                    }
                    Kind::TextPair
                } else if (slicing || returns_element || replacement.is_some())
                    && borrowed.contains(v)
                {
                    let source = *v;
                    *v = fresh(&mut f.types);
                    clone_text(&mut f.types, out, source, *v);
                    Kind::Owned
                } else if pair_result {
                    Kind::Pair
                } else if scalar_pair && hi.is_some() && !error_words.contains(v) {
                    Kind::ScalarPair
                } else if let Some(tag) = *hi {
                    match constants.get(&tag)? {
                        0 if f.types[v.index()] == MirTy::I64 && !error_words.contains(v) => (),
                        0 if f.types[v.index()] == MirTy::MaybeObj && number_edges.get(v).is_some_and(|&ok|dominators.dominates(ok,b.id)) => (),
                        1 if error_words.remove(v) => {
                            if forwarded.remove(v) {
                                owning_errors = true;
                            } else {
                                borrowed_errors.push(bid);
                            }
                        }
                        _ => return None,
                    }
                    Kind::Tagged
                } else if owned.remove(v) {
                    Kind::Owned
                } else if scalars.contains(v) && helper {
                    Kind::Words
                } else if packed.contains(v) && helper {
                    Kind::Packed
                } else if pair_rows.ids.contains(v) && helper {
                    pair_rows.read(*v);
                    Kind::PairRows
                } else if arrays.contains(v) && helper {
                    returned_views.insert(*v);
                    Kind::Vector
                } else if borrowed.contains(v) {
                    borrowed_text.push(bid);
                    Kind::Text
                } else if helper && f.ret_ty == Some(MirTy::F64) && f.types[v.index()] == MirTy::F64
                {
                    Kind::Float
                } else if matches!(f.ret_ty, Some(MirTy::I64 | MirTy::Bool)) {
                    Kind::Word
                } else {
                    return None;
                };
                result = Some(match (result, kind) {
                    (Some(Kind::Text), Kind::Owned) | (Some(Kind::Owned), Kind::Text) => {
                        Kind::Owned
                    }
                    (Some(previous), _) if previous != kind => return None,
                    _ => kind,
                });
            }
            if !owned.is_empty() || !protected.is_empty() {
                return None;
            }
        }
        for (pred, word) in integer_edges {
            if payloads.integer(word) {
                payloads.integer_use(word, pred)?;
            }
        }
        payloads.finish_merges(f)?;
        if !delayed_push.is_empty() || !directory_errors.is_empty()
            || !dynamic_tags.is_empty()
            || !variants.is_empty()
            || !pending_options.is_empty()
            || !pending_pairs.is_empty()
            || !payloads.complete()
            || scalar_reads.values().any(|(_, remaining)| *remaining != 0)
        {
            self.failure = format!("{}: unaccounted structured payload use", f.name);
            return None;
        }
        if let Some(layout) = shape {
            layout.signature(f);
        }
        if tail_optional {
            if !tail_transfer {
                return None;
            }
            f.set_wide_result(&[MirTy::I64, MirTy::I64, MirTy::Bool]);
        }
        if !text_payloads.is_empty() {
            return None;
        }
        self.failure = format!("{}: escaping or incomplete pair", f.name);
        if !short_loans.is_empty() || !scalar_projections.is_empty() {
            return None;
        }
        if !identities.is_empty() || !identity_reads.is_empty() || !option_reads.is_empty() || !published.is_empty() {
            return None;
        }
        if !merged.is_empty()
            || !edge_owners.is_empty()
            || !copy_literal.is_empty()
            || carried
                .iter()
                .any(|(dest, v)| slices.contains(v) && !snapshots.contains(dest))
            || !slice_ok.is_empty()
            || !pairs.is_empty()
            || !unpack.is_empty()
            || objects.values().any(|(_, left)| *left != 0)
            || fields.values().any(|(_, count)| *count != 0)
        {
            return None;
        }
        self.failure = format!("{}: incompatible vector or text merge", f.name);
        if !errors.is_empty()
            || !error_words.is_empty()
            || !writable.is_empty() || !mutable_words.is_empty()
            || !check_scalars.is_subset(&scalars)
            || !check_packed.is_subset(&packed)
            || !check_vectors.iter().all(|v| arrays.contains(v))
            || !check_text.iter().all(|v| borrowed.contains(v))
        {
            return None;
        }
        if owners.values().any(|(_, n)| *n != 0) {
            return None;
        }
        if !mutations.is_empty() || !native_projections.complete(){return None}
        if !pair_rows.validate(&uses) {
            self.failure=format!("{}: incompatible pair vector use",f.name);
            return None
        }
        // A plain or fallible vector can append owned rows through
        // one caller place while returning an independently pinned prefix.
        // Trace the written view back through loop phis before deciding
        // which caller argument must publish. Other inputs stay read-only.
        if matches!(result, Some(Kind::VectorResult | Kind::Vector)) && owns_added_rows && borrowed_writes.is_empty() && !local.writes.is_empty() {
            let mut changed = local.writes.clone();
            loop {
                let before = changed.len();
                for (dst, src) in &local.edges {
                    if changed.contains(dst) { changed.insert(*src); }
                }
                if before == changed.len() { break; }
            }
            let writers: Vec<_> = params.iter().enumerate().filter_map(|(j,k)|
                (*k == Kind::Rows && changed.contains(&f.params[j])).then_some(j)).collect();
            if let [position] = writers.as_slice() {
                if result == Some(Kind::Vector) {
                    // Publishing a write does not detach an unchanged prefix.
                    // Preserve the source dependency even for conditional updates.
                    // Extra read-only inputs are safe when every return
                    // depends solely on this writer. LocalRows::closed checks
                    // the other inputs against all writes after alias closure.
                    if !rebuild
                        || returned_views.is_empty() || returned_views.iter().any(|&v|
                            !origins.dependencies(v).is_some_and(|s| s == BTreeSet::from([*position]))) {
                        return None;
                    }
                    self.row_sources.insert(label?.0, BTreeSet::from([*position]));
                    independent = false;
                }
                local.inputs.remove(&f.params[*position]);
                self.row_appends.insert(label?.0, writers);
            }
        }
        if !scratch_sources.is_subset(&scratch_rows)|| !indexed_calls.is_empty() || !local.closed() {
            self.failure = format!("{}: owned vector element may escape its frame", f.name);
            return None;
        }
        let writers: Vec<_> = params
            .iter()
            .enumerate()
            .filter_map(|(j, k)| {
                (*k == Kind::Vector && local.managed.contains(&f.params[j])).then_some(j)
            })
            .collect();
        if !writers.is_empty() {
            if !borrowed_writes.is_disjoint(&local.managed)
                || !matches!(result,Some(Kind::Structured(s)) if s.form==structured::Form::Unit)
            {
                return None;
            }
            self.row_writers.insert(label?.0, writers);
        }
        // Only a producer with no borrowed pushes, input vectors or
        // pass-through views can outlive a temporary text argument.
        if result == Some(Kind::VectorResult) && borrowed_writes.is_empty()
            && let Some(inputs) = ok_returns.iter().try_fold(BTreeSet::new(), |mut all, &id| {
                all.extend(origins.dependencies(id)?);
                Some(all)
            })
        {
            // A helper may return a view derived from its input. When every
            // path traces back to a local owner, even across a loop, the
            // outer result is independent of this frame and its arguments.
            if !ok_returns.is_empty() && inputs.is_empty() {
                self.independent_results.insert(label?.0);
            }
            self.row_sources.insert(label?.0, inputs);
        }
        if result == Some(Kind::VectorResult) && independent && borrowed_writes.is_empty() {
            self.independent_results.insert(label?.0);
        }
        if !returned_views.is_disjoint(&local.managed) {
            result = Some(if independent && returned_views.is_disjoint(&local.inputs) {
                Kind::IndependentRows
            } else {
                Kind::Rows
            });
        }
        if !discard_errors.is_empty()
            || !ok_flags.is_empty()
            || !ok_texts.is_empty()
            || !ok_views.is_empty()
            || !ok_bytes.is_empty()
            || !err_texts.is_empty()
        {
            return None;
        }
        if !ignored.is_empty()
            || !processes.starts.is_empty()
            || !processes.waits.is_empty()
            || !scalar_success.is_empty()
        {
            return None;
        }
        // An error-only helper has no success owner or implicit success
        // ABI. Allow only proven tagged errors, forwarded intact at a tail.
        if niche_result && result.is_none() && !err_returns.is_empty()
            && f.blocks.iter().all(|b| match &b.term {
                Some(Terminator::Return {lo:Some(v),hi:None,more}) => more.is_empty() && err_returns.contains(v),
                Some(Terminator::Return {..}) => false,
                _=>true,
            })
        {
            result=Some(Kind::ErrorOnly);
            f.ret_ty=Some(MirTy::I64);
        } else if niche_result && result == Some(Kind::Child) {
            f.ret_ty = Some(MirTy::I64);
        } else if niche_result && result == Some(Kind::FileText) {
            if !invalid_blocks.is_empty()
                || converted.is_empty()
                || !err_returns.is_empty()
                || !text_returns.is_empty()
                || !ok_returns.is_empty()
            {
                return None;
            }
            f.ret_ty = Some(MirTy::I64);
        } else if niche_result {
            if ok_returns.is_empty() == text_returns.is_empty()
                || (err_returns.is_empty() && !forwards_tuple && !forwards_text_result && views.forwarded.is_empty())
            {
                return None;
            }
            f.ret_ty = Some(MirTy::I64);
        }
        if !scalar_results.is_empty() {
            if result != Some(Kind::TextResult)
                || text_returns.len() != scalar_results.len()
                || forwards_text_result
            {
                return None;
            }
            for block in &mut f.blocks {
                if let Some(Terminator::Return { lo, hi, more }) = &mut block.term {
                    if hi.is_some() || !more.is_empty() {
                        return None;
                    }
                    let id = (*lo)?;
                    *hi = Some(if let Some(n) = scalar_results.remove(&id) {
                        n
                    } else if err_returns.contains(&id) {
                        constant(&mut f.types, &mut block.insts, 0)
                    } else {
                        return None;
                    });
                }
            }
            f.set_wide_result(&[MirTy::I64, MirTy::I64]);
            result = Some(pair_layout?);
        }
        // A single calling convention covers all error exits. When an
        // owning error can reach this caller, materialize borrowed errors
        // before the local view slots close, only on their selected edge.
        for (needed, blocks) in [
            (owning_errors, borrowed_errors),
            (result == Some(Kind::Owned), borrowed_text),
        ] {
            if !needed {
                continue;
            }
            for bid in blocks {
                let b = &mut f.blocks[bid];
                let Some(Terminator::Return { lo: Some(v), .. }) = &mut b.term else {
                    return None;
                };
                let out = &mut b.insts;
                let source = *v;
                *v = fresh(&mut f.types);
                clone_text(&mut f.types, out, source, *v);
            }
        }
        if let Some(frame) = indexed_output {
            f.params.push(frame.slot);
            f.ret_ty = Some(MirTy::I64);
        }
        if !product_returns.is_empty() || products.values().any(|(_,_,left)|*left!=0) {return None}
        if let Some(slots)=product_output {
            if result!=Some(Kind::TextProduct(product_layout?)){return None}
            f.params.extend(slots);
        }
        if !groups.is_empty() || projections_left.values().any(|(n, _)| *n != 0) {return None}
        if !group_output.is_empty() {
            let detached = group_fields.iter().all(|&v|
                origins.dependencies(v).is_some_and(|inputs| inputs.is_empty()));
            if ok_returns.len()!=1 || !borrowed_writes.is_empty()
                || (!detached && (!independent || !local.inputs.is_empty())) {
                self.failure=format!("{}: vector product requires independently owned fields",f.name);
                return None
            }
            f.params.extend(group_output);
        }
        if let Some((_,_,slots))=flat_return { f.params.extend(slots); }
        if let Some((slot,_))=native_output {f.params.push(slot);}
        if let Some(slot) = rows_output {
            if !independent || !borrowed_writes.is_empty() || !local.inputs.is_empty() {
                return None;
            }
            f.params.push(slot);
        }
        if let Some((_, ptr)) = snapshot_output {
            f.params.push(ptr);
        }
        self.failure = format!("{}: invalid result frame", f.name);
        views.finish(
            f,
            matches!(
                result?,
                Kind::Words
                    | Kind::Packed
                    | Kind::Vector
                    | Kind::PairRows
                    | Kind::Rows
                    | Kind::IndependentRows
                    | Kind::VectorResult
            ),
            &err_returns,
        )?;
        for t in &mut f.types {
            if *t == MirTy::HeapRef {
                *t = MirTy::I64;
            }
        }
        if !instance_procs.is_empty() || !table_loads.is_empty() || !global_procs.is_empty()
            || !pending.is_empty()
            || !bindings.is_empty()
            || !records.is_empty()
            || !successes.is_empty()
        {
            return None;
        }
        if f.ret_ty == Some(MirTy::HeapRef) {
            f.ret_ty = Some(MirTy::I64);
        }
        if owning_errors {
            return (result == Some(Kind::Tagged)).then_some(Kind::OwnedTagged);
        }
        result
    }
}

pub(super) fn helpers(
    module: &mut ObjectModule,
    windows: bool,
    files: bool,
    mkdir: bool,
    directory: bool,
    blocks: bool,
    channels: bool,
) -> Result<(), Text> {
    native_mir::start_native_capture();
    let mut p = compiler::Pipeline::new();
    p.set_host_grants(compiler::HostGrants {
        allow_memory: vec![Text::new()],
        allow_libc: true,
        ..Default::default()
    });
    p.set_memory(common::MemoryStrategy::NoFree);
    p.set_opt_level(compiler::OptLevel::None);
    p.set_keep_fns_in(Some(std::sync::Arc::new(|s: &str| {
        s.ends_with("<input>.coil")
    })));
    let (provider, alloc, free) = if windows {
        (
            include_str!("../../../machine/src/memory/bytes_windows64.coil"),
            &["GetProcessHeap", "HeapAlloc"][..],
            &["GetProcessHeap", "HeapFree"][..],
        )
    } else {
        (
            include_str!("../../../machine/src/memory/bytes_unix64.coil"),
            &["malloc"][..],
            &["free"][..],
        )
    };
    let compiled = p.compile_src(&format!(
        "{}\n{provider}\n{}",
        concat!(
            include_str!("../../../machine/src/memory/string_storage.coil"),
            "\n",
            include_str!("strings.coil"),
            "\n",
            include_str!("views.coil"),
            "\n",
            include_str!("directory.coil"),
            "\n",
            include_str!("paths.coil"),
            "\n",
            include_str!("channel.coil")
        ),
        if blocks {
            include_str!("blocks.coil")
        } else {
            ""
        }
    ));
    let bodies = native_mir::take_native_capture();
    compiled.map_err(|e| format!("text provider: {e:?}"))?;
    if files {
        let body = bodies
            .iter()
            .find(|b| b.name == "rf_from_bytes")
            .ok_or("missing byte conversion")?;
        bootstrap_native::emit_linked(
            module,
            &body.mir,
            &body.name,
            &[
                "coil_bootstrap_system_alloc",
                "coil_bootstrap_system_free",
                "memcpy",
                "rf_valid_text",
                "rf_exit",
            ],
        );
    }
    if blocks {
        let body = bodies
            .iter()
            .find(|b| b.name == "rf_clear_blocks")
            .ok_or("missing block release")?;
        bootstrap_native::emit_linked(
            module,
            &body.mir,
            &body.name,
            &[
                "rf_items",
                "rf_view_length",
                "free",
                "coil_bootstrap_rf_assign",
            ],
        );
    }
    if directory {
        let body = bodies
            .iter()
            .find(|b| b.name == "rf_directory")
            .ok_or("missing directory helper")?;
        bootstrap_native::emit_linked(
            module,
            &body.mir,
            &body.name,
            &[
                "rf_dir_open",
                "rf_dir_next",
                "rf_dir_sort",
                "rf_items",
                "rf_view_length",
                "coil_bootstrap_rf_assign",
                "coil_bootstrap_rf_append",
                "coil_bootstrap_rf_adopt",
            ],
        );
    }
    if channels {
        for (name, imports) in [
            (
                "rf_samples",
                &[
                    "coil_bootstrap_system_alloc",
                    "rf_exit",
                    "coil_bootstrap_rf_assign",
                ][..],
            ),
            ("rf_push", &["coil_bootstrap_system_alloc", "rf_exit"][..]),
            (
                "rf_pop",
                &[
                    "coil_bootstrap_system_free",
                    "rf_channel_poll",
                    "memcpy",
                    "coil_bootstrap_rf_assign",
                    "coil_bootstrap_rf_release",
                ],
            ),
            ("rf_shut", &[]),
            ("rf_drain", &["coil_bootstrap_rf_pop"]),
        ] {
            let body = bodies
                .iter()
                .find(|b| b.name == name)
                .ok_or("missing channel helper")?;
            bootstrap_native::emit_linked(module, &body.mir, name, imports);
        }
    }
    if mkdir {
        let body = bodies
            .iter()
            .find(|b| b.name == "rf_mkdir_all")
            .ok_or("missing rf_mkdir_all")?;
        bootstrap_native::emit_linked(
            module,
            &body.mir,
            &body.name,
            &[
                "strlen",
                "rf_mkdir_one",
                "coil_bootstrap_system_alloc",
                "memcpy",
                "coil_bootstrap_system_free",
            ],
        );
    }
    for (name, imports) in [
        ("system_alloc", alloc),
        ("system_free", free),
        ("string_offset", &[]),
        (
            "rf_slice",
            &[
                "strlen",
                "coil_bootstrap_string_offset",
                "coil_bootstrap_system_alloc",
                "memcpy",
            ],
        ),
        ("rf_replace", &["coil_bootstrap_rf_drop"]),
        ("rf_move_text", &[]),
        ("rf_borrow_text", &[]),
        ("rf_string_byte", &["strlen"]),
        ("rf_drop", &["strlen", "coil_bootstrap_system_free"]),
        (
            "rf_release",
            &["coil_bootstrap_system_free", "coil_bootstrap_rf_drop"],
        ),
        ("rf_adopt", &["coil_bootstrap_system_alloc", "rf_exit"]),
        (
            "rf_pair_offset", &["rf_view_length","rf_report_panic"],
        ),
        (
            "rf_zero_words",
            &[
                "rf_exit",
                "coil_bootstrap_rf_byte_view",
                "coil_bootstrap_rf_assign",
            ],
        ),
        (
            "rf_copy_bytes",
            &[
                "coil_bootstrap_rf_byte_view",
                "memcpy",
                "coil_bootstrap_rf_assign",
            ],
        ),
        (
            "rf_byte_view",
            &[
                "coil_bootstrap_rf_assign",
                "rf_exit",
                "coil_bootstrap_system_alloc",
            ],
        ),
        ("rf_expand_bytes",&["coil_bootstrap_rf_zero_words","rf_items"]),
        ("rf_reserve_words",&["rf_exit","coil_bootstrap_rf_byte_view"]),
        ("rf_detach_words",&["rf_view_length","rf_items","coil_bootstrap_rf_byte_view","memcpy","coil_bootstrap_rf_assign"]),
        ("rf_update_word",&["rf_view_length","rf_report_panic","coil_bootstrap_rf_detach_words","rf_items"]),
        (
            "rf_update_text",
            &[
                "rf_view_length",
                "rf_report_panic",
                "rf_exit",
                "coil_bootstrap_rf_byte_view",
                "rf_items",
                "coil_bootstrap_rf_adopt",
                "coil_bootstrap_rf_slice",
                "coil_bootstrap_rf_assign",
            ],
        ),
        (
            "rf_struct_image",
            &[
                "rf_view_length",
                "rf_items",
                "rf_exit",
                "coil_bootstrap_rf_zero_words",
            ],
        ),
        ("rf_new_record", &["coil_bootstrap_system_alloc", "rf_exit"]),
        (
            "rf_clear_records",
            &["coil_bootstrap_rf_release", "coil_bootstrap_system_free"],
        ),
        ("rf_assign", &["coil_bootstrap_rf_release"]),
        (
            "rf_append",
            &[
                "rf_view_length",
                "rf_items",
                "rf_exit",
                "coil_bootstrap_system_alloc",
                "memcpy",
                "coil_bootstrap_rf_assign",
            ],
        ),
        (
            "rf_concat",
            &["strlen", "memcpy", "coil_bootstrap_system_alloc"],
        ),
        (
            "rf_output",
            &[
                "strlen",
                "memcpy",
                "rf_write",
                "coil_bootstrap_system_alloc",
                "coil_bootstrap_system_free",
                "coil_bootstrap_rf_drop",
            ],
        ),
    ] {
        let b = bodies
            .iter()
            .find(|b| b.name == name)
            .ok_or_else(|| format!("missing {name}"))?;
        bootstrap_native::emit_linked(module, &b.mir, name, imports);
    }
    Ok(())
}

// Accept only a fresh packed array with a single reserve, returned unchanged.
fn capacity_view(target: Label, bodies: &[NativeBody], word:u8) -> bool {
    let Some(f) = bodies
        .iter()
        .find(|b| b.entry == Some(target))
        .map(|b| &b.mir)
    else {
        return false;
    };
    let ([n], [b]) = (f.params.as_slice(), f.blocks.as_slice()) else {
        return false;
    };
    let [
        Alloc {
            dest,
            kind: MirAllocKind::Array,
            elems,
            kinds,
        },
        GcBarrier {
            dest: array,
            object,
            kind: MirGcKind::Safepoint,
        },
        reserve @ HostInvoke {
            args,
            layout: 0,
            dest_hi: None,
            ..
        },
    ] = b.insts.as_slice()
    else {
        return false;
    };
    f.cleanup.is_none()
        && f.ret_ty == Some(MirTy::HeapRef)
        && f.ty(*n) == MirTy::I64
        && *kinds == common::PackedKinds::from(word)
        && elems.is_empty()
        && dest == object
        && host(reserve, "vec_reserve")
        && args.as_slice() == [*array, *n]
        && returns(b, *array)
}

// Inline a pure vector constructor or its zero-argument forwarding helper.
fn empty_view(target: Label, bodies: &[NativeBody]) -> Option<Kind> {
    let body = |label| {
        bodies
            .iter()
            .find(|b| b.entry == Some(label))
            .map(|b| &b.mir)
    };
    let layout = |f: &MirFunc| {
        if empty_vector(f) {
            Some(Kind::Vector)
        } else if empty_kind(f, common::WORD_BYTE) {
            Some(Kind::Packed)
        } else if empty_kind(f, common::WORD_SCALAR) {
            Some(Kind::Words)
        } else {
            None
        }
    };
    let f = body(target)?;
    if let Some(kind) = layout(f) {
        return Some(kind);
    }
    let [b] = f.blocks.as_slice() else {
        return None;
    };
    let [
        Call {
            target,
            dest,
            args,
            dest_hi: None,
            dest_more,
        },
    ] = b.insts.as_slice()
    else {
        return None;
    };
    if !f.params.is_empty()
        || f.cleanup.is_some()
        || f.ret_ty != Some(MirTy::HeapRef)
        || !args.is_empty()
        || !dest_more.is_empty()
        || !returns(b, *dest)
    {
        return None;
    }
    layout(body(*target)?)
}

// Follow aliases of each vector argument through joins. A text borrow may
// accompany these arguments only if the callee cannot store into them,
// publish them to its caller or pass an alias to another helper.
fn reads_only(f: &MirFunc, kinds: &[Kind]) -> bool {
    let inputs: BTreeSet<_> = f
        .params
        .iter()
        .zip(kinds)
        .filter_map(|(v, kind)| matches!(kind, Kind::Vector | Kind::Rows).then_some(*v))
        .collect();
    if inputs.is_empty() || kinds.len() != f.params.len() {
        return false;
    }
    observes_only(f, inputs, None)
}

// A loan on a refillable byte buffer must stay isolated across every
// loop merge. Ordinary immutable row inputs may merge with other rows.
fn observes_only(
    f: &MirFunc,
    mut inputs: BTreeSet<ValueId>,
    mut loans: Option<&mut Vec<(Label,usize,usize)>>,
) -> bool {
    let isolated = loans.is_some();
    loop {
        let count = inputs.len();
        for b in &f.blocks {
            for i in &b.insts {
                if !i.operands().iter().any(|v| inputs.contains(v)) {
                    continue;
                }
                match i {
                    Phi {
                        dest,
                        ty: MirTy::HeapRef,
                        ..
                    } => {
                        inputs.insert(*dest);
                    }
                    ArrayLen { array, .. } if inputs.contains(array) => (),
                    Index { array, dest, .. } if inputs.contains(array)
                        && (!isolated || matches!(f.ty(*dest), MirTy::Bool | MirTy::I64)) => (),
                    Call {target, args, ..} if isolated => {
                        let Some(pending) = loans.as_deref_mut() else {return false};
                        let mut positions = args.iter().enumerate()
                            .filter(|(_,v)| inputs.contains(*v)).map(|(k,_)| k);
                        let Some(index) = positions.next() else {return false};
                        if positions.next().is_some() {return false}
                        if inputs.len()==count { pending.push((*target,args.len(),index)); }
                    }
                    KeepAlive { .. } | ClearWord { .. } if !isolated => (),
                    _ => return false,
                }
            }
            if b.term
                .as_ref()
                .is_none_or(|t| t.uses().any(|v| inputs.contains(&v)))
            {
                return false;
            }
        }
        if inputs.len() == count {
            return !isolated || f.blocks.iter().flat_map(|b| &b.insts).all(|i| match i {
                Phi { dest, args, .. } if inputs.contains(dest) =>
                    args.iter().all(|(_,v)| inputs.contains(v)),
                _ => true,
            });
        }
    }
}

// HeapRef also represents a vector. Only select the text snapshot
// proof for a return whose phi chain has a verified text input. The
// lowering still validates every incoming value, including backedges.
fn text_seed(f: &MirFunc, params: &[Kind], result: ValueId) -> bool {
    let mut pending = vec![result];
    let mut seen = BTreeSet::new();
    while let Some(id) = pending.pop() {
        if f.params.iter().zip(params).any(|(v,k)| *v==id && *k==Kind::Text) { return true; }
        if !seen.insert(id) {
            continue;
        }
        for inst in f.blocks.iter().flat_map(|b| &b.insts) {
            match inst {
                String { dest, .. } if *dest == id => return true,
                HostInvoke { dest, native_id: common::STRING_CONCAT_ID, .. } if *dest == id => return true,
                Phi {
                    dest,
                    args,
                    ty: MirTy::HeapRef,
                } if *dest == id => {
                    pending.extend(args.iter().map(|(_, v)| *v));
                    break;
                }
                _ => {}
            }
        }
    }
    false
}

// The second lane is already owned. Protect it while the first
// allocation can still fail, then transfer both in the wide return.
fn complete_text_pair(types: &mut Vec<MirTy>, out: &mut Vec<MirInst>, src: ValueId, second: ValueId) -> ValueId {
    watch(types, out, second);
    let first = fresh(types);
    clone_text(types, out, src, first);
    out.push(direct(fresh(types), "rf_disarm", &[second]));
    first
}

fn clone_text(types: &mut Vec<MirTy>, out: &mut Vec<MirInst>, src: ValueId, dest: ValueId) {
    let zero = constant(types, out, 0);
    let end = constant(types, out, i64::MAX);
    let tmp = fresh(types);
    out.push(direct(tmp, "coil_bootstrap_rf_slice", &[src, zero, end]));
    out.push(direct(dest, "rf_require", &[tmp]));
}

// The word emitter's existing record primitive allocates aligned stack slots.
// All views are initialized on entry, including those on untaken branches.
// A vector result is copied into caller storage before the frame releases it.
#[derive(Default)]
struct Views {
    // A tail call can fill the caller's own result slot. Never treat
    // its tagged error as a view or copy the success back onto itself.
    output: Option<ValueId>,
    forwarded: BTreeSet<ValueId>,
    records: Option<ValueId>,
    watches: Vec<ValueId>,
    slots: Vec<ValueId>,
    entry: Vec<MirInst>,
}
impl Views {
    fn record(
        &mut self,
        types: &mut Vec<MirTy>,
        out: &mut Vec<MirInst>,
        width: usize,
        mask: i64,
    ) -> Option<ValueId> {
        if !(1..=common::PACKED_KIND_WORDS).contains(&width) {
            return None;
        }
        let owner = if let Some(owner) = self.records {
            owner
        } else {
            let slot = self.slot(types);
            let owner = fresh(types);
            self.entry.push(direct(owner, "rf_mark_records", &[slot]));
            self.records = Some(owner);
            owner
        };
        let n = constant(types, out, width as i64);
        let bits = constant(types, out, mask);
        let record = fresh(types);
        out.push(direct(
            record,
            "coil_bootstrap_rf_new_record",
            &[owner, n, bits],
        ));
        Some(record)
    }

    fn watch_slot(&mut self, types: &mut Vec<MirTy>) -> ValueId {
        let z = constant(types, &mut self.entry, 0);
        let frame = fresh(types);
        self.entry.push(direct(frame, "rf_record", &[z, z]));
        self.entry.push(direct(fresh(types), "rf_watch", &[frame]));
        self.watches.push(frame);
        frame
    }
    fn slot(&mut self, types: &mut Vec<MirTy>) -> ValueId {
        let z = constant(types, &mut self.entry, 0);
        let ptr = fresh(types);
        self.entry.push(direct(ptr, "rf_record", &[z, z, z, z]));
        let slot = fresh(types);
        self.entry.push(direct(slot, "rf_open_view", &[ptr]));
        self.slots.push(slot);
        slot
    }
    fn finish(self, f: &mut MirFunc, vector: bool, err_returns: &BTreeSet<ValueId>) -> Option<()> {
        if !vector && self.slots.is_empty() && self.watches.is_empty() {
            return Some(());
        }
        if f.entry.index() != 0
            || self.slots.len() + self.watches.len() > 1024
            || f.blocks.iter().any(|b| {
                b.term
                    .as_ref()
                    .is_some_and(|t| t.successors().any(|s| s.index() == 0))
            })
        {
            return None;
        }
        if self.output.is_some() && !vector {
            return None;
        }
        let ret = vector.then(|| {
            let p = self.output.unwrap_or_else(|| fresh(&mut f.types));
            f.params.push(p);
            p
        });
        f.blocks.first_mut()?.insts.splice(0..0, self.entry);
        for b in &mut f.blocks {
            if let Some(Terminator::Return { lo: Some(v), .. }) = &mut b.term {
                if let Some(slot) =
                    ret.filter(|_| !err_returns.contains(v) && !self.forwarded.contains(v))
                {
                    let result = fresh(&mut f.types);
                    b.insts.push(direct(result, "rf_copy_view", &[slot, *v]));
                    *v = result;
                }
                // rf_exit drains the entire active view chain itself.
                if b.insts
                    .iter()
                    .any(|i| matches!(i, ExternCall { sig, .. } if sig.symbol == "rf_exit"))
                {
                    continue;
                }
                for frame in self.watches.iter().rev() {
                    b.insts
                        .push(direct(fresh(&mut f.types), "rf_close_watch", &[*frame]));
                }
                for slot in self.slots.iter().rev() {
                    b.insts
                        .push(direct(fresh(&mut f.types), "rf_close_view", &[*slot]));
                }
            }
        }
        Some(())
    }
}

fn watch(types: &mut Vec<MirTy>, out: &mut Vec<MirInst>, v: ValueId) {
    let z = constant(types, out, 0);
    let frame = fresh(types);
    out.push(direct(frame, "rf_record", &[v, z]));
    out.push(direct(fresh(types), "rf_watch", &[frame]));
}

// Track copies and loop aliases to a fixed point. Caller-owned views are
// read-only. Element borrows must end at output or be copied before the
// view closes. An unchecked transfer across a call remains an escape.
#[derive(Default)]
struct LocalRows {
    inputs: BTreeSet<ValueId>,
    writes: BTreeSet<ValueId>,
    merged: BTreeSet<ValueId>,
    managed: BTreeSet<ValueId>,
    escape: BTreeSet<ValueId>,
    edges: Vec<(ValueId, ValueId)>,
}
impl LocalRows {
    fn closed(&mut self) -> bool {
        if self.managed.is_empty() {
            return true;
        }
        loop {
            let count = self.managed.len() + self.inputs.len();
            for (a, b) in &self.edges {
                if self.inputs.contains(a) || self.inputs.contains(b) {
                    self.inputs.extend([*a, *b]);
                }
                if self.managed.contains(a) || self.managed.contains(b) {
                    self.managed.extend([*a, *b]);
                }
            }
            if self.managed.len() + self.inputs.len() == count {
                return self.managed.is_disjoint(&self.escape)
                    && self.inputs.is_disjoint(&self.writes);
            }
        }
    }
}

// A loop accumulator selects either its previous string or the latest
// call result. Prove a closed SSA cycle: the old value is used only by
// the merge, the replacement clear and the final return. The update
// cannot run without replacing the slot on that edge.
fn text_replacement(f: &MirFunc, uses: &[usize]) -> Option<ValueId> {
    if f.ret_ty != Some(MirTy::HeapRef) {
        return None;
    }
    for update in &f.blocks {
        let [
            ..,
            Call {
                dest: new,
                dest_hi: None,
                dest_more,
                ..
            },
            ClearWord { value: old, .. },
        ] = update.insts.as_slice()
        else {
            continue;
        };
        let Some(Terminator::Jump { dest: join }) = update.term else {
            continue;
        };
        if !dest_more.is_empty()
            || uses[new.index()] != 1
            || uses[old.index()] != 3
            || !f.blocks.iter().any(|b| returns(b, *old))
        {
            continue;
        }
        let Some(Phi {
            dest: next,
            ty: MirTy::HeapRef,
            args,
        }) = f.blocks[join.index()].insts.first()
        else {
            continue;
        };
        if args.len() != 2
            || !args.contains(&(update.id, *new))
            || !args.iter().any(|(_, v)| v == old)
            || uses[next.index()] != 1
        {
            continue;
        }
        if f.blocks.iter().any(|b|b.insts.iter().any(|i|matches!(i,Phi{dest,ty:MirTy::HeapRef,args} if dest==old && args.len()==2 && args.contains(&(join,*next)) &&
            args.iter().any(|(pred,v)| f.blocks[pred.index()].insts.iter().any(|inst|matches!(inst,String{dest,..} if dest==v)))))){
            return Some(*new)
        }
    }
    None
}

fn byte_range(
    data: ValueId,
    packed: &BTreeSet<ValueId>,
    bytes: &BTreeMap<ValueId, ValueId>,
    types: &mut Vec<MirTy>,
    out: &mut Vec<MirInst>,
) -> Option<(ValueId, ValueId)> {
    if !packed.contains(&data) {
        return Some((data, *bytes.get(&data)?));
    }
    let ptr = fresh(types);
    let len = fresh(types);
    out.push(direct(ptr, "rf_items", &[data]));
    out.push(direct(len, "rf_view_length", &[data]));
    Some((ptr, len))
}
