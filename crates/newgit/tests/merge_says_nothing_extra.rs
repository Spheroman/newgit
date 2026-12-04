//! A merge that landed below root says nothing about where, whatever the
//! remote reports as its anchor (#496). "The trackers above it roll up to
//! it" described the Worker's anchoring; on `newgit serve` a landing is one
//! transaction and nothing rolls up later.
//!
//! New tests live in their own file per AGENTS.md's "Working in parallel".

#![allow(dead_code)]

include!("support/fake_remote.rs");

fn merge_once(fixture: &Fixture, work: &str) -> String {
    std::fs::write(fixture.store.join("change.txt"), work).expect("write");
    git(&fixture.store, &["add", "-A"]);
    git(&fixture.store, &["commit", "-q", "-m", "work"]);
    fixture.ok(&fixture.store, &["merge", "main"])
}

#[test]
fn a_merge_landed_below_root_does_not_say_trackers_roll_up() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    fixture.remote.state.lock().expect("state").anchor = Some("t3code__repos".to_owned());
    let merged = merge_once(&fixture, "one\n");
    assert!(merged.contains("Merged `"), "{merged}");
    assert!(!merged.contains("roll up"), "{merged}");
    assert!(!merged.contains("landed at"), "{merged}");
}

#[test]
fn a_merge_at_root_or_from_a_remote_without_anchors_says_the_same() {
    let (_guard, temp) = tempdir();
    let fixture = setup(&temp);
    fixture.remote.state.lock().expect("state").anchor = Some("root".to_owned());
    let at_root = merge_once(&fixture, "one\n");
    fixture.remote.state.lock().expect("state").anchor = None;
    let none = merge_once(&fixture, "two\n");
    for merged in [&at_root, &none] {
        assert!(!merged.contains("roll up"), "{merged}");
        assert!(!merged.contains("landed at"), "{merged}");
    }
}
