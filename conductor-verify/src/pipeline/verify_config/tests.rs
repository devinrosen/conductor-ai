//! The parser cases `test-verify-config.sh` covered before #3705, one by one, plus document
//! order, shell quoting and the downstream repos' configs.

use super::*;

const F: &str = ".conductor/verify.toml";

fn ok(text: &str) -> VerifyConfig {
    parse_verify_config(text, F).unwrap_or_else(|e| panic!("unexpected error: {e}"))
}

fn err(text: &str) -> VerifyConfigError {
    match parse_verify_config(text, F) {
        Ok(cfg) => panic!("expected an error, got {cfg:?}"),
        Err(e) => e,
    }
}

/// The error is at `line` (`None`: a whole-file rule) and its message contains `needle`.
#[track_caller]
fn rejects(text: &str, line: Option<usize>, needle: &str) {
    let e = err(text);
    assert_eq!(e.line, line, "line of: {e}");
    assert!(e.message.contains(needle), "expected [{needle}] in: {e}");
    assert_eq!(e.file, F);
}

/// A TOML syntax error: the `toml` crate's message, at a line of the file.
#[track_caller]
fn rejects_syntax(text: &str, line: usize) {
    let e = err(text);
    assert_eq!(e.line, Some(line), "line of: {e}");
    assert!(!e.message.is_empty());
    assert!(!e.message.contains('\n'), "one line: {e}");
}

/// A TOML syntax error somewhere from line `from` on (where the parser notices it).
#[track_caller]
fn rejects_syntax_from(text: &str, from: usize) {
    let e = err(text);
    let line = e.line.unwrap_or_else(|| panic!("no line: {e}"));
    assert!(line >= from, "line {line} before {from}: {e}");
}

fn v(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn kl(key: &str, values: &[&str]) -> KeyList {
    KeyList {
        key: key.to_string(),
        values: v(values),
    }
}

const FULL: &str = r#"# comment
conductor = "cargo run -q --bin conductor --"   # trailing comment
crates = ["alpha", "beta"]
templates = "tpl/"

[prebuild]
command = "cd web && bun run build"
creates = "web/dist"
requires_tool = "bun"
crates = ["beta"]

[features]
alpha = ["f1", "f2"]
"beta" = ["g"]

[smoke_inputs]
analyze-ux = ["repo=x", 'note=a b']
"#;

#[test]
fn the_full_example_parses_into_every_value() {
    let c = ok(FULL);
    assert_eq!(c.config_file, F);
    assert_eq!(
        c.conductor,
        v(&["cargo", "run", "-q", "--bin", "conductor", "--"])
    );
    assert_eq!(c.crates, Some(v(&["alpha", "beta"])));
    assert_eq!(c.templates, "tpl");
    assert_eq!(
        c.prebuild,
        PrebuildSettings {
            command: "cd web && bun run build".into(),
            creates: "web/dist".into(),
            requires_tool: "bun".into(),
            crates: v(&["beta"]),
        }
    );
    assert_eq!(
        c.features,
        vec![kl("alpha", &["f1", "f2"]), kl("beta", &["g"])]
    );
    assert_eq!(
        c.smoke_inputs,
        vec![kl("analyze-ux", &["repo=x", "note=a b"])]
    );
    assert!(c.commands.is_none());
}

#[test]
fn no_file_and_an_empty_file_are_the_defaults() {
    let missing = load_verify_config(Path::new("/nonexistent/verify.toml"), F).unwrap();
    assert_eq!(missing, VerifyConfig::default());
    assert_eq!(missing.config_file, "");
    assert_eq!(missing.conductor, v(&["conductor"]));
    assert_eq!(missing.review.detect_diff, "scope");
    assert_eq!(missing.review.code, "listed");

    let empty = ok("");
    assert_eq!(
        empty,
        VerifyConfig {
            config_file: F.to_string(),
            ..VerifyConfig::default()
        }
    );
    assert_eq!(ok("# only a comment\n\n").conductor, v(&["conductor"]));
}

#[test]
fn load_reads_the_file_and_names_it_as_given() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("verify.toml");
    std::fs::write(&path, "templates = \"tpl\"\n").unwrap();
    let c = load_verify_config(&path, "custom.toml").unwrap();
    assert_eq!(c.config_file, "custom.toml");
    assert_eq!(c.templates, "tpl");

    std::fs::write(&path, "templates = tpl\n").unwrap();
    let e = load_verify_config(&path, "custom.toml").unwrap_err();
    assert!(e.to_string().starts_with("custom.toml:1: "), "{e}");
}

