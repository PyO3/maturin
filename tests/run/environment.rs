use crate::common::{handle_result, other};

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
