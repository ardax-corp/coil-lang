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
//!
//! A call whose result is fresh is a site too (`docs/internals/auto-regions.md`):
//! flagged as a `Make` is, it may call the callee's region clone, whose
//! own objects that reach nothing but its result are the region's
//! ([`mark_clone`]). Codegen calls the clone where it made one, and the
//! callee itself anywhere else, whose objects are then the heap's.

use rustc_hash::FxHashSet as HashSet;

use super::escape::{CallLookup, Escape, Src};
use super::{Builtin, HirBody, HirId, HirKind, HirModule};
use crate::typechecking::ty;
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
    // The region's objects first: they take the first bits, those it
    // makes before the calls that may.
    let mut makes: Vec<(HirId, usize)> = Vec::new();
    for make in [true, false] {
        for (i, k) in home.iter().enumerate() {
            let id = HirId(i as u32);
            let kind = &body.expr(id).kind;
            let site = if make { matches!(kind, HirKind::Make { .. }) } else { matches!(kind, HirKind::Call { .. }) };
            if site && let Some(k) = *k {
                makes.push((id, k));
            }
        }
    }
    if makes.is_empty() {
        return None;
    }
    let mut e = Escape::new(module, body, lookup);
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
                // An early free lets nothing escape: one of a region's
                // object goes ([`drop_region_frees`]).
                if !is_free(body, id) {
                    e.sink(id, &mut escaped, &mut returned);
                }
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
    flag(body, &e, flagged)
}

/// Whether node `id` is an early free ([`Builtin::FreeEarly`]).
fn is_free(body: &HirBody, id: HirId) -> bool {
    matches!(body.expr(id).kind, HirKind::Builtin { op: Builtin::FreeEarly { .. }, .. })
}

/// `body` with `flagged` marked [`HirFlags::REGION`] and the early frees
/// of their objects dropped, since the region ends them. A site whose
/// object an early free may meet along with something the region does
/// not own stays the heap's, and so does what such a free may reach
/// with it. `None` when nothing is left flagged.
fn flag(body: &HirBody, e: &Escape<'_, '_>, mut flagged: Vec<HirId>) -> Option<HirBody> {
    let frees: Vec<(HirId, Src)> = (0..body.exprs.len())
        .map(|i| HirId(i as u32))
        .filter(|&id| is_free(body, id))
        .filter_map(|id| match &body.expr(id).kind {
            HirKind::Builtin { args, .. } => {
                let s = args.iter().fold(Src::EMPTY, |m, a| m.union(e.src_of(*a)));
                Some((id, e.close(s)))
            }
            _ => None,
        })
        .collect();
    let mask = |flagged: &[HirId]| {
        flagged.iter().filter_map(|&m| e.site_of(m)).fold(0u64, |m, bit| m | 1 << bit)
    };
    loop {
        let owned = mask(&flagged);
        let mixed = frees
            .iter()
            .filter(|(_, s)| s.sites & owned != 0 && (s.sites & !owned != 0 || s.params != 0 || s.other))
            .fold(0u64, |m, (_, s)| m | s.sites);
        if mixed & owned == 0 {
            break;
        }
        flagged.retain(|&m| e.site_of(m).is_some_and(|bit| mixed & (1 << bit) == 0));
    }
    if flagged.is_empty() {
        return None;
    }
    let owned = mask(&flagged);
    let mut out = body.clone();
    for (id, s) in frees {
        if s.sites & owned != 0 {
            out.exprs[id.0 as usize].kind = HirKind::Block { stmts: Vec::new(), tail: None };
        }
    }
    for m in flagged {
        out.exprs[m.0 as usize].flags.insert(HirFlags::REGION);
    }
    Some(out)
}

