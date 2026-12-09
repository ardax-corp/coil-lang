//! One body's MIR as a wasm function.
//!
//! Every word is an `i64` local (a `float` on its bits); the first parameter
//! is the call's `NativeCtx`. Ops the emitter does not do inline call the
//! `coil_native_*` helper the interpreter calls for them, and a helper that
//! bailed sends the function out through its bail exit, as native code does
//! (`docs/internals/native.md`, "Panics").

use std::collections::HashMap;

use compiler::native_mir::{
    AllocCall, BlockId, Label, MirAllocKind, MirBinOp, MirCastKind, MirCmpOp, MirConst, MirFunc, MirInst, MirTy, MirUnaryOp, Terminator, ValueId, alloc_call, is_generator, is_tail_call_inst, ty_of, word_kind,
};
use machine::native::{NO_SITE, NOT_AN_ENUM, NativeSite, TRAP_HELPER, TRAP_OVERFLOW};

use crate::cfg::{self, Cfg};
use crate::enc::{self, Code};
use crate::module::FuncType;

/// The runner's helpers a body may call, by name, with their wasm types.
pub const HELPERS: &[(&str, &[u8], &[u8])] = {
    use enc::{F64 as F, I32 as P, I64 as W};
    &[
        ("coil_native_unwind", &[P, W, W], &[]),
        ("coil_native_int_op", &[P, W, W, W], &[W]),
        ("coil_native_fmod", &[F, F], &[F]),
        ("coil_native_powf", &[F, F], &[F]),
        ("coil_native_call_pc", &[P, W, P, W], &[W]),
        ("coil_native_collect", &[P], &[]),
        ("coil_native_rc", &[P, W, W], &[W]),
        ("coil_native_probe", &[P, W], &[W]),
        ("coil_native_panic", &[P, W, W], &[W]),
        ("coil_native_print", &[P, W], &[W]),
        ("coil_native_string", &[P, W], &[W]),
        ("coil_native_stringify", &[P, W, W], &[W]),
        ("coil_native_eq", &[P, W, W], &[W]),
        ("coil_native_format", &[P, W, P, W], &[W]),
        ("coil_native_host", &[P, W, W, P, W], &[W]),
        ("coil_native_product_load", &[P, W, W], &[W]),
        ("coil_native_enum_tag", &[W], &[W]),
        ("coil_native_free_early", &[P, W, W], &[W]),
        ("coil_native_index", &[P, W, W], &[W]),
        ("coil_native_store_index", &[P, W, W, W], &[W]),
        ("coil_native_len", &[W], &[W]),
        ("coil_native_set_field", &[P, W, W, W], &[W]),
        ("coil_native_array_push", &[P, W, W], &[W]),
        ("coil_native_alloc", &[P, W, P, W, W], &[W]),
        ("coil_native_offer_slot", &[P, W], &[W]),
        ("coil_native_defer_pc", &[P, W, P, W], &[]),
        ("coil_native_interp_pc", &[P, W, P, W], &[W]),
        ("coil_native_cow", &[P, W, W], &[W]),
        ("coil_native_cow_field", &[P, W, W], &[W]),
        ("coil_native_cow_index", &[P, W, W], &[W]),
        ("coil_native_cow_pin", &[P, W], &[W]),
        ("coil_native_cow_unpin", &[P, W, W], &[W]),
        ("coil_native_cow_mark", &[P], &[W]),
        ("coil_native_cow_note", &[P, W, W], &[W]),
        ("coil_native_rc_reuse", &[P, W, W], &[W]),
        ("coil_native_call_value", &[P, W, P, W, W], &[W]),
        ("coil_native_vector", &[P, W, W, P, W, P, W, W, W], &[W]),
        ("coil_native_resume", &[P, W, W, W], &[W]),
        ("coil_native_coro_done", &[P, W], &[W]),
        ("coil_native_lane_index", &[P, W, W], &[W]),
        ("coil_native_lane_store", &[P, W, W, W, W, W, W, W], &[W]),
        ("coil_native_lane_push", &[P, W, W, W, W, W, W], &[W]),
        ("coil_native_lanes_to_words", &[P, W, W, W, W], &[W]),
    ]
};

/// What every body's code may refer to.
pub struct Env {
    pub helpers: HashMap<&'static str, u32>,
    pub ctx_bail: u32,
    pub ctx_ret_hi: u32,
    pub ctx_gc_due: u32,
    pub ctx_statics: u32,
    pub ctx_statics_len: u32,
    pub depth: u32,
    pub sp: u32,
    /// Where the code table's data is in memory (`crate::TABLE_DATA`).
    pub data_at: u32,
}

/// What a body's callers need of it.
#[derive(Clone)]
pub struct Callee {
    pub pc: Option<u32>,
    /// Its function index, when it has wasm code.
    pub func: Option<u32>,
    pub params: usize,
    pub words: usize,
    pub is_drop: bool,
}

/// A body's wasm type: `ctx`, then its parameters; one result per word.
pub fn body_type(params: usize, words: usize) -> FuncType {
    let mut p = vec![enc::I32];
    p.extend(std::iter::repeat_n(enc::I64, params));
    FuncType { params: p, results: vec![enc::I64; words] }
}

/// Words a body returns: one, or two with a `hi` word.
pub fn ret_words(f: &MirFunc) -> usize {
    if f.ret_hi_ty.is_some() { 2 } else { 1 }
}

/// Why `f` gets no wasm code, if it does not.
pub fn refusal(f: &MirFunc) -> Option<String> {
    if let Some(why) = f.emit_refusal {
        return Some(why.to_string());
    }
    if is_generator(f) {
        return Some("a generator (runs on the interpreter until compiled parking)".to_string());
    }
    if f.home_base.is_some() {
        return Some("a cleanup pad (runs on the interpreter)".to_string());
    }
    if !f.ret_more_tys.is_empty() {
        return Some("a result of more than two words".to_string());
    }
    for b in &f.blocks {
        for i in &b.insts {
            if let Some(why) = inst_refusal(f, i) {
                return Some(why);
            }
        }
        if b.term.is_none() {
            return Some("a block with no terminator".to_string());
        }
        if let Some(Terminator::Return { more, .. }) = &b.term
            && !more.is_empty()
        {
            return Some("a result of more than two words".to_string());
        }
    }
    None
}

