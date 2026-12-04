//! `compose::parse_log`, the one reader of `git log -z --name-only` in
//! `compose::LOG_FORMAT` (#503, from #499's review): the client's outgoing
//! walks and the remote's check of what a tracker's history touches read
//! through it, so neither can drift from the other.

use newgit_core::compose::{self, Logged};

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

#[test]
fn commits_with_their_parents_and_paths() {
    let output = format!("\0\0{A} {B}\0\nsrc/a\0b c\0\0\0{B} \0\n.env\0");
    let commits = compose::parse_log(&output).expect("read");
    assert_eq!(
        commits,
        vec![
            Logged {
                id: A,
                parents: vec![B],
                paths: vec!["src/a", "b c"]
            },
            Logged {
                id: B,
                parents: vec![],
                paths: vec![".env"]
            },
        ]
    );
}

#[test]
fn a_path_that_looks_like_a_header_is_a_path() {
    // `\x01<a> <b>` read as a header under the old format; so does a name
    // that is a pair of ids, or one with the old marker anywhere in it.
    let output = format!("\0\0{A} {B}\0\n\u{1}{A} {B}\0{A} {B}\0x\u{1}y\0");
    let commits = compose::parse_log(&output).expect("read");
    assert_eq!(commits.len(), 1);
    assert_eq!(
        commits[0].paths,
        vec![
            format!("\u{1}{A} {B}"),
            format!("{A} {B}"),
            "x\u{1}y".to_owned()
        ]
    );
}

#[test]
fn output_it_does_not_recognise_is_an_error() {
    for output in [
        format!("\u{1}{A} {B}\0.env"),
        format!("\0\0short {B}\0.env"),
        format!("\0\0{A} {B}x\0.env"),
        ".env\0".to_owned(),
        format!("\0\0{A} {B}\0.env\0\0stray"),
    ] {
        assert!(compose::parse_log(&output).is_err(), "{output:?}");
    }
}
