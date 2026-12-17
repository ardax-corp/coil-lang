//! Explicit frame effects in final MIR. This covers neither moves folded
//! into another op nor heap stores (docs/internals/ownership-transitions.md).

use super::{MirFunc, MirInst, MirTy, ValueId};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameEffect {
    Acquire,
    Release,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameTransition {
    pub effect: FrameEffect,
    pub source: ValueId,
    pub guard: Option<ValueId>,
    pub token: ValueId,
    pub representation: MirTy,
}

impl FrameTransition {
    pub fn releases(self) -> bool {
        self.effect == FrameEffect::Release
    }

    /// Only unguarded heap words have the inline hook's provenance.
    pub fn inline_eligible(self) -> bool {
        self.guard.is_none() && self.representation.is_heap_word()
    }

    /// Test the guard before reading the word or calling the strategy.
    #[inline]
    pub fn resolve(self, mut read: impl FnMut(ValueId) -> u64) -> Option<u64> {
        if self.guard.is_some_and(|g| read(g) == 0) {
            return None;
        }
        Some(read(self.source))
    }
}

impl MirFunc {
    /// Decode and check at the verifier and engine boundaries, including
    /// bodies loaded from an archive with verification disabled.
    #[inline]
    pub fn frame_transition(&self, inst: &MirInst) -> Result<FrameTransition, String> {
        let (effect, token, source, guard) = match *inst {
            MirInst::RcInc { dest, src, guard } => (FrameEffect::Acquire, dest, src, guard),
            MirInst::RcDec { dest, src, guard } => (FrameEffect::Release, dest, src, guard),
            _ => return Err("expected an explicit frame ownership op".into()),
        };
        let representation = self.ty(source);
        if self.ty(token) != MirTy::Bool || !(representation.is_heap_word() || representation.is_int() || representation == MirTy::Value) {
            return Err(format!("{token} reference count op type"));
        }
        if guard.is_some_and(|g| self.ty(g) != MirTy::Bool) {
            return Err(format!("{token} reference count op guard is not bool"));
        }
        Ok(FrameTransition { effect, token, source, guard, representation })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_transition_checks_guards_and_preserves_tagged_words() {
        let mut f = MirFunc::new("frame");
        let (src, guard, dest) = (ValueId(0), ValueId(1), ValueId(2));
        f.types = vec![MirTy::NicheRes, MirTy::Bool, MirTy::Bool];
        for inst in [
            MirInst::RcInc { dest, src, guard: Some(guard) },
            MirInst::RcDec { dest, src, guard: Some(guard) },
        ] {
            let event = f.frame_transition(&inst).unwrap();
            assert_eq!(event.releases(), matches!(inst, MirInst::RcDec { .. }));
            assert!(!event.inline_eligible());
            assert_eq!(event.resolve(|v| { assert_eq!(v, guard); 0 }), None);
            assert_eq!(event.resolve(|v| if v == guard { 1 } else { 0x101 }), Some(0x101));
        }
        let plain = MirInst::RcInc { dest, src, guard: None };
        assert!(f.frame_transition(&plain).unwrap().inline_eligible());
        for ty in [MirTy::I64, MirTy::MaybeObj, MirTy::Value] {
            f.types[0] = ty;
            assert!(!f.frame_transition(&plain).unwrap().inline_eligible());
        }
        assert!(f.frame_transition(&MirInst::RcDec { dest, src, guard: Some(src) }).is_err());
        f.types[0] = MirTy::F64;
        assert!(f.frame_transition(&plain).is_err());
    }
}
