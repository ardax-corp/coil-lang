//! Print / parse a small CLIF-like text form for round-trip tests.

use super::func::{MirBlock, MirFunc};
use super::inst::{MirAllocKind, MirCastKind, MirConst, MirInst, MirLaneShape, MirUnaryOp, Terminator};
#[cfg(test)]
use super::inst::{BlockId, MirBinOp, MirCmpOp, MirGcKind, ValueId};
use super::ty::MirTy;

/// A [`MirLaneShape`] as the text form writes it.
fn lane_shape(s: &MirLaneShape) -> String {
    format!("{}/{}/{}", s.tag_mask, s.payload_mask, s.unit_mask)
}

impl std::fmt::Display for MirFunc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "func @{}", self.name)?;
        write!(f, "(")?;
        for (i, p) in self.params.iter().enumerate() {
            if i > 0 {
                write!(f, ", ")?;
            }
            write!(f, "{p}: {}", self.ty(*p))?;
        }
        write!(f, ")")?;
        if let Some(rt) = self.ret_ty {
            write!(f, " -> {rt}")?;
            if let Some(hi) = self.ret_hi_ty {
                write!(f, ", {hi}")?;
                for ty in &self.ret_more_tys {
                    write!(f, ", {ty}")?;
                }
            }
        }
        writeln!(f, " {{")?;
        for block in &self.blocks {
            write_block(f, self, block)?;
        }
        write!(f, "}}")
    }
}

fn write_block(
    f: &mut std::fmt::Formatter<'_>,
    func: &MirFunc,
    block: &MirBlock,
) -> std::fmt::Result {
    writeln!(f, "{}:", block.id)?;
    for inst in &block.insts {
        write!(f, "    ")?;
        write_inst(f, func, inst)?;
        writeln!(f)?;
    }
    write!(f, "    ")?;
    match &block.term {
        Some(Terminator::Jump { dest }) => writeln!(f, "jump {dest}")?,
        Some(Terminator::Br {
            cond,
            taken,
            not_taken,
        }) => writeln!(f, "brif {cond}, {taken}, {not_taken}")?,
        Some(Terminator::JumpIfMatch {
            scrutinee,
            tag,
            payloads,
            taken,
            not_taken,
        }) => {
            write!(f, "jumpifmatch {scrutinee}, {tag}")?;
            for p in payloads {
                write!(f, ", {p}")?;
            }
            writeln!(f, ", {taken}, {not_taken}")?;
        }
        Some(Terminator::Return {
            lo: Some(v),
            hi: Some(h),
            more,
        }) => {
            write!(f, "return {v}, {h}")?;
            for w in more {
                write!(f, ", {w}")?;
            }
            writeln!(f)?
        }
        Some(Terminator::Return {
            lo: Some(v),
            hi: None,
            ..
        }) => writeln!(f, "return {v}")?,
        Some(Terminator::Return { lo: None, .. }) => writeln!(f, "return")?,
        Some(Terminator::Unreachable) => writeln!(f, "unreachable")?,
        None => writeln!(f, "unreachable")?,
    }
    Ok(())
}

/// An owned store's counted word, after its operands.
fn owned_word(f: &mut std::fmt::Formatter<'_>, owned: Option<super::inst::ValueId>) -> std::fmt::Result {
    match owned {
        Some(w) => write!(f, ", {w}"),
        None => Ok(()),
    }
}