fn inst_refusal(f: &MirFunc, i: &MirInst) -> Option<String> {
    let name = match i {
        MirInst::Const { .. }
        | MirInst::Cmp { .. }
        | MirInst::Unary { .. }
        | MirInst::Cast { .. }
        | MirInst::Phi { .. }
        | MirInst::KeepAlive { .. }
        | MirInst::ClearWord { .. }
        | MirInst::GcBarrier { .. }
        | MirInst::Probe { .. }
        | MirInst::RcInc { .. }
        | MirInst::RcDec { .. }
        | MirInst::Panic { .. }
        | MirInst::Print { .. }
        | MirInst::String { .. }
        | MirInst::Stringify { .. }
        | MirInst::StrEq { .. }
        | MirInst::Format { .. }
        | MirInst::HostInvoke { .. }
        | MirInst::ProductLoad { .. }
        | MirInst::MatchPayload { .. }
        | MirInst::LoadStatic { .. }
        | MirInst::StoreStatic { .. }
        | MirInst::FreeEarly { .. }
        | MirInst::Index { .. }
        | MirInst::StoreIndex { .. }
        | MirInst::ArrayLen { .. }
        | MirInst::HeapFieldStore { .. }
        | MirInst::ArrayPush { .. }
        | MirInst::Alloc { .. }
        | MirInst::AllocAt { .. }
        | MirInst::HomeLoad { .. }
        | MirInst::HomeStore { .. }
        | MirInst::Bin { .. }
        | MirInst::CodePtr { .. }
        | MirInst::Cow { .. }
        | MirInst::CowIndex { .. }
        | MirInst::CowPin { .. }
        | MirInst::CowUnpin { .. }
        | MirInst::RcReuse { .. }
        | MirInst::ResumeCoro { .. }
        | MirInst::DoneCoro { .. }
        | MirInst::LanesToWords { .. } => return None,
        MirInst::ByteScan { .. } | MirInst::VecLoop { .. } => {
            return compiler::native_mir::vector_op(i).is_none().then(|| "a vector op the runtime's encoding cannot hold".to_string());
        }
        MirInst::CallIndirect { args, .. } => {
            return (args.len() > 64).then(|| "an indirect call of more than 64 words".to_string());
        }
        MirInst::LaneIndex { dest_more: more, .. } | MirInst::LaneStore { more, .. } | MirInst::LanePush { more, .. } => {
            return (!more.is_empty()).then(|| "a lane element of more than two words (not compiled yet)".to_string());
        }
        MirInst::Call { dest_more, .. } => {
            return (!dest_more.is_empty()).then(|| "a call of more than two result words".to_string());
        }
        other => format!("{other:?}"),
    };
    let _ = f;
    let op = name.split([' ', '{', '(']).next().unwrap_or("op").to_string();
    Some(format!("`{op}` (not compiled yet)"))
}

/// The state of one body's lowering.
pub struct Lower<'a> {
    env: &'a Env,
    f: &'a MirFunc,
    callees: &'a [Callee],
    by_label: &'a HashMap<Label, usize>,
    /// `pos_of[block id]`.
    pos_of: Vec<usize>,
    cfg: Cfg,
    /// Each value's local.
    loc: Vec<u32>,
    /// Scratch `i64` locals.
    t0: u32,
    t1: u32,
    /// The words of a helper call.
    spt: u32,
    /// Temporaries of φ copies.
    phi_tmp: Vec<u32>,
    words: usize,
    site_pc: Option<u32>,
    /// The body's entry id.
    pc: Option<u32>,
    /// The `i32` local with the address of the body's homes on the shadow
    /// stack, and their bytes there, when it has any.
    homes: Option<(u32, u32)>,
    pub sites: &'a mut Vec<NativeSite>,
    /// The code table's data (`crate::TABLE_DATA`).
    data: &'a mut Vec<u64>,
    c: Code,
    /// The structured context: each open `block` / `loop` / `if`, innermost last.
    ctx: Vec<Frame>,
    /// Locals past the parameters, by type.
    locals: Vec<u8>,
}

/// A call's argument word.
enum Word {
    Value(ValueId),
    Local(u32),
}

#[derive(Clone, Copy, PartialEq)]
enum Frame {
    If,
    Loop(usize),
    BlockBefore(usize),
}

