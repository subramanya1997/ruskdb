//! Freeing what a script leaves behind.
//!
//! Values are reference counted. A script can tie them into circles, for
//! example by adding a list to itself, and those are never freed by counting.
//! Every list and map that has taken in a value which may refer to others is
//! therefore remembered. Between runs, those no longer reachable from what the
//! environment keeps are emptied, which breaks the circles.
//!
//! What a run leaves in its environment belongs to that environment, and is
//! looked at once more when that is dropped. Only what the scripts of a
//! scripted metric keep belongs to all of them. As that may be a lot, it is not
//! looked through after every run.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::{Rc, Weak};

use crate::map::Map;
use crate::value::{List, Value};

enum Container {
    List(Weak<List>),
    Map(Weak<Map>),
}

struct Tracked {
    owner: u32,
    container: Container,
}

thread_local! {
    static TRACKED: RefCell<Vec<Tracked>> = const { RefCell::new(Vec::new()) };
    static GRAVE: RefCell<Vec<Value>> = const { RefCell::new(Vec::new()) };
    static BURYING: Cell<bool> = const { Cell::new(false) };
    /// Whom containers made now belong to.
    static OWNER: Cell<u32> = const { Cell::new(0) };
    static OWNERS: Cell<u32> = const { Cell::new(0) };
    static STATES: RefCell<Vec<(u32, Value)>> = const { RefCell::new(Vec::new()) };
}

/// A number no other owner on this thread has.
pub(crate) fn new_owner() -> u32 {
    OWNERS.set(OWNERS.get().wrapping_add(1));
    OWNERS.get()
}

/// While this lives, new containers belong to an owner.
pub(crate) struct Owned(u32);

pub(crate) fn own(owner: u32) -> Owned {
    Owned(OWNER.replace(owner))
}

impl Drop for Owned {
    fn drop(&mut self) {
        OWNER.set(self.0);
    }
}

/// Remembers a value that outlives the environment it was made in.
pub(crate) fn keep(owner: u32, value: Value) {
    STATES.with_borrow_mut(|states| {
        states.retain(|(o, _)| *o != owner);
        states.push((owner, value));
    });
}

/// Lets go of everything an owner had, except what a kept value refers to.
pub(crate) fn disown(owner: u32) {
    let old = STATES.with_borrow_mut(|states| {
        let at = states.iter().position(|(o, _)| *o == owner);
        at.map(|at| states.swap_remove(at))
    });
    drop(old);
    let suspects = take_from(owner);
    let states = STATES.with_borrow(|states| states.clone());
    let heir = states.first().map_or(0, |(owner, _)| *owner);
    let roots: Vec<&Value> = states.iter().map(|(_, value)| value).collect();
    sweep(suspects, &roots, heir);
}

fn take_from(owner: u32) -> Vec<Tracked> {
    TRACKED.with_borrow_mut(|all| {
        let (own, others) = std::mem::take(all).into_iter().partition(|t| t.owner == owner);
        *all = others;
        own
    })
}

/// Lets go of what an owner has and no kept value refers to. Returns how many
/// containers are left.
pub(crate) fn tidy(owner: u32) -> usize {
    let own = take_from(owner);
    let others = tracked();
    let states = STATES.with_borrow(|states| states.clone());
    let roots: Vec<&Value> = states.iter().map(|(_, value)| value).collect();
    sweep(own, &roots, owner);
    tracked() - others
}

pub(crate) fn track_list(list: &Rc<List>) {
    if !list.tracked.replace(true) {
        TRACKED.with_borrow_mut(|all| all.push(tracked_as(Container::List(Rc::downgrade(list)))));
    }
}

pub(crate) fn track_map(map: &Rc<Map>) {
    if !map.tracked.replace(true) {
        TRACKED.with_borrow_mut(|all| all.push(tracked_as(Container::Map(Rc::downgrade(map)))));
    }
}

fn tracked_as(container: Container) -> Tracked {
    Tracked { owner: OWNER.get(), container }
}

pub(crate) fn tracked() -> usize {
    TRACKED.with_borrow(Vec::len)
}

/// Drops values one after the other instead of one inside the other: a list
/// of lists a million deep would overflow the stack.
pub(crate) fn bury(values: impl Iterator<Item = Value>) {
    let queued = GRAVE.try_with(|grave| {
        let mut grave = grave.borrow_mut();
        grave.extend(values.filter(Value::may_refer));
        !grave.is_empty()
    });
    // At the end of a thread its queue is gone, and with it any deep value.
    if queued != Ok(true) || BURYING.replace(true) {
        return;
    }
    while let Some(next) = GRAVE.with_borrow_mut(Vec::pop) {
        drop(next);
    }
    BURYING.set(false);
}

/// Empties remembered containers from `since` on that cannot be reached from
/// `roots`. Values held anywhere else at this moment must be among the roots.
pub(crate) fn collect(since: usize, roots: &[&Value]) {
    let suspects = TRACKED.with_borrow_mut(|all| all.split_off(since.min(all.len())));
    sweep(suspects, roots, OWNER.get());
}

/// Whatever can still be reached goes to `heir`.
fn sweep(suspects: Vec<Tracked>, roots: &[&Value], heir: u32) {
    if suspects.is_empty() {
        return;
    }
    let mut reached = HashSet::new();
    let mut open: Vec<Value> = roots.iter().map(|v| (*v).clone()).collect();
    while let Some(value) = open.pop() {
        match &value {
            Value::List(list) if reached.insert(Rc::as_ptr(list) as usize) => {
                list.refers(&mut |v| open.push(v.clone()));
            }
            Value::Map(map) if reached.insert(Rc::as_ptr(map) as usize) => {
                map.each(|k, v| open.extend([k, v].into_iter().filter(|v| v.may_refer()).cloned()));
            }
            Value::Obj(object) if reached.insert(Rc::as_ptr(object) as usize) => {
                object.refers(&mut |v| open.extend(v.may_refer().then(|| v.clone())));
            }
            _ => {}
        }
    }
    let mut kept = Vec::new();
    let mut garbage = Vec::new();
    for suspect in suspects {
        match &suspect.container {
            Container::List(list) => match list.upgrade() {
                Some(list) if reached.contains(&(Rc::as_ptr(&list) as usize)) => kept.push(suspect),
                Some(list) => garbage.extend(list.take()),
                None => {}
            },
            Container::Map(map) => match map.upgrade() {
                Some(map) if reached.contains(&(Rc::as_ptr(&map) as usize)) => kept.push(suspect),
                Some(map) => garbage.extend(map.take()),
                None => {}
            },
        }
    }
    kept.iter_mut().for_each(|t| t.owner = heir);
    TRACKED.with_borrow_mut(|all| all.extend(kept));
    bury(garbage.into_iter());
}