fn write_inst(f: &mut std::fmt::Formatter<'_>, func: &MirFunc, inst: &MirInst) -> std::fmt::Result {
    match inst {
        MirInst::Const { dest, c } => {
            write!(f, "{dest} = ")?;
            match *c {
                MirConst::I64(v) => write!(f, "iconst.i64 {v}"),
                MirConst::F64(b) => write!(f, "fconst.f64 bits={b}"),
                MirConst::Bool(v) => write!(f, "bconst {v}"),
            }
        }
        MirInst::Bin {
            dest,
            op,
            ty,
            lhs,
            rhs,
        } => write!(f, "{dest} = {} {lhs}, {rhs}", op.as_str(*ty)),
        MirInst::Cmp {
            dest,
            op,
            ty,
            lhs,
            rhs,
        } => write!(f, "{dest} = {} {lhs}, {rhs}", op.as_str(ty.is_float())),
        MirInst::ByteScan { dest, from, bound, inclusive, backward, streams, scalars, expr } => {
            let to = match (*backward, *inclusive) {
                (false, false) => "..",
                (false, true) => "..=",
                (true, false) => " down to >",
                (true, true) => " down to >=",
            };
            write!(f, "{dest} = bytescan {from}{to}{bound} {expr} [")?;
            for (s, (a, i)) in streams.iter().enumerate() {
                write!(f, "{}s{s}={a}@{i}", if s > 0 { ", " } else { "" })?;
            }
            for (k, v) in scalars.iter().enumerate() {
                write!(f, ", k{k}={v}")?;
            }
            write!(f, "]")
        }
        MirInst::VecLoop { dest, pos, stop, from, to, kind } => {
            write!(f, "{dest} = vecloop {from}..{to} {kind:?}")?;
            if let Some(p) = pos {
                write!(f, " pos {p}")?;
            }
            match stop {
                Some(s) => write!(f, " stop {s}"),
                None => Ok(()),
            }
        }
        MirInst::Unary { dest, op, src } => {
            let name = match (op, func.ty(*src).is_float()) {
                (MirUnaryOp::Neg, false) => "ineg",
                (MirUnaryOp::Neg, true) => "fneg",
                (MirUnaryOp::Not, _) if func.ty(*src) == MirTy::Bool => "bnot",
                (MirUnaryOp::Not, _) => "lnot",
            };
            write!(f, "{dest} = {name} {src}")
        }
        MirInst::Cast {
            dest,
            kind,
            to,
            src,
        } => {
            let from = func.ty(*src);
            let name = match kind {
                MirCastKind::IntToFloat => format!("fcvt.{to}.{from}"),
                MirCastKind::FloatToInt => format!("ftrunc.{to}.{from}"),
                MirCastKind::RoundF32 => format!("fround32.{to}.{from}"),
                MirCastKind::Word => format!("word.{to}.{from}"),
            };
            write!(f, "{dest} = {name} {src}")
        }
        MirInst::HostInvoke {
            dest,
            dest_hi,
            native_id,
            layout,
            args,
        } => {
            let name = super::host_allow::host_edge_spec(*native_id)
                .map(|s| s.name)
                .unwrap_or("unknown");
            if let Some(hi) = dest_hi {
                write!(f, "{dest}, {hi} = ")?;
            } else {
                write!(f, "{dest} = ")?;
            }
            if *layout == 0 {
                write!(f, "host.{name}")?;
            } else {
                write!(f, "host.{name}.L{layout}")?;
            }
            for (i, a) in args.iter().enumerate() {
                if i == 0 {
                    write!(f, " {a}")?;
                } else {
                    write!(f, ", {a}")?;
                }
            }
            Ok(())
        }
        MirInst::Ffi { dest, op, operand, args } => {
            write!(f, "{dest} = ffi.{} {operand}", op.as_str())?;
            for a in args {
                write!(f, ", {a}")?;
            }
            Ok(())
        }
        MirInst::ExternCall { dest, sig, args } => {
            write!(f, "{dest} = extern {}", sig.symbol)?;
            for a in args {
                write!(f, ", {a}")?;
            }
            Ok(())
        }
        MirInst::Call {
            dest,
            dest_hi,
            dest_more,
            target,
            args,
        } => {
            if let Some(hi) = dest_hi {
                write!(f, "{dest}, {hi}")?;
                for w in dest_more {
                    write!(f, ", {w}")?;
                }
                write!(f, " = call.{} {}", func.ty(*dest), target.0)?;
            } else {
                write!(f, "{dest} = call.{} {}", func.ty(*dest), target.0)?;
            }
            for (i, a) in args.iter().enumerate() {
                if i == 0 {
                    write!(f, " {a}")?;
                } else {
                    write!(f, ", {a}")?;
                }
            }
            Ok(())
        }
        MirInst::CallIndirect { dest, callee, args, dicts, pair } => {
            match pair {
                Some((hi, _)) => write!(f, "{dest}, {hi} = callind.{} {callee}", func.ty(*dest))?,
                None => write!(f, "{dest} = callind.{} {callee}", func.ty(*dest))?,
            }
            for a in args {
                write!(f, ", {a}")?;
            }
            if *dicts != 0 {
                write!(f, " dicts {dicts}")?;
            }
            if let Some((_, unpair)) = pair {
                write!(f, " unpair {}", unpair.0)?;
            }
            Ok(())
        }
        MirInst::MatchPayload {
            dest,
            scrutinee,
            index,
        } => write!(f, "{dest} = matchpayload {scrutinee}, {index}"),
        MirInst::ProductLoad { dest, object, slot } => write!(f, "{dest} = productload {object}, {slot}"),
        MirInst::HeapFieldStore {
            dest,
            object,
            value,
            index,
            scalar,
            owned,
        } => {
            write!(f, "{dest} = heapsetfield.{} {object}, {value}, {index}", if *scalar { "num" } else if owned.is_some() { "owned" } else { "slot" })?;
            owned_word(f, *owned)
        }
        MirInst::Index {
            dest,
            array,
            index,
            unchecked,
        } => {
            let name = if *unchecked { "index.u" } else { "index" };
            write!(f, "{dest} = {name} {array}, {index}")
        }
        MirInst::StoreIndex {
            dest,
            array,
            index,
            value,
            unchecked,
            scalar,
            owned,
        } => {
            let name = match (*unchecked, *scalar, owned.is_some()) {
                (true, true, _) => "storeindex.num.u",
                (true, false, true) => "storeindex.owned.u",
                (true, false, false) => "storeindex.u",
                (false, true, _) => "storeindex.num",
                (false, false, true) => "storeindex.owned",
                (false, false, false) => "storeindex",
            };
            write!(f, "{dest} = {name} {array}, {index}, {value}")?;
            owned_word(f, *owned)
        }
        MirInst::ArrayLen { dest, array } => write!(f, "{dest} = arraylen {array}"),
        MirInst::LaneIndex { dest, dest_hi, dest_more, array, index, shape } => {
            write!(f, "{dest}, {dest_hi}")?;
            for w in dest_more {
                write!(f, ", {w}")?;
            }
            write!(f, " = laneindex.{}.{}", func.ty(*dest), func.ty(*dest_hi))?;
            for w in dest_more {
                write!(f, ".{}", func.ty(*w))?;
            }
            write!(f, " {array}, {index}")?;
            // A wide element's heap lanes and nesting.
            if *shape != MirLaneShape::default() {
                write!(f, ", {}", lane_shape(shape))?;
            }
            Ok(())
        }
        MirInst::LaneStore { dest, array, index, lo, hi, more, shape } => {
            write!(f, "{dest} = lanestore {array}, {index}, {lo}, {hi}, ")?;
            for w in more {
                write!(f, "{w}, ")?;
            }
            write!(f, "{}", lane_shape(shape))
        }
        MirInst::LanePush { dest, array, lo, hi, more, shape } => {
            write!(f, "{dest} = lanepush {array}, {lo}, {hi}, ")?;
            for w in more {
                write!(f, "{w}, ")?;
            }
            write!(f, "{}", lane_shape(shape))
        }
        MirInst::LanesToWords { dest, array, shape } => write!(f, "{dest} = lanestowords {array}, {}", lane_shape(shape)),
        MirInst::ResumeCoro {
            dest,
            handle,
            send,
        } => {
            write!(f, "{dest} = resumecoro {handle}")?;
            if let Some(s) = send {
                write!(f, ", {s}")?;
            }
            Ok(())
        }
        MirInst::Yield { dest, value, from, receive, missing } => {
            let op = if *from && *receive && func.ty(*dest) == MirTy::I64 { "yieldfrom.word" } else if *from { "yieldfrom" } else { "yield" };
            let recv = if *receive { ".recv" } else { "" };
            write!(f, "{dest}")?;
            if let Some(flag) = missing { write!(f, ", {flag}")?; }
            write!(f, " = {op}{recv} {value}")
        }
        MirInst::DoneCoro { dest, handle } => write!(f, "{dest} = donecoro {handle}"),
        MirInst::YieldWord { dest, idx, value } => write!(f, "{dest} = yieldword {idx}, {value}"),
        MirInst::ResumeWord { dest, idx } => write!(f, "{dest} = resumeword {idx}"),
        MirInst::LoadStatic { dest, slot } => write!(f, "{dest} = loadstatic {slot}"),
        MirInst::StoreStatic { dest, slot, value } => write!(f, "{dest} = storestatic {slot}, {value}"),
        MirInst::HomeLoad { dest, home } => write!(f, "{dest} = homeload {home}"),
        MirInst::HomeStore { dest, home, value } => write!(f, "{dest} = homestore {home}, {value}"),
        MirInst::ClearWord { dest, value } => write!(f, "{dest} = clearword {value}"),
        MirInst::KeepAlive { dest, value } => write!(f, "{dest} = keepalive {value}"),
        MirInst::Probe { dest, id } => write!(f, "{dest} = probe {id}"),
        MirInst::ArrayPush { dest, array, value, owned } => {
            write!(f, "{dest} = arraypush{} {array}, {value}", if owned.is_some() { ".owned" } else { "" })?;
            owned_word(f, *owned)
        }
        MirInst::Alloc { dest, kind, elems, kinds } | MirInst::AllocAt { dest, kind, elems, kinds, .. } => {
            let at = if let MirInst::AllocAt { slot, owned, .. } = inst { Some((*slot, *owned)) } else { None };
            write!(f, "{dest} = {}.{}", if at.is_some() { "allocat" } else { "alloc" }, kind.as_str())?;
            if *kinds != 0 {
                write!(f, "[{kinds}]")?;
            }
            if let Some((slot, owned)) = at {
                match slot {
                    Some(slot) => write!(f, " {slot},")?,
                    None => write!(f, " -,")?,
                }
                if owned != 0 {
                    write!(f, " owned {owned},")?;
                }
            }
            match *kind {
                MirAllocKind::Object { type_id, nfields } => {
                    write!(f, " {type_id}, {nfields}")?;
                }
                MirAllocKind::TUPLE => {}
                MirAllocKind::Enum { tag } => write!(f, " {tag}")?,
                MirAllocKind::DropEnum { tag, type_id } => write!(f, " {tag}, {type_id}")?,
                MirAllocKind::Coro { target } => write!(f, " {}", target.0)?,
                MirAllocKind::Fn { target, operand, mask } => {
                    write!(f, " {}, {operand}", target.0)?;
                    // A partial application's fill mask (none: no filled
                    // parameters).
                    if mask != 0 {
                        write!(f, ", mask {mask}")?;
                    }
                }
                MirAllocKind::PolyFn { target } => write!(f, " {}", target.0)?,
                MirAllocKind::PolyFnCapture { target, params } => {
                    write!(f, " {}", target.0)?;
                    // Its declared parameter count (none: unrecorded).
                    if params != 0 {
                        write!(f, ", params {params}")?;
                    }
                }
                MirAllocKind::Lanes { tag_mask, more: 0 } => write!(f, " {tag_mask}")?,
                // A wide element's words per element after the mask.
                MirAllocKind::Lanes { tag_mask, more } => write!(f, " {tag_mask}/{}", 2 + more)?,
                MirAllocKind::Array => {}
            }
            for (i, e) in elems.iter().enumerate() {
                if i == 0
                    && matches!(*kind, MirAllocKind::Array | MirAllocKind::TUPLE)
                {
                    write!(f, " {e}")?;
                } else {
                    write!(f, ", {e}")?;
                }
            }
            Ok(())
        }
        MirInst::GcBarrier { dest, kind, object } => write!(f, "{dest} = gcbarrier.{} {object}", kind.as_str()),
        MirInst::String { dest, idx } => write!(f, "{dest} = string {idx}"),
        MirInst::CodePtr { dest, target } => write!(f, "{dest} = codeptr {}", target.0),
        MirInst::Print { dest, src } => write!(f, "{dest} = print {src}"),
        MirInst::FreeEarly { dest, value, deep } => write!(f, "{dest} = free{} {value}", if *deep { ".deep" } else { "" }),
        MirInst::Panic { dest, msg, explicit: true } => write!(f, "{dest} = panic {msg}"),
        MirInst::Panic { dest, msg, explicit: false } => write!(f, "{dest} = panic.check {msg}"),
        MirInst::Stringify { dest, src, tag: None } => write!(f, "{dest} = stringify {src}"),
        MirInst::Stringify { dest, src, tag: Some(tag) } => write!(f, "{dest} = stringify.typed {tag}, {src}"),
        MirInst::Cow { dest, src, unique, field: None } => write!(f, "{dest} = cow.{} {src}", if *unique { "unique" } else { "share" }),
        MirInst::Cow { dest, src, field: Some(i), .. } => write!(f, "{dest} = cow.unique_field {src} {i}"),
        MirInst::CowIndex { dest, array, index } => write!(f, "{dest} = cow.unique_index {array}, {index}"),
        MirInst::CowPin { dest, src } => write!(f, "{dest} = cow.pin {src}"),
        MirInst::CowUnpin { dest, src, saved } => write!(f, "{dest} = cow.unpin {src}, {saved}"),
        MirInst::RcReuse { dest, src, moved: 0 } => write!(f, "{dest} = rc.reuse {src}"),
        MirInst::RcReuse { dest, src, moved } => write!(f, "{dest} = rc.reuse {src}, moved {moved}"),
        MirInst::RcInc { dest, src, guard } | MirInst::RcDec { dest, src, guard } => {
            let op = if matches!(inst, MirInst::RcInc { .. }) { "rc.inc" } else { "rc.dec" };
            write!(f, "{dest} = {op} {src}")?;
            match guard {
                Some(g) => write!(f, " if {g}"),
                None => Ok(()),
            }
        }
        MirInst::StrEq { dest, lhs, rhs, ne, strings } => {
            let op = if *ne { "strne" } else { "streq" };
            write!(f, "{dest} = {op}{} {lhs}, {rhs}", if *strings { ".str" } else { "" })
        }
        MirInst::Select { dest, ty, cond, then, els } => write!(f, "{dest} = select.{ty} {cond}, {then}, {els}"),
        MirInst::Phi { dest, ty, args } => {
            write!(f, "{dest} = phi.{ty} [")?;
            for (i, (b, v)) in args.iter().enumerate() {
                if i > 0 {
                    write!(f, ", ")?;
                }
                write!(f, "{b}: {v}")?;
            }
            write!(f, "]")
        }
    }
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError(pub String);

#[cfg(test)]
impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
impl std::error::Error for ParseError {}

/// Parse one [`MirFunc`] from the text form [`MirFunc`] prints.
#[cfg(test)]
pub fn parse_func(src: &str) -> Result<MirFunc, ParseError> {
    let mut p = Parser::new(src);
    p.parse_func()
}

#[cfg(test)]
struct Parser<'a> {
    s: &'a str,
    i: usize,
}

