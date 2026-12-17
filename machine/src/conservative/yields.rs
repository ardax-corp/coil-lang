//! Identity checks for one explicit WASI census. A state address can be
//! reused on resume, so the invocation and publication must agree even
//! when the address matches. The objects in the frames may alias freely.

pub const FRAMES: usize = 8;

#[derive(Default)]
pub(crate) struct YieldSet {
    seen: [(u64, usize); FRAMES],
    pub(crate) len: usize,
}

impl YieldSet {
    pub(crate) fn accept(&mut self, active: usize, call: (u64, usize), offered: Option<(u64, usize)>) -> Option<()> {
        let (generation, state) = call;
        if offered != Some(call) || generation == 0 || state == 0
            || active == 0 || active >= FRAMES - self.len
            || self.seen[..self.len].iter().any(|&(g, s)| generation == g || state == s)
        {
            return None;
        }
        self.seen[self.len] = call;
        self.len += 1;
        Some(())
    }
}

#[test]
fn require_current_unique_publications() {
    let mut set = YieldSet::default();
    let a = (1, 100);
    let b = (2, 200);
    assert_eq!(set.accept(1, a, Some(a)), Some(()));
    for (call, offer) in [
        (b, None), (b, Some((1, 200))), (b, Some((2, 300))),
        (a, Some(a)), ((1, 200), Some((1, 200))), ((2, 100), Some((2, 100))),
    ] {
        assert_eq!(set.accept(1, call, offer), None);
    }
    assert_eq!(set.accept(FRAMES - 1, b, Some(b)), None);
    assert_eq!(set.accept(FRAMES - 2, b, Some(b)), Some(()));
}
