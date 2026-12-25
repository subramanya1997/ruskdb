//! Variables of a function, and the slots they live in.

use crate::types::Ty;

#[derive(Debug, Clone, Copy)]
pub(super) struct Local {
    pub slot: u32,
    pub ty: Ty,
    /// What a lambda captured, or an API hands in, cannot be assigned to.
    pub writable: bool,
}

/// A function or lambda while it is compiled.
pub(super) struct Frame {
    scopes: Vec<Vec<(String, Local)>>,
    next: u32,
    /// The most slots in use at any time.
    pub slots: u32,
    pub returns: Ty,
    /// The script itself has the variables of its context, functions do not.
    pub sees_context: bool,
    /// Used for the messages about returning.
    pub is_main: bool,
}

impl Frame {
    pub fn new(returns: Ty, sees_context: bool, is_main: bool) -> Frame {
        Frame { scopes: vec![Vec::new()], next: 0, slots: 0, returns, sees_context, is_main }
    }

    pub fn find(&self, name: &str) -> Option<Local> {
        self.scopes.iter().rev().flatten().find(|(n, _)| n == name).map(|(_, local)| *local)
    }

    pub fn declare(&mut self, name: &str, ty: Ty, writable: bool) -> u32 {
        let slot = self.temporary();
        if let Some(scope) = self.scopes.last_mut() {
            scope.push((name.to_string(), Local { slot, ty, writable }));
        }
        slot
    }

    /// Forbids assignments to the variable declared last.
    pub fn freeze(&mut self) {
        if let Some((_, local)) = self.scopes.last_mut().and_then(|scope| scope.last_mut()) {
            local.writable = false;
        }
    }

    /// A slot without a name.
    pub fn temporary(&mut self) -> u32 {
        let slot = self.next;
        self.next += 1;
        self.slots = self.slots.max(self.next);
        slot
    }

    /// Enters a scope and returns what `leave` needs to undo it.
    pub fn enter(&mut self) -> u32 {
        self.scopes.push(Vec::new());
        self.next
    }

    pub fn leave(&mut self, next: u32) {
        self.scopes.pop();
        self.next = next;
    }
}