#[cfg(test)]
impl<'a> Parser<'a> {
    fn new(s: &'a str) -> Self {
        Self { s, i: 0 }
    }

    fn parse_func(&mut self) -> Result<MirFunc, ParseError> {
        self.kw("func")?;
        self.expect('@')?;
        let name = self.ident()?;
        let mut func = MirFunc::new(name);
        func.blocks.clear();
        self.expect('(')?;
        if !self.eat(')') {
            loop {
                let v = self.value()?;
                self.expect(':')?;
                let ty = self.ty()?;
                ensure_ty(&mut func.types, v, ty);
                func.params.push(v);
                if self.eat(')') {
                    break;
                }
                self.expect(',')?;
            }
        }
        if self.eat_str("->") {
            func.ret_ty = Some(self.ty()?);
            if self.eat(',') {
                func.ret_hi_ty = Some(self.ty()?);
                func.ret_layout = crate::layout::MirLayout::TwoSlot;
                while self.eat(',') {
                    func.ret_more_tys.push(self.ty()?);
                }
            }
        }
        self.expect('{')?;
        while !self.eat('}') {
            let block = self.parse_block(&mut func.types)?;
            func.blocks.push(block);
        }
        if func.blocks.is_empty() {
            return Err(ParseError("no blocks".into()));
        }
        func.entry = func.blocks[0].id;
        Ok(func)
    }

    fn parse_block(&mut self, types: &mut Vec<MirTy>) -> Result<MirBlock, ParseError> {
        let id = self.block()?;
        self.expect(':')?;
        let mut insts = Vec::new();
        let mut term = None;
        loop {
            if self.peek_block_header() || self.peek('}') || self.eof() {
                break;
            }
            if self.peek_term() {
                term = Some(self.parse_term()?);
                break;
            }
            insts.push(self.parse_inst(types)?);
        }
        Ok(MirBlock { id, insts, term })
    }

