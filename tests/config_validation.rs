// Tests assert by panicking: unwrap/expect/panic are the idiomatic way to fail
// a test loudly, so the restriction lints that forbid them in library code do
// not apply here.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use cargo_ff::{Config, Error};

#[test]
fn run_rejects_zero_workers() {
    let mut cfg = Config::default();
    cfg.workers = Some(0);
    let err = cargo_ff::run(&cfg).expect_err("workers=0 must be rejected");
    assert!(matches!(err, Error::InvalidWorkers(0)));
}

#[test]
fn run_rejects_unknown_package_and_deduplicates_names() {
    // `-p <name>` for a package that isn't a workspace member must error rather
    // than silently format nothing. Runs `cargo metadata` on this crate, then
    // fails package selection before any rustfmt process is spawned.
    let mut cfg = Config::default();
    cfg.packages = vec![
        "definitely-not-a-real-package".to_string(),
        "definitely-not-a-real-package".to_string(),
    ];
    let err = cargo_ff::run(&cfg).expect_err("an unknown -p package must be rejected");
    match err {
        Error::UnknownPackages(pkgs) => {
            assert_eq!(pkgs, vec!["definitely-not-a-real-package".to_string()]);
        }
        other => panic!("expected UnknownPackages, got {other:?}"),
    }
}

#[test]
fn run_handles_per_target_editions_and_duplicate_check_flag() {
    let dir = std::env::temp_dir().join(format!("ff-per-target-ed-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).unwrap();

    // Package defaults to edition 2021 (`let gen = 1;` is valid in 2021, a
    // keyword error in 2024), while a `[[bin]]` target overrides to 2024
    // (`async || {}` is valid in 2024, a syntax error in 2021).
    std::fs::write(
        dir.join("Cargo.toml"),
        r#"[package]
name = "mixed-targets"
version = "0.1.0"
edition = "2021"

[[bin]]
name = "ed2024"
path = "src/ed2024.rs"
edition = "2024"
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("src/lib.rs"),
        "pub fn f() -> i32 {\n    let gen = 1;\n    gen\n}\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("src/ed2024.rs"),
        "fn main() {\n    let _ = async || {};\n}\n",
    )
    .unwrap();

    let mut cfg = Config::default();
    cfg.manifest_path = Some(dir.join("Cargo.toml"));
    cfg.check = true;
    // Also verify `--check -- --check` is deduplicated instead of failing with
    // rustfmt's "Option 'check' given more than once".
    cfg.rustfmt_args = vec!["--check".to_string()];

    let report = cargo_ff::run(&cfg).expect("mixed-edition crate must format cleanly");
    assert_eq!(report.exit_code, 0, "expected clean check report");
    assert!(report.failures.is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(feature = "cli")]
#[test]
fn cli_rejects_zero_workers() {
    use clap::Parser;

    let err = cargo_ff::cli::Cli::try_parse_from(["cargo-ff", "--ff-workers", "0"])
        .expect_err("clap must reject workers=0");
    assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
}
