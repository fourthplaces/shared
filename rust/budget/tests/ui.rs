//! The `compile_fail` half of the contract suite (C04, C14, C26, C33, C34, C40, C46, C52, C54):
//! each file under `tests/ui` is a program the contract says must not compile, and each
//! `.stderr` beside it records WHY it does not (so a typo cannot pass as a refusal). The
//! `pass` directory holds the programs the contract says must compile as written.
//!
//! Regenerate the snapshots after reading them: `TRYBUILD=overwrite cargo test -p budget --test ui`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::disallowed_methods,
    clippy::cast_possible_truncation,
    clippy::let_underscore_must_use,
    clippy::map_err_ignore,
    clippy::fn_params_excessive_bools,
    reason = "tests, examples and experiments assert and time by panicking and by the wall clock; they are not product code"
)]

#[test]
fn ui() {
    let t = trybuild::TestCases::new();
    t.compile_fail("tests/ui/*.rs");
    t.pass("tests/ui/pass/*.rs");
}

/// C34: `sqlx` is behind feature `pg`, and `fakes` is a dev-dependency feature that does not reach a
/// normal build (resolver 2).
#[test]
fn features_do_not_leak_into_a_normal_build() {
    let run = |args: &[&str]| {
        let out =
            std::process::Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
                .args(args)
                .output()
                .expect("cargo tree runs");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let no_default = run(&[
        "tree",
        "-p",
        "budget",
        "--no-default-features",
        "-e",
        "normal",
        "--prefix",
        "none",
    ]);
    assert!(
        !no_default.contains("sqlx"),
        "no sqlx without feature pg:\n{no_default}"
    );
    let normal = run(&[
        "tree", "-p", "budget", "-e", "normal", "-f", "{p} {f}", "--prefix", "none",
    ]);
    let own = normal
        .lines()
        .find(|l| l.starts_with("budget "))
        .expect("the crate itself is listed");
    assert!(
        !own.contains("fakes") && !own.contains("contract-suite"),
        "dev features leaked into a normal build: {own}"
    );
}

fn cargo() -> std::process::Command {
    std::process::Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
}

/// The workspace's own target directory (it honours `CARGO_TARGET_DIR` and a configured
/// `build.target-dir`), so the nested builds below share the dependencies the outer build made
/// instead of compiling them again inside the crate directory.
fn workspace_target_dir() -> std::path::PathBuf {
    let out = cargo()
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .output()
        .expect("cargo metadata runs");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json = String::from_utf8(out.stdout).unwrap();
    let key = "\"target_directory\":\"";
    let from = json.find(key).expect("metadata names the target directory") + key.len();
    let len = json[from..].find('"').expect("the value ends");
    std::path::PathBuf::from(&json[from..from + len])
}

/// The feature switches the contract advertises each build clean under the workspace lints (they
/// turn dead code into an error, so a configuration nobody builds rots into a wall of them). The
/// empty set is the ORGAN build (contract section 1): it must compile with the same `Spend` and
/// the same types, and compile no sqlx.
#[test]
fn every_feature_switch_builds() {
    let target = workspace_target_dir().join("budget-feature-matrix");
    let check = |features: &str| {
        let mut c = cargo();
        c.args(["check", "-p", "budget", "--lib", "--no-default-features"])
            .args(["--message-format", "json"])
            .arg("--target-dir")
            .arg(&target);
        if !features.is_empty() {
            c.args(["--features", features]);
        }
        let out = c.output().expect("cargo check runs");
        assert!(
            out.status.success(),
            "features [{features}]: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let organ = check("");
    assert!(
        !organ.contains("sqlx"),
        "the organ build (no features) compiled sqlx"
    );
    for features in ["pg", "fakes", "pg,fakes", "contract-suite"] {
        check(features);
    }
}