#[test]
fn crates_keep_their_order() {
    assert_eq!(
        ok(r#"crates = ["beta", "alpha"]"#).crates,
        Some(v(&["beta", "alpha"]))
    );
}

// --- multi-line arrays (#3670) ----------------------------------------------------------

#[test]
fn a_multi_line_array_one_element_per_line_no_trailing_comma() {
    let c = ok("crates = [\n  \"beta\",\n  \"alpha\"\n]\n");
    assert_eq!(c.crates, Some(v(&["beta", "alpha"])));
}

#[test]
fn a_multi_line_array_with_trailing_comma_comments_and_blank_lines() {
    let c = ok(r#"[features]
alpha = [   # comment after the bracket
  # a comment line
  "f1",   # comment after an element

  "f2", "f3",
]
beta = ["g"]
"#);
    assert_eq!(
        c.features,
        vec![kl("alpha", &["f1", "f2", "f3"]), kl("beta", &["g"])]
    );
}

#[test]
fn a_multi_line_array_in_the_commands_lint_shape_of_conductor_mobile_ios_289() {
    let c = ok(r#"[commands]
lint = [
  "swift package plugin --allow-writing-to-package-directory swiftformat . --lint",
  "swift package plugin --allow-writing-to-package-directory swiftlint lint || true",
]
fix = ["swiftformat ."]
"#);
    let cmds = c.commands.unwrap();
    assert_eq!(
        cmds.lint,
        v(&[
            "swift package plugin --allow-writing-to-package-directory swiftformat . --lint",
            "swift package plugin --allow-writing-to-package-directory swiftlint lint || true",
        ])
    );
    assert_eq!(cmds.fix, v(&["swiftformat ."]));
}

#[test]
fn a_multi_line_array_with_elements_on_the_opening_line_and_a_leading_comma() {
    let c = ok("crates = [\"alpha\",\n  \"beta\"\n  , \"root\"]\n");
    assert_eq!(c.crates, Some(v(&["alpha", "beta", "root"])));
}

#[test]
fn a_multi_line_empty_array_sets_the_key_and_later_keys_are_read() {
    let c = ok(r#"[review]
code_names = [
]
code_extensions = [
  "swift",
]
detect_diff = "full"

[smoke_inputs]
x = ["k=v"]
"#);
    assert_eq!(c.review.code_names, Some(vec![]));
    assert_eq!(c.review.code_extensions, Some(v(&["swift"])));
    assert_eq!(c.review.detect_diff, "full");
    assert_eq!(c.smoke_inputs, vec![kl("x", &["k=v"])]);
}

#[test]
fn crlf_line_endings_parse() {
    let c = ok("crates = [\r\n  \"alpha\",\r\n  \"beta\",\r\n]\r\ntemplates = \"tpl\"\r\n");
    assert_eq!(c.crates, Some(v(&["alpha", "beta"])));
    assert_eq!(c.templates, "tpl");

    let c = ok("[features]\r\n\"a-b\" = [\"x\"]\r\n");
    assert_eq!(c.features, vec![kl("a-b", &["x"])]);
}

#[test]
fn crlf_errors_name_the_right_line() {
    rejects(
        "templates = \"tpl\"\r\n[smoke_inputs]\r\nx = [\"novalue\"]\r\n",
        Some(3),
        "smoke_inputs entries must be k=v",
    );
}

// --- rejections: each names the file and line ---------------------------------------------

#[test]
fn rejects_an_unknown_key() {
    rejects(
        "crates = [\"a\"]\nverbose = \"yes\"",
        Some(2),
        "unknown key `verbose`",
    );
}

#[test]
fn rejects_an_unknown_table() {
    rejects("[verify]\nx = \"y\"", Some(1), "unknown table [verify]");
}

#[test]
fn rejects_an_unknown_key_in_a_table() {
    rejects(
        "[prebuild]\ncmd = \"x\"",
        Some(2),
        "unknown key `cmd` in [prebuild]",
    );
}

#[test]
fn rejects_an_unclosed_multi_line_array() {
    rejects_syntax_from("templates = \"tpl\"\ncrates = [\n  \"a\",\n  \"b\",", 2);
}

#[test]
fn rejects_an_unclosed_array_followed_by_a_table() {
    rejects_syntax_from("crates = [\n  \"a\",\n[prebuild]\ncommand = \"x\"", 2);
}

#[test]
fn rejects_a_missing_comma_between_lines() {
    rejects_syntax_from("crates = [\n  \"a\"\n  \"b\"\n]", 2);
}

#[test]
fn rejects_a_nested_array_on_a_continuation_line() {
    rejects(
        "crates = [\n  [\"a\"],\n]",
        Some(2),
        "nested arrays are not supported",
    );
}

#[test]
fn rejects_an_inline_table_on_a_continuation_line() {
    rejects(
        "crates = [\n  { a = \"b\" },\n]",
        Some(2),
        "inline tables are not supported",
    );
}

#[test]
fn rejects_an_unquoted_element_on_a_continuation_line() {
    rejects_syntax("crates = [\n  a,\n]", 2);
}

#[test]
fn rejects_a_number_element() {
    rejects(
        "crates = [\n  \"a\",\n  1,\n]",
        Some(3),
        "array elements must be quoted strings",
    );
}

#[test]
fn rejects_a_double_comma_across_lines() {
    rejects_syntax_from("crates = [\n  \"a\",\n  ,\n]", 2);
}

#[test]
fn rejects_a_leading_or_double_comma() {
    rejects_syntax("crates = [, \"a\"]", 1);
    rejects_syntax("crates = [\"a\",, \"b\"]", 1);
}

#[test]
fn rejects_text_after_a_multi_line_array() {
    rejects_syntax("crates = [\n  \"a\",\n] extra", 3);
}

#[test]
fn rejects_a_multi_line_array_for_a_string_key() {
    rejects(
        "templates = [\n  \"a\",\n]",
        Some(1),
        "`templates` must be a string",
    );
}

#[test]
fn rejects_an_unterminated_string_in_a_multi_line_array() {
    rejects_syntax("crates = [\n  \"a,\n]", 2);
}

#[test]
fn rejects_a_bad_smoke_input_inside_a_multi_line_array() {
    rejects(
        "[smoke_inputs]\nx = [\n  \"k=v\",\n  \"novalue\",\n]",
        Some(4),
        "smoke_inputs entries must be k=v, got `novalue`",
    );
}

#[test]
fn rejects_an_unquoted_value() {
    rejects_syntax("templates = tpl", 1);
}

#[test]
fn rejects_an_inline_table_value() {
    rejects(
        "crates = { a = 1 }",
        Some(1),
        "`crates` must be an array of strings",
    );
}

#[test]
fn rejects_an_array_where_a_string_belongs_and_the_reverse() {
    rejects(
        "templates = [\"a\"]",
        Some(1),
        "`templates` must be a string",
    );
    rejects("crates = \"a\"", Some(1), "`crates` must be an array");
}

#[test]
fn rejects_an_unquoted_array_element() {
    rejects_syntax("crates = [a, b]", 1);
}

#[test]
fn rejects_text_after_a_value() {
    rejects_syntax("templates = \"a\" extra", 1);
    rejects_syntax("crates = [\"a\"] extra", 1);
}

#[test]
fn rejects_an_unterminated_string() {
    rejects_syntax("templates = \"abc", 1);
}

#[test]
fn rejects_a_newline_or_tab_in_a_value() {
    rejects(
        "templates = \"a\\nb\"",
        Some(1),
        "a value contains a tab or control character",
    );
    rejects(
        "crates = [\"a\",\n  \"b\\tc\"]",
        Some(2),
        "a value contains a tab or control character",
    );
    rejects(
        "[features]\n\"a\\tb\" = [\"x\"]",
        Some(2),
        "a value contains a tab or control character",
    );
    rejects(
        "templates = \"\"\"\nmulti\nline\"\"\"",
        Some(1),
        "a value contains a tab or control character",
    );
}

#[test]
fn rejects_a_duplicate_key_at_its_second_line() {
    rejects_syntax("templates = \"a\"\ntemplates = \"b\"", 2);
    rejects_syntax("clippy_args = [\"-q\"]\nclippy_args = [\"-q\"]", 2);
}

#[test]
fn rejects_a_duplicate_table() {
    rejects_syntax("[features]\n[features]", 2);
    rejects_syntax("[path_crates]\n\"a/\" = [\"alpha\"]\n[path_crates]", 3);
    rejects_syntax("[review]\n[review]", 2);
    rejects_syntax("[commands]\n[commands]", 2);
}

#[test]
fn a_dotted_key_is_the_table_it_names() {
    // Real TOML: `prebuild.command` is [prebuild]'s `command`, so the table rules apply.
    rejects(
        "prebuild.command = \"x\"",
        None,
        "[prebuild] needs both command and creates",
    );
    let c = ok("prebuild.command = \"x\"\nprebuild.creates = \"out\"");
    assert_eq!(c.prebuild.command, "x");
    assert_eq!(c.prebuild.creates, "out");
}

#[test]
fn rejects_an_array_of_tables() {
    rejects(
        "[[prebuild]]",
        Some(1),
        "`prebuild` must be a [prebuild] table",
    );
}

#[test]
fn rejects_a_table_name_given_a_value() {
    rejects(
        "commands = [\"make\"]",
        Some(1),
        "`commands` must be a [commands] table",
    );
}

#[test]
fn rejects_a_missing_equals() {
    rejects_syntax("crates [\"a\"]", 1);
}

#[test]
fn rejects_a_smoke_input_without_equals() {
    rejects(
        "[smoke_inputs]\nx = [\"novalue\"]",
        Some(2),
        "smoke_inputs entries must be k=v",
    );
    rejects(
        "[smoke_inputs]\nx = [\"=v\"]",
        Some(2),
        "smoke_inputs entries must be k=v",
    );
}

#[test]
fn rejects_a_bad_feature_name() {
    rejects(
        "[features]\na = [\"x y\"]",
        Some(2),
        "feature names may use letters, digits and _ / : . - only, got `x y`",
    );
    assert_eq!(
        ok("[features]\na = [\"dep:x\", \"b/c\", \"d.e-f_g\"]").features,
        vec![kl("a", &["dep:x", "b/c", "d.e-f_g"])]
    );
}

#[test]
fn a_feature_value_must_be_an_array() {
    rejects(
        "[features]\na = \"x\"",
        Some(2),
        "`a` must be an array of strings",
    );
}

#[test]
fn rejects_an_empty_conductor_command() {
    rejects("conductor = \"\"", None, "conductor must not be empty");
    rejects("conductor = \"   \"", None, "conductor must not be empty");
}

#[test]
fn the_conductor_command_is_word_split() {
    assert_eq!(
        ok("conductor = \"  my-conductor   --flag \"").conductor,
        v(&["my-conductor", "--flag"])
    );
    assert_eq!(
        ok("conductor = 'stubconductor'").conductor,
        v(&["stubconductor"])
    );
}

#[test]
fn clippy_args_rules() {
    rejects(
        "clippy_args = [\"--all-features\", \"--\"]",
        Some(1),
        "clippy_args takes cargo flags; lint flags after `--` are not supported",
    );
    rejects(
        "clippy_args = \"--all-features\"",
        Some(1),
        "`clippy_args` must be an array",
    );
    assert!(ok("").clippy_args.is_empty());
    assert!(ok("clippy_args = []").clippy_args.is_empty());
    assert_eq!(
        ok("clippy_args = [\"--features\", \"a b\", \"--all-features\"]").clippy_args,
        v(&["--features", "a b", "--all-features"])
    );
}

#[test]
fn rejects_a_prebuild_without_creates_or_command() {
    rejects(
        "[prebuild]\ncommand = \"make\"",
        None,
        "[prebuild] needs both command and creates",
    );
    rejects(
        "[prebuild]\ncreates = \"out\"",
        None,
        "[prebuild] needs both command and creates",
    );
    rejects(
        "[prebuild]\ncrates = []",
        None,
        "[prebuild] needs both command and creates",
    );
    rejects(
        "[prebuild]\ncommand = \"\"\ncreates = \"out\"",
        None,
        "[prebuild] needs both command and creates",
    );
    // An empty table sets nothing.
    assert_eq!(ok("[prebuild]").prebuild, PrebuildSettings::default());
}

#[test]
fn an_empty_crates_array_checks_no_crates() {
    assert_eq!(ok("crates = []").crates, Some(vec![]));
    assert_eq!(ok("").crates, None);
}

// --- [path_crates] (#3607) ----------------------------------------------------------------

const PC: &str = r#"[path_crates]
".conductor/" = ["alpha", "beta"]
"docs"        = ["beta"]
"Makefile"    = ["alpha"]
"#;

#[test]
fn path_crates_parse_in_order_with_the_trailing_slash_stripped() {
    assert_eq!(
        ok(PC).path_crates,
        vec![
            kl(".conductor", &["alpha", "beta"]),
            kl("docs", &["beta"]),
            kl("Makefile", &["alpha"]),
        ]
    );
}

#[test]
fn path_crates_an_empty_array_maps_nothing() {
    let c = ok("[path_crates]\n\"docs/\" = []");
    assert_eq!(c.path_crates, vec![kl("docs", &[])]);
    assert!(c.to_shell().contains("\nVC_PATH_CRATES=''\n"));
}

#[test]
fn path_crates_membership_is_not_checked_without_crates() {
    // vc_resolve_crates checks it against cargo metadata.
    assert_eq!(
        ok("[path_crates]\n\"docs/\" = [\"nope\"]").path_crates,
        vec![kl("docs", &["nope"])]
    );
}

#[test]
fn path_crates_a_crate_that_crates_leaves_out_is_an_error_at_its_line() {
    rejects(
        "crates = [\"alpha\"]\n\n[path_crates]\n\"docs/\" = [\n  \"alpha\",\n  \"beta\",\n]",
        Some(6),
        "[path_crates] \"docs\" lists `beta`, which is not a checked crate (checked: alpha)",
    );
    assert_eq!(
        ok("crates = [\"alpha\", \"beta\"]\n[path_crates]\n\"docs/\" = [\"beta\"]").path_crates,
        vec![kl("docs", &["beta"])]
    );
}

#[test]
fn path_crates_rejections() {
    rejects(
        "[path_crates]\n\"\" = [\"alpha\"]",
        Some(2),
        "path_crates keys are paths relative to the repo root, not empty or absolute",
    );
    rejects(
        "[path_crates]\n\"/etc\" = [\"alpha\"]",
        Some(2),
        "not empty or absolute",
    );
    rejects(
        "[path_crates]\n\".conductor/\" = \"alpha\"",
        Some(2),
        "`.conductor/` must be an array",
    );
    rejects(
        "[path_crates]\n\"x/\" = [\"a b\"]",
        Some(2),
        "path_crates entries are crate names (letters, digits, _ and - only), got `a b`",
    );
}

#[test]
fn path_crates_an_unquoted_dotted_key_is_a_nested_table() {
    // `.conductor = [...]` is not valid TOML (a key can't start with a dot).
    rejects_syntax("[path_crates]\n.conductor = [\"a\"]", 2);
    // `a.b = [...]` is a dotted key: a table where an array belongs.
    rejects(
        "[path_crates]\na.b = [\"a\"]",
        Some(2),
        "`a` must be an array",
    );
}

// --- [path_tests] (#4204) -----------------------------------------------------------------

fn pt(key: &str, filters: &[(&str, &str)]) -> PathTests {
    PathTests {
        key: key.to_string(),
        filters: filters
            .iter()
            .map(|(c, f)| (c.to_string(), f.to_string()))
            .collect(),
    }
}

#[test]
fn path_tests_parse_in_order_with_the_trailing_slash_stripped() {
    let c = ok(r#"[path_tests]
".conductor/" = { beta = "binary(cli_tests) | binary(queue_contract)", alpha = "test(replaceable_verify)" }
"pipeline"    = { beta = "binary(cli_tests)" }

[path_tests."docs/"]
alpha = "test(/^docs::/)"
"#);
    assert_eq!(
        c.path_tests,
        vec![
            pt(
                ".conductor",
                &[
                    ("beta", "binary(cli_tests) | binary(queue_contract)"),
                    ("alpha", "test(replaceable_verify)"),
                ]
            ),
            pt("pipeline", &[("beta", "binary(cli_tests)")]),
            pt("docs", &[("alpha", "test(/^docs::/)")]),
        ]
    );
    // Only the Rust runner reads it: no shell variable.
    assert!(!c.to_shell().contains("PATH_TESTS"));
}

#[test]
fn path_tests_a_crate_that_crates_leaves_out_is_an_error_at_its_line() {
    rejects(
        "crates = [\"alpha\"]\n\n[path_tests.\"docs/\"]\nalpha = \"test(a)\"\nbeta = \"test(b)\"",
        Some(5),
        "[path_tests] \"docs\" lists `beta`, which is not a checked crate (checked: alpha)",
    );
    assert_eq!(
        ok("crates = [\"alpha\", \"beta\"]\n[path_tests]\n\"docs/\" = { beta = \"test(b)\" }")
            .path_tests,
        vec![pt("docs", &[("beta", "test(b)")])]
    );
    // Without `crates`, resolve_crates checks it against cargo metadata.
    assert_eq!(
        ok("[path_tests]\n\"docs/\" = { nope = \"test(b)\" }").path_tests,
        vec![pt("docs", &[("nope", "test(b)")])]
    );
}

#[test]
fn path_tests_rejections() {
    rejects(
        "[path_tests]\n\"\" = { alpha = \"test(a)\" }",
        Some(2),
        "path_tests keys are paths relative to the repo root, not empty or absolute",
    );
    rejects(
        "[path_tests]\n\"/etc\" = { alpha = \"test(a)\" }",
        Some(2),
        "not empty or absolute",
    );
    rejects(
        "[path_tests]\n\".conductor/\" = \"test(a)\"",
        Some(2),
        "`.conductor/` must be a table of crate name to nextest filter",
    );
    rejects(
        "[path_tests]\n\".conductor/\" = [\"alpha\"]",
        Some(2),
        "must be a table of crate name to nextest filter",
    );
    rejects(
        "[path_tests]\n\"x/\" = { \"a b\" = \"test(a)\" }",
        Some(2),
        "path_tests crates are crate names (letters, digits, _ and - only), got `a b`",
    );
    rejects(
        "[path_tests]\n\"x/\" = { alpha = [\"test(a)\"] }",
        Some(2),
        "[path_tests] \"x\" `alpha` must be a nextest filter expression string",
    );
    rejects(
        "[path_tests]\n\"x/\" = { alpha = \"  \" }",
        Some(2),
        "[path_tests] \"x\" `alpha` must not hold an empty filter",
    );
    rejects(
        "[path_tests]\n\"x/\" = { alpha = \"test(a)\\tx\" }",
        Some(2),
        "a value contains a tab or control character",
    );
}

#[test]
fn path_tests_a_key_also_in_path_crates_is_an_error() {
    // The trailing slash doesn't matter: both keys are compared without it.
    rejects(
        "[path_crates]\n\".conductor/\" = [\"alpha\"]\n\n[path_tests]\n\".conductor\" = { alpha = \"test(a)\" }",
        Some(5),
        "\".conductor\" is a key of both [path_crates] and [path_tests]",
    );
    // A nested path is not the same key.
    let c = ok("[path_crates]\n\".conductor/\" = [\"alpha\"]\n[path_tests]\n\".conductor/scripts/\" = { alpha = \"test(a)\" }");
    assert_eq!(
        c.path_tests,
        vec![pt(".conductor/scripts", &[("alpha", "test(a)")])]
    );
}

#[test]
fn path_tests_is_cargo_only() {
    rejects(
        "[path_tests]\n\"docs/\" = { alpha = \"test(a)\" }\n[commands]",
        None,
        "remove `[path_tests]`",
    );
}

#[test]
fn map_tables_keep_document_order() {
    let c = ok(r#"[features]
zeta = ["a"]
alpha = ["b"]
mid = ["c"]

[smoke_inputs]
z = ["k=1"]
a = ["k=2"]

[path_crates]
"z/" = ["x"]
"a/" = ["y"]
"m" = ["z"]
"#);
    let keys = |l: &[KeyList]| l.iter().map(|k| k.key.clone()).collect::<Vec<_>>();
    assert_eq!(keys(&c.features), v(&["zeta", "alpha", "mid"]));
    assert_eq!(keys(&c.smoke_inputs), v(&["z", "a"]));
    assert_eq!(keys(&c.path_crates), v(&["z", "a", "m"]));
    assert!(c.to_shell().contains("VC_PATH_CRATES='z\tx\na\ty\nm\tz'\n"));
}

// --- [review] (#3628, #3664) --------------------------------------------------------------

#[test]
fn review_the_allow_list_keys_parse() {
    let c = ok(r#"[review]
code_extensions = ["swift", "py", "tar.gz"]
code_names = ["Package.resolved", "Makefile"]
detect_diff = "full"
"#);
    assert_eq!(
        c.review.code_extensions,
        Some(v(&["swift", "py", "tar.gz"]))
    );
    assert_eq!(
        c.review.code_names,
        Some(v(&["Package.resolved", "Makefile"]))
    );
    assert_eq!(c.review.detect_diff, "full");
}

#[test]
fn review_no_table_leaves_the_defaults() {
    assert_eq!(ok("templates = \"tpl\"").review, ReviewSettings::default());
    assert_eq!(ok("[review]").review, ReviewSettings::default());
}

#[test]
fn review_an_empty_array_sets_the_key_with_no_entries() {
    let c = ok("[review]\ncode_extensions = []\ncode_names = []");
    assert_eq!(c.review.code_extensions, Some(vec![]));
    assert_eq!(c.review.code_names, Some(vec![]));
    let sh = c.to_shell();
    assert!(sh.contains("\nVC_REVIEW_CODE_EXTENSIONS=''\nVC_REVIEW_CODE_EXTENSIONS_SET='1'\n"));
    assert!(sh.contains("\nVC_REVIEW_CODE_NAMES=''\nVC_REVIEW_CODE_NAMES_SET='1'\n"));
}

#[test]
fn review_detect_diff_scope_is_accepted() {
    assert_eq!(
        ok("[review]\ndetect_diff = \"scope\"").review.detect_diff,
        "scope"
    );
}

#[test]
fn review_rejections() {
    rejects(
        "[review]\ncode_ext = [\"swift\"]",
        Some(2),
        "unknown key `code_ext` in [review]",
    );
    for bad in [
        "\".swift\"",
        "\"*.swift\"",
        "\"\"",
        "\"a..b\"",
        "\"swift.\"",
    ] {
        rejects(
            &format!("[review]\ncode_extensions = [{bad}]"),
            Some(2),
            "code_extensions entries are extensions without the dot",
        );
    }
    for bad in ["\"a/b\"", "\"Package.*\"", "\"\"", "\"a?\"", "\"[ab]\""] {
        rejects(
            &format!("[review]\ncode_names = [{bad}]"),
            Some(2),
            "code_names entries are file names without a directory or glob characters",
        );
    }
    rejects(
        "[review]\ndetect_diff = \"partial\"",
        Some(2),
        "detect_diff must be \"full\" or \"scope\", got `partial`",
    );
    rejects(
        "[review]\ncode_extensions = \"swift\"",
        Some(2),
        "`code_extensions` must be an array",
    );
    rejects(
        "[review]\ndetect_diff = [\"full\"]",
        Some(2),
        "`detect_diff` must be a string",
    );
}

#[test]
fn review_the_deny_list_keys_parse() {
    let c = ok(r#"[review]
code = "all-except"
include_conductor = true
not_code_extensions = ["md", "png"]
not_code_globs = [
  "docs/**",   # prose
  "*.xcassets/**",
]
"#);
    assert_eq!(c.review.code, "all-except");
    assert!(c.review.include_conductor);
    assert_eq!(c.review.not_code_extensions, v(&["md", "png"]));
    assert_eq!(c.review.not_code_globs, v(&["docs/**", "*.xcassets/**"]));
}

#[test]
fn review_code_listed_with_include_conductor_and_code_extensions() {
    let c = ok("[review]\ncode = \"listed\"\ninclude_conductor = true\ncode_extensions = [\"py\"]");
    assert_eq!(c.review.code, "listed");
    assert!(c.review.include_conductor);
    assert_eq!(c.review.code_extensions, Some(v(&["py"])));
}

#[test]
fn review_include_conductor_false_and_a_comment_after_a_bool() {
    assert!(
        !ok("[review]\ninclude_conductor = false # off")
            .review
            .include_conductor
    );
    assert!(
        ok("[review]\ninclude_conductor = true   # on")
            .review
            .include_conductor
    );
}

#[test]
fn review_an_empty_not_code_list_is_accepted_in_all_except_mode() {
    let c = ok("[review]\ncode = \"all-except\"\nnot_code_globs = []");
    assert_eq!(c.review.code, "all-except");
    assert!(c.review.not_code_globs.is_empty());
}

#[test]
fn review_deny_list_rejections() {
    rejects(
        "[review]\ncode = \"deny\"",
        Some(2),
        "code must be \"listed\" or \"all-except\", got `deny`",
    );
    rejects(
        "[review]\ninclude_conductor = \"true\"",
        Some(2),
        "`include_conductor` must be true or false (unquoted)",
    );
    rejects_syntax("[review]\ninclude_conductor = yes", 2);
    rejects_syntax("[review]\ninclude_conductor = true false", 2);
    rejects(
        "[review]\ninclude_conductor = [true]",
        Some(2),
        "`include_conductor` must be true or false",
    );
    rejects(
        "[review]\ndetect_diff = true",
        Some(2),
        "`detect_diff` must be a string",
    );
    rejects(
        "[review]\ncode = \"all-except\"\nnot_code_extensions = [\".md\"]",
        Some(3),
        "not_code_extensions entries are extensions without the dot",
    );
    rejects(
        "[review]\ncode = \"all-except\"\nnot_code_globs = [\"\"]",
        Some(3),
        "not_code_globs entries are patterns on the repo-relative path, not empty or absolute",
    );
    rejects(
        "[review]\ncode = \"all-except\"\nnot_code_globs = [\"/docs/**\"]",
        Some(3),
        "not_code_globs entries are patterns on the repo-relative path",
    );
}

#[test]
fn review_mode_combinations_are_whole_file_errors() {
    let e = err("[review]\nnot_code_globs = [\"docs/**\"]");
    assert_eq!(
        e.to_string(),
        ".conductor/verify.toml: [review] `not_code_globs` needs files_are_code = \"unless-listed\""
    );
    rejects(
        "[review]\ncode = \"listed\"\nnot_code_extensions = []",
        None,
        "[review] `not_code_extensions` needs files_are_code = \"unless-listed\"",
    );
    rejects(
        "[review]\ncode = \"all-except\"\ncode_extensions = [\"swift\"]",
        None,
        "[review] `code_extensions` is the allow-list; it can't be combined with files_are_code = \"unless-listed\"",
    );
    rejects(
        "[review]\ncode_names = []\ncode = \"all-except\"",
        None,
        "[review] `code_names` is the allow-list",
    );
    // code_extensions is named when both are set, as before.
    rejects(
        "[review]\ncode_names = []\ncode_extensions = []\ncode = \"all-except\"",
        None,
        "[review] `code_extensions` is the allow-list",
    );
}

// --- [commands] (#3625) ----------------------------------------------------------------

const CMDS: &str = r#"conductor = "my-conductor"
templates = "tpl"

[commands]
build = "make build"
test = ["make test", 'echo "a b"']
lint = ["swiftlint lint || true"]
fix = ["swiftformat ."]

[smoke_inputs]
x = ["k=v"]
"#;

#[test]
fn commands_the_table_parses_into_command_mode() {
    let c = ok(CMDS);
    assert_eq!(
        c.commands,
        Some(CommandSettings {
            build: "make build".into(),
            test: v(&["make test", "echo \"a b\""]),
            lint: v(&["swiftlint lint || true"]),
            fix: v(&["swiftformat ."]),
            ..CommandSettings::default()
        })
    );
    assert_eq!(c.conductor, v(&["my-conductor"]));
    assert_eq!(c.templates, "tpl");
    assert!(c.to_shell().contains("\nVC_COMMAND_MODE='1'\n"));
}

#[test]
fn commands_an_empty_table_is_command_mode_with_no_commands() {
    let c = ok("[commands]");
    assert_eq!(c.commands, Some(CommandSettings::default()));
    let sh = c.to_shell();
    assert!(sh.contains("\nVC_COMMAND_MODE='1'\n"));
    assert!(sh.contains("\nVC_CMD_BUILD=''\nVC_CMD_TEST=''\nVC_CMD_LINT=''\nVC_CMD_FIX=''\n"));
}

#[test]
fn commands_without_the_table_it_is_cargo_mode() {
    let c = ok("crates = [\"alpha\"]");
    assert!(c.commands.is_none());
    assert!(c.to_shell().contains("\nVC_COMMAND_MODE='0'\n"));
}

#[test]
fn commands_rejections() {
    rejects(
        "[commands]\ncheck = [\"x\"]",
        Some(2),
        "unknown key `check` in [commands]",
    );
    rejects(
        "[commands]\nbuild = [\"make\"]",
        Some(2),
        "`build` must be a string",
    );
    rejects(
        "[commands]\ntest = \"make test\"",
        Some(2),
        "`test` must be an array",
    );
    rejects(
        "[commands]\nlint = [\"swiftlint\", \"  \"]",
        Some(2),
        "[commands] `lint` must not hold an empty command",
    );
    rejects(
        "[commands]\nbuild = \"\"",
        Some(2),
        "[commands] `build` must not hold an empty command",
    );
}

#[test]
fn commands_with_a_cargo_only_key_or_table() {
    rejects(
        "crates = [\"alpha\"]\n[commands]",
        None,
        "[commands] replaces cargo; remove `crates`",
    );
    rejects("crates = []\n[commands]", None, "remove `crates`");
    rejects(
        "clippy_args = [\"-q\"]\n[commands]",
        None,
        "remove `clippy_args`",
    );
    rejects(
        "[commands]\n[features]\nalpha = [\"x\"]",
        None,
        "remove `[features]`",
    );
    rejects(
        "[path_crates]\n\"docs/\" = [\"alpha\"]\n[commands]",
        None,
        "remove `[path_crates]`",
    );
    rejects(
        "[commands]\n[prebuild]\ncommand = \"make\"\ncreates = \"out\"",
        None,
        "remove `[prebuild]`",
    );
    // The first in document order is named.
    rejects(
        "clippy_args = []\ncrates = []\n[commands]",
        None,
        "remove `clippy_args`",
    );
}

// --- [[test_when]] (#3785) -------------------------------------------------------------

const TEST_WHEN: &str = r#"[[test_when]]
paths = ["ConductorUITests/**", ".conductor/scripts/ios-ui-test.sh"]
run = ".conductor/scripts/ios-ui-test.sh"
repeat = 3

[[test_when]]
paths = ["docs/"]
run = "make docs-check"
"#;

#[test]
fn test_when_entries_parse_in_order_with_repeat_defaulting_to_1() {
    let c = ok(TEST_WHEN);
    assert_eq!(
        c.test_when,
        vec![
            TestWhen {
                paths: v(&["ConductorUITests/**", ".conductor/scripts/ios-ui-test.sh"]),
                run: ".conductor/scripts/ios-ui-test.sh".to_string(),
                repeat: 3,
                stage: Stage::Test,
                reader: None,
                timeout: None,
                run_early: None,
            },
            TestWhen {
                paths: v(&["docs/"]),
                run: "make docs-check".to_string(),
                repeat: 1,
                stage: Stage::Test,
                reader: None,
                timeout: None,
                run_early: None,
            },
        ]
    );
    // Mode-neutral: cargo mode stays cargo mode.
    assert!(c.commands.is_none());
    assert!(ok("").test_when.is_empty());
}

#[test]
fn test_when_works_with_commands_and_with_crates() {
    let c = ok(&format!("{TEST_WHEN}\n[commands]\ntest = [\"make test\"]"));
    assert!(c.commands.is_some());
    assert_eq!(c.test_when.len(), 2);
    let c = ok(&format!("crates = [\"alpha\"]\n{TEST_WHEN}"));
    assert_eq!(c.crates, Some(v(&["alpha"])));
    assert_eq!(c.test_when.len(), 2);
}

#[test]
fn test_when_rejections() {
    // Line 1 is another key, so the entry's header is line 2.
    let entry = |body: &str| format!("templates = \"t\"\n[[test_when]]\n{body}");
    // A missing or empty `paths`, a missing or blank `run`: at the entry's header.
    rejects(&entry("run = \"x\""), Some(2), "needs `paths`");
    rejects(&entry("paths = []\nrun = \"x\""), Some(2), "needs `paths`");
    rejects(&entry("paths = [\"a/**\"]"), Some(2), "needs `run`");
    rejects(
        &entry("paths = [\"a/**\"]\nrun = \"  \""),
        Some(4),
        "`run` must not hold an empty command",
    );
    // `repeat` must be an unquoted whole number from 1 to 100.
    for bad in ["0", "-1", "\"3\"", "1.5", "101", "true"] {
        rejects(
            &entry(&format!("paths = [\"a/**\"]\nrun = \"x\"\nrepeat = {bad}")),
            Some(5),
            "`repeat` must be a whole number from 1 to 100",
        );
    }
    let c = ok(&entry("paths = [\"a/**\"]\nrun = \"x\"\nrepeat = 100"));
    assert_eq!(c.test_when[0].repeat, 100);
    // Value types and rules.
    rejects(
        &entry("paths = \"a/**\"\nrun = \"x\""),
        Some(3),
        "`paths` must be an array of strings",
    );
    rejects(
        &entry("paths = [\"a/**\"]\nrun = [\"x\"]"),
        Some(4),
        "`run` must be a string",
    );
    rejects(
        &entry("paths = [\"/abs/**\"]\nrun = \"x\""),
        Some(3),
        "test_when paths are globs on the repo-relative path, not empty or absolute",
    );
    rejects(
        &entry("paths = [\"\"]\nrun = \"x\""),
        Some(3),
        "not empty or absolute",
    );
    // An unknown key.
    rejects(
        &entry("paths = [\"a/**\"]\nrun = \"x\"\ntimes = 2"),
        Some(5),
        "unknown key `times` in [test_when]",
    );
    // A plain table or a value is not an array of tables.
    rejects(
        "[test_when]\npaths = [\"a/**\"]\nrun = \"x\"",
        Some(1),
        "`test_when` must be an array of tables, written [[test_when]]",
    );
    rejects("test_when = \"x\"", Some(1), "must be an array of tables");
    rejects("test_when = [\"x\"]", Some(1), "must be an array of tables");
}

// --- [fix] (#3990) ---------------------------------------------------------------------

#[test]
fn fix_run_checks_defaults_to_true() {
    assert!(VerifyConfig::default().fix.run_checks);
    assert!(ok("").fix.run_checks);
    assert!(ok("[fix]").fix.run_checks);
    assert!(ok("[fix]\nrun_checks = true").fix.run_checks);
}

#[test]
fn fix_run_checks_false_turns_it_off() {
    let c = ok("[fix]\nrun_checks = false  # slow build");
    assert_eq!(c.fix, FixSettings { run_checks: false });
    let sh = c.to_shell();
    assert!(
        sh.contains("\nVC_CMD_FIX=''\nVC_FIX_RUN_CHECKS='0'\n"),
        "in:\n{sh}"
    );
}

#[test]
fn fix_is_mode_neutral() {
    let c = ok("[commands]\nbuild = \"make\"\n[fix]\nrun_checks = false");
    assert!(c.commands.is_some());
    assert!(!c.fix.run_checks);
    let c = ok("crates = [\"alpha\"]\n[fix]\nrun_checks = false");
    assert_eq!(c.crates, Some(v(&["alpha"])));
    assert!(!c.fix.run_checks);
    let c = ok("[fix]\nrun_checks = false\n[commands]");
    assert!(c.commands.is_some());
}

#[test]
fn fix_rejections() {
    rejects(
        "[fix]\nrun_checks = \"no\"",
        Some(2),
        "`run_checks` must be true or false (unquoted)",
    );
    rejects("[fix]\nrun_checks = 0", Some(2), "must be true or false");
    rejects(
        "[fix]\nrun_checks = false\nbuild = \"make\"",
        Some(3),
        "unknown key `build` in [fix]",
    );
    rejects("fix = 1", Some(1), "`fix` must be a [fix] table");
}

#[test]
fn acceptance_probe_copy_defaults_to_none() {
    assert!(VerifyConfig::default().acceptance.probe_copy.is_empty());
    assert!(ok("").acceptance.probe_copy.is_empty());
    assert!(ok("[acceptance]").acceptance.probe_copy.is_empty());
    assert!(ok("[acceptance]\nprobe_copy = []")
        .acceptance
        .probe_copy
        .is_empty());
}

#[test]
fn acceptance_probe_copy_keeps_order_and_strips_a_trailing_slash() {
    let c = ok("[acceptance]\nprobe_copy = [\"target\", \"build/DerivedData/\", \".build\"]");
    assert_eq!(
        c.acceptance,
        AcceptanceSettings {
            probe_copy: v(&["target", "build/DerivedData", ".build"]),
        }
    );
    let sh = c.to_shell();
    assert!(
        sh.contains("\nVC_FIX_RUN_CHECKS='1'\nVC_ACCEPTANCE_PROBE_COPY='target\nbuild/DerivedData\n.build'\n"),
        "in:\n{sh}"
    );
    let j = serde_json::to_value(&c).unwrap();
    assert_eq!(
        j["acceptance"]["probe_copy"],
        serde_json::json!(["target", "build/DerivedData", ".build"])
    );
}

#[test]
fn acceptance_is_mode_neutral() {
    let c = ok("[commands]\nbuild = \"make\"\n[acceptance]\nprobe_copy = [\"DerivedData\"]");
    assert!(c.commands.is_some());
    assert_eq!(c.acceptance.probe_copy, v(&["DerivedData"]));
    let c = ok("crates = [\"alpha\"]\n[acceptance]\nprobe_copy = [\"target\"]");
    assert_eq!(c.crates, Some(v(&["alpha"])));
    assert_eq!(c.acceptance.probe_copy, v(&["target"]));
    let c = ok("[acceptance]\nprobe_copy = [\"target\"]\n[commands]");
    assert!(c.commands.is_some());
}

#[test]
fn acceptance_rejections() {
    rejects(
        "[acceptance]\nprobe_copy = \"target\"",
        Some(2),
        "`probe_copy` must be an array of strings",
    );
    rejects(
        "[acceptance]\nprobe_copy = [\"target\",\n  1]",
        Some(3),
        "array elements must be quoted strings",
    );
    for bad in [
        "",
        ".",
        "./",
        "/abs",
        "../x",
        "a/../b",
        "target/..",
        "*",
        "target/*",
        "a?b",
        "[ab]",
        ".git",
        ".git/",
        ".git/objects",
        "./.git",
    ] {
        rejects(
            &format!("[acceptance]\nprobe_copy = [\"target\",\n  \"{bad}\"]"),
            Some(3),
            &format!(
                "probe_copy entries are paths relative to the repo root (no .., globs or .git), got `{bad}`"
            ),
        );
    }
    rejects(
        "[acceptance]\nprobe_copy = [\"target\"]\nprobe_env = \"x\"",
        Some(3),
        "unknown key `probe_env` in [acceptance]",
    );
    rejects(
        "acceptance = 1",
        Some(1),
        "`acceptance` must be a [acceptance] table",
    );
}

#[test]
fn acceptance_probe_copy_rejects_control_characters() {
    // A newline would split the entry in the newline-joined shell export and hide a `..`.
    for bad in ["a\\n../x", "a\\tb", "a\\rb"] {
        rejects(
            &format!("[acceptance]\nprobe_copy = [\"target\",\n  \"{bad}\"]"),
            Some(3),
            "a value contains a tab or control character",
        );
    }
}

#[test]
fn acceptance_probe_copy_accepts_dot_names_that_are_not_git() {
    let c = ok("[acceptance]\nprobe_copy = [\".gitignored-out\", \"a/.git-cache\", \"./target\"]");
    assert_eq!(
        c.acceptance.probe_copy,
        v(&[".gitignored-out", "a/.git-cache", "./target"])
    );
}

// --- after_review (#4367) -----------------------------------------------------------------

#[test]
fn after_review_is_full_unless_quick_in_either_mode() {
    assert_eq!(ok("").after_review, AfterReview::Full);
    assert_eq!(
        ok("after_review = \"full\"").after_review,
        AfterReview::Full
    );
    for rest in ["crates = [\"a\"]", "[commands]\nbuild = \"make\""] {
        let c = ok(&format!("after_review = \"quick\"\n{rest}"));
        assert_eq!(c.after_review, AfterReview::Quick);
        assert!(c.to_shell().contains("\nVC_AFTER_REVIEW='quick'\n"));
        assert_eq!(serde_json::to_value(&c).unwrap()["after_review"], "quick");
    }
}

#[test]
fn after_review_rejections() {
    let msg = "after_review must be \"full\" or \"quick\", got `fast`";
    rejects("crates = [\"a\"]\nafter_review = \"fast\"", Some(2), msg);
    rejects(
        "after_review = true",
        Some(1),
        "`after_review` must be a string",
    );
}

// --- script_tests_before_pr (#4773) -------------------------------------------------------

#[test]
fn script_tests_before_pr_is_affected_unless_near_in_either_mode() {
    let c = ok("");
    assert_eq!(c.script_tests_before_pr, ScriptTestsBeforePr::Affected);
    assert!(c
        .to_shell()
        .contains("\nVC_SCRIPT_TESTS_BEFORE_PR='affected'\n"));
    assert_eq!(
        ok("script_tests_before_pr = \"affected\"").script_tests_before_pr,
        ScriptTestsBeforePr::Affected
    );
    for rest in ["crates = [\"a\"]", "[commands]\nbuild = \"make\""] {
        let c = ok(&format!("script_tests_before_pr = \"near\"\n{rest}"));
        assert_eq!(c.script_tests_before_pr, ScriptTestsBeforePr::Near);
        assert!(c
            .to_shell()
            .contains("\nVC_SCRIPT_TESTS_BEFORE_PR='near'\n"));
        assert_eq!(
            serde_json::to_value(&c).unwrap()["script_tests_before_pr"],
            "near"
        );
    }
}

#[test]
fn script_tests_before_pr_rejections() {
    rejects(
        "crates = [\"a\"]\nscript_tests_before_pr = \"all\"",
        Some(2),
        "script_tests_before_pr must be \"affected\" or \"near\", got `all`",
    );
    rejects(
        "script_tests_before_pr = true",
        Some(1),
        "`script_tests_before_pr` must be a string",
    );
}

// --- renamed settings (#4605) -------------------------------------------------------------

/// The shell lines of `text`, for comparing an old and a new name's output.
fn sh(text: &str) -> String {
    ok(text).to_shell()
}

#[test]
fn checks_after_review_and_after_review_give_the_same_config() {
    for value in ["quick", "full"] {
        let old = format!("crates = [\"a\"]\nafter_review = \"{value}\"");
        let new = format!("crates = [\"a\"]\nchecks_after_review = \"{value}\"");
        assert_eq!(ok(&old), ok(&new), "{value}");
        assert_eq!(sh(&old), sh(&new), "{value}");
        assert!(sh(&new).contains(&format!("\nVC_AFTER_REVIEW='{value}'\n")));
    }
    assert_eq!(
        ok("checks_after_review = \"quick\"").after_review,
        AfterReview::Quick
    );
    rejects(
        "checks_after_review = \"fast\"",
        Some(1),
        "checks_after_review must be \"full\" or \"quick\", got `fast`",
    );
}

#[test]
fn files_are_code_and_code_give_the_same_config_and_shell_lines() {
    for (old, new, stored) in [
        ("all-except", "unless-listed", "all-except"),
        ("listed", "if-listed", "listed"),
    ] {
        let rest = if old == "all-except" {
            "not_code_globs = [\"docs/**\"]"
        } else {
            "code_extensions = [\"py\"]"
        };
        let old_text = format!("[review]\ncode = \"{old}\"\n{rest}");
        let new_text = format!("[review]\nfiles_are_code = \"{new}\"\n{rest}");
        assert_eq!(ok(&old_text), ok(&new_text), "{new}");
        assert_eq!(ok(&new_text).review.code, stored);
        // An older pipeline base compares `VC_REVIEW_CODE_MODE` with the old values.
        assert_eq!(sh(&old_text), sh(&new_text), "{new}");
        assert!(sh(&new_text).contains(&format!("\nVC_REVIEW_CODE_MODE='{stored}'\n")));
        let json = serde_json::to_value(ok(&new_text)).unwrap();
        assert_eq!(json["review"]["code"], stored);
    }
}

#[test]
fn pick_reviewers_from_and_detect_diff_give_the_same_config_and_shell_lines() {
    for (old, new) in [("full", "full-diff"), ("scope", "review-scope")] {
        let old_text = format!("[review]\ndetect_diff = \"{old}\"");
        let new_text = format!("[review]\npick_reviewers_from = \"{new}\"");
        assert_eq!(ok(&old_text), ok(&new_text), "{new}");
        assert_eq!(ok(&new_text).review.detect_diff, old);
        assert_eq!(sh(&old_text), sh(&new_text), "{new}");
        assert!(sh(&new_text).contains(&format!("\nVC_REVIEW_DETECT_DIFF='{old}'\n")));
    }
}

#[test]
fn a_renamed_key_takes_only_its_own_names_values() {
    rejects(
        "[review]\nfiles_are_code = \"all-except\"",
        Some(2),
        "files_are_code must be \"if-listed\" or \"unless-listed\", got `all-except`",
    );
    rejects(
        "[review]\ncode = \"unless-listed\"",
        Some(2),
        "code must be \"listed\" or \"all-except\", got `unless-listed`",
    );
    rejects(
        "[review]\npick_reviewers_from = \"scope\"",
        Some(2),
        "pick_reviewers_from must be \"full-diff\" or \"review-scope\", got `scope`",
    );
    rejects(
        "[review]\ndetect_diff = \"full-diff\"",
        Some(2),
        "detect_diff must be \"full\" or \"scope\", got `full-diff`",
    );
    rejects(
        "[review]\nfiles_are_code = true",
        Some(2),
        "`files_are_code` must be a string",
    );
}

#[test]
fn an_old_and_a_new_name_together_are_refused_naming_both() {
    for (text, line, old, new) in [
        (
            "after_review = \"quick\"\ncrates = [\"a\"]\nchecks_after_review = \"quick\"",
            3,
            "`after_review`",
            "`checks_after_review`",
        ),
        (
            "checks_after_review = \"full\"\nafter_review = \"full\"",
            2,
            "`after_review`",
            "`checks_after_review`",
        ),
        (
            "[review]\ncode = \"listed\"\nfiles_are_code = \"if-listed\"",
            3,
            "`[review] code`",
            "`[review] files_are_code`",
        ),
        (
            "[review]\npick_reviewers_from = \"full-diff\"\ndetect_diff = \"full\"",
            3,
            "`[review] detect_diff`",
            "`[review] pick_reviewers_from`",
        ),
    ] {
        let e = err(text);
        assert_eq!(e.line, Some(line), "{text}: {e}");
        assert!(e.message.contains(old), "{text}: {e}");
        assert!(e.message.contains(new), "{text}: {e}");
        assert_eq!(e.file, F);
    }
}

#[test]
fn every_verify_rename_of_the_table_is_read_by_the_parser() {
    use crate::pipeline::setting_names::{SettingsFile, RENAMES};
    for r in RENAMES.iter().filter(|r| r.file == SettingsFile::Verify) {
        // `[flaky] budget_secs` is a number and `budget` a duration string, so the two names
        // take different forms; `flaky_budget_and_its_old_name_budget_secs_give_the_same_result`
        // covers that pair.
        if r.old == "budget_secs" {
            continue;
        }
        let text = |key: &str, value: &str| {
            let line = format!("{key} = \"{value}\"");
            match r.table {
                [] => line,
                [t] => format!("[{t}]\n{line}"),
                other => panic!("no verify.toml text for {other:?}"),
            }
        };
        let pairs: Vec<(&str, &str)> = if r.values.is_empty() {
            vec![("quick", "quick"), ("full", "full")]
        } else {
            r.values.to_vec()
        };
        let configs: Vec<VerifyConfig> = pairs
            .iter()
            .map(|(old, new)| {
                let c = ok(&text(r.old, old));
                assert_eq!(
                    c,
                    ok(&text(r.new, new)),
                    "{} = {old} -> {} = {new}",
                    r.old,
                    r.new
                );
                c
            })
            .collect();
        // Each value was read: the two values give two configs.
        assert_ne!(configs[0], configs[1], "{}", r.new);
    }
}

// --- shell output ------------------------------------------------------------------------

#[test]
fn the_defaults_print_every_variable() {
    assert_eq!(
        VerifyConfig::default().to_shell(),
        "VC_CONDUCTOR=('conductor')
VC_CLIPPY_ARGS=()
VC_CONFIG_FILE=''
VC_TEMPLATES=''
VC_PREBUILD_COMMAND=''
VC_PREBUILD_CREATES=''
VC_PREBUILD_TOOL=''
VC_PREBUILD_CRATES=''
VC_FEATURES=''
VC_SMOKE_INPUTS=''
VC_PATH_CRATES=''
VC_REVIEW_CODE_EXTENSIONS=''
VC_REVIEW_CODE_EXTENSIONS_SET='0'
VC_REVIEW_CODE_NAMES=''
VC_REVIEW_CODE_NAMES_SET='0'
VC_REVIEW_DETECT_DIFF='scope'
VC_REVIEW_CODE_MODE='listed'
VC_REVIEW_NOT_CODE_EXTENSIONS=''
VC_REVIEW_NOT_CODE_GLOBS=''
VC_REVIEW_INCLUDE_CONDUCTOR='0'
VC_CRATES=''
VC_COMMAND_MODE='0'
VC_CMD_BUILD=''
VC_CMD_TEST=''
VC_CMD_LINT=''
VC_CMD_FIX=''
VC_FIX_RUN_CHECKS='1'
VC_ACCEPTANCE_PROBE_COPY=''
VC_TEST_PATTERNS=''
VC_AFTER_REVIEW='full'
VC_SCRIPT_TESTS_BEFORE_PR='affected'
_VC_CFG_CRATES=''
_VC_CFG_CRATES_SET='0'
"
    );
}

#[test]
fn the_full_example_prints_newline_and_tab_lists() {
    let sh = ok(FULL).to_shell();
    for line in [
        "VC_CONDUCTOR=('cargo' 'run' '-q' '--bin' 'conductor' '--')\n",
        "\nVC_TEMPLATES='tpl'\n",
        "\nVC_PREBUILD_CRATES='beta'\n",
        "\nVC_FEATURES='alpha\tf1\nalpha\tf2\nbeta\tg'\n",
        "\nVC_SMOKE_INPUTS='analyze-ux\trepo=x\nanalyze-ux\tnote=a b'\n",
        "\n_VC_CFG_CRATES='alpha\nbeta'\n_VC_CFG_CRATES_SET='1'\n",
    ] {
        assert!(sh.contains(line), "missing {line:?} in:\n{sh}");
    }
}

#[test]
fn shell_quote_escapes_single_quotes_only() {
    assert_eq!(shell_quote(""), "''");
    assert_eq!(shell_quote("a b"), "'a b'");
    assert_eq!(shell_quote("it's"), r"'it'\''s'");
    assert_eq!(shell_quote(r#"$HOME `x` \n "q""#), r#"'$HOME `x` \n "q"'"#);
}

/// The output evals in bash to exactly the parsed values.
#[test]
fn the_shell_output_round_trips_through_bash() {
    // `clippy_args` is cargo-only and can't be combined with `[commands]`: two files.
    let cargo = ok(r#"conductor = "my-conductor --x"
clippy_args = ["--features", "a b", "it's", "$HOME", "back\\slash", "`tick`", "--all-features"]
"#);
    let c = ok(r#"conductor = "my-conductor --x"

[commands]
build = "echo 'one' && echo \"two\" $PATH"
test = ["make test", "printf '%s\\n' \"a b\""]
"#);
    let script = format!(
        "{}\nprintf '[%s]\\n' \"${{VC_CONDUCTOR[@]}}\" \"${{VC_CLIPPY_ARGS[@]}}\"\n{}\nprintf '<%s>\\n' \"$VC_CMD_BUILD\" \"$VC_CMD_TEST\" \"$VC_COMMAND_MODE\"\n",
        cargo.to_shell(),
        c.to_shell()
    );
    let out = std::process::Command::new("bash")
        .arg("-c")
        .arg(&script)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .output()
        .expect("bash runs");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        "[my-conductor]\n[--x]\n[--features]\n[a b]\n[it's]\n[$HOME]\n[back\\slash]\n[`tick`]\n[--all-features]\n\
         <echo 'one' && echo \"two\" $PATH>\n<make test\nprintf '%s\\n' \"a b\">\n<1>\n"
    );
}

#[test]
fn the_json_form_has_arrays_not_lists() {
    let j = serde_json::to_value(ok(CMDS)).unwrap();
    assert_eq!(j["conductor"], serde_json::json!(["my-conductor"]));
    assert_eq!(j["commands"]["test"][1], "echo \"a b\"");
    assert_eq!(j["smoke_inputs"][0]["key"], "x");
    assert_eq!(j["smoke_inputs"][0]["values"], serde_json::json!(["k=v"]));
    assert_eq!(j["crates"], serde_json::Value::Null);
}

// --- the downstream repos' configs (#3705 parity) -----------------------------------------
// Their default branches' verify.toml (comments dropped), with the values the bash parser
// gave for them.

#[test]
fn downstream_conductor_ai() {
    let c = ok(include_str!("../../../../.conductor/verify.toml"));
    assert_eq!(
        c.conductor,
        v(&["cargo", "run", "-q", "--bin", "conductor", "--"])
    );
    assert_eq!(
        c.crates,
        Some(v(&[
            "conductor-base",
            "conductor-verify",
            "conductor-core",
            "conductor-cli",
            "conductor-tui",
            "conductor-server"
        ]))
    );
    assert_eq!(c.templates, "conductor-core/templates");
    assert_eq!(c.prebuild, PrebuildSettings::default());
    assert_eq!(c.features, vec![kl("conductor-core", &["test-helpers"])]);
    assert_eq!(
        c.smoke_inputs,
        vec![
            kl("analyze-repo-for-agents", &["repo=conductor-ai"]),
            kl("analyze-ux", &["repo=conductor-ai"]),
            kl("generate-diagrams", &["repo=conductor-ai"]),
        ]
    );
    assert_eq!(
        c.path_crates,
        vec![
            kl(
                ".config",
                &[
                    "conductor-base",
                    "conductor-verify",
                    "conductor-core",
                    "conductor-cli",
                    "conductor-tui",
                    "conductor-server"
                ]
            ),
            kl(
                "rust-toolchain.toml",
                &[
                    "conductor-base",
                    "conductor-verify",
                    "conductor-core",
                    "conductor-cli",
                    "conductor-tui",
                    "conductor-server"
                ]
            ),
            kl(
                "conductor-base",
                &[
                    "conductor-base",
                    "conductor-verify",
                    "conductor-core",
                    "conductor-cli",
                    "conductor-tui",
                    "conductor-server"
                ]
            ),
            kl(
                "conductor-verify",
                &[
                    "conductor-verify",
                    "conductor-core",
                    "conductor-cli",
                    "conductor-tui",
                    "conductor-server"
                ]
            ),
        ]
    );
    // #4244: a pipeline-only change runs the listed tests, not the whole suites.
    let keys: Vec<&str> = c.path_tests.iter().map(|p| p.key.as_str()).collect();
    assert_eq!(
        keys,
        vec![
            ".conductor",
            "pipeline",
            "docs/schemas",
            ".github/workflows/ci.yml",
            "conductor-server",
            "conductor-cli/tests/all"
        ]
    );
}

#[test]
fn downstream_runkon() {
    let c = ok(r#"clippy_args = ["--all-features"]

[features]
runkon-flow = ["test-utils", "sqlite"]
runkon-anthropic = ["test-utils"]
runkon-flow-executors = ["test-utils"]
runkon-google = ["test-utils"]
runkon-notify = ["test-utils"]
"#);
    assert_eq!(c.clippy_args, v(&["--all-features"]));
    assert!(c.to_shell().contains(
        "\nVC_FEATURES='runkon-flow\ttest-utils\nrunkon-flow\tsqlite\nrunkon-anthropic\ttest-utils\nrunkon-flow-executors\ttest-utils\nrunkon-google\ttest-utils\nrunkon-notify\ttest-utils'\n"
    ));
}

#[test]
fn downstream_conductor_mobile_ios() {
    let c = ok(r#"[commands]
build = ".conductor/scripts/ios-build.sh"
lint = ["swift package plugin --allow-writing-to-package-directory swiftlint lint --strict", "swift package plugin --allow-writing-to-package-directory swiftformat . --lint"]
fix = ["swift package plugin --allow-writing-to-package-directory swiftformat ."]

[review]
code_extensions = ["swift", "xib", "storyboard", "plist", "pbxproj", "xcconfig", "entitlements"]
code_names = ["Package.swift", "Package.resolved"]
"#);
    let cmds = c.commands.clone().unwrap();
    assert_eq!(cmds.build, ".conductor/scripts/ios-build.sh");
    assert!(cmds.test.is_empty());
    assert_eq!(cmds.lint.len(), 2);
    assert_eq!(
        c.review.code_names,
        Some(v(&["Package.swift", "Package.resolved"]))
    );
    assert_eq!(c.review.code_extensions.as_ref().unwrap().len(), 7);
}

#[test]
fn downstream_ios_app() {
    let c = ok(r#"[commands]
lint = ["swift package plugin --allow-writing-to-package-directory swiftlint lint || true", "swift package plugin --allow-writing-to-package-directory swiftformat . --lint"]
fix = ["swift package plugin --allow-writing-to-package-directory swiftformat ."]

[review]
code = "all-except"
not_code_extensions = ["md", "png", "jpg", "jpeg", "gif", "heic", "webp", "svg", "pdf", "mov", "mp4"]
not_code_globs = ["docs/*", "*.xcassets/*"]
include_conductor = true
detect_diff = "full"
"#);
    let sh = c.to_shell();
    for line in [
        "\nVC_REVIEW_DETECT_DIFF='full'\nVC_REVIEW_CODE_MODE='all-except'\n",
        "\nVC_REVIEW_NOT_CODE_EXTENSIONS='md\npng\njpg\njpeg\ngif\nheic\nwebp\nsvg\npdf\nmov\nmp4'\n",
        "\nVC_REVIEW_NOT_CODE_GLOBS='docs/*\n*.xcassets/*'\nVC_REVIEW_INCLUDE_CONDUCTOR='1'\n",
        "\nVC_CMD_LINT='swift package plugin --allow-writing-to-package-directory swiftlint lint || true\nswift package plugin --allow-writing-to-package-directory swiftformat . --lint'\n",
        "\nVC_COMMAND_MODE='1'\n",
    ] {
        assert!(sh.contains(line), "missing {line:?} in:\n{sh}");
    }
}

// --- [[test_pattern]] (#3986) ------------------------------------------------------------

#[test]
fn test_pattern_entries_are_read_in_order() {
    let c = ok(r#"[[test_pattern]]
paths = ["**/*.kt", "android/"]
pattern = '^\s*@Test\s+fun\s+(\w+)'

[[test_pattern]]
paths = ["**/*_spec.rb"]
pattern = '^\s*it\s+"([^"]+)"'
"#);
    assert_eq!(
        c.test_patterns,
        vec![
            TestPattern {
                paths: v(&["**/*.kt", "android/"]),
                pattern: r"^\s*@Test\s+fun\s+(\w+)".to_string(),
            },
            TestPattern {
                paths: v(&["**/*_spec.rb"]),
                pattern: r#"^\s*it\s+"([^"]+)""#.to_string(),
            },
        ]
    );
    let sh = c.to_shell();
    assert!(
        sh.contains("\nVC_TEST_PATTERNS='**/*.kt\t^\\s*@Test\\s+fun\\s+(\\w+)\nandroid/\t^\\s*@Test\\s+fun\\s+(\\w+)\n**/*_spec.rb\t^\\s*it\\s+\"([^\"]+)\"'\n"),
        "{sh}"
    );
}

#[test]
fn test_pattern_works_with_commands() {
    let c = ok(r#"[commands]
test = ["make test"]

[[test_pattern]]
paths = ["**/*.kt"]
pattern = 'fun (test\w+)'
"#);
    assert!(c.commands.is_some());
    assert_eq!(c.test_patterns.len(), 1);
}

#[test]
fn test_pattern_rejects_bad_entries() {
    rejects(
        "test_pattern = \"x\"\n",
        Some(1),
        "must be an array of tables, written [[test_pattern]]",
    );
    rejects(
        "[[test_pattern]]\npattern = '(x)'\n",
        Some(1),
        "needs `paths`, a non-empty array of globs",
    );
    rejects(
        "[[test_pattern]]\npaths = []\npattern = '(x)'\n",
        Some(1),
        "needs `paths`, a non-empty array of globs",
    );
    rejects(
        "[[test_pattern]]\npaths = [\"**/*.kt\"]\n",
        Some(1),
        "needs `pattern`",
    );
    rejects(
        "[[test_pattern]]\npaths = [\"/abs/*.kt\"]\npattern = '(x)'\n",
        Some(2),
        "not empty or absolute",
    );
    rejects(
        "[[test_pattern]]\npaths = [\"**/*.kt\"]\npattern = 'fun \\w+'\n",
        Some(3),
        "needs a capture group",
    );
    rejects(
        "[[test_pattern]]\npaths = [\"**/*.kt\"]\npattern = 'fun (\\w+'\n",
        Some(3),
        "is not a valid regex",
    );
    rejects(
        "[[test_pattern]]\npaths = [\"**/*.kt\"]\npattern = ''\n",
        Some(3),
        "must not be empty",
    );
    rejects(
        "[[test_pattern]]\npaths = [\"**/*.kt\"]\npattern = '(x)'\nrun = \"y\"\n",
        Some(4),
        "unknown key `run` in [test_pattern]",
    );
    rejects(
        "[[test_pattern]]\npaths = [\"**/*.kt\"]\npattern = 1\n",
        Some(3),
        "`pattern` must be a string",
    );
}

// --- #4114: [stages], [flaky], [output], device commands, command options -------------------

#[test]
fn a_config_without_the_new_keys_keeps_their_defaults() {
    let c = ok(FULL);
    assert_eq!(c.stages, StageSettings::default());
    assert_eq!(c.stages.order, DEFAULT_STAGE_ORDER.to_vec());
    assert_eq!(c.stages.timeout, None);
    assert_eq!(c.flaky, FlakySettings::default());
    assert_eq!(c.output, OutputSettings::default());
    assert!(c.test_when.is_empty());
    let empty = ok("");
    assert_eq!(empty.flaky.reruns, 5);
    assert_eq!(empty.flaky.max_tests, 50);
    assert_eq!(empty.flaky.budget_secs, 120);
    assert!(empty.flaky.enabled);
    assert_eq!(empty.output.context_chars, 6000);
    assert_eq!(empty.output.max_failures, 200);
}

#[test]
fn stages_order_and_timeout_parse() {
    let c = ok("[stages]\norder = [\"lint\", \"build\", \"test\", \"device\"]\ntimeout = 600\n");
    assert_eq!(
        c.stages.order,
        vec![Stage::Lint, Stage::Build, Stage::Test, Stage::Device]
    );
    assert_eq!(c.stages.timeout, Some(600));
}

#[test]
fn an_order_other_than_the_default_warns_that_verify_wf_uses_the_default() {
    assert!(ok("").warnings(F).is_empty());
    assert!(
        ok("[stages]\norder = [\"build\", \"lint\", \"test\", \"device\"]\n")
            .warnings(F)
            .is_empty()
    );
    let w = ok("[stages]\norder = [\"lint\", \"build\", \"test\", \"device\"]\n").warnings(F);
    assert_eq!(w.len(), 1, "{w:?}");
    assert!(
        w[0].starts_with(".conductor/verify.toml: [stages] order is lint, build, test, device"),
        "{}",
        w[0]
    );
    assert!(
        w[0].contains("verify.wf's stage loop uses the default order (build, lint, test, device)"),
        "{}",
        w[0]
    );
}

#[test]
fn stages_order_must_name_each_stage_once() {
    rejects(
        "[stages]\norder = [\"lint\", \"bild\", \"test\", \"device\"]\n",
        Some(2),
        "unknown stage `bild` in [stages] order",
    );
    rejects(
        "[stages]\norder = [\"lint\", \"lint\", \"test\", \"device\"]\n",
        Some(2),
        "[stages] order lists `lint` twice",
    );
    rejects(
        "[stages]\norder = [\"lint\", \"build\"]\n",
        Some(2),
        "must list each of lint, build, test and device once",
    );
    rejects(
        "[stages]\norder = \"lint\"\n",
        Some(2),
        "must be an array of strings",
    );
    rejects(
        "[stages]\ntimeout = 0\n",
        Some(2),
        "`timeout` must be a duration from \"1s\" to \"24h\"",
    );
    rejects("[stages]\ntimeout = \"60\"\n", Some(2), "such as \"30m\"");
    rejects(
        "[stages]\nfoo = 1\n",
        Some(2),
        "unknown key `foo` in [stages]",
    );
}

#[test]
fn flaky_settings_parse_and_check_their_ranges() {
    let c = ok("[flaky]\nenabled = false\nreruns = 3\nmax_tests = 0\nbudget_secs = 30\n");
    assert_eq!(
        c.flaky,
        FlakySettings {
            enabled: false,
            reruns: 3,
            max_tests: 0,
            budget_secs: 30,
        }
    );
    rejects(
        "[flaky]\nreruns = 0\n",
        Some(2),
        "`reruns` must be a whole number from 1 to 100",
    );
    rejects(
        "[flaky]\nenabled = \"yes\"\n",
        Some(2),
        "`enabled` must be true or false",
    );
    rejects(
        "[flaky]\nmax_tests = -1\n",
        Some(2),
        "`max_tests` must be a whole number",
    );
    rejects(
        "[flaky]\nbudget = 1\n",
        Some(2),
        "`budget` must be a duration from \"0s\" to \"24h\"",
    );
    rejects(
        "[flaky]\nbudget_s = 1\n",
        Some(2),
        "unknown key `budget_s` in [flaky]",
    );
}

// --- #4606: one way to write a duration ------------------------------------------------------

#[test]
fn flaky_budget_and_its_old_name_budget_secs_give_the_same_result() {
    for (old, new) in [
        ("budget_secs = 30", "budget = \"30s\""),
        ("budget_secs = 120", "budget = \"2m\""),
        ("budget_secs = 0", "budget = \"0s\""),
        ("budget_secs = 86400", "budget = \"24h\""),
    ] {
        let a = ok(&format!("[flaky]\nreruns = 3\n{old}\n"));
        let b = ok(&format!("[flaky]\nreruns = 3\n{new}\n"));
        assert_eq!(a.flaky, b.flaky, "{old} / {new}");
    }
    assert_eq!(ok("[flaky]\nbudget = \"30s\"\n").flaky.budget_secs, 30);
    assert_eq!(ok("[flaky]\nbudget = \"0s\"\n").flaky.budget_secs, 0);
}

#[test]
fn flaky_budget_takes_only_a_duration_in_its_range() {
    for bad in [
        "budget = \"25h\"",
        "budget = 120",
        "budget = \"120\"",
        "budget = \"2 m\"",
        "budget = \"1.5h\"",
        "budget = true",
    ] {
        let text = format!("[flaky]\n{bad}\n");
        rejects(
            &text,
            Some(2),
            "`budget` must be a duration from \"0s\" to \"24h\"",
        );
        rejects(&text, Some(2), "such as \"120s\"");
    }
    // The old name keeps its own form and range.
    rejects(
        "[flaky]\nbudget_secs = \"120s\"\n",
        Some(2),
        "`budget_secs` must be a whole number from 0 to 86400",
    );
    rejects(
        "[flaky]\nbudget_secs = 86401\n",
        Some(2),
        "`budget_secs` must be a whole number from 0 to 86400",
    );
}

#[test]
fn flaky_budget_under_both_names_is_refused_naming_both() {
    for (text, line) in [
        ("[flaky]\nbudget_secs = 120\nbudget = \"2m\"\n", 3),
        ("[flaky]\nbudget = \"2m\"\nbudget_secs = 120\n", 3),
    ] {
        rejects(text, Some(line), "`[flaky] budget_secs`");
        rejects(text, Some(line), "`[flaky] budget`");
        rejects(text, Some(line), "keep only `[flaky] budget`");
    }
}

#[test]
fn a_timeout_takes_a_duration_or_a_bare_number_of_seconds() {
    for t in ["\"30m\"", "\"1800s\"", "1800"] {
        let c = ok(&format!("[stages]\ntimeout = {t}\n"));
        assert_eq!(c.stages.timeout, Some(1800), "[stages] timeout = {t}");

        let c = ok(&format!(
            "[commands]\nbuild = {{ run = \"make\", timeout = {t} }}\n\
             test = [{{ run = \"make test\", timeout = {t} }}]\n"
        ));
        let cmds = c.commands.expect("command mode");
        assert_eq!(
            cmds.option("build", 0),
            (None, Some(1800)),
            "build timeout = {t}"
        );
        assert_eq!(
            cmds.option("test", 0),
            (None, Some(1800)),
            "test timeout = {t}"
        );

        let c = ok(&format!(
            "[[test_when]]\npaths = [\"ios/**\"]\nrun = \"x\"\ntimeout = {t}\n"
        ));
        assert_eq!(
            c.test_when[0].timeout,
            Some(1800),
            "[[test_when]] timeout = {t}"
        );
    }
    assert_eq!(
        ok("[stages]\ntimeout = \"1h\"\n").stages.timeout,
        Some(3600)
    );
    assert_eq!(ok("[stages]\ntimeout = \"1s\"\n").stages.timeout, Some(1));
    assert_eq!(
        ok("[stages]\ntimeout = \"24h\"\n").stages.timeout,
        Some(86_400)
    );
}

#[test]
fn an_invalid_timeout_is_refused_showing_a_valid_one() {
    for t in [
        "\"0s\"",
        "\"25h\"",
        "0",
        "86401",
        "-5",
        "\"30 m\"",
        "\"1.5h\"",
        "\"1800\"",
        "\"30min\"",
        "true",
    ] {
        for (text, line) in [
            (format!("[stages]\ntimeout = {t}\n"), 2),
            (
                format!("[commands]\ntest = [{{ run = \"x\", timeout = {t} }}]\n"),
                2,
            ),
            (
                format!("[[test_when]]\npaths = [\"a/**\"]\nrun = \"x\"\ntimeout = {t}\n"),
                4,
            ),
        ] {
            rejects(
                &text,
                Some(line),
                "`timeout` must be a duration from \"1s\" to \"24h\"",
            );
            rejects(&text, Some(line), "such as \"30m\"");
            rejects(
                &text,
                Some(line),
                "a whole number of seconds from 1 to 86400",
            );
        }
    }
}

#[test]
fn output_settings_parse_and_check_their_ranges() {
    let c = ok("[output]\ncontext_chars = 2000\nmax_failures = 10\n");
    assert_eq!(c.output.context_chars, 2000);
    assert_eq!(c.output.max_failures, 10);
    rejects(
        "[output]\ncontext_chars = 0\n",
        Some(2),
        "`context_chars` must be a whole number from 1",
    );
    rejects(
        "[output]\nlines = 3\n",
        Some(2),
        "unknown key `lines` in [output]",
    );
}

#[test]
fn commands_device_and_inline_tables_parse() {
    let c = ok(r#"[commands]
build = { run = "make", timeout = 900 }
test = ["make test", { run = "go test ./...", reader = "exit-code", timeout = 60 }]
lint = [{ run = "cargo clippy", reader = "cargo" }]
device = ["xcodebuild test"]
"#);
    let cmds = c.commands.expect("command mode");
    assert_eq!(cmds.build, "make");
    assert_eq!(cmds.test, v(&["make test", "go test ./..."]));
    assert_eq!(cmds.lint, v(&["cargo clippy"]));
    assert_eq!(cmds.device, v(&["xcodebuild test"]));
    assert_eq!(cmds.option("build", 0), (None, Some(900)));
    assert_eq!(cmds.option("test", 0), (None, None));
    assert_eq!(
        cmds.option("test", 1),
        (Some(ReaderKind::ExitCode), Some(60))
    );
    assert_eq!(cmds.option("lint", 0), (Some(ReaderKind::Cargo), None));
    assert_eq!(cmds.option("device", 0), (None, None));
}

#[test]
fn commands_device_paths_names_the_code_the_device_commands_cover() {
    let c = ok(r#"[commands]
test = ["make test"]
device = ["xcodebuild test -scheme App"]
device_paths = ["ios/App/**", "ios/AppTests/**"]
"#);
    let cmds = c.commands.expect("command mode");
    assert_eq!(cmds.device_paths, v(&["ios/App/**", "ios/AppTests/**"]));
    // Without it, all code: an empty list.
    let c = ok("[commands]\ndevice = [\"xcodebuild test\"]\n");
    assert!(c.commands.unwrap().device_paths.is_empty());
}

#[test]
fn commands_device_paths_is_checked() {
    rejects(
        "[commands]\ndevice = [\"x\"]\ndevice_paths = []\n",
        Some(3),
        "`device_paths` must be a non-empty array of globs",
    );
    rejects(
        "[commands]\ndevice = [\"x\"]\ndevice_paths = [\"/ios/**\"]\n",
        Some(3),
        "device_paths are globs on the repo-relative path, not empty or absolute, got `/ios/**`",
    );
    rejects(
        "[commands]\ndevice = [\"x\"]\ndevice_paths = [\"ios/**\", \" \"]\n",
        Some(3),
        "device_paths are globs on the repo-relative path",
    );
    rejects(
        "[commands]\ndevice = [\"x\"]\ndevice_paths = \"ios/**\"\n",
        Some(3),
        "`device_paths` must be an array of strings",
    );
    rejects(
        "[commands]\ntest = [\"x\"]\ndevice_paths = [\"ios/**\"]\n",
        None,
        "[commands] `device_paths` names what the `device` commands cover; there are none",
    );
}

#[test]
fn a_command_table_is_checked() {
    rejects(
        "[commands]\ntest = [{ reader = \"cargo\" }]\n",
        Some(2),
        "needs `run`, the command",
    );
    rejects(
        "[commands]\ntest = [{ run = \"x\", reader = \"jest\" }]\n",
        Some(2),
        "`reader` must be \"nextest\", \"cargo\" or \"exit-code\", got `jest`",
    );
    rejects(
        "[commands]\ntest = [{ run = \"x\", shell = \"zsh\" }]\n",
        Some(2),
        "unknown key `shell` in a [commands] `test` command",
    );
    rejects(
        "[commands]\ndevice = \"xcodebuild\"\n",
        Some(2),
        "`device` must be an array of commands",
    );
    rejects(
        "[commands]\ntest = [{ run = \"x\", timeout = 0 }]\n",
        Some(2),
        "`timeout` must be a duration from \"1s\" to \"24h\"",
    );
}

#[test]
fn test_when_takes_stage_reader_and_timeout() {
    let c = ok(r#"[[test_when]]
paths = ["ios/**"]
run = "xcodebuild test"
stage = "device"
reader = "exit-code"
timeout = 1200

[[test_when]]
paths = ["web/**"]
run = "bun test"
"#);
    assert_eq!(c.test_when.len(), 2);
    assert_eq!(c.test_when[0].stage, Stage::Device);
    assert_eq!(c.test_when[0].reader, Some(ReaderKind::ExitCode));
    assert_eq!(c.test_when[0].timeout, Some(1200));
    assert_eq!(c.test_when[1].stage, Stage::Test);
    assert_eq!(c.test_when[1].reader, None);
    assert_eq!(c.test_when[1].timeout, None);
}

#[test]
fn test_when_stage_must_be_test_or_device() {
    rejects(
        "[[test_when]]\npaths = [\"a/**\"]\nrun = \"x\"\nstage = \"lint\"\n",
        Some(4),
        "[[test_when]] `stage` must be \"test\" or \"device\", got `lint`",
    );
    rejects(
        "[[test_when]]\npaths = [\"a/**\"]\nrun = \"x\"\nstage = \"simulator\"\n",
        Some(4),
        "got `simulator`",
    );
}

// --- run_early (#4470) ------------------------------------------------------------------

#[test]
fn test_when_run_early_is_accepted_with_the_device_stage_in_either_order() {
    let c = ok(r#"[[test_when]]
paths = ["App/**"]
stage = "device"
run = "ui-test.sh"
run_early = "ui-test.sh --only-touched"

[[test_when]]
paths = ["Kit/**"]
run_early = "kit-test.sh --smoke"
run = "kit-test.sh"
stage = "device"

[[test_when]]
paths = ["web/**"]
run = "bun test"
"#);
    assert_eq!(
        c.test_when[0].run_early.as_deref(),
        Some("ui-test.sh --only-touched")
    );
    assert_eq!(c.test_when[0].run, "ui-test.sh");
    assert_eq!(
        c.test_when[1].run_early.as_deref(),
        Some("kit-test.sh --smoke")
    );
    assert_eq!(c.test_when[1].stage, Stage::Device);
    assert_eq!(c.test_when[2].run_early, None);
}

#[test]
fn test_when_run_early_is_refused_without_the_device_stage() {
    // No stage: the default, test.
    rejects(
        r#"[[test_when]]
paths = ["a/**"]
run = "x"
run_early = "y"
"#,
        Some(4),
        "[[test_when]] `run_early` needs `stage = \"device\"`",
    );
    rejects(
        r#"[[test_when]]
paths = ["a/**"]
run_early = "y"
run = "x"
stage = "test"
"#,
        Some(3),
        "`run_early` needs `stage = \"device\"`",
    );
}

#[test]
fn test_when_run_early_is_refused_blank() {
    rejects(
        r#"[[test_when]]
paths = ["a/**"]
run = "x"
stage = "device"
run_early = "  "
"#,
        Some(5),
        "[[test_when]] `run_early` must not hold an empty command",
    );
    rejects(
        r#"[[test_when]]
paths = ["a/**"]
run = "x"
stage = "device"
run_early = 3
"#,
        Some(5),
        "`run_early` must be a string",
    );
}

#[test]
fn run_early_is_refused_on_a_commands_command() {
    for key in ["device", "test"] {
        rejects(
            &format!(
                r#"[commands]
{key} = [
  {{ run = "x", run_early = "y" }},
]
"#
            ),
            Some(3),
            "`run_early` is a [[test_when]] key (with `stage = \"device\"`); a [commands] command takes run, reader and timeout",
        );
    }
}

#[test]
fn stage_names_round_trip() {
    for st in Stage::ALL {
        assert_eq!(Stage::parse(st.as_str()), Some(st));
        assert_eq!(st.to_string(), st.as_str());
    }
    assert_eq!(Stage::parse("all"), None);
    for r in [ReaderKind::Nextest, ReaderKind::Cargo, ReaderKind::ExitCode] {
        assert_eq!(ReaderKind::parse(r.as_str()), Some(r));
    }
}

// --- fix_checks_markdown: byte for byte the vc_fix_checks cases of test-verify-config.sh -----

#[test]
fn fix_checks_command_mode_lists_build_each_lint_and_each_test() {
    let c = ok(r#"[commands]
build = "make build"
test = ["make test"]
lint = ["swiftlint lint", "swiftformat . --lint"]
fix = ["swiftformat ."]
"#);
    assert_eq!(
        c.fix_checks_markdown(),
        "- Compile error: `make build`
- Lint error: `swiftlint lint` (limit it to the changed files where the tool allows it)
- Lint error: `swiftformat . --lint` (limit it to the changed files where the tool allows it)
- Failing test: `make test`, narrowed to that one test (skip it when the runner can't select one)"
    );
}

#[test]
fn fix_checks_command_mode_without_build_or_lint() {
    let c = ok("[commands]\ntest = [\"npm test\"]\n");
    assert_eq!(
        c.fix_checks_markdown(),
        "- Failing test: `npm test`, narrowed to that one test (skip it when the runner can't select one)"
    );
    assert_eq!(ok("[commands]\n").fix_checks_markdown(), "");
}

#[test]
fn fix_checks_cargo_mode_with_clippy_args_and_features() {
    let c = ok(r#"clippy_args = ["--all-features", "a b"]

[features]
alpha = ["x", "y"]
beta = ["z"]
"#);
    assert_eq!(
        c.fix_checks_markdown(),
        "- Compile error: `cargo build`
- Clippy error: `cargo clippy -p <crate> --all-targets --all-features a\\ b -- -D warnings`, for the crate the error is in
- Failing test: `cargo nextest run -p <crate> <features> <test name>`, with `<features>` the crate's line below (none when it has no line)
  - alpha: `--features x,y`
  - beta: `--features z`"
    );
}

#[test]
fn fix_checks_cargo_mode_without_a_file() {
    assert_eq!(
        ok("").fix_checks_markdown(),
        "- Compile error: `cargo build`
- Clippy error: `cargo clippy -p <crate> --all-targets -- -D warnings`, for the crate the error is in
- Failing test: `cargo nextest run -p <crate> <features> <test name>`, with `<features>` the crate's line below (none when it has no line)"
    );
}

#[test]
fn fix_checks_is_empty_when_run_checks_is_false() {
    let c =
        ok("[commands]\nbuild = \"make\"\nlint = [\"swiftlint\"]\n\n[fix]\nrun_checks = false\n");
    assert_eq!(c.fix_checks_markdown(), "");
    assert_eq!(ok("[fix]\nrun_checks = false\n").fix_checks_markdown(), "");
}

#[test]
fn bash_printf_q_matches_bash() {
    assert_eq!(bash_printf_q("--all-features"), "--all-features");
    assert_eq!(bash_printf_q("a b"), "a\\ b");
    assert_eq!(bash_printf_q("x'y"), "x\\'y");
    assert_eq!(bash_printf_q(""), "''");
}

// --- workspace_features_args (#4205) -----------------------------------------------------

#[test]
fn workspace_features_args_is_empty_without_features() {
    assert!(ok("").workspace_features_args().is_empty());
    assert!(ok("[features]\n").workspace_features_args().is_empty());
}

#[test]
fn workspace_features_args_qualifies_each_feature_with_its_crate() {
    let c = ok("[features]\nconductor-core = [\"test-helpers\"]\n");
    assert_eq!(
        c.workspace_features_args(),
        v(&["--features", "conductor-core/test-helpers"])
    );
}

#[test]
fn workspace_features_args_is_the_union_of_every_entry_in_order_each_once() {
    let c = ok("[features]\na = [\"x\", \"y\"]\nb = [\"z\", \"a/x\"]\n");
    assert_eq!(
        c.workspace_features_args(),
        v(&["--features", "a/x,a/y,b/z"])
    );
    // The per-crate form is unchanged.
    assert_eq!(c.features_args("a"), v(&["--features", "x,y"]));
}
