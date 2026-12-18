//! Identity checks for one explicit WASI census. A state address can be
//! reused on resume, so the invocation and publication must agree even
//! when the address matches. The objects in the frames may alias freely.

pub const FRAMES: usize = 8;

/// A typed yield-from operand and the child's park at publication.
#[derive(Clone, Copy, PartialEq)]
pub(crate) struct Delegation {
    pub(crate) handle: u64,
    pub(crate) identity: (u64, usize),
}

#[derive(Default, Clone, Copy)]
pub(crate) struct Owner {
    pub(crate) handle: u64,
    pub(crate) active: bool,
    pub(crate) child: Option<Delegation>,
}

#[derive(Default)]
pub(crate) struct YieldSet {
    seen: [(u64, usize); FRAMES],
    pub(crate) len: usize,
}

impl YieldSet {
    /// One independently accepted row per suspended generator in heap
    /// order. Only a witnessed parent can name a direct child. Never
    /// promote arbitrary spilled words, deeper chains or stale parks.
    pub(crate) fn covers(&self, owners: &[Owner]) -> bool {
        if owners.len() != self.len {
            return false;
        }
        let mut linked = [false; FRAMES];
        for owner in owners {
            let Some(edge) = owner.child else { continue };
            if !owner.active {
                return false;
            }
            let Some(i) = owners.iter().position(|o| o.handle == edge.handle) else {
                return false;
            };
            if owners[i].child.is_some() || self.seen[i] != edge.identity || linked[i] {
                return false;
            }
            linked[i] = true;
        }
        owners
            .iter()
            .enumerate()
            .all(|(i, owner)| owner.active || linked[i])
    }

    pub(crate) fn accept(
        &mut self,
        active: usize,
        call: (u64, usize),
        offered: Option<(u64, usize)>,
    ) -> Option<()> {
        let (generation, state) = call;
        if offered != Some(call)
            || generation == 0
            || state == 0
            || active == 0
            || active >= FRAMES - self.len
            || self.seen[..self.len]
                .iter()
                .any(|&(g, s)| generation == g || state == s)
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
        (b, None),
        (b, Some((1, 200))),
        (b, Some((2, 300))),
        (a, Some(a)),
        ((1, 200), Some((1, 200))),
        ((2, 100), Some((2, 100))),
    ] {
        assert_eq!(set.accept(1, call, offer), None);
    }
    assert_eq!(set.accept(FRAMES - 1, b, Some(b)), None);
    assert_eq!(set.accept(FRAMES - 2, b, Some(b)), Some(()));
}

#[test]
fn delegated_child_requires_the_exact_current_park() {
    let mut set = YieldSet::default();
    let child = (2, 200);
    for id in [child, (1, 100), (3, 300)] {
        set.accept(1, id, Some(id)).unwrap();
    }
    let leaf = Owner {
        handle: 11,
        ..Owner::default()
    };
    let edge = Delegation {
        handle: 11,
        identity: child,
    };
    let parent = Owner {
        handle: 12,
        active: true,
        child: Some(edge),
    };
    let other = Owner {
        handle: 13,
        active: true,
        child: None,
    };
    assert!(set.covers(&[leaf, parent, other]));
    assert!(!set.covers(&[leaf, parent]));
    assert!(!set.covers(&[
        leaf,
        Owner {
            active: false,
            ..parent
        },
        other
    ]));
    assert!(!set.covers(&[
        leaf,
        parent,
        Owner {
            child: Some(edge),
            ..other
        }
    ]));
    for identity in [(1, 200), (2, 100), (3, 300)] {
        let stale = Delegation { identity, ..edge };
        assert!(!set.covers(&[
            leaf,
            Owner {
                child: Some(stale),
                ..parent
            },
            other
        ]));
    }
}