    fn parse_inst(&mut self, types: &mut Vec<MirTy>) -> Result<MirInst, ParseError> {
        let dest = self.value()?;
        let dest_hi = if self.eat(',') {
            Some(self.value()?)
        } else {
            None
        };
        let mut dest_more = Vec::new();
        while dest_hi.is_some() && self.eat(',') {
            dest_more.push(self.value()?);
        }
        self.expect('=')?;
        let op = self.ident_dots()?;
        if !dest_more.is_empty() && !op.starts_with("call.") && !op.starts_with("laneindex.") {
            return Err(ParseError("more than two dests is call-only".into()));
        }
        if let Some(rest) = op.strip_prefix("laneindex.") {
            let tys = rest.split('.').map(|t| MirTy::parse(t).ok_or_else(|| ParseError(op.clone()))).collect::<Result<Vec<_>, _>>()?;
            let hi = dest_hi.ok_or_else(|| ParseError("laneindex takes two dests".into()))?;
            if tys.len() != 2 + dest_more.len() {
                return Err(ParseError(op.clone()));
            }
            let array = self.value()?;
            self.expect(',')?;
            let index = self.value()?;
            let shape = if self.eat(',') { self.lane_shape()? } else { MirLaneShape::default() };
            for (&v, &ty) in [dest, hi].iter().chain(&dest_more).zip(&tys) {
                ensure_ty(types, v, ty);
            }
            return Ok(MirInst::LaneIndex { dest, dest_hi: hi, dest_more, array, index, shape });
        }
        if dest_hi.is_some() && op != "yield.recv" && !op.starts_with("call.") && !op.starts_with("callind.") && !op.starts_with("host.") {
            return Err(ParseError("pair dest is call-only".into()));
        }
        if let Some(rest) = op.strip_prefix("iconst.") {
            let ty = MirTy::parse(rest).ok_or_else(|| ParseError(op.clone()))?;
            let n = self.int()?;
            let c = match ty {
                MirTy::I64 => MirConst::I64(n),
                _ => return Err(ParseError("iconst type".into())),
            };
            ensure_ty(types, dest, c.ty());
            return Ok(MirInst::Const { dest, c });
        }
        if let Some(rest) = op.strip_prefix("fconst.") {
            let ty = MirTy::parse(rest).ok_or_else(|| ParseError(op.clone()))?;
            self.kw("bits")?;
            self.expect('=')?;
            let bits = self.uint()?;
            let c = match ty {
                MirTy::F64 => MirConst::F64(bits),
                _ => return Err(ParseError("fconst type".into())),
            };
            ensure_ty(types, dest, c.ty());
            return Ok(MirInst::Const { dest, c });
        }
        if op == "bconst" {
            let v = self.bool()?;
            ensure_ty(types, dest, MirTy::Bool);
            return Ok(MirInst::Const {
                dest,
                c: MirConst::Bool(v),
            });
        }
        if let Some((bop, float)) = MirBinOp::parse(&op) {
            let lhs = self.value()?;
            self.expect(',')?;
            let rhs = self.value()?;
            let ty = if float { MirTy::F64 } else { MirTy::I64 };
            let ty = match (peek_ty(types, lhs), peek_ty(types, rhs)) {
                (a, b) if a == b && a.is_specialized() => a,
                _ => ty,
            };
            if float && !ty.is_float() {
                return Err(ParseError("f-binop on int".into()));
            }
            ensure_ty(types, dest, ty);
            return Ok(MirInst::Bin {
                dest,
                op: bop,
                ty,
                lhs,
                rhs,
            });
        }
        if let Some((cop, float)) = MirCmpOp::parse(&op) {
            let lhs = self.value()?;
            self.expect(',')?;
            let rhs = self.value()?;
            let ty = if float {
                if peek_ty(types, lhs).is_float() {
                    peek_ty(types, lhs)
                } else {
                    MirTy::F64
                }
            } else if peek_ty(types, lhs).is_int() {
                peek_ty(types, lhs)
            } else {
                MirTy::I64
            };
            ensure_ty(types, dest, MirTy::Bool);
            return Ok(MirInst::Cmp {
                dest,
                op: cop,
                ty,
                lhs,
                rhs,
            });
        }
        if op == "lnot"
            || op == "matchpayload"
            || op == "productload"
            || op == "heapsetfield"
            || op == "heapsetfield.slot"
            || op == "heapsetfield.num"
            || op == "heapsetfield.owned"
        {
            if op == "lnot" {
                let src = self.value()?;
                ensure_ty(types, dest, MirTy::Bool);
                return Ok(MirInst::Unary {
                    dest,
                    op: MirUnaryOp::Not,
                    src,
                });
            }
            if op == "matchpayload" {
                let scrutinee = self.value()?;
                self.expect(',')?;
                let index = self.uint()? as u32;
                ensure_ty(types, dest, peek_ty(types, scrutinee));
                return Ok(MirInst::MatchPayload {
                    dest,
                    scrutinee,
                    index,
                });
            }
            if op == "productload" {
                let object = self.value()?;
                self.expect(',')?;
                let index = self.uint()? as u32;
                ensure_ty(types, dest, MirTy::I64);
                return Ok(MirInst::ProductLoad { dest, object, slot: index });
            }
            if op == "heapsetfield.slot" || op == "heapsetfield.num" || op == "heapsetfield.owned" {
                let object = self.value()?;
                self.expect(',')?;
                let value = self.value()?;
                ensure_ty(types, dest, peek_ty(types, value));
                self.expect(',')?;
                let index = self.uint()? as u32;
                let owned = if op == "heapsetfield.owned" { Some(self.owned_word()?) } else { None };
                return Ok(MirInst::HeapFieldStore {
                    dest,
                    object,
                    value,
                    index,
                    scalar: op == "heapsetfield.num",
                    owned,
                });
            }
        }
        if op == "index" || op == "index.u" {
            let array = self.value()?;
            self.expect(',')?;
            let index = self.value()?;
            ensure_ty(types, dest, MirTy::I64);
            return Ok(MirInst::Index {
                dest,
                array,
                index,
                unchecked: op.ends_with(".u"),
            });
        }
        if matches!(op.as_str(), "storeindex" | "storeindex.u" | "storeindex.num" | "storeindex.num.u" | "storeindex.owned" | "storeindex.owned.u") {
            let array = self.value()?;
            self.expect(',')?;
            let index = self.value()?;
            self.expect(',')?;
            let value = self.value()?;
            ensure_ty(types, dest, peek_ty(types, value));
            let owned = if op.starts_with("storeindex.owned") { Some(self.owned_word()?) } else { None };
            return Ok(MirInst::StoreIndex {
                dest,
                array,
                index,
                value,
                unchecked: op.ends_with(".u"),
                scalar: op.starts_with("storeindex.num"),
                owned,
            });
        }
        if op == "arraylen" {
            let array = self.value()?;
            ensure_ty(types, dest, MirTy::I64);
            return Ok(MirInst::ArrayLen { dest, array });
        }
        if op == "resumecoro" {
            let handle = self.value()?;
            let send = if self.eat(',') {
                Some(self.value()?)
            } else {
                None
            };
            ensure_ty(types, dest, MirTy::I64);
            return Ok(MirInst::ResumeCoro {
                dest,
                handle,
                send,
            });
        }
        if op == "yield" || op == "yield.recv" || op == "yieldfrom" || op == "yieldfrom.recv" || op == "yieldfrom.word.recv" {
            let value = self.value()?;
            let receive = op.ends_with(".recv");
            ensure_ty(types, dest, if op == "yieldfrom.recv" { MirTy::HeapRef } else if receive { MirTy::I64 } else { MirTy::Bool });
            if let Some(flag) = dest_hi { ensure_ty(types, flag, MirTy::Bool); }
            return Ok(MirInst::Yield {
                missing: dest_hi,
                dest,
                value,
                from: op.starts_with("yieldfrom"),
                receive,
            });
        }
        if op == "yieldword" {
            let idx = self.uint()? as u8;
            self.expect(',')?;
            let value = self.value()?;
            ensure_ty(types, dest, MirTy::Bool);
            return Ok(MirInst::YieldWord { dest, idx, value });
        }
        if op == "resumeword" {
            let idx = self.uint()? as u8;
            ensure_ty(types, dest, MirTy::I64);
            return Ok(MirInst::ResumeWord { dest, idx });
        }
        if op == "donecoro" {
            let handle = self.value()?;
            ensure_ty(types, dest, MirTy::Bool);
            return Ok(MirInst::DoneCoro { dest, handle });
        }
        if op == "probe" {
            let id = self.uint()? as u32;
            ensure_ty(types, dest, MirTy::Bool);
            return Ok(MirInst::Probe { dest, id });
        }
        if op == "loadstatic" {
            let slot = self.uint()? as u32;
            ensure_ty(types, dest, MirTy::I64);
            return Ok(MirInst::LoadStatic { dest, slot });
        }
        if op == "storestatic" {
            let slot = self.uint()? as u32;
            self.expect(',')?;
            let value = self.value()?;
            ensure_ty(types, dest, MirTy::Bool);
            return Ok(MirInst::StoreStatic { dest, slot, value });
        }
        if op == "clearword" {
            let value = self.value()?;
            ensure_ty(types, dest, MirTy::Bool);
            return Ok(MirInst::ClearWord { dest, value });
        }
        if op == "keepalive" {
            let value = self.value()?;
            ensure_ty(types, dest, MirTy::Bool);
            return Ok(MirInst::KeepAlive { dest, value });
        }
        if op == "lanestore" || op == "lanepush" {
            let array = self.value()?;
            self.expect(',')?;
            let index = if op == "lanestore" {
                let i = self.value()?;
                self.expect(',')?;
                Some(i)
            } else {
                None
            };
            let lo = self.value()?;
            self.expect(',')?;
            let hi = self.value()?;
            self.expect(',')?;
            // A wide element's further words, then the shape.
            let mut more = Vec::new();
            while self.peek('v') {
                more.push(self.value()?);
                self.expect(',')?;
            }
            let shape = self.lane_shape()?;
            return Ok(match index {
                Some(index) => {
                    ensure_ty(types, dest, MirTy::Bool);
                    MirInst::LaneStore { dest, array, index, lo, hi, more, shape }
                }
                None => {
                    ensure_ty(types, dest, MirTy::HeapRef);
                    MirInst::LanePush { dest, array, lo, hi, more, shape }
                }
            });
        }
        if op == "lanestowords" {
            let array = self.value()?;
            self.expect(',')?;
            let shape = self.lane_shape()?;
            ensure_ty(types, dest, MirTy::HeapRef);
            return Ok(MirInst::LanesToWords { dest, array, shape });
        }
        if op == "arraypush" || op == "arraypush.owned" {
            let array = self.value()?;
            self.expect(',')?;
            let value = self.value()?;
            ensure_ty(types, dest, MirTy::HeapRef);
            let owned = if op == "arraypush.owned" { Some(self.owned_word()?) } else { None };
            return Ok(MirInst::ArrayPush { dest, array, value, owned });
        }
        if op == "ineg" || op == "fneg" || op == "bnot" {
            let src = self.value()?;
            let ty = if op == "bnot" {
                MirTy::Bool
            } else if op == "fneg" {
                if peek_ty(types, src).is_float() {
                    peek_ty(types, src)
                } else {
                    MirTy::F64
                }
            } else if peek_ty(types, src).is_int() {
                peek_ty(types, src)
            } else {
                MirTy::I64
            };
            ensure_ty(types, dest, ty);
            let uop = if op == "bnot" {
                MirUnaryOp::Not
            } else {
                MirUnaryOp::Neg
            };
            return Ok(MirInst::Unary { dest, op: uop, src });
        }
        if let Some(rest) = op.strip_prefix("fcvt.") {
            let mut parts = rest.split('.');
            let to =
                MirTy::parse(parts.next().unwrap_or("")).ok_or_else(|| ParseError(op.clone()))?;
            let src = self.value()?;
            ensure_ty(types, dest, to);
            return Ok(MirInst::Cast {
                dest,
                kind: MirCastKind::IntToFloat,
                to,
                src,
            });
        }
        if let Some(rest) = op.strip_prefix("ftrunc.") {
            let mut parts = rest.split('.');
            let to =
                MirTy::parse(parts.next().unwrap_or("")).ok_or_else(|| ParseError(op.clone()))?;
            let src = self.value()?;
            ensure_ty(types, dest, to);
            return Ok(MirInst::Cast {
                dest,
                kind: MirCastKind::FloatToInt,
                to,
                src,
            });
        }
        if let Some(rest) = op.strip_prefix("fround32.") {
            let mut parts = rest.split('.');
            let to =
                MirTy::parse(parts.next().unwrap_or("")).ok_or_else(|| ParseError(op.clone()))?;
            let src = self.value()?;
            ensure_ty(types, dest, to);
            return Ok(MirInst::Cast {
                dest,
                kind: MirCastKind::RoundF32,
                to,
                src,
            });
        }
        if let Some(rest) = op.strip_prefix("word.") {
            let mut parts = rest.split('.');
            let to =
                MirTy::parse(parts.next().unwrap_or("")).ok_or_else(|| ParseError(op.clone()))?;
            let src = self.value()?;
            ensure_ty(types, dest, to);
            return Ok(MirInst::Cast {
                dest,
                kind: MirCastKind::Word,
                to,
                src,
            });
        }
        if let Some(rest) = op.strip_prefix("select.") {
            let ty = MirTy::parse(rest).ok_or_else(|| ParseError(op.clone()))?;
            let cond = self.value()?;
            self.expect(',')?;
            let then = self.value()?;
            self.expect(',')?;
            let els = self.value()?;
            ensure_ty(types, dest, ty);
            return Ok(MirInst::Select { dest, ty, cond, then, els });
        }
        if let Some(rest) = op.strip_prefix("phi.") {
            let ty = MirTy::parse(rest).ok_or_else(|| ParseError(op.clone()))?;
            self.expect('[')?;
            let mut args = Vec::new();
            if !self.eat(']') {
                loop {
                    let b = self.block()?;
                    self.expect(':')?;
                    let v = self.value()?;
                    args.push((b, v));
                    if self.eat(']') {
                        break;
                    }
                    self.expect(',')?;
                }
            }
            ensure_ty(types, dest, ty);
            return Ok(MirInst::Phi { dest, ty, args });
        }
        if let Some(name) = op.strip_prefix("host.") {
            let (name, layout) = match name.rsplit_once(".L") {
                Some((base, lay)) => (
                    base,
                    lay.parse::<u8>()
                        .map_err(|_| ParseError(format!("host layout {lay}")))?,
                ),
                None => (name, 0u8),
            };
            let spec = super::host_allow::host_edge_spec_by_name(name)
                .ok_or_else(|| ParseError(format!("unknown host {name}")))?;
            let mut args = Vec::new();
            if spec.args.is_empty() {
                // no operands
            } else {
                args.push(self.value()?);
                for _ in 1..spec.args.len() {
                    self.expect(',')?;
                    args.push(self.value()?);
                }
                // A thread spawn's own arguments follow its function.
                while super::host_allow::host_variadic(spec.id) && self.eat(',') {
                    args.push(self.value()?);
                }
            }
            ensure_ty(types, dest, spec.ret);
            if let Some(hi) = dest_hi {
                ensure_ty(types, hi, MirTy::I64);
            }
            return Ok(MirInst::HostInvoke {
                dest,
                dest_hi,
                native_id: spec.id,
                layout,
                args,
            });
        }
        if let Some(ty_s) = op.strip_prefix("callind.") {
            let ty = MirTy::parse(ty_s).ok_or_else(|| ParseError(op.clone()))?;
            let callee = self.value()?;
            let mut args = Vec::new();
            while self.eat(',') {
                args.push(self.value()?);
            }
            let dicts = if self.eat_str("dicts") { self.uint()? as u32 } else { 0 };
            let unpair = if self.eat_str("unpair") { Some(crate::bodies::Label(self.uint()? as u32)) } else { None };
            ensure_ty(types, dest, ty);
            let pair = match (dest_hi, unpair) {
                (Some(hi), Some(unpair)) => {
                    ensure_ty(types, hi, MirTy::I64);
                    Some((hi, unpair))
                }
                (None, None) => None,
                _ => return Err(ParseError("callind pair".into())),
            };
            return Ok(MirInst::CallIndirect { dest, callee, args, dicts, pair });
        }
        if let Some(ty_s) = op.strip_prefix("call.") {
            let ty = MirTy::parse(ty_s).ok_or_else(|| ParseError(op.clone()))?;
            let target = crate::bodies::Label(self.uint()? as u32);
            let mut args = Vec::new();
            if self.peek('v') {
                args.push(self.value()?);
                while self.eat(',') {
                    args.push(self.value()?);
                }
            }
            ensure_ty(types, dest, ty);
            if let Some(hi) = dest_hi {
                ensure_ty(types, hi, MirTy::I64);
            }
            for &w in &dest_more {
                ensure_ty(types, w, MirTy::I64);
            }
            return Ok(MirInst::Call {
                dest,
                dest_hi,
                dest_more,
                target,
                args,
            });
        }
        let at = op.strip_prefix("allocat.");
        if let Some(kind_s) = at.or_else(|| op.strip_prefix("alloc.")) {
            let kinds = if self.eat('[') {
                let k = common::PackedKinds::try_from(self.uint()?).map_err(|_| ParseError("alloc kinds".into()))?;
                self.expect(']')?;
                k
            } else {
                0
            };
            let slot = match at {
                Some(_) => {
                    let s = if self.eat('-') { None } else { Some(self.value()?) };
                    self.expect(',')?;
                    let owned = if self.eat_str("owned ") {
                        let m = self.uint()? as u32;
                        self.expect(',')?;
                        m
                    } else {
                        0
                    };
                    Some((s, owned))
                }
                None => None,
            };
            let kind = match kind_s {
                "array" => MirAllocKind::Array,
                "lanes" => {
                    let tag_mask = self.uint()?;
                    let more = if self.eat('/') { (self.uint()? as u8).checked_sub(2).ok_or_else(|| ParseError("lane words".into()))? } else { 0 };
                    MirAllocKind::Lanes { tag_mask, more }
                }
                "tuple" => MirAllocKind::TUPLE,
                "object" => {
                    let type_id = self.uint()? as u32;
                    self.expect(',')?;
                    let nfields = self.uint()? as u32;
                    MirAllocKind::Object { type_id, nfields }
                }
                "enum" => MirAllocKind::Enum {
                    tag: self.uint()? as u32,
                },
                "dropenum" => {
                    let tag = self.uint()? as u32;
                    self.expect(',')?;
                    let type_id = self.uint()? as u32;
                    MirAllocKind::DropEnum { tag, type_id }
                }
                "coro" => MirAllocKind::Coro {
                    target: crate::bodies::Label(self.uint()? as u32),
                },
                "fn" => {
                    let target = crate::bodies::Label(self.uint()? as u32);
                    self.expect(',')?;
                    let operand = self.uint()? as u32;
                    let mask = if self.eat_str(", mask ") { self.uint()? as u32 } else { 0 };
                    MirAllocKind::Fn { target, operand, mask }
                }
                "polyfn" => MirAllocKind::PolyFn {
                    target: crate::bodies::Label(self.uint()? as u32),
                },
                "polyfncap" => {
                    let target = crate::bodies::Label(self.uint()? as u32);
                    let params = if self.eat_str(", params ") { self.uint()? as u32 } else { 0 };
                    MirAllocKind::PolyFnCapture { target, params }
                }
                _ => return Err(ParseError(format!("unknown alloc {kind_s}"))),
            };
            let mut elems = Vec::new();
            let _ = self.eat(',');
            // A `PolyFn` has no elements: the next line's value is not one.
            if !matches!(kind, MirAllocKind::PolyFn { .. }) && self.peek('v') {
                elems.push(self.value()?);
                while self.eat(',') {
                    elems.push(self.value()?);
                }
            }
            ensure_ty(types, dest, MirTy::HeapRef);
            if let Some(slot) = slot {
                let (slot, owned) = slot;
                return Ok(MirInst::AllocAt { dest, slot, owned, kind, elems, kinds });
            }
            return Ok(MirInst::Alloc { dest, kind, elems, kinds });
        }
        if let Some(kind_s) = op.strip_prefix("gcbarrier.") {
            let kind = MirGcKind::parse(kind_s)
                .ok_or_else(|| ParseError(format!("unknown gc {kind_s}")))?;
            let object = self.value()?;
            ensure_ty(types, dest, MirTy::HeapRef);
            return Ok(MirInst::GcBarrier { dest, kind, object });
        }
        if op == "codeptr" {
            let target = crate::bodies::Label(self.uint()? as u32);
            ensure_ty(types, dest, MirTy::I64);
            return Ok(MirInst::CodePtr { dest, target });
        }
        if op == "string" {
            let idx = self.uint()? as u32;
            ensure_ty(types, dest, MirTy::HeapRef);
            return Ok(MirInst::String { dest, idx });
        }
        if op == "free" || op == "free.deep" {
            let value = self.value()?;
            ensure_ty(types, dest, MirTy::Bool);
            return Ok(MirInst::FreeEarly { dest, value, deep: op == "free.deep" });
        }
        if op == "print" {
            let src = self.value()?;
            ensure_ty(types, dest, MirTy::Bool);
            return Ok(MirInst::Print { dest, src });
        }
        if op == "panic" || op == "panic.check" {
            let msg = self.value()?;
            ensure_ty(types, dest, MirTy::Bool);
            return Ok(MirInst::Panic { dest, msg, explicit: op == "panic" });
        }
        if op == "cow.share" || op == "cow.unique" {
            let src = self.value()?;
            ensure_ty(types, dest, MirTy::HeapRef);
            return Ok(MirInst::Cow { dest, src, unique: op == "cow.unique", field: None });
        }
        if op == "cow.unique_index" {
            let array = self.value()?;
            self.expect(',')?;
            let index = self.value()?;
            ensure_ty(types, dest, MirTy::HeapRef);
            return Ok(MirInst::CowIndex { dest, array, index });
        }
        if op == "cow.pin" {
            let src = self.value()?;
            ensure_ty(types, dest, MirTy::Bool);
            return Ok(MirInst::CowPin { dest, src });
        }
        if op == "cow.unpin" {
            let src = self.value()?;
            self.expect(',')?;
            let saved = self.value()?;
            ensure_ty(types, dest, MirTy::Bool);
            return Ok(MirInst::CowUnpin { dest, src, saved });
        }
        if op == "rc.reuse" {
            let src = self.value()?;
            let moved = if self.eat_str(", moved ") { self.uint()? as u32 } else { 0 };
            ensure_ty(types, dest, MirTy::I64);
            return Ok(MirInst::RcReuse { dest, src, moved });
        }
        if op == "rc.inc" || op == "rc.dec" {
            let src = self.value()?;
            // The guard is on the op's own line.
            let guard = if self.starts(" if ") {
                self.i += 4;
                Some(self.value()?)
            } else {
                None
            };
            ensure_ty(types, dest, MirTy::Bool);
            return Ok(if op == "rc.inc" { MirInst::RcInc { dest, src, guard } } else { MirInst::RcDec { dest, src, guard } });
        }
        if op == "cow.unique_field" {
            let src = self.value()?;
            let i = self.uint()?;
            ensure_ty(types, dest, MirTy::HeapRef);
            return Ok(MirInst::Cow { dest, src, unique: true, field: Some(i as u32) });
        }
        if op == "stringify" || op == "stringify.typed" {
            let tag = if op == "stringify.typed" {
                let tag = self.uint()? as u32;
                self.expect(',')?;
                Some(tag)
            } else {
                None
            };
            let src = self.value()?;
            ensure_ty(types, dest, MirTy::HeapRef);
            return Ok(MirInst::Stringify { dest, src, tag });
        }
        if let Some(base @ ("streq" | "strne")) = op.strip_suffix(".str").or(Some(op.as_str())) {
            let strings = op.len() != base.len();
            let lhs = self.value()?;
            self.expect(',')?;
            let rhs = self.value()?;
            ensure_ty(types, dest, MirTy::Bool);
            return Ok(MirInst::StrEq {
                dest,
                lhs,
                rhs,
                ne: base == "strne",
                strings,
            });
        }
        Err(ParseError(format!("unknown op {op}")))
    }

