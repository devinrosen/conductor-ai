//! Test-only helpers that prevent the unit-test suite from touching the
//! developer's real `~/.conductor` directory.
//!
//! `conductor_core::config::conductor_dir()` resolves the global data dir
//! once via `OnceLock`, honoring `CONDUCTOR_HOME` if it's set when the
//! lookup happens. Several `App` handler tests (settings → runtimes,
//! workflow exec config, etc.) construct in-memory fixtures that, when
//! exercised, eventually call `save_config` or read paths derived from
//! `conductor_dir()`. Without isolation those writes land in the
//! developer's real `~/.conductor/config.toml`.
//!
//! `conductor_core::isolate_test_home!` in `main.rs` sets `CONDUCTOR_HOME`
//! to a temp folder before any test runs and removes the folder at exit.
//! Every `make_app`-style test helper calls [`isolate_conductor_home`] to
//! check that before it constructs `Config::default()`.

/// Panics unless `CONDUCTOR_HOME` is set for this test process. It makes no
/// folder of its own, because nothing would remove it (#4357).
pub(crate) fn isolate_conductor_home() {
    assert!(
        std::env::var_os("CONDUCTOR_HOME").is_some_and(|home| !home.is_empty()),
        "CONDUCTOR_HOME is not set: isolate_test_home! did not run"
    );
}
