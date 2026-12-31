//! Checks that the build profile keeps enough debug information for a backtrace (#4705).
//!
//! The workspace `Cargo.toml` builds with `debug = "line-tables-only"`. A panic in a test must
//! still print a backtrace that names file and line of conductor's own code; this test fails when
//! the profile drops the line tables too.

#[test]
fn backtrace_names_file_and_line_of_own_code() {
    #[rustfmt::skip]
    let (bt, line) = (std::backtrace::Backtrace::force_capture().to_string(), line!());
    // `file!()` is relative to the workspace root, the backtrace's path to the crate root.
    let (_, in_crate) = file!().split_once("src/").expect("file!() is under src/");
    let at = format!("src/{in_crate}:{line}");
    assert!(
        bt.contains(&at),
        "backtrace should name {at}; it was:\n{bt}"
    );
}