    fn parse_term(&mut self) -> Result<Terminator, ParseError> {
        let k = self.ident()?;
        match k.as_str() {
            "jump" => Ok(Terminator::Jump {
                dest: self.block()?,
            }),
            "brif" => {
                let cond = self.value()?;
                self.expect(',')?;
                let taken = self.block()?;
                self.expect(',')?;
                let not_taken = self.block()?;
                Ok(Terminator::Br {
                    cond,
                    taken,
                    not_taken,
                })
            }
            "jumpifmatch" => {
                let scrutinee = self.value()?;
                self.expect(',')?;
                let tag = self.uint()? as u32;
                let mut payloads = Vec::new();
                self.expect(',')?;
                // payloads then taken, not_taken — last two are blocks.
                loop {
                    self.skip();
                    let start = self.i;
                    if self.peek('v') {
                        payloads.push(self.value()?);
                        if !self.eat(',') {
                            return Err(ParseError("jumpifmatch needs dest blocks".into()));
                        }
                        continue;
                    }
                    self.i = start;
                    let taken = self.block()?;
                    self.expect(',')?;
                    let not_taken = self.block()?;
                    return Ok(Terminator::JumpIfMatch {
                        scrutinee,
                        tag,
                        payloads,
                        taken,
                        not_taken,
                    });
                }
            }
            "return" => {
                if self.peek('v') {
                    let lo = self.value()?;
                    let hi = if self.eat(',') {
                        Some(self.value()?)
                    } else {
                        None
                    };
                    let mut more = Vec::new();
                    while hi.is_some() && self.eat(',') {
                        more.push(self.value()?);
                    }
                    Ok(Terminator::Return { lo: Some(lo), hi, more })
                } else {
                    Ok(Terminator::Return { lo: None, hi: None, more: Vec::new() })
                }
            }
            "unreachable" => Ok(Terminator::Unreachable),
            _ => Err(ParseError(format!("bad term {k}"))),
        }
    }

