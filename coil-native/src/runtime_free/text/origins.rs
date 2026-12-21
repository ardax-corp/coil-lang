//! Prove the ownership of a returned row prefix, independently of scratch
//! vectors and other arguments. This information never crosses the native ABI.
use super::*;

#[derive(Default)]
pub(super) struct Origins {
    // Empty predecessor list means a verified owned source (including empty).
    // A missing definition is unknown, never a fresh source.
    from: BTreeMap<ValueId, Vec<ValueId>>,
    inputs: BTreeMap<ValueId, usize>,
}

impl Origins {
    pub fn input(&mut self, id: ValueId, position: usize) {
        self.inputs.insert(id, position);
    }

    pub fn define(&mut self, id: ValueId, sources: impl IntoIterator<Item = ValueId>) {
        self.from.insert(id, sources.into_iter().collect());
    }

    // A loop phi can refer to its own previous prefix. Walk each operand
    // once, requiring a root on every path out of the cycle. Reject any
    // component with no initialized prefix, even beside a valid arm.
    pub fn dependencies(&self, id: ValueId) -> Option<BTreeSet<usize>> {
        let mut work = vec![id];
        let mut seen = BTreeSet::new();
        let mut rooted = BTreeSet::new();
        let mut users = BTreeMap::<ValueId, Vec<ValueId>>::new();
        let mut params = BTreeSet::new();
        while let Some(v) = work.pop() {
            if !seen.insert(v) {
                continue;
            }
            if let Some(&index) = self.inputs.get(&v) {
                params.insert(index);
                rooted.insert(v);
                continue;
            }
            let sources = self.from.get(&v)?;
            if sources.is_empty() {
                rooted.insert(v);
            }
            for &src in sources {
                users.entry(src).or_default().push(v);
                work.push(src);
            }
        }
        work.extend(rooted.iter().copied());
        while let Some(v) = work.pop() {
            for &user in users.get(&v).into_iter().flatten() {
                if rooted.insert(user) {
                    work.push(user);
                }
            }
        }
        (seen == rooted).then_some(params)
    }
}
