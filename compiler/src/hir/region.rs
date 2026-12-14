//! Arena regions in a counting program (`docs/internals/memory-strategy.md`,
//! step 4c): which objects a `#[memory(Arena)] region { … }` makes.
//!
//! HIR build makes a region a block `{ enter; let r = { … }; exit; r }`
//! ([`Builtin::RegionEnter`], [`Builtin::RegionExit`]). Once the body is
//! optimized, a `Make` in a region is flagged [`HirFlags::REGION`] when the
//! escape facts show nothing reaches its object once the region closes:
//!
//! - no code of the region lets it escape: a store into an object that is
//!   not this body's, a callee that keeps it, a capture, a `yield`;
//! - no code after the region reads it: no local read outside the region
//!   may hold it, nor anything such a local's objects hold.
//!
//! The rest is counted in the heap as anywhere else, so what a region hands
//! out needs no copy. A flagged object is the innermost open region's:
//! native code bumps it into the region's chunks with the immortal count,
//! and the region's end gives it back (`Heap::region_exit` in the runtime). An
//! engine that allocates it in the heap instead is right too. The walk is
//! flow-insensitive, as the escape facts are: a local read anywhere outside
//! the region counts, before it or after it. A site past the escape facts'
//! first 63 shares their facts with others, so it is never flagged.

use std::collections::HashSet;

use super::escape::{CallLookup, Escape, Src};
use super::{Builtin, HirBody, HirId, HirKind, HirModule};
use crate::hir::HirFlags;

/// Bit the escape facts share among their later sites.
const SHARED_BIT: u32 = 63;

/// `body` with the objects its arena regions make flagged, or `None` when
/// it flags none.
pub(super) fn mark(module: &HirModule, body: &HirBody, lookup: &CallLookup<'_>) -> Option<HirBody> {
    let regions = regions(body);
    if regions.is_empty() || body.is_coro {
        return None;
    }
    // A lambda's captures are read from `module`; a body spliced from
    // another module may name lambdas it does not hold.
    if body.exprs.iter().any(|x| matches!(x.kind, HirKind::Lambda { body: i } if i >= module.bodies.len())) {
        return None;
    }
    // The innermost region of each `Make`: the one it is made in.
    let mut home: Vec<Option<usize>> = vec![None; body.exprs.len()];
    for (k, nodes) in regions.iter().enumerate() {
        for &id in nodes {
            let slot = &mut home[id.0 as usize];
            // Regions nest: the smaller one is the inner.
            if slot.is_none_or(|o| regions[o].len() > nodes.len()) {
                *slot = Some(k);
            }
        }
    }
    let makes: Vec<(HirId, usize)> = (0..body.exprs.len())
        .filter_map(|i| {
            let id = HirId(i as u32);
            matches!(body.expr(id).kind, HirKind::Make { .. }).then_some(())?;
            home[i].map(|k| (id, k))
        })
        .collect();
    if makes.is_empty() {
        return None;
    }
    let mut e = Escape::new(module, body, lookup);
    // The region's objects first: they take the first bits.
    for &(m, _) in &makes {
        e.src(m);
    }
    e.solve_locals();
    // What leaves each region: what its code lets escape, and what the
    // locals read outside it may hold.
    let left: Vec<Src> = regions
        .iter()
        .map(|nodes| {
            let (mut escaped, mut returned) = (Src::EMPTY, Src::EMPTY);
            for &id in nodes {
                e.sink(id, &mut escaped, &mut returned);
            }
            let mut out = escaped.union(returned);
            for i in 0..body.exprs.len() {
                let id = HirId(i as u32);
                if let HirKind::Local(l) = body.expr(id).kind
                    && !nodes.contains(&id)
                {
                    out = out.union(e.local(l));
                }
            }
            e.close(out)
        })
        .collect();
    let flagged: Vec<HirId> = makes
        .into_iter()
        .filter(|&(m, k)| e.site_of(m).is_some_and(|bit| bit != SHARED_BIT && left[k].sites & (1 << bit) == 0))
        .map(|(m, _)| m)
        .collect();
    if flagged.is_empty() {
        return None;
    }
    let mut out = body.clone();
    for m in flagged {
        out.exprs[m.0 as usize].flags.insert(HirFlags::REGION);
    }
    Some(out)
}

/// The nodes of each region of `body`: what runs between a
/// [`Builtin::RegionEnter`] and the [`Builtin::RegionExit`] after it in one
/// block.
fn regions(body: &HirBody) -> Vec<HashSet<HirId>> {
    let op = |id: HirId| match &body.expr(id).kind {
        HirKind::Builtin { op, .. } => Some(op.clone()),
        _ => None,
    };
    let mut out = Vec::new();
    for e in &body.exprs {
        let HirKind::Block { stmts, .. } = &e.kind else { continue };
        let mut open = None;
        for (k, &s) in stmts.iter().enumerate() {
            match op(s) {
                Some(Builtin::RegionEnter) => open = Some(k),
                Some(Builtin::RegionExit) => {
                    if let Some(a) = open.take() {
                        let mut nodes = HashSet::new();
                        for &t in &stmts[a + 1..k] {
                            body.visit_ids(t, &mut |i| {
                                nodes.insert(i);
                            });
                        }
                        out.push(nodes);
                    }
                }
                _ => {}
            }
        }
    }
    out
}
