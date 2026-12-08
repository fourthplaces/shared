//! What must not compile (the same layout as `supervisor/tests/ui.rs`): a prompt's own give-up (`Prompt::give_up_after`) is refused where the
//! prompt is built when it has no seconds or no record behind it, and a page-reading prompt (`Prompt<Picture, O>::new`) is refused when a model on its
//! list cannot see a file. `pass_*` files must compile as written. The first line of a wall is the
//! reason in words, and `every_wall_names_its_reason` checks the compiler's own message says it.
//!
//! Regenerate the snapshots after reading them: `TRYBUILD=overwrite cargo test -p ai-client --test ui`.
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests assert by panicking")]

use std::path::Path;

#[test]
fn ui() {
    let t = trybuild::TestCases::new();
    t.compile_fail("tests/ui/waiting_*.rs");
    t.compile_fail("tests/ui/blind_*.rs");
    t.pass("tests/ui/pass_*.rs");
}

#[test]
fn every_wall_names_its_reason() {
    let dir = Path::new("tests/ui");
    let mut walls = 0;
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let is_wall = path.extension().is_some_and(|e| e == "rs") && path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("waiting_") || n.starts_with("blind_"));
        if !is_wall {
            continue;
        }
        walls += 1;
        let source = std::fs::read_to_string(&path).unwrap();
        let want = source.lines().next().and_then(|l| l.strip_prefix("//! expect: ")).unwrap_or_else(|| panic!("{}: the first line must be `//! expect: <the reason>`", path.display()));
        let stderr = std::fs::read_to_string(path.with_extension("stderr")).unwrap_or_else(|e| panic!("{}: no snapshot ({e})", path.display()));
        assert!(stderr.contains(want), "{} is refused, but not for the reason it names ({want:?}):\n{stderr}", path.display());
    }
    assert_eq!(walls, 3, "a wall went missing: two for GiveUp::measured, one for Prompt<Picture, O>::new");
}
