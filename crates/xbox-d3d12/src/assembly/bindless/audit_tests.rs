use super::audit::*;

#[test]
fn a_slot_still_naming_a_destroyed_image_is_found_once() {
    let mut audit = Audit::default();
    audit.record(4, 0xAA, &[3, 7]);
    audit.record(5, 0xBB, &[3]);
    let mut found = audit.naming(0xAA);
    found.sort_unstable();
    assert_eq!(found, vec![(4, 3), (4, 7)]);
    assert!(audit.naming(0xAA).is_empty());
    assert_eq!(audit.naming(0xBB), vec![(5, 3)]);
}

#[test]
fn a_slot_given_back_or_rewritten_names_nothing_of_the_old_image() {
    let mut audit = Audit::default();
    audit.record(1, 0xAA, &[3]);
    audit.clear(1);
    assert!(audit.naming(0xAA).is_empty());
    audit.record(2, 0xAA, &[3]);
    audit.record(2, 0xCC, &[3]);
    assert!(audit.naming(0xAA).is_empty());
    assert_eq!(audit.naming(0xCC), vec![(2, 3)]);
}

#[test]
fn notes_stop_at_the_limit() {
    let mut audit = Audit::default();
    let allowed = (0..200).filter(|_| audit.may_note()).count();
    assert_eq!(allowed, 64);
}
