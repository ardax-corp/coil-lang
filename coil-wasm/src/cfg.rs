//! A body's control flow as wasm needs it: reverse postorder, dominators,
//! loop headers and merge nodes, for the structuring in `emit.rs` (Ramsey,
//! "Beyond Relooper", 2022). A body whose flow is not reducible is refused.

use compiler::native_mir::{MirFunc, Terminator};

pub struct Cfg {
    /// Each block's reverse-postorder number; `usize::MAX`: unreachable.
    pub rpo: Vec<usize>,
    /// The target of a back edge.
    pub loop_header: Vec<bool>,
    /// More than one forward edge comes in.
    pub merge: Vec<bool>,
    /// Dominator-tree children of each block, in reverse postorder.
    pub children: Vec<Vec<usize>>,
}

pub fn successors(f: &MirFunc, pos_of: &[usize], b: usize) -> Vec<usize> {
    let pos = |id: compiler::native_mir::BlockId| pos_of[id.0 as usize];
    match &f.blocks[b].term {
        Some(Terminator::Jump { dest }) => vec![pos(*dest)],
        Some(Terminator::Br { taken, not_taken, .. }) | Some(Terminator::JumpIfMatch { taken, not_taken, .. }) => vec![pos(*taken), pos(*not_taken)],
        _ => Vec::new(),
    }
}

/// `pos_of[block id]`: the block's position in `f.blocks`.
pub fn analyze(f: &MirFunc, pos_of: &[usize]) -> Result<Cfg, String> {
    let n = f.blocks.len();
    let entry = *pos_of.get(f.entry.0 as usize).filter(|&&p| p < n).ok_or("no entry block")?;
    let succ: Vec<Vec<usize>> = (0..n).map(|b| successors(f, pos_of, b)).collect();
    // Postorder by an explicit stack.
    let mut seen = vec![false; n];
    let mut post = Vec::with_capacity(n);
    let mut stack = vec![(entry, 0usize)];
    seen[entry] = true;
    while let Some((b, i)) = stack.pop() {
        if let Some(&s) = succ[b].get(i) {
            stack.push((b, i + 1));
            if !seen[s] {
                seen[s] = true;
                stack.push((s, 0));
            }
        } else {
            post.push(b);
        }
    }
    let order: Vec<usize> = post.iter().rev().copied().collect();
    let mut rpo = vec![usize::MAX; n];
    for (i, &b) in order.iter().enumerate() {
        rpo[b] = i;
    }
    let mut preds = vec![Vec::new(); n];
    for &b in &order {
        for &s in &succ[b] {
            preds[s].push(b);
        }
    }
    // Cooper, Harvey and Kennedy.
    let mut idom = vec![usize::MAX; n];
    idom[entry] = entry;
    let intersect = |idom: &[usize], mut a: usize, mut b: usize| {
        while a != b {
            while rpo[a] > rpo[b] {
                a = idom[a];
            }
            while rpo[b] > rpo[a] {
                b = idom[b];
            }
        }
        a
    };
    let mut changed = true;
    while changed {
        changed = false;
        for &b in order.iter().skip(1) {
            let mut new = usize::MAX;
            for &p in &preds[b] {
                if idom[p] == usize::MAX {
                    continue;
                }
                new = if new == usize::MAX { p } else { intersect(&idom, p, new) };
            }
            if new != usize::MAX && idom[b] != new {
                idom[b] = new;
                changed = true;
            }
        }
    }
    let dominates = |a: usize, mut b: usize| loop {
        if a == b {
            return true;
        }
        if b == entry {
            return false;
        }
        b = idom[b];
    };
    let mut loop_header = vec![false; n];
    let mut forward_in = vec![0usize; n];
    for &b in &order {
        for &s in &succ[b] {
            if rpo[s] <= rpo[b] {
                if !dominates(s, b) {
                    return Err("irreducible control flow".to_string());
                }
                loop_header[s] = true;
            } else {
                forward_in[s] += 1;
            }
        }
    }
    let merge = forward_in.iter().map(|&k| k > 1).collect();
    let mut children = vec![Vec::new(); n];
    for &b in order.iter().skip(1) {
        children[idom[b]].push(b);
    }
    Ok(Cfg { rpo, loop_header, merge, children })
}

#[cfg(test)]
mod tests {
    use super::*;
    use compiler::native_mir::{BlockId, MirBlock, MirTy, ValueId};

    /// A body of blocks `0..n` with these terminators (`None`: return).
    fn body(terms: &[Option<&[u32]>]) -> MirFunc {
        let mut f = MirFunc::new("t");
        f.blocks.clear();
        f.types = vec![MirTy::Bool];
        for (i, t) in terms.iter().enumerate() {
            let mut b = MirBlock::new(BlockId(i as u32));
            b.term = Some(match t {
                None => Terminator::Return { lo: None, hi: None, more: Vec::new() },
                Some([d]) => Terminator::Jump { dest: BlockId(*d) },
                Some([a, b]) => Terminator::Br { cond: ValueId(0), taken: BlockId(*a), not_taken: BlockId(*b) },
                Some(_) => unreachable!(),
            });
            f.blocks.push(b);
        }
        f.entry = BlockId(0);
        f
    }

    fn cfg(terms: &[Option<&[u32]>]) -> Result<Cfg, String> {
        let f = body(terms);
        let pos_of: Vec<usize> = (0..terms.len()).collect();
        analyze(&f, &pos_of)
    }

    #[test]
    fn a_diamond_merges_at_its_join() {
        let c = cfg(&[Some(&[1, 2]), Some(&[3]), Some(&[3]), None]).unwrap();
        assert_eq!(c.merge, [false, false, false, true]);
        assert!(c.loop_header.iter().all(|&h| !h));
        // The join is the entry's child, as are both arms.
        assert_eq!(c.children[0].len(), 3);
    }

    #[test]
    fn a_back_edge_makes_a_loop_header() {
        let c = cfg(&[Some(&[1]), Some(&[2, 3]), Some(&[1]), None]).unwrap();
        assert_eq!(c.loop_header, [false, true, false, false]);
    }

    #[test]
    fn irreducible_flow_is_refused() {
        // Two entries into the cycle 1 <-> 2.
        let e = cfg(&[Some(&[1, 2]), Some(&[2]), Some(&[1])]).err().unwrap();
        assert!(e.contains("irreducible"));
    }
}