impl<'a> Lower<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(env: &'a Env, f: &'a MirFunc, callees: &'a [Callee], by_label: &'a HashMap<Label, usize>, pc: Option<u32>, site_pc: Option<u32>, sites: &'a mut Vec<NativeSite>, data: &'a mut Vec<u64>) -> Result<Self, String> {
        let max_id = f.blocks.iter().map(|b| b.id.0 as usize + 1).max().unwrap_or(0);
        let mut pos_of = vec![usize::MAX; max_id.max(f.entry.0 as usize + 1)];
        for (i, b) in f.blocks.iter().enumerate() {
            pos_of[b.id.0 as usize] = i;
        }
        let cfg = cfg::analyze(f, &pos_of)?;
        let nparams = f.params.len() as u32;
        let mut loc = vec![u32::MAX; f.types.len()];
        for (i, p) in f.params.iter().enumerate() {
            if let Some(l) = loc.get_mut(p.index()) {
                *l = 1 + i as u32;
            }
        }
        let mut locals = Vec::new();
        let mut next = 1 + nparams;
        for l in &mut loc {
            if *l == u32::MAX {
                *l = next;
                next += 1;
                locals.push(enc::I64);
            }
        }
        let mut alloc = |t: u8, locals: &mut Vec<u8>| {
            let i = next;
            next += 1;
            locals.push(t);
            i
        };
        let t0 = alloc(enc::I64, &mut locals);
        let t1 = alloc(enc::I64, &mut locals);
        let spt = alloc(enc::I32, &mut locals);
        let phis = f.blocks.iter().map(|b| b.insts.iter().filter(|i| matches!(i, MirInst::Phi { .. })).count()).max().unwrap_or(0);
        let phi_tmp = (0..phis).map(|_| alloc(enc::I64, &mut locals)).collect();
        let homes = (!f.homes.is_empty()).then(|| (alloc(enc::I32, &mut locals), (f.homes.len() * 8).next_multiple_of(16) as u32));
        Ok(Self { env, f, callees, by_label, pos_of, cfg, loc, t0, t1, spt, phi_tmp, words: ret_words(f), site_pc, pc, homes, sites, data, c: Code::default(), ctx: Vec::new(), locals })
    }

    fn l(&self, v: ValueId) -> u32 {
        self.loc[v.index()]
    }

    fn get(&mut self, v: ValueId) {
        let l = self.l(v);
        self.c.local_get(l);
    }

    fn set(&mut self, v: ValueId) {
        let l = self.l(v);
        self.c.local_set(l);
    }

    /// Set `v` from the word on the stack, as the interpreter's `set_word`:
    /// a `bool` word is `1` when its low byte is.
    fn set_word(&mut self, v: ValueId) {
        if ty_of(self.f, v) == MirTy::Bool {
            self.c.i64_const(0xff).raw(enc::I64_AND).i64_const(1).raw(enc::I64_EQ).raw(enc::I64_EXTEND_I32_U);
        }
        self.set(v);
    }

    fn zero(&mut self, v: ValueId) {
        self.c.i64_const(0);
        self.set(v);
    }

    fn ctx(&mut self) {
        self.c.local_get(0);
    }

    fn site(&mut self, loc: Option<common::DebugLoc>) -> u64 {
        match self.site_pc {
            Some(body_id) => {
                self.sites.push(NativeSite { body_id, loc: loc.unwrap_or(common::DebugLoc::unknown()) });
                (self.sites.len() - 1) as u64
            }
            None => NO_SITE,
        }
    }

    /// What a frame of this body is taken to use of the engine's stack: a
    /// word per local, and some.
    fn frame_cost(&self) -> u32 {
        32 + 8 * (1 + self.f.params.len() + self.locals.len()) as u32
    }

    /// Give the frame's stack budget and homes back.
    fn leave(&mut self) {
        let d = self.env.depth;
        let cost = self.frame_cost() as i32;
        self.c.global_get(d).i32_const(cost).i32_add().global_set(d);
        if let Some((_, bytes)) = self.homes {
            self.release(bytes);
        }
    }

    /// Leave through the bail exit: record `code` at `site`, give the
    /// frame's depth back and return zeros.
    fn bail(&mut self, code: u64, site: u64) {
        self.ctx();
        self.c.i64_const(code as i64).i64_const(site as i64).call(self.env.helpers["coil_native_unwind"]);
        // The armed `defer`s run on the interpreter, from the homes.
        if let (Some((hp, _)), Some(pc), true) = (self.homes, self.pc, self.f.cleanup.is_some()) {
            self.ctx();
            self.c.i64_const(i64::from(pc)).local_get(hp).i64_const(self.f.homes.len() as i64);
            self.call_helper("coil_native_defer_pc");
        }
        self.leave();
        for _ in 0..self.words {
            self.c.i64_const(0);
        }
        self.c.ret();
    }

    /// Bail when the last helper set the context's flag.
    fn check(&mut self, site: u64) {
        self.ctx();
        self.c.i64_load(self.env.ctx_bail).i64_eqz().i32_eqz().if_();
        self.bail(TRAP_HELPER, site);
        self.c.end();
    }

    fn call_helper(&mut self, name: &str) {
        self.c.call(self.env.helpers[name]);
    }

    /// Put `words` on the shadow stack and push its address; `release`
    /// gives the space back.
    fn words(&mut self, words: &[Option<ValueId>], extra: &[u64]) -> u32 {
        let n = words.len() + extra.len();
        let bytes = (n * 8).next_multiple_of(16) as i32;
        let sp = self.env.sp;
        self.c.global_get(sp).i32_const(bytes).i32_sub().local_tee(self.spt).global_set(sp);
        for (i, w) in words.iter().enumerate() {
            self.c.local_get(self.spt);
            match w {
                Some(v) => self.get(*v),
                None => {
                    self.c.i64_const(0);
                }
            }
            self.c.i64_store((i * 8) as u32);
        }
        for (k, &x) in extra.iter().enumerate() {
            self.c.local_get(self.spt).i64_const(x as i64).i64_store(((words.len() + k) * 8) as u32);
        }
        self.c.local_get(self.spt);
        bytes as u32
    }

    fn release(&mut self, bytes: u32) {
        let sp = self.env.sp;
        self.c.global_get(sp).i32_const(bytes as i32).i32_add().global_set(sp);
    }

    /// The whole function body: locals, then code.
    pub fn lower(mut self) -> Result<Vec<u8>, String> {
        // The stack check: past the budget, this call and every call it
        // makes run on the interpreter, whose frames are on the heap.
        let d = self.env.depth;
        let cost = self.frame_cost() as i32;
        self.c.global_get(d).i32_const(cost).raw(enc::I32_LT_S).if_();
        let pc = self.pc.ok_or("a body with no entry id")?;
        let params: Vec<_> = self.f.params.iter().map(|p| Some(*p)).collect();
        self.ctx();
        self.c.i64_const(i64::from(pc));
        let bytes = self.words(&params, &[]);
        self.c.i64_const(params.len() as i64);
        self.call_helper("coil_native_interp_pc");
        self.release(bytes);
        if self.words == 2 {
            self.ctx();
            self.c.i64_load(self.env.ctx_ret_hi);
        }
        self.c.ret().end();
        self.c.global_get(d).i32_const(cost).i32_sub().global_set(d);
        // The homes, zeroed: every `defer` starts disarmed.
        if let Some((hp, bytes)) = self.homes {
            let sp = self.env.sp;
            self.c.global_get(sp).i32_const(bytes as i32).i32_sub().local_tee(hp).global_set(sp);
            for i in 0..self.f.homes.len() {
                self.c.local_get(hp).i64_const(0).i64_store((i * 8) as u32);
            }
        }
        let entry = self.pos_of[self.f.entry.0 as usize];
        self.do_tree(entry)?;
        // Every path ended in a return or a branch.
        self.c.unreachable().end();
        let mut out = Vec::new();
        // Locals, one run per type change.
        let mut runs: Vec<(u32, u8)> = Vec::new();
        for &t in &self.locals {
            match runs.last_mut() {
                Some((n, lt)) if *lt == t => *n += 1,
                _ => runs.push((1, t)),
            }
        }
        enc::uleb(&mut out, runs.len() as u64);
        for (n, t) in runs {
            enc::uleb(&mut out, u64::from(n));
            out.push(t);
        }
        out.extend_from_slice(&self.c.b);
        Ok(out)
    }

    fn merge_children(&self, x: usize) -> Vec<usize> {
        let mut ys: Vec<usize> = self.cfg.children[x].iter().copied().filter(|&c| self.cfg.merge[c]).collect();
        ys.sort_by_key(|&y| std::cmp::Reverse(self.cfg.rpo[y]));
        ys
    }

    fn do_tree(&mut self, x: usize) -> Result<(), String> {
        let ys = self.merge_children(x);
        if self.cfg.loop_header[x] {
            self.c.loop_();
            self.ctx.push(Frame::Loop(x));
            self.node_within(x, &ys)?;
            self.ctx.pop();
            self.c.end();
        } else {
            self.node_within(x, &ys)?;
        }
        Ok(())
    }

    fn node_within(&mut self, x: usize, ys: &[usize]) -> Result<(), String> {
        if let Some((&y0, rest)) = ys.split_first() {
            self.c.block();
            self.ctx.push(Frame::BlockBefore(y0));
            self.node_within(x, rest)?;
            self.ctx.pop();
            self.c.end();
            return self.do_tree(y0);
        }
        let f = self.f;
        let blk = &f.blocks[x];
        for (k, inst) in blk.insts.iter().enumerate() {
            self.inst(x, k, inst)?;
        }
        let term_site = || Some(f.term_loc(blk.id));
        match blk.term.as_ref().ok_or("no terminator")? {
            Terminator::Jump { dest } => self.branch(x, *dest),
            Terminator::Br { cond, taken, not_taken } => {
                self.get(*cond);
                self.c.raw(enc::I32_WRAP_I64).if_();
                self.ctx.push(Frame::If);
                self.branch(x, *taken)?;
                self.c.else_();
                self.branch(x, *not_taken)?;
                self.ctx.pop();
                self.c.end();
                Ok(())
            }
            Terminator::JumpIfMatch { scrutinee, tag, payloads, taken, not_taken } => {
                let site = self.site(term_site());
                let s = self.l(*scrutinee);
                match ty_of(f, *scrutinee) {
                    MirTy::NicheOpt => {
                        // `None` is 0 (tag 0).
                        self.c.local_get(s).i64_eqz();
                        if *tag != 0 {
                            self.c.i32_eqz();
                        }
                    }
                    MirTy::NicheRes => {
                        // `Err` has the low bit set (tag 1).
                        self.c.local_get(s).i64_const(1).raw(enc::I64_AND).i64_eqz();
                        if *tag == 1 {
                            self.c.i32_eqz();
                        }
                    }
                    _ => {
                        // A boxed enum: `tag | payload length << 32`.
                        self.c.local_get(s);
                        self.call_helper("coil_native_enum_tag");
                        self.c.local_tee(self.t0).i64_const(NOT_AN_ENUM as i64).raw(enc::I64_EQ).if_();
                        self.bail(TRAP_HELPER, site);
                        self.c.end();
                        // hit = low word == tag
                        self.c.local_get(self.t0).i64_const(0xffff_ffff).raw(enc::I64_AND).i64_const(i64::from(*tag)).raw(enc::I64_EQ).if_();
                        self.c.local_get(self.t0).i64_const(32).raw(0x88).i64_const(payloads.len() as i64).raw(enc::I64_NE).if_();
                        self.bail(TRAP_HELPER, site);
                        self.c.end().end();
                        self.c.local_get(self.t0).i64_const(0xffff_ffff).raw(enc::I64_AND).i64_const(i64::from(*tag)).raw(enc::I64_EQ);
                    }
                }
                self.c.if_();
                self.ctx.push(Frame::If);
                let niche = matches!(ty_of(f, *scrutinee), MirTy::NicheOpt | MirTy::NicheRes);
                for (i, p) in payloads.iter().enumerate() {
                    if niche {
                        self.c.local_get(s);
                    } else {
                        self.ctx();
                        self.c.local_get(s).i64_const(i as i64);
                        self.call_helper("coil_native_product_load");
                    }
                    self.set_word(*p);
                    if !niche {
                        self.check(site);
                    }
                }
                self.branch(x, *taken)?;
                self.c.else_();
                self.branch(x, *not_taken)?;
                self.ctx.pop();
                self.c.end();
                Ok(())
            }
            Terminator::Return { lo, hi, .. } => {
                self.ret_tail(*lo, *hi);
                Ok(())
            }
            Terminator::Unreachable => {
                let site = self.site(term_site());
                self.bail(TRAP_HELPER, site);
                Ok(())
            }
        }
    }

    fn ret_tail(&mut self, lo: Option<ValueId>, hi: Option<ValueId>) {
        // A `drop` this body's last owners left due runs before it returns.
        self.ctx();
        self.c.i64_load(self.env.ctx_gc_due).i64_eqz().i32_eqz().if_();
        self.ctx();
        self.call_helper("coil_native_collect");
        self.c.end();
        self.leave();
        match lo {
            Some(v) => self.get(v),
            None => {
                self.c.i64_const(0);
            }
        }
        if self.words == 2 {
            match hi {
                Some(v) => self.get(v),
                None => {
                    self.c.i64_const(0);
                }
            }
        }
        self.c.ret();
    }

    /// The φ copies of edge `from` → `to`, then the jump.
    fn branch(&mut self, from: usize, to: BlockId) -> Result<(), String> {
        let to = self.pos_of[to.0 as usize];
        let from_id = self.f.blocks[from].id;
        let f = self.f;
        let mut moves = Vec::new();
        for i in &f.blocks[to].insts {
            if let MirInst::Phi { dest, args, .. } = i
                && let Some((_, v)) = args.iter().find(|(b, _)| *b == from_id)
            {
                moves.push((*dest, *v));
            }
        }
        for (k, (_, v)) in moves.iter().enumerate() {
            self.get(*v);
            self.c.local_set(self.phi_tmp[k]);
        }
        for (k, (d, _)) in moves.iter().enumerate() {
            self.c.local_get(self.phi_tmp[k]);
            self.set(*d);
        }
        let back = self.cfg.rpo[to] <= self.cfg.rpo[from];
        if back || self.cfg.merge[to] {
            let want = if back { Frame::Loop(to) } else { Frame::BlockBefore(to) };
            let depth = self.ctx.iter().rev().position(|&fr| fr == want).ok_or("a branch with no enclosing label")?;
            self.c.br(depth as u32);
            Ok(())
        } else {
            self.do_tree(to)
        }
    }

    fn inst(&mut self, block: usize, k: usize, inst: &MirInst) -> Result<(), String> {
        let f = self.f;
        let loc = Some(f.op_loc(inst.dest()));
        match inst {
            MirInst::Const { dest, c } => {
                let v = match *c {
                    MirConst::I64(v) => v,
                    MirConst::F64(bits) => bits as i64,
                    MirConst::Bool(b) => i64::from(b),
                };
                self.c.i64_const(v);
                self.set(*dest);
            }
            MirInst::Bin { dest, op, ty, lhs, rhs } => self.bin(*dest, *op, *ty, *lhs, *rhs, loc),
            MirInst::Cmp { dest, op, ty, lhs, rhs } => {
                let float = *ty == MirTy::F64;
                self.get(*lhs);
                if float {
                    self.c.raw(enc::F64_REINTERPRET_I64);
                }
                self.get(*rhs);
                if float {
                    self.c.raw(enc::F64_REINTERPRET_I64);
                }
                let code = match (op, float) {
                    (MirCmpOp::Lt, false) => enc::I64_LT_S,
                    (MirCmpOp::Le, false) => enc::I64_LE_S,
                    (MirCmpOp::Gt, false) => enc::I64_GT_S,
                    (MirCmpOp::Ge, false) => enc::I64_GE_S,
                    (MirCmpOp::Eq, false) => enc::I64_EQ,
                    (MirCmpOp::Ne, false) => enc::I64_NE,
                    (MirCmpOp::ULt, _) => enc::I64_LT_U,
                    (MirCmpOp::ULe, _) => enc::I64_LE_U,
                    (MirCmpOp::UGt, _) => enc::I64_GT_U,
                    (MirCmpOp::UGe, _) => enc::I64_GE_U,
                    (MirCmpOp::Lt, true) => enc::F64_LT,
                    (MirCmpOp::Le, true) => enc::F64_LE,
                    (MirCmpOp::Gt, true) => enc::F64_GT,
                    (MirCmpOp::Ge, true) => enc::F64_GE,
                    (MirCmpOp::Eq, true) => enc::F64_EQ,
                    (MirCmpOp::Ne, true) => enc::F64_NE,
                };
                self.c.raw(code).raw(enc::I64_EXTEND_I32_U);
                self.set(*dest);
            }
            MirInst::Unary { dest, op, src } => match (op, ty_of(f, *src)) {
                (MirUnaryOp::Neg, MirTy::F64) => {
                    self.get(*src);
                    self.c.raw(enc::F64_REINTERPRET_I64).raw(enc::F64_NEG).raw(enc::I64_REINTERPRET_F64);
                    self.set(*dest);
                }
                (MirUnaryOp::Neg, _) => {
                    self.get(*src);
                    self.c.i64_const(i64::MIN).raw(enc::I64_EQ).if_();
                    let site = self.site(loc);
                    self.bail(TRAP_OVERFLOW, site);
                    self.c.end();
                    self.c.i64_const(0);
                    self.get(*src);
                    self.c.raw(enc::I64_SUB);
                    self.set(*dest);
                }
                (MirUnaryOp::Not, _) => {
                    self.get(*src);
                    self.c.i64_eqz().raw(enc::I64_EXTEND_I32_U);
                    self.set(*dest);
                }
            },
            MirInst::Cast { dest, kind, src, .. } => {
                self.get(*src);
                match kind {
                    MirCastKind::IntToFloat => {
                        self.c.raw(enc::F64_CONVERT_I64_S).raw(enc::I64_REINTERPRET_F64);
                    }
                    // Rust `as`: saturating, NaN is 0, as the runtime.
                    MirCastKind::FloatToInt => {
                        self.c.raw(enc::F64_REINTERPRET_I64).fc(enc::TRUNC_SAT_F64_S_I64);
                    }
                    MirCastKind::RoundF32 => {
                        self.c.raw(enc::F64_REINTERPRET_I64).raw(enc::F32_DEMOTE_F64).raw(enc::F64_PROMOTE_F32).raw(enc::I64_REINTERPRET_F64);
                    }
                    MirCastKind::Word => {}
                }
                self.set(*dest);
            }
            MirInst::Phi { .. } => {}
            MirInst::KeepAlive { dest, .. } | MirInst::ClearWord { dest, .. } => self.zero(*dest),
            MirInst::GcBarrier { dest, .. } => {
                // It names the object the op right before it made.
                match k.checked_sub(1).map(|i| f.blocks[block].insts[i].dest()) {
                    Some(prev) => {
                        self.get(prev);
                        self.set(*dest);
                    }
                    None => self.zero(*dest),
                }
            }
            MirInst::Probe { dest, id } => {
                self.ctx();
                self.c.i64_const(i64::from(*id));
                self.call_helper("coil_native_probe");
                self.c.drop_();
                self.zero(*dest);
            }
            MirInst::RcInc { dest, src, guard } | MirInst::RcDec { dest, src, guard } => {
                let dec = matches!(inst, MirInst::RcDec { .. });
                if let Some(g) = guard {
                    self.get(*g);
                    self.c.i64_eqz().i32_eqz().if_();
                }
                self.ctx();
                self.get(*src);
                self.c.i64_const(i64::from(dec));
                self.call_helper("coil_native_rc");
                self.c.drop_();
                if guard.is_some() {
                    self.c.end();
                }
                self.zero(*dest);
            }
            MirInst::Panic { msg, explicit, .. } => {
                let site = self.site(loc);
                self.ctx();
                self.get(*msg);
                self.c.i64_const(i64::from(*explicit));
                self.call_helper("coil_native_panic");
                self.c.drop_();
                self.bail(TRAP_HELPER, site);
            }
            MirInst::Print { dest, src } => self.helper1(*dest, "coil_native_print", &[*src], &[], loc),
            MirInst::String { dest, idx } => self.helper1(*dest, "coil_native_string", &[], &[u64::from(*idx)], loc),
            MirInst::Stringify { dest, src, tag } => {
                let op = common::stringify_instruction_operand(*tag);
                self.helper1(*dest, "coil_native_stringify", &[*src], &[u64::from(op)], loc);
            }
            MirInst::StrEq { dest, lhs, rhs, ne, .. } => {
                let site = self.site(loc);
                self.ctx();
                self.get(*lhs);
                self.get(*rhs);
                self.call_helper("coil_native_eq");
                if *ne {
                    self.c.i64_const(1).raw(enc::I64_XOR);
                }
                self.set(*dest);
                self.check(site);
            }
            MirInst::Format { dest, fmt, args } => {
                let site = self.site(loc);
                let ws: Vec<_> = args.iter().map(|a| Some(*a)).collect();
                self.ctx();
                self.get(*fmt);
                let bytes = self.words(&ws, &[]);
                self.c.i64_const(args.len() as i64);
                self.call_helper("coil_native_format");
                self.set_word(*dest);
                self.release(bytes);
                self.check(site);
            }
            MirInst::HostInvoke { dest, native_id, .. } if *native_id == common::UNWIND_RESUME_ID => self.zero(*dest),
            MirInst::HostInvoke { dest, dest_hi, native_id, layout, args } => {
                let site = self.site(loc);
                let ws: Vec<_> = args.iter().map(|a| Some(*a)).collect();
                self.ctx();
                self.c.i64_const(i64::from(*native_id)).i64_const(i64::from(*layout));
                let bytes = self.words(&ws, &[]);
                self.c.i64_const(args.len() as i64);
                self.call_helper("coil_native_host");
                self.c.local_set(self.t0);
                self.release(bytes);
                self.check(site);
                self.c.local_get(self.t0);
                self.set(*dest);
                if let Some(h) = dest_hi {
                    self.ctx();
                    self.c.i64_load(self.env.ctx_ret_hi);
                    self.set(*h);
                }
            }
            MirInst::ProductLoad { dest, object, slot } => self.helper1(*dest, "coil_native_product_load", &[*object], &[u64::from(*slot)], loc),
            MirInst::MatchPayload { dest, scrutinee, index } => {
                // One the block's `JumpIfMatch` binds belongs to the taken edge.
                if matches!(&f.blocks[block].term, Some(Terminator::JumpIfMatch { payloads, .. }) if payloads.contains(dest)) {
                    return Ok(());
                }
                if matches!(ty_of(f, *scrutinee), MirTy::NicheOpt | MirTy::NicheRes) {
                    self.get(*scrutinee);
                    self.set_word(*dest);
                } else {
                    self.helper1(*dest, "coil_native_product_load", &[*scrutinee], &[u64::from(*index)], loc);
                }
            }
            MirInst::LoadStatic { dest, slot } => {
                let site = self.site(loc);
                self.statics_bound(*slot, site);
                self.ctx();
                self.c.raw(0x28).raw(2);
                enc::uleb(&mut self.c.b, u64::from(self.env.ctx_statics));
                self.c.i64_load(*slot * 8);
                self.set_word(*dest);
            }
            MirInst::StoreStatic { dest, slot, value } => {
                let site = self.site(loc);
                self.statics_bound(*slot, site);
                self.ctx();
                self.c.raw(0x28).raw(2);
                enc::uleb(&mut self.c.b, u64::from(self.env.ctx_statics));
                self.get(*value);
                self.c.i64_store(*slot * 8);
                self.zero(*dest);
            }
            MirInst::FreeEarly { dest, value, deep } => {
                let site = self.site(loc);
                self.ctx();
                self.get(*value);
                self.c.i64_const(i64::from(*deep));
                self.call_helper("coil_native_free_early");
                self.c.drop_();
                self.check(site);
                self.zero(*dest);
            }
            MirInst::Index { dest, array, index, .. } => {
                let site = self.site(loc);
                self.ctx();
                self.get(*array);
                self.get(*index);
                self.call_helper("coil_native_index");
                self.set_word(*dest);
                self.check(site);
            }
            MirInst::ArrayLen { dest, array } => {
                self.get(*array);
                self.call_helper("coil_native_len");
                self.set(*dest);
            }
            MirInst::StoreIndex { dest, array, index, value, owned, .. } => {
                let site = self.site(loc);
                self.ctx();
                self.get(*array);
                self.get(*index);
                self.get(*value);
                self.call_helper("coil_native_store_index");
                self.c.drop_();
                self.check(site);
                self.release_owned(*owned);
                self.get(*value);
                self.set(*dest);
            }
            MirInst::HeapFieldStore { dest, object, value, index, owned, .. } => {
                let site = self.site(loc);
                self.ctx();
                self.get(*object);
                self.c.i64_const(i64::from(*index));
                self.get(*value);
                self.call_helper("coil_native_set_field");
                self.c.local_set(self.t0);
                self.check(site);
                self.release_owned(*owned);
                self.c.local_get(self.t0);
                self.set(*dest);
            }
            MirInst::ArrayPush { dest, array, value, owned } => {
                let site = self.site(loc);
                self.ctx();
                self.get(*array);
                self.get(*value);
                self.call_helper("coil_native_array_push");
                self.c.local_set(self.t0);
                self.check(site);
                self.release_owned(*owned);
                self.c.local_get(self.t0);
                self.set(*dest);
            }
            MirInst::Alloc { dest, kind, elems, kinds } | MirInst::AllocAt { dest, kind, elems, kinds, .. } => {
                let site = self.site(loc);
                if let MirInst::AllocAt { slot: Some(slot), .. } = inst {
                    self.ctx();
                    self.get(*slot);
                    self.call_helper("coil_native_offer_slot");
                    self.c.drop_();
                }
                let pc_of = |t: Label| self.by_label.get(&t).and_then(|&i| self.callees[i].pc);
                let packed = || {
                    common::pack_word_kinds(elems.iter().map(|w| match ty_of(f, *w) {
                        MirTy::I64 | MirTy::MaybeObj if f.opaque_words => common::WORD_UNKNOWN,
                        t => word_kind(t),
                    }))
                };
                let Ok(AllocCall { code, n, extra, last }) = alloc_call(*kind, elems.len(), *kinds, packed, pc_of) else {
                    return Err("an allocation of a function with no entry".to_string());
                };
                let _: &MirAllocKind = kind;
                let ws: Vec<_> = elems.iter().map(|e| Some(*e)).collect();
                let extra_words: Vec<u64> = last.into_iter().collect();
                self.ctx();
                self.c.i64_const(code as i64);
                let bytes = self.words(&ws, &extra_words);
                self.c.i64_const(n as i64).i64_const(extra as i64);
                self.call_helper("coil_native_alloc");
                self.set(*dest);
                self.release(bytes);
                self.check(site);
                if let MirInst::AllocAt { owned, .. } = inst {
                    for (i, e) in elems.iter().enumerate() {
                        if i < 32 && owned & (1 << i) != 0 {
                            self.ctx();
                            self.get(*e);
                            self.c.i64_const(1);
                            self.call_helper("coil_native_rc");
                            self.c.drop_();
                        }
                    }
                }
            }
            MirInst::HomeLoad { dest, home } => {
                let (hp, _) = self.homes.ok_or("a home in a body with none")?;
                self.c.local_get(hp).i64_load(u32::from(*home) * 8);
                self.set_word(*dest);
            }
            MirInst::HomeStore { dest, home, value } => {
                let (hp, _) = self.homes.ok_or("a home in a body with none")?;
                self.c.local_get(hp);
                self.get(*value);
                self.c.i64_store(u32::from(*home) * 8);
                self.zero(*dest);
            }
            MirInst::CodePtr { dest, target } => {
                let pc = self.by_label.get(target).and_then(|&i| self.callees[i].pc).ok_or("a code pointer to a body with no entry")?;
                self.c.i64_const(i64::from(pc));
                self.set(*dest);
            }
            MirInst::Cow { dest, src, unique, field } => {
                let site = self.site(loc);
                self.cow_mark();
                self.ctx();
                self.get(*src);
                match field {
                    Some(i) => {
                        self.c.i64_const(i64::from(*i));
                        self.call_helper("coil_native_cow_field");
                    }
                    None => {
                        self.c.i64_const(i64::from(*unique));
                        self.call_helper("coil_native_cow");
                    }
                }
                self.c.local_set(self.t0);
                self.check(site);
                self.cow_note(site);
                self.c.local_get(self.t0);
                self.set_word(*dest);
            }
            MirInst::CowIndex { dest, array, index } => {
                let site = self.site(loc);
                self.cow_mark();
                self.ctx();
                self.get(*array);
                self.get(*index);
                self.call_helper("coil_native_cow_index");
                self.c.local_set(self.t0);
                self.check(site);
                self.cow_note(site);
                self.c.local_get(self.t0);
                self.set_word(*dest);
            }
            MirInst::CowPin { dest, src } => {
                self.ctx();
                self.get(*src);
                self.call_helper("coil_native_cow_pin");
                self.set(*dest);
            }
            MirInst::CowUnpin { dest, src, saved } => {
                self.ctx();
                self.get(*src);
                self.get(*saved);
                self.call_helper("coil_native_cow_unpin");
                self.c.drop_();
                self.zero(*dest);
            }
            MirInst::RcReuse { dest, src, moved } => {
                self.ctx();
                self.get(*src);
                self.c.i64_const(i64::from(*moved));
                self.call_helper("coil_native_rc_reuse");
                self.set(*dest);
            }
            MirInst::ResumeCoro { dest, handle, send } => {
                let site = self.site(loc);
                self.ctx();
                self.get(*handle);
                match send {
                    Some(v) => {
                        self.get(*v);
                        self.c.i64_const(1);
                    }
                    None => {
                        self.c.i64_const(0).i64_const(0);
                    }
                }
                self.call_helper("coil_native_resume");
                self.c.local_set(self.t0);
                self.check(site);
                self.c.local_get(self.t0);
                self.set_word(*dest);
            }
            MirInst::DoneCoro { dest, handle } => {
                self.ctx();
                self.get(*handle);
                self.call_helper("coil_native_coro_done");
                self.set_word(*dest);
            }
            MirInst::LaneIndex { dest, dest_hi, array, index, .. } => {
                let site = self.site(loc);
                self.ctx();
                self.get(*array);
                self.get(*index);
                self.call_helper("coil_native_lane_index");
                self.c.local_set(self.t0);
                self.check(site);
                self.c.local_get(self.t0);
                self.set_word(*dest);
                self.ctx();
                self.c.i64_load(self.env.ctx_ret_hi);
                self.set_word(*dest_hi);
            }
            MirInst::LaneStore { dest, array, index, lo, hi, shape, .. } => {
                let site = self.site(loc);
                self.ctx();
                for v in [array, index, lo, hi] {
                    self.get(*v);
                }
                self.shape(shape);
                self.call_helper("coil_native_lane_store");
                self.c.drop_();
                self.check(site);
                self.c.i64_const(1);
                self.set(*dest);
            }
            MirInst::LanePush { dest, array, lo, hi, shape, .. } => {
                let site = self.site(loc);
                self.ctx();
                for v in [array, lo, hi] {
                    self.get(*v);
                }
                self.shape(shape);
                self.call_helper("coil_native_lane_push");
                self.c.local_set(self.t0);
                self.check(site);
                self.c.local_get(self.t0);
                self.set(*dest);
            }
            MirInst::LanesToWords { dest, array, shape } => {
                let site = self.site(loc);
                self.ctx();
                self.get(*array);
                self.shape(shape);
                self.call_helper("coil_native_lanes_to_words");
                self.c.local_set(self.t0);
                self.check(site);
                self.c.local_get(self.t0);
                self.set(*dest);
            }
            MirInst::ByteScan { from, bound, .. } | MirInst::VecLoop { from, to: bound, .. } => {
                let op = compiler::native_mir::vector_op(inst).ok_or("a vector op the runtime's encoding cannot hold")?;
                let site = self.site(loc);
                let at = self.env.data_at + 8 * self.data.len() as u32;
                self.data.extend_from_slice(&op.body);
                // The frame: the start value, the position, then the inputs.
                let mut frame = vec![op.start, None];
                frame.extend(op.inputs.iter().map(|v| Some(*v)));
                self.ctx();
                self.c.i64_const(op.kind as i64).i64_const(i64::from(op.flags)).i32_const(at as i32).i64_const(op.body.len() as i64);
                let bytes = self.words(&frame, &[]);
                self.c.i64_const(frame.len() as i64);
                self.get(*from);
                self.get(*bound);
                self.call_helper("coil_native_vector");
                self.c.local_set(self.t0);
                match inst {
                    MirInst::ByteScan { dest, .. } => {
                        self.c.local_get(self.t0);
                        self.set(*dest);
                    }
                    MirInst::VecLoop { dest, pos, stop, .. } => {
                        self.c.local_get(self.spt).i64_load(0);
                        self.set(*dest);
                        if let Some(p) = pos {
                            self.c.local_get(self.spt).i64_load(8);
                            self.set(*p);
                        }
                        if let Some(st) = stop {
                            self.c.local_get(self.t0);
                            self.set(*st);
                        }
                    }
                    _ => unreachable!(),
                }
                self.release(bytes);
                self.check(site);
            }
            MirInst::CallIndirect { dest, callee, args, dicts, pair } => {
                let site = self.site(loc);
                let ws: Vec<_> = args.iter().map(|a| Some(*a)).collect();
                self.ctx();
                self.get(*callee);
                let bytes = self.words(&ws, &[]);
                self.c.i64_const(args.len() as i64).i64_const(i64::from(*dicts));
                self.call_helper("coil_native_call_value");
                self.c.local_set(self.t0);
                self.release(bytes);
                self.check(site);
                match pair {
                    // A two-word result: `unpair` on the one word.
                    Some((hi, unpair)) => {
                        let tmp = self.t0;
                        self.call_words(*unpair, &[Word::Local(tmp)], *dest, Some(*hi), site, false)?;
                    }
                    None => {
                        self.c.local_get(self.t0);
                        self.set_word(*dest);
                    }
                }
            }
            MirInst::Call { dest, dest_hi, target, args, .. } => self.call(block, inst, *dest, *dest_hi, *target, args, loc)?,
            other => return Err(format!("{other:?} is not compiled")),
        }
        Ok(())
    }

    /// Before a copy-on-write op: the copy report's mark, in `t1`.
    fn cow_mark(&mut self) {
        self.ctx();
        self.call_helper("coil_native_cow_mark");
        self.c.local_set(self.t1);
    }

    /// After it: the copies it made, noted at `site`.
    fn cow_note(&mut self, site: u64) {
        self.ctx();
        self.c.local_get(self.t1).i64_const(site as i64);
        self.call_helper("coil_native_cow_note");
        self.c.drop_();
    }

    fn shape(&mut self, shape: &compiler::native_mir::MirLaneShape) {
        self.c.i64_const(shape.tag_mask as i64).i64_const(shape.payload_mask as i64).i64_const(shape.unit_mask as i64);
    }

    fn statics_bound(&mut self, slot: u32, site: u64) {
        self.ctx();
        self.c.i64_load(self.env.ctx_statics_len).i64_const(i64::from(slot)).raw(enc::I64_LE_U).if_();
        self.bail(TRAP_HELPER, site);
        self.c.end();
    }

    /// The frame's owner of a stored word goes (the store took its own).
    fn release_owned(&mut self, owned: Option<ValueId>) {
        if let Some(o) = owned {
            self.ctx();
            self.get(o);
            self.c.i64_const(1);
            self.call_helper("coil_native_rc");
            self.c.drop_();
        }
    }

    /// `dest = helper(ctx, values.., consts..)`, then the bail check.
    fn helper1(&mut self, dest: ValueId, name: &str, values: &[ValueId], consts: &[u64], loc: Option<common::DebugLoc>) {
        let site = self.site(loc);
        self.ctx();
        for v in values {
            self.get(*v);
        }
        for &c in consts {
            self.c.i64_const(c as i64);
        }
        self.call_helper(name);
        self.set_word(dest);
        self.check(site);
    }

    fn bin(&mut self, dest: ValueId, op: MirBinOp, ty: MirTy, lhs: ValueId, rhs: ValueId, loc: Option<common::DebugLoc>) {
        if ty == MirTy::F64 {
            let f = |s: &mut Self, v| {
                s.get(v);
                s.c.raw(enc::F64_REINTERPRET_I64);
            };
            f(self, lhs);
            f(self, rhs);
            match op {
                MirBinOp::Add => {
                    self.c.raw(enc::F64_ADD);
                }
                MirBinOp::Sub => {
                    self.c.raw(enc::F64_SUB);
                }
                MirBinOp::Mul => {
                    self.c.raw(enc::F64_MUL);
                }
                MirBinOp::Div => {
                    self.c.raw(enc::F64_DIV);
                }
                MirBinOp::Rem => self.call_helper("coil_native_fmod"),
                MirBinOp::Pow => self.call_helper("coil_native_powf"),
                // Nothing lowers a float bit op.
                _ => {
                    self.c.drop_().drop_();
                    self.c.i64_const(f64::NAN.to_bits() as i64).raw(enc::F64_REINTERPRET_I64);
                }
            }
            self.c.raw(enc::I64_REINTERPRET_F64);
            self.set(dest);
            return;
        }
        let (a, b, d) = (self.l(lhs), self.l(rhs), self.l(dest));
        match op {
            MirBinOp::Add | MirBinOp::Sub => {
                let add = op == MirBinOp::Add;
                self.c.local_get(a).local_get(b).raw(if add { enc::I64_ADD } else { enc::I64_SUB }).local_set(self.t0);
                // Overflow: add when both operands differ in sign from the
                // result; sub when they differ in sign and the result's
                // differs from `a`'s.
                if add {
                    self.c.local_get(a).local_get(self.t0).raw(enc::I64_XOR).local_get(b).local_get(self.t0).raw(enc::I64_XOR);
                } else {
                    self.c.local_get(a).local_get(b).raw(enc::I64_XOR).local_get(a).local_get(self.t0).raw(enc::I64_XOR);
                }
                self.c.raw(enc::I64_AND).i64_const(0).raw(enc::I64_LT_S).if_();
                let site = self.site(loc);
                self.bail(TRAP_OVERFLOW, site);
                self.c.end();
                self.c.local_get(self.t0).local_set(d);
            }
            MirBinOp::BitAnd | MirBinOp::BitOr | MirBinOp::Xor => {
                let code = match op {
                    MirBinOp::BitAnd => enc::I64_AND,
                    MirBinOp::BitOr => enc::I64_OR,
                    _ => enc::I64_XOR,
                };
                self.c.local_get(a).local_get(b).raw(code).local_set(d);
            }
            _ => {
                let code = match op {
                    MirBinOp::Mul => machine::native::WASM_INT_MUL,
                    MirBinOp::Div => machine::native::WASM_INT_DIV,
                    MirBinOp::Rem => machine::native::WASM_INT_REM,
                    MirBinOp::Shl => machine::native::WASM_INT_SHL,
                    MirBinOp::Shr => machine::native::WASM_INT_SHR,
                    _ => machine::native::WASM_INT_POW,
                };
                let site = self.site(loc);
                self.ctx();
                self.c.i64_const(code as i64).local_get(a).local_get(b);
                self.call_helper("coil_native_int_op");
                self.c.local_set(d);
                self.check(site);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn call(&mut self, block: usize, inst: &MirInst, dest: ValueId, dest_hi: Option<ValueId>, target: Label, args: &[ValueId], loc: Option<common::DebugLoc>) -> Result<(), String> {
        let f = self.f;
        let site = self.site(loc);
        let words: Vec<Word> = args.iter().map(|a| Word::Value(*a)).collect();
        let tail = is_tail_call_inst(f, &f.blocks[block], inst);
        self.call_words(target, &words, dest, dest_hi, site, tail)
    }

    /// A direct call of `target` on `args`, its words to `dest` and
    /// `dest_hi`. `tail`: the call is the body's result, which a callee
    /// with code returns in its place (`return_call`).
    fn call_words(&mut self, target: Label, args: &[Word], dest: ValueId, dest_hi: Option<ValueId>, site: u64, tail: bool) -> Result<(), String> {
        let &ci = self.by_label.get(&target).ok_or("a call of a body with no code")?;
        let callee = self.callees[ci].clone();
        if callee.is_drop {
            return Err("a call of a `drop` (not compiled yet)".to_string());
        }
        let push = |s: &mut Self, w: Option<&Word>| match w {
            Some(Word::Value(v)) => s.get(*v),
            Some(Word::Local(l)) => {
                s.c.local_get(*l);
            }
            None => {
                s.c.i64_const(0);
            }
        };
        match callee.func {
            Some(func) => {
                // A frame with homes stays for its cleanup pad.
                let tail = tail && callee.words == self.words && self.homes.is_none();
                self.ctx();
                for i in 0..callee.params {
                    push(self, args.get(i));
                }
                if tail {
                    self.leave();
                    self.c.return_call(func);
                    // The block's own return never runs; it stays valid code.
                    return Ok(());
                }
                self.c.call(func);
                if callee.words == 2 {
                    match dest_hi {
                        Some(h) => self.set(h),
                        None => {
                            self.c.drop_();
                        }
                    }
                }
                self.set(dest);
                self.check(site);
            }
            None => {
                let pc = callee.pc.ok_or("a call of a body with no entry")?;
                let n = callee.params.max(args.len());
                self.ctx();
                self.c.i64_const(i64::from(pc));
                let bytes = (n * 8).next_multiple_of(16) as i32;
                let sp = self.env.sp;
                self.c.global_get(sp).i32_const(bytes).i32_sub().local_tee(self.spt).global_set(sp);
                for i in 0..n {
                    self.c.local_get(self.spt);
                    push(self, args.get(i));
                    self.c.i64_store((i * 8) as u32);
                }
                self.c.local_get(self.spt).i64_const(n as i64);
                self.call_helper("coil_native_call_pc");
                self.set_word(dest);
                self.release(bytes as u32);
                self.check(site);
                if let Some(h) = dest_hi {
                    self.ctx();
                    self.c.i64_load(self.env.ctx_ret_hi);
                    self.set_word(h);
                }
            }
        }
        Ok(())
    }
}

/// The entry the runtime calls: `(ctx, *const u64 words) -> u64`, which
/// unpacks the words, calls body function `func` and leaves a second word
/// in `ctx.ret_hi`.
pub fn entry_body(env: &Env, f: &MirFunc, func: u32) -> Vec<u8> {
    let mut c = Code::default();
    let words = ret_words(f);
    c.local_get(0);
    for (i, &p) in f.params.iter().enumerate() {
        c.local_get(1).i64_load((i * 8) as u32);
        if ty_of(f, p) == MirTy::Bool {
            c.i64_const(0xff).raw(enc::I64_AND).i64_const(1).raw(enc::I64_EQ).raw(enc::I64_EXTEND_I32_U);
        }
    }
    c.call(func);
    // Locals: one i64 for the high word.
    let mut out = Vec::new();
    if words == 2 {
        c.local_set(2);
        c.local_get(0).local_get(2).i64_store(env.ctx_ret_hi);
        out.extend_from_slice(&[1, 1, enc::I64]);
    } else {
        out.push(0);
    }
    c.end();
    out.extend_from_slice(&c.b);
    out
}