/// `body` with a region opened around each statement whose call of a
/// function with a heavy region clone (`heavy`) makes a result that dies in
/// it (step 4 of `docs/internals/auto-regions.md`), its objects flagged as
/// [`mark`] flags a written region's. A statement that may leave early
/// (`return`, `break`, `continue`, a `yield`), only calls it in a loop, or
/// holds a region of its own is left alone, and so is one whose result
/// outlives it. `None` when no region is opened.
pub(super) fn infer(module: &HirModule, body: &HirBody, lookup: &CallLookup<'_>, heavy: &dyn Fn(HirId) -> bool) -> Option<HirBody> {
    if body.is_coro {
        return None;
    }
    let leaves = |root: HirId| {
        let mut out = false;
        body.visit_ids(root, &mut |i| {
            out |= matches!(
                body.expr(i).kind,
                HirKind::Return(_)
                    | HirKind::Break
                    | HirKind::Continue
                    | HirKind::Yield { .. }
                    | HirKind::Resume { .. }
                    | HirKind::Defer { .. }
                    | HirKind::Builtin { op: Builtin::RegionEnter | Builtin::RegionExit, .. }
            );
        });
        out
    };
    // A call in a loop is the business of a statement in that loop: a region
    // around the loop would keep what every round makes until its end.
    let looped: HashSet<HirId> = body
        .exprs
        .iter()
        .filter_map(|e| match e.kind {
            HirKind::Loop { body } | HirKind::ForIn { body, .. } => Some(body),
            _ => None,
        })
        .collect();
    let calls = |root: HirId| {
        let mut out = false;
        let mut inside: HashSet<HirId> = HashSet::default();
        body.visit_ids(root, &mut |i| {
            if looped.contains(&i) {
                body.visit_ids(i, &mut |j| {
                    inside.insert(j);
                });
            }
        });
        body.visit_ids(root, &mut |i| out |= matches!(body.expr(i).kind, HirKind::Call { .. }) && !inside.contains(&i) && heavy(i));
        out
    };
    let mut out = body.clone();
    // Each opened region's enter and exit nodes.
    let mut opened: Vec<(HirId, HirId)> = Vec::new();
    for i in 0..body.exprs.len() {
        let HirKind::Block { stmts, tail } = &body.exprs[i].kind else { continue };
        let mut next = Vec::with_capacity(stmts.len());
        let mut changed = false;
        for &stmt in stmts {
            if calls(stmt) && !leaves(stmt) {
                let span = body.expr(stmt).span;
                let enter = out.push_new(HirKind::Builtin { op: Builtin::RegionEnter, args: Vec::new() }, Some(ty::unit()), span);
                let exit = out.push_new(HirKind::Builtin { op: Builtin::RegionExit, args: Vec::new() }, Some(ty::unit()), span);
                next.extend([enter, stmt, exit]);
                opened.push((enter, exit));
                changed = true;
            } else {
                next.push(stmt);
            }
        }
        if changed {
            out.exprs[i].kind = HirKind::Block { stmts: next, tail: *tail };
        }
    }
    if opened.is_empty() {
        return None;
    }
    let marked = mark(module, &out, lookup)?;
    // A region that flags nothing costs its enter and exit: it goes. The
    // flags themselves are [`mark`]'s once the body's frees are in.
    let flagged: Vec<HashSet<HirId>> = regions(&marked);
    let mut kept = false;
    for (enter, exit) in opened {
        let inside = flagged.iter().find(|nodes| marked_region(&marked, enter, exit, nodes));
        if inside.is_some_and(|nodes| nodes.iter().any(|&n| marked.expr(n).flags.contains(HirFlags::REGION))) {
            kept = true;
        } else {
            for id in [enter, exit] {
                out.exprs[id.0 as usize].kind = HirKind::Block { stmts: Vec::new(), tail: None };
            }
        }
    }
    kept.then_some(out)
}

/// Whether `nodes`, one of [`regions`], is the region `enter` opens and
/// `exit` closes: the statements of the block that holds both.
fn marked_region(body: &HirBody, enter: HirId, exit: HirId, nodes: &HashSet<HirId>) -> bool {
    body.exprs.iter().any(|e| match &e.kind {
        HirKind::Block { stmts, .. } => match (stmts.iter().position(|&s| s == enter), stmts.iter().position(|&s| s == exit)) {
            (Some(a), Some(b)) if a + 2 == b => nodes.contains(&stmts[a + 1]),
            _ => false,
        },
        _ => false,
    })
}

/// Function `body` as its region clone runs it, inside a region of its
/// caller's that its result does not outlive: each object it makes, and
/// each fresh result of a call, that nothing reaches but its result and
/// its own locals flagged [`HirFlags::REGION`]. What it lets escape (a
/// store into a parameter's object or a static, a callee that keeps it, a
/// capture) stays the heap's. `None` for a body a clone does not suit: a
/// coroutine, one with lambdas or a region of its own.
pub(super) fn mark_clone(module: &HirModule, body: &HirBody, lookup: &CallLookup<'_>) -> Option<HirBody> {
    if body.is_coro
        || body.exprs.iter().any(|x| {
            matches!(x.kind, HirKind::Lambda { .. } | HirKind::Builtin { op: Builtin::RegionEnter, .. })
        })
    {
        return None;
    }
    let sites: Vec<HirId> = [true, false]
        .into_iter()
        .flat_map(|make| {
            (0..body.exprs.len()).map(|i| HirId(i as u32)).filter(move |&id| {
                let kind = &body.expr(id).kind;
                if make { matches!(kind, HirKind::Make { .. }) } else { matches!(kind, HirKind::Call { .. }) }
            })
        })
        .collect();
    let mut e = Escape::new(module, body, lookup);
    for &m in &sites {
        e.src(m);
    }
    e.solve_locals();
    // What it hands back is the region's: only what escapes is not.
    let (mut escaped, mut returned) = (Src::EMPTY, Src::EMPTY);
    for i in 0..body.exprs.len() {
        let id = HirId(i as u32);
        if !is_free(body, id) {
            e.sink(id, &mut escaped, &mut returned);
        }
    }
    let left = e.close(escaped);
    let flagged = sites
        .into_iter()
        .filter(|&m| e.site_of(m).is_some_and(|bit| bit != SHARED_BIT && left.sites & (1 << bit) == 0))
        .collect();
    flag(body, &e, flagged)
}

/// The nodes of each region of `body`: what runs between a
/// [`Builtin::RegionEnter`] and the [`Builtin::RegionExit`] after it in one
/// block.
fn regions(body: &HirBody) -> Vec<HashSet<HirId>> {
    let op = |id: HirId| match &body.expr(id).kind {
        HirKind::Builtin { op, .. } => Some(*op),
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
                        let mut nodes = HashSet::default();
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