    fn peek_term(&mut self) -> bool {
        let save = self.i;
        self.skip();
        let ok = self.starts("jumpifmatch")
            || self.starts("jump")
            || self.starts("brif")
            || self.starts("return")
            || self.starts("unreachable");
        self.i = save;
        ok
    }

    fn peek_block_header(&mut self) -> bool {
        let save = self.i;
        self.skip();
        let ok = if self.starts("bb") {
            self.i += 2;
            while self.peek_char().is_some_and(|c| c.is_ascii_digit()) {
                self.i += 1;
            }
            self.skip();
            self.peek(':')
        } else {
            false
        };
        self.i = save;
        ok
    }

    fn kw(&mut self, w: &str) -> Result<(), ParseError> {
        self.skip();
        if self.starts(w) {
            let after = self.i + w.len();
            if after < self.s.len() && self.s.as_bytes()[after].is_ascii_alphanumeric() {
                return Err(ParseError(format!("expected {w}")));
            }
            self.i = after;
            Ok(())
        } else {
            Err(ParseError(format!("expected {w}")))
        }
    }

    fn eat_str(&mut self, w: &str) -> bool {
        self.skip();
        if self.starts(w) {
            self.i += w.len();
            true
        } else {
            false
        }
    }

    fn ident(&mut self) -> Result<String, ParseError> {
        self.skip();
        let start = self.i;
        if !self
            .peek_char()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        {
            return Err(ParseError("ident".into()));
        }
        self.i += 1;
        while self
            .peek_char()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            self.i += 1;
        }
        Ok(self.s[start..self.i].to_string())
    }

    fn ident_dots(&mut self) -> Result<String, ParseError> {
        self.skip();
        let start = self.i;
        if !self.peek_char().is_some_and(|c| c.is_ascii_alphabetic()) {
            return Err(ParseError("opcode".into()));
        }
        while self
            .peek_char()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
        {
            self.i += 1;
        }
        Ok(self.s[start..self.i].to_string())
    }

    /// An owned store's counted word: `, vN` after its operands.
    fn owned_word(&mut self) -> Result<ValueId, ParseError> {
        self.expect(',')?;
        self.value()
    }

    fn value(&mut self) -> Result<ValueId, ParseError> {
        self.skip();
        self.expect('v')?;
        Ok(ValueId(self.uint()? as u32))
    }

    fn block(&mut self) -> Result<BlockId, ParseError> {
        self.skip();
        if !self.starts("bb") {
            return Err(ParseError("bb".into()));
        }
        self.i += 2;
        Ok(BlockId(self.uint()? as u32))
    }

    fn ty(&mut self) -> Result<MirTy, ParseError> {
        let n = self.ident()?;
        MirTy::parse(&n).ok_or_else(|| ParseError(format!("type {n}")))
    }

    fn int(&mut self) -> Result<i64, ParseError> {
        self.skip();
        let neg = self.eat('-');
        let n = self.uint()? as i64;
        Ok(if neg { -n } else { n })
    }

    /// A [`MirLaneShape`]: `tag_mask/payload_mask/unit_mask`.
    fn lane_shape(&mut self) -> Result<MirLaneShape, ParseError> {
        let tag_mask = self.uint()?;
        self.expect('/')?;
        let payload_mask = self.uint()?;
        self.expect('/')?;
        let unit_mask = self.uint()?;
        Ok(MirLaneShape { tag_mask, payload_mask, unit_mask })
    }

    fn uint(&mut self) -> Result<u64, ParseError> {
        self.skip();
        let start = self.i;
        while self.peek_char().is_some_and(|c| c.is_ascii_digit()) {
            self.i += 1;
        }
        if start == self.i {
            return Err(ParseError("number".into()));
        }
        self.s[start..self.i]
            .parse()
            .map_err(|_| ParseError("number".into()))
    }

    fn bool(&mut self) -> Result<bool, ParseError> {
        if self.eat_str("true") {
            Ok(true)
        } else if self.eat_str("false") {
            Ok(false)
        } else {
            Err(ParseError("bool".into()))
        }
    }

    fn expect(&mut self, c: char) -> Result<(), ParseError> {
        self.skip();
        if self.eat(c) {
            Ok(())
        } else {
            Err(ParseError(format!("expected {c:?} at {}", self.i)))
        }
    }

    fn eat(&mut self, c: char) -> bool {
        self.skip();
        if self.peek(c) {
            self.i += c.len_utf8();
            true
        } else {
            false
        }
    }

    fn peek(&mut self, c: char) -> bool {
        self.skip();
        self.peek_char() == Some(c)
    }

    fn peek_char(&self) -> Option<char> {
        self.s[self.i..].chars().next()
    }

    fn starts(&self, w: &str) -> bool {
        self.s[self.i..].starts_with(w)
    }

    fn eof(&mut self) -> bool {
        self.skip();
        self.i >= self.s.len()
    }

    fn skip(&mut self) {
        loop {
            while self.peek_char().is_some_and(|c| c.is_whitespace()) {
                self.i += self.peek_char().unwrap().len_utf8();
            }
            if self.starts("//") {
                while self.peek_char().is_some_and(|c| c != '\n') {
                    self.i += 1;
                }
                continue;
            }
            break;
        }
    }
}

