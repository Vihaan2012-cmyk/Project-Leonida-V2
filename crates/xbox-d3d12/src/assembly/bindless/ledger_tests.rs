use super::ledger::*;
use crate::descriptor::fasthash::FastSet;

fn bindings(ids: &[u32]) -> Bindings {
    let mut b = Bindings::default();
    for &id in ids {
        b.push(id);
    }
    b
}

fn set(ids: &[u32]) -> FastSet<u32> {
    ids.iter().copied().collect()
}

#[test]
fn slots_are_found_by_the_resource_that_owns_them() {
    let mut ledger = Ledger::default();
    ledger.write(1, 10, bindings(&[3]));
    ledger.write(2, 10, bindings(&[3]));
    ledger.write(3, 11, bindings(&[3]));
    let mut slots = ledger.slots_of(&set(&[10]));
    slots.sort_unstable();
    assert_eq!(slots, vec![1, 2]);
    assert_eq!(ledger.slots_of(&set(&[10, 11])).len(), 3);
    assert!(ledger.slots_of(&set(&[12])).is_empty());
    assert_eq!(ledger.owners_of(&[1, 3, 9]), vec![10, 11]);
}

#[test]
fn a_slot_written_for_another_resource_leaves_the_first() {
    let mut ledger = Ledger::default();
    ledger.write(1, 10, bindings(&[3]));
    ledger.write(1, 11, bindings(&[3]));
    assert!(ledger.slots_of(&set(&[10])).is_empty());
    assert_eq!(ledger.slots_of(&set(&[11])), vec![1]);
    assert_eq!(ledger.owner(1), Some(11));
}

#[test]
fn only_bindings_no_longer_written_are_given_back() {
    let mut ledger = Ledger::default();
    assert_eq!(ledger.write(1, 10, bindings(&[3, 4, 5])), bindings(&[]));
    assert_eq!(ledger.write(1, 10, bindings(&[3, 6])), bindings(&[4, 5]));
    assert_eq!(ledger.clear(1), bindings(&[3, 6]));
    assert_eq!(ledger.clear(1), bindings(&[]));
    assert_eq!(ledger.owner(1), None);
    assert!(ledger.slots_of(&set(&[10])).is_empty());
}

#[test]
fn a_binding_pushed_twice_counts_once() {
    let b = bindings(&[3, 3, 4]);
    assert_eq!(b.as_slice(), &[3, 4]);
}
