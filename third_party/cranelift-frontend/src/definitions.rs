//! The definitions of one variable by block. Coil's addition: upstream keeps
//! an array as long as the highest block for each variable, so a function
//! with many of both takes memory for each pair (coil-lang#3619).

use alloc::vec::Vec;
use cranelift_codegen::entity::EntityRef;
use cranelift_codegen::ir::{Block, Value};
use cranelift_codegen::packed_option::PackedOption;

#[derive(Clone)]
pub enum Definitions {
    /// By block index, while a fair part of the array is in use.
    Dense { values: Vec<PackedOption<Value>>, used: usize },
    /// In block order.
    Sparse(Vec<(Block, Value)>),
}

/// An array of this many blocks is never too long.
const SHORT: usize = 64;
/// At least one in so many entries of a longer array is in use.
const LONGEST: usize = 16;
/// A list goes back to an array when one in so many is: fewer than
/// [`LONGEST`], so that a variable does not change its form at every block.
const AGAIN: usize = 8;

impl Default for Definitions {
    fn default() -> Self {
        Self::Dense { values: Vec::new(), used: 0 }
    }
}

impl Definitions {
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Dense { used, .. } => *used == 0,
            Self::Sparse(list) => list.is_empty(),
        }
    }

    pub fn get(&self, block: Block) -> Option<Value> {
        match self {
            Self::Dense { values, .. } => values.get(block.index())?.expand(),
            Self::Sparse(list) => match list.last()? {
                // The block being filled is most often the last.
                &(last, value) if last == block => Some(value),
                _ => list.binary_search_by_key(&block, |d| d.0).ok().map(|at| list[at].1),
            },
        }
    }

    pub fn set(&mut self, block: Block, value: Value) {
        let index = block.index();
        match self {
            Self::Dense { values, used } => {
                if index >= values.len() {
                    if index >= SHORT.max(LONGEST * *used) {
                        let some = |(i, v): (usize, &PackedOption<Value>)| Some((Block::new(i), v.expand()?));
                        let mut list: Vec<_> = values.iter().enumerate().filter_map(some).collect();
                        list.push((block, value));
                        *self = Self::Sparse(list);
                        return;
                    }
                    values.resize(index + 1, None.into());
                }
                *used += usize::from(values[index].is_none());
                values[index] = value.into();
            }
            Self::Sparse(list) => {
                match list.binary_search_by_key(&block, |d| d.0) {
                    Ok(at) => {
                        list[at].1 = value;
                        return;
                    }
                    Err(at) => list.insert(at, (block, value)),
                }
                let end = list.last().map_or(0, |d| d.0.index() + 1);
                if end <= AGAIN * list.len() {
                    let mut values = alloc::vec![None.into(); end];
                    for &(block, value) in list.iter() {
                        values[block.index()] = value.into();
                    }
                    *self = Self::Dense { values, used: list.len() };
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_forms_keep_what_was_set() {
        // Every block, one in twenty, and a far one before the rest.
        let orders: [(Vec<usize>, bool); 3] = [
            ((0..500).collect(), true),
            ((0..500).map(|i| i * 20).collect(), false),
            ([9_000].into_iter().chain((0..2_000).rev()).collect(), true),
        ];
        for (blocks, dense) in orders {
            let mut d = Definitions::default();
            assert!(d.is_empty());
            for &b in &blocks {
                assert_eq!(d.get(Block::new(b)), None);
                d.set(Block::new(b), Value::new(b));
                d.set(Block::new(b), Value::new(b + 1));
            }
            assert!(!d.is_empty());
            assert_eq!(matches!(d, Definitions::Dense { .. }), dense);
            for &b in &blocks {
                assert_eq!(d.get(Block::new(b)), Some(Value::new(b + 1)));
            }
            assert_eq!(d.get(Block::new(20_001)), None);
        }
    }
}