#[cfg(test)]
fn ensure_ty(types: &mut Vec<MirTy>, v: ValueId, ty: MirTy) {
    if v.index() >= types.len() {
        types.resize(v.index() + 1, MirTy::Bottom);
    }
    if types[v.index()] == MirTy::Bottom {
        types[v.index()] = ty;
    }
}

#[cfg(test)]
fn peek_ty(types: &[MirTy], v: ValueId) -> MirTy {
    types.get(v.index()).copied().unwrap_or(MirTy::Bottom)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mir::builder::MirBuilder;
    use crate::mir::inst::LocalId;

    #[test]
    fn round_trip_builder_func() {
        let mut b = MirBuilder::new("add1");
        let x = b.add_param(MirTy::I64).unwrap();
        let one = b.ins_const(MirConst::I64(1)).unwrap();
        let y = b.ins_binop(MirBinOp::Add, x, one).unwrap();
        b.ret(Some(y)).unwrap();
        let f = b.finish().unwrap();
        let text = f.to_string();
        let g = parse_func(&text).expect(&text);
        assert_eq!(g.name, f.name);
        assert_eq!(g.params.len(), f.params.len());
        assert_eq!(g.blocks.len(), f.blocks.len());
        assert_eq!(
            g.block(BlockId(0)).insts.len(),
            f.block(BlockId(0)).insts.len()
        );
        g.verify().unwrap();
        let again = parse_func(&g.to_string()).unwrap();
        assert_eq!(again, g);
    }

    #[test]
    fn round_trip_phi_text() {
        let src = r#"
func @join(v0: i64) -> i64 {
bb0:
    v1 = iconst.i64 0
    v2 = icmp.slt v0, v1
    brif v2, bb1, bb2
bb1:
    v3 = iconst.i64 1
    jump bb3
bb2:
    v4 = iconst.i64 2
    jump bb3
bb3:
    v5 = phi.i64 [bb1: v3, bb2: v4]
    return v5
}
"#;
        let f = parse_func(src).unwrap();
        f.verify().unwrap();
        let g = parse_func(&f.to_string()).unwrap();
        assert_eq!(f, g);
        let _ = LocalId(0);
    }

    #[test]
    fn round_trip_string_eq() {
        let src = r#"
func @eq(v0: heapref, v1: heapref) -> bool {
bb0:
    v2 = streq.str v0, v1
    v3 = strne v0, v1
    return v3
}
"#;
        let f = parse_func(src).unwrap();
        let strings: Vec<_> = f.blocks[0].insts.iter().filter_map(|i| match i {
            MirInst::StrEq { strings, .. } => Some(*strings),
            _ => None,
        }).collect();
        assert_eq!(strings, [true, false]);
        let g = parse_func(&f.to_string()).unwrap();
        assert_eq!(f, g);
    }

    #[test]
    fn round_trip_function_values() {
        use crate::mir::inst::{MirAllocKind, MirGcKind};
        let mut b = MirBuilder::new("closures");
        let k = b.add_param(MirTy::I64).unwrap();
        let x = b.add_param(MirTy::I64).unwrap();
        let kind = MirAllocKind::Fn {
            target: crate::bodies::Label(7),
            operand: 3,
            mask: 0,
        };
        let f = b.ins_alloc(kind, vec![k]).unwrap();
        let f = b.ins_gc_barrier(MirGcKind::Safepoint, f).unwrap();
        let g = b.ins_alloc(MirAllocKind::PolyFn { target: crate::bodies::Label(9) }, Vec::new()).unwrap();
        let _ = b.ins_gc_barrier(MirGcKind::Safepoint, g).unwrap();
        // A partial application: its first parameter filled.
        let partial = MirAllocKind::Fn {
            target: crate::bodies::Label(8),
            operand: 0x0002_0100,
            mask: 1,
        };
        let p = b.ins_alloc(partial, vec![x]).unwrap();
        let _ = b.ins_gc_barrier(MirGcKind::Safepoint, p).unwrap();
        // An instance dictionary: a method's code pointer in a tuple.
        let code = b.ins_code_ptr(crate::bodies::Label(11)).unwrap();
        let dict = b.ins_alloc(MirAllocKind::TUPLE, vec![code]).unwrap();
        let dict = b.ins_gc_barrier(MirGcKind::Safepoint, dict).unwrap();
        // A constrained generic's value over its dictionary, called with
        // the call site's.
        let poly = b.ins_alloc(MirAllocKind::PolyFnCapture { target: crate::bodies::Label(12), params: 0 }, vec![dict]).unwrap();
        let poly = b.ins_gc_barrier(MirGcKind::Safepoint, poly).unwrap();
        let _ = b.ins_call_indirect_dicts(poly, vec![x, dict], 1, MirTy::I64).unwrap();
        let y = b.ins_call_indirect(f, vec![x], MirTy::I64).unwrap();
        // A dictionary method: the code pointer itself is the callee.
        let _ = b.ins_call_indirect(code, vec![x, dict], MirTy::I64).unwrap();
        let flag = b.ins_const(crate::mir::inst::MirConst::Bool(true)).unwrap();
        assert!(b.ins_call_indirect(flag, vec![k], MirTy::I64).is_err(), "callee must be a heap word or a code pointer");
        b.ret(Some(y)).unwrap();
        let func = b.finish().unwrap();
        func.verify().unwrap();
        let text = func.to_string();
        assert!(text.contains("alloc.fn 7, 3, v0"), "{text}");
        assert!(text.contains("alloc.fn 8, 131328, mask 1, v1"), "{text}");
        assert!(text.contains("alloc.polyfn 9"), "{text}");
        assert!(text.contains("= codeptr 11"), "{text}");
        assert!(text.contains("alloc.polyfncap 12, v"), "{text}");
        assert!(text.contains(" dicts 1"), "{text}");
        assert!(text.contains("callind.i64 v"), "{text}");
        let again = parse_func(&text).expect(&text);
        again.verify().unwrap();
        assert_eq!(again.to_string(), text);
        let call = again.blocks[0].insts.iter().find(|i| matches!(i, MirInst::CallIndirect { .. })).unwrap();
        assert!(call.is_effect_barrier());
    }

    /// A body that returns four words and a caller that reads three of
    /// another's: words 3.. print after the second and parse back.
    #[test]
    fn round_trip_wide_returns() {
        let callee = r#"
func @wide(v0: i64) -> i64, i64, i64, i64 {
bb0:
    v1 = iconst.i64 10
    v2 = iadd v0, v1
    v3 = imul v0, v1
    v4 = isub v0, v1
    return v0, v2, v3, v4
}
"#;
        let caller = r#"
func @sum(v0: i64) -> i64 {
bb0:
    v1, v2, v3 = call.i64 1 v0
    v4 = iadd v1, v2
    v5 = iadd v4, v3
    return v5
}
"#;
        let f = parse_func(callee).expect(callee);
        f.verify().unwrap();
        assert_eq!(f.ret_more_tys, [MirTy::I64, MirTy::I64]);
        match &f.blocks[0].term {
            Some(Terminator::Return { more, .. }) => assert_eq!(more, &[ValueId(3), ValueId(4)]),
            other => panic!("{other:?}"),
        }
        assert_eq!(parse_func(&f.to_string()).unwrap(), f);
        let g = parse_func(caller).expect(caller);
        g.verify().unwrap();
        match &g.blocks[0].insts[0] {
            MirInst::Call { dest_hi: Some(h), dest_more, .. } => {
                assert_eq!((*h, dest_more.as_slice()), (ValueId(2), &[ValueId(3)][..]));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(g.blocks[0].insts[0].dests().collect::<Vec<_>>(), [ValueId(1), ValueId(2), ValueId(3)]);
        assert_eq!(parse_func(&g.to_string()).unwrap(), g);
        // Words past the second are a call's only.
        assert!(parse_func("func @x() -> i64 {\nbb0:\n    v0, v1, v2 = iconst.i64 1\n    return v0\n}\n").is_err());
    }

    /// A lane array of wide elements: its alloc's words per element, an
    /// element read's further dests and a store's and push's further
    /// words print, parse back and verify.
    #[test]
    fn wide_lane_ops_round_trip() {
        let src = r#"
func @lanes(v0: i64) -> f64 {
bb0:
    v1 = alloc.lanes 0/3, v0, v0, v0
    v2 = iconst.i64 1
    v3 = fcvt.f64.i64 v0
    v4 = lanepush v1, v0, v2, v3, 0/0/0
    v5 = lanestore v4, v2, v2, v0, v3, 0/0/0
    v6, v7, v8 = laneindex.i64.i64.f64 v4, v2
    return v8
}
"#;
        let f = parse_func(src).expect(src);
        f.verify().unwrap();
        match &f.blocks[0].insts[0] {
            MirInst::Alloc { kind: MirAllocKind::Lanes { tag_mask: 0, more: 1 }, .. } => {}
            other => panic!("{other:?}"),
        }
        assert_eq!(f.blocks[0].insts[5].dests().count(), 3);
        assert_eq!(parse_func(&f.to_string()).unwrap(), f);
        // A wide word must be a number, and a wide shape untagged.
        assert!(parse_func(&src.replace("0/0/0\n    v5", "1/1/0\n    v5")).unwrap().verify().is_err());
    }

    /// The builder's wide forms: `ret_words` types words 3.. on the
    /// function, `ins_call_more` gives a call's; both verify and print.
    #[test]
    fn builder_makes_wide_calls_and_returns() {
        let mut b = MirBuilder::new("wide");
        let x = b.add_param(MirTy::I64).unwrap();
        let y = b.ins_cast(MirCastKind::IntToFloat, MirTy::F64, x).unwrap();
        b.ret_words(x, x, &[y, x]).unwrap();
        let f = b.finish().unwrap();
        assert_eq!(f.ret_more_tys, [MirTy::F64, MirTy::I64]);
        assert!(f.to_string().contains("-> i64, i64, f64, i64"), "{f}");
        let mut b = MirBuilder::new("caller");
        let x = b.add_param(MirTy::I64).unwrap();
        let abi = crate::layout::CallAbi { params: vec![MirTy::I64], ret: MirTy::I64, ret_hi: Some(MirTy::I64) };
        let (lo, hi, more) = b.ins_call_more(crate::bodies::Label(1), vec![x], &abi, &[MirTy::F64, MirTy::I64]).unwrap();
        let hi = hi.expect("a second word");
        assert_eq!(more.len(), 2);
        let s = b.ins_binop(MirBinOp::Add, lo, hi).unwrap();
        let s = b.ins_binop(MirBinOp::Add, s, more[1]).unwrap();
        b.ret(Some(s)).unwrap();
        let g = b.finish().unwrap();
        assert!(g.blocks[0].insts[0].dests().eq([lo, hi, more[0], more[1]]));
        let mut b = MirBuilder::new("bad");
        let x = b.add_param(MirTy::I64).unwrap();
        let one = crate::layout::CallAbi { params: vec![MirTy::I64], ret: MirTy::I64, ret_hi: None };
        assert!(b.ins_call_more(crate::bodies::Label(1), vec![x], &one, &[MirTy::I64]).is_err(), "words 3.. need a second");
    }

    /// The verifier holds a return to the function's word count.
    #[test]
    fn verify_rejects_a_return_of_the_wrong_width() {
        let src = "func @w(v0: i64) -> i64, i64, i64 {\nbb0:\n    return v0, v0\n}\n";
        assert!(parse_func(src).unwrap().verify().is_err());
        let src = "func @w(v0: i64) -> i64, i64 {\nbb0:\n    return v0, v0, v0\n}\n";
        assert!(parse_func(src).unwrap().verify().is_err());
        let src = "func @w(v0: i64) -> i64, i64, i64 {\nbb0:\n    return v0, v0, v0\n}\n";
        parse_func(src).unwrap().verify().unwrap();
        // A direct call returns at most `2 + MAX_CALL_RET_MORE` words.
        let words = |n: usize| {
            let tys = vec!["i64"; n].join(", ");
            let vals = vec!["v0"; n].join(", ");
            format!("func @w(v0: i64) -> {tys} {{\nbb0:\n    return {vals}\n}}\n")
        };
        let most = 2 + crate::mir::MAX_CALL_RET_MORE;
        parse_func(&words(most)).unwrap().verify().unwrap();
        assert!(parse_func(&words(most + 1)).unwrap().verify().is_err(), "{} words", most + 1);
        let short = words(most).replacen(", v0\n", "\n", 1);
        assert!(parse_func(&short).unwrap().verify().is_err(), "{most} words declared, {} returned", most - 1);
    }
}
