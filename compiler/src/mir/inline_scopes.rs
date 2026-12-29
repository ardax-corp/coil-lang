//! The inline scopes of a compile: the calls inlining replaced, by the id
//! op locations name them with ([`common::DebugLoc::scope`]).

use std::cell::RefCell;
use std::rc::Rc;

use common::InlineScope;
use rustc_hash::FxHashMap as HashMap;

/// The table, shared between lowering, which meets most scopes, and the
/// passes over the captured bodies, which make the last ones.
#[derive(Clone, Default)]
pub struct InlineScopes(Rc<RefCell<Table>>);

#[derive(Default)]
struct Table {
    list: Vec<InlineScope>,
    ids: HashMap<InlineScope, u32>,
}

impl InlineScopes {
    /// The id of `scope`, the same for the same scope.
    pub fn intern(&self, scope: InlineScope) -> u32 {
        let mut t = self.0.borrow_mut();
        if let Some(&id) = t.ids.get(&scope) {
            return id;
        }
        t.list.push(scope.clone());
        let id = t.list.len() as u32;
        t.ids.insert(scope, id);
        id
    }

    /// Scope `id`; `None` for 0, which is no scope.
    pub fn get(&self, id: u32) -> Option<InlineScope> {
        self.0.borrow().list.get((id as usize).checked_sub(1)?).cloned()
    }

    /// Every scope, by id - 1.
    pub fn list(&self) -> Vec<InlineScope> {
        self.0.borrow().list.clone()
    }
}
