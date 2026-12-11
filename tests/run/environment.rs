use crate::common::{handle_result, other};
use time::macros::datetime;

#[test]
#[cfg_attr(not(target_os = "linux"), ignore)]
fn musl() {
    let ran = handle_result(other::test_musl());
    if !ran {
        eprintln!("Warning: rustup and/or musl target not installed, test didn't run");
    }
}

#[test]
#[cfg(unix)]
fn unreadable_dir() {
    handle_result(other::test_unreadable_dir())
}

#[test]
fn wheel_source_date_epoch() {
    handle_result(other::check_wheel_mtimes(
        "test-crates/bin-with-python-module",
        Some("0"),
        vec![datetime!(1980-01-01 0:00)],
        "wheel_source_date_epoch",
    ))
}

#[test]
fn sdist_no_source_date_epoch() {
    handle_result(other::check_sdist_mtimes(
        "test-crates/pyo3-mixed-include-exclude",
        None,
        1153704088,
        "sdist_no_source_date_epoch",
    ))
}

#[test]
fn sdist_source_date_epoch() {
    handle_result(other::check_sdist_mtimes(
        "test-crates/pyo3-mixed-include-exclude",
        Some("1"),
        1,
        "sdist_source_date_epoch",
    ))
}
