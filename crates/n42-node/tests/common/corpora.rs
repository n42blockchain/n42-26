//! The vector corpora that are not committed: each is named by a variable.

use std::path::PathBuf;

/// The directory `env` names. Unset, the test is passed over, but with
/// `N42_REQUIRE_CORPORA=1` (set where the corpora must run) that is a
/// failure.
pub fn directory(env: &str) -> Option<PathBuf> {
    let directory = std::env::var_os(env).map(PathBuf::from);
    if directory.is_none() {
        assert!(
            std::env::var_os("N42_REQUIRE_CORPORA").is_none_or(|value| value != "1"),
            "N42_REQUIRE_CORPORA=1, but {env} is unset: the corpus did not run"
        );
        eprintln!("{env} is unset: its corpus is not run");
    }
    directory
}
