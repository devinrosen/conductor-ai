//! The schemas agree with the readers of the three files (#4425): what a reader refuses, the
//! schema refuses, and what it reads, the schema accepts.

use std::path::{Path, PathBuf};

use serde_json::Value;

use super::*;
use crate::pipeline::pin::parse_pipeline_toml;
use crate::pipeline::setting_names::RENAMES;
use crate::pipeline::verify_config::parse_verify_config;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// A TOML file as the JSON a schema checks.
fn json_of(text: &str) -> Value {
    let value: toml::Value = toml::from_str(text).unwrap_or_else(|e| panic!("{e}\n{text}"));
    serde_json::to_value(value).expect("TOML is JSON")
}

/// Why `kind`'s schema refuses `text`: empty when it fits.
fn schema_errors(kind: SettingsSchema, text: &str) -> Vec<String> {
    let schema = schema(kind);
    let validator = jsonschema::draft7::new(&schema).expect("the schema compiles");
    let instance = json_of(text);
    let mut errors = Vec::new();
    for error in validator.iter_errors(&instance) {
        errors.push(error.to_string());
    }
    errors
}

/// Why `kind`'s reader refuses `text`, if it does.
fn reader_error(kind: SettingsSchema, text: &str) -> Option<String> {
    match kind {
        SettingsSchema::Pipeline => parse_pipeline_toml(text, "pipeline.toml")
            .err()
            .map(|e| e.to_string()),
        SettingsSchema::Verify => parse_verify_config(text, "verify.toml")
            .err()
            .map(|e| e.to_string()),
        SettingsSchema::Config => crate::config::parse_config_text(text, Path::new("config.toml"))
            .err()
            .map(|e| e.to_string()),
    }
}

/// `text` fits `kind`'s schema and its reader reads it.
fn assert_fits_and_reads(kind: SettingsSchema, text: &str, what: &str) {
    let errors = schema_errors(kind, text);
    assert!(errors.is_empty(), "{what} doesn't fit: {errors:?}\n{text}");
    if let Some(e) = reader_error(kind, text) {
        panic!("{what} isn't read: {e}\n{text}");
    }
}

/// `text` doesn't fit `kind`'s schema, and its reader refuses it.
fn assert_both_refuse(kind: SettingsSchema, text: &str) {
    assert!(
        !schema_errors(kind, text).is_empty(),
        "the schema accepts:\n{text}"
    );
    assert!(
        reader_error(kind, text).is_some(),
        "the reader accepts:\n{text}"
    );
}

#[test]
fn committed_schemas_are_up_to_date() {
    for (path, expected) in generated_files() {
        let committed = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(
            committed == expected,
            "{} is out of date. Run `{REGENERATE}` and commit the result.",
            path.display()
        );
    }
}

#[test]
fn the_schemas_are_draft_07_and_name_their_file() {
    for kind in SettingsSchema::ALL {
        let schema = schema(kind);
        assert_eq!(
            schema["$schema"], "http://json-schema.org/draft-07/schema#",
            "{kind:?}"
        );
        assert_eq!(schema["title"], kind.settings_file(), "{kind:?}");
        assert!(
            schema.get("$defs").is_none(),
            "{kind:?}: draft-07 uses definitions"
        );
        let description = schema["description"].as_str().unwrap_or_default();
        assert!(!description.is_empty(), "{kind:?} has no description");
    }
}

#[test]
fn this_repos_pipeline_toml_and_verify_toml_fit() {
    let root = repo_root();
    for (kind, file) in [
        (SettingsSchema::Pipeline, ".conductor/pipeline.toml"),
        (SettingsSchema::Verify, ".conductor/verify.toml"),
    ] {
        let text = read(&root.join(file));
        assert!(
            text.starts_with(&format!("#:schema ../docs/schemas/{}.json\n", kind.name())),
            "{file} starts with its #:schema line"
        );
        assert_fits_and_reads(kind, &text, file);
    }
}

/// The ```toml blocks of `markdown` whose first line is `marker`, with their line numbers.
fn marked_blocks(markdown: &str, marker: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut lines = markdown.lines().enumerate();
    while let Some((n, line)) = lines.next() {
        if line.trim() != "```toml" {
            continue;
        }
        let body: Vec<&str> = lines
            .by_ref()
            .map(|(_, l)| l)
            .take_while(|l| l.trim() != "```")
            .collect();
        if body.first().is_some_and(|first| first.trim() == marker) {
            out.push((n + 2, body.join("\n")));
        }
    }
    out
}

#[test]
fn readme_whole_file_examples_fit_and_are_read() {
    let readme = read(&repo_root().join("pipeline/README.md"));
    for (kind, marker, floor) in [
        (SettingsSchema::Pipeline, "# .conductor/pipeline.toml", 20),
        (SettingsSchema::Verify, "# .conductor/verify.toml", 9),
    ] {
        let blocks = marked_blocks(&readme, marker);
        assert!(
            blocks.len() >= floor,
            "found {} blocks starting with `{marker}`, expected at least {floor}",
            blocks.len()
        );
        for (line, text) in blocks {
            assert_fits_and_reads(kind, &text, &format!("pipeline/README.md:{line}"));
        }
    }
}

#[test]
fn pipeline_toml_a_misspelled_key_and_a_wrong_type_are_refused() {
    let kind = SettingsSchema::Pipeline;
    // A misspelled key, in the root and in a table.
    assert_both_refuse(kind, "bse = \"0.48.0\"\n");
    assert_both_refuse(kind, "base = \"0.48.0\"\n[agents]\nisolat = true\n");
    assert_both_refuse(kind, "[agent]\nisolate = true\n");
    assert_both_refuse(
        kind,
        "[[queue.hold_merge]]\nbase_branch = \"r/*\"\nreasn = \"QA\"\n",
    );
    // A value of the wrong type, or one the reader refuses.
    assert_both_refuse(kind, "[agents]\nisolate = \"yes\"\n");
    assert_both_refuse(kind, "[queue]\ngive_back_slot_after = 120\n");
    assert_both_refuse(kind, "[review]\ndelivery = \"email\"\n");
    assert_both_refuse(kind, "[cache_ttl]\nimplement = \"10m\"\n");
    assert_both_refuse(kind, "base = \"v0.48\"\n");
}

#[test]
fn pipeline_toml_a_key_under_a_table_with_free_names_fits() {
    let kind = SettingsSchema::Pipeline;
    assert_fits_and_reads(
        kind,
        "[models]\nsome-new-agent = \"claude-opus-5-5\"\n",
        "models",
    );
    assert_fits_and_reads(kind, "[cache_ttl]\nsome-new-agent = \"5m\"\n", "cache_ttl");
    assert_fits_and_reads(
        kind,
        "[step_pools]\nsome-new-step = \"gpu\"\n",
        "step_pools",
    );
}

#[test]
fn verify_toml_a_misspelled_key_and_a_wrong_type_are_refused() {
    let kind = SettingsSchema::Verify;
    // A misspelled key, in the root and in a table.
    assert_both_refuse(kind, "crate = [\"a\"]\n");
    assert_both_refuse(kind, "[flaky]\nenabld = true\n");
    assert_both_refuse(kind, "[commands]\ntests = [\"make test\"]\n");
    assert_both_refuse(
        kind,
        "[commands]\ntest = [{ run = \"t\", timout = \"1m\" }]\n",
    );
    assert_both_refuse(
        kind,
        "[[test_when]]\npaths = [\"a/**\"]\nrun = \"t\"\nrepeats = 2\n",
    );
    // A value of the wrong type, or one the reader refuses.
    assert_both_refuse(kind, "[output]\nmax_failures = \"200\"\n");
    assert_both_refuse(kind, "[review]\ninclude_conductor = \"yes\"\n");
    assert_both_refuse(kind, "[commands]\ntest = \"make test\"\n");
    assert_both_refuse(kind, "[stages]\ntimeout = \"30 min\"\n");
    assert_both_refuse(kind, "[flaky]\nbudget = 120\n");
    assert_both_refuse(kind, "checks_after_review = \"fast\"\n");
    assert_both_refuse(kind, "[review]\nfiles_are_code = \"listed\"\n");
}

#[test]
fn verify_toml_a_key_under_a_table_with_free_names_fits() {
    let kind = SettingsSchema::Verify;
    assert_fits_and_reads(kind, "[features]\nmy-crate = [\"x\"]\n", "features");
    assert_fits_and_reads(
        kind,
        "[smoke_inputs]\nmy-flow = [\"repo=r\"]\n",
        "smoke_inputs",
    );
    assert_fits_and_reads(
        kind,
        "[path_crates]\n\"src/\" = [\"my-crate\"]\n",
        "path_crates",
    );
    assert_fits_and_reads(
        kind,
        "[path_tests.\"src/\"]\nmy-crate = \"test(foo)\"\n",
        "path_tests",
    );
}

#[test]
fn config_toml_a_misspelled_key_and_a_wrong_type_are_refused() {
    let kind = SettingsSchema::Config;
    // A misspelled key where the reader refuses one.
    assert_both_refuse(kind, "[queue.priority]\nreveiw = 1\n");
    assert_both_refuse(kind, "[repos.r.queue.priority]\nmax_wiat = \"5m\"\n");
    assert_both_refuse(kind, "[queue.watch_modes.focus]\nretri = true\n");
    // A value of the wrong type, or one the reader refuses.
    assert_both_refuse(kind, "[general]\nkeep_awake = \"yes\"\n");
    assert_both_refuse(kind, "[queue]\nmax_concurrent = \"2\"\n");
    assert_both_refuse(kind, "[queue.priority]\nmerge = 12\n");
    assert_both_refuse(kind, "[queue]\nstall_margin = 0.5\n");
    assert_both_refuse(kind, "[[notify.hooks]]\nrun = \"x.sh\"\n");
    assert_both_refuse(kind, "[web]\nport = 8080\n");
}

#[test]
fn config_toml_a_key_under_a_table_with_free_names_fits() {
    let kind = SettingsSchema::Config;
    assert_fits_and_reads(kind, "[repos.any-slug]\nqueue_check = true\n", "repos");
    assert_fits_and_reads(kind, "[queue.pools]\ngpu = 2\n", "queue.pools");
    assert_fits_and_reads(kind, "[runtimes.mine]\ntype = \"script\"\n", "runtimes");
    assert_fits_and_reads(
        kind,
        "[repos.r.models]\nimplement = \"opus\"\n",
        "repo models",
    );
}

#[test]
fn config_toml_an_unknown_key_the_reader_accepts_fits() {
    let kind = SettingsSchema::Config;
    // Tables without a fixed list of keys ignore an unknown one, and so does the schema.
    assert_fits_and_reads(kind, "[general]\nsome_future_key = 1\n", "general");
    assert_fits_and_reads(kind, "[tui]\ntheme = \"dark\"\n", "a table of the TUI");
    // An empty `[web]`, or one with only `[web.push]`, loads with a warning.
    assert_fits_and_reads(kind, "[web]\n", "empty web");
    assert_fits_and_reads(kind, "[web.push]\nvapid_public_key = \"k\"\n", "web.push");
}

/// The files of `kind`'s all-keys fixture: several for verify, whose modes exclude each other.
fn all_keys_fixtures(kind: SettingsSchema) -> Vec<PathBuf> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/settings_schema/fixtures");
    let names: &[&str] = match kind {
        SettingsSchema::Pipeline => &["pipeline-all-keys.toml"],
        SettingsSchema::Verify => &[
            "verify-all-keys-cargo.toml",
            "verify-all-keys-commands.toml",
        ],
        SettingsSchema::Config => &["config-all-keys.toml"],
    };
    names.iter().map(|n| dir.join(n)).collect()
}

#[test]
fn every_all_keys_fixture_fits_and_is_read() {
    for kind in SettingsSchema::ALL {
        for path in all_keys_fixtures(kind) {
            assert_fits_and_reads(kind, &read(&path), &path.display().to_string());
        }
    }
}

/// Every property of `schema` that isn't deprecated, as a path: a key, `*` for any key of a
/// table with free names and `[]` for any element of a list.
fn property_paths(root: &Value) -> Vec<Vec<String>> {
    fn walk(root: &Value, schema: &Value, path: &mut Vec<String>, out: &mut Vec<Vec<String>>) {
        assert!(path.len() < 16, "the schema nests too deep at {path:?}");
        let Some(object) = schema.as_object() else {
            return;
        };
        if let Some(reference) = object.get("$ref").and_then(Value::as_str) {
            let pointer = reference.strip_prefix('#').expect("a local $ref");
            let target = root.pointer(pointer).expect("the $ref exists");
            walk(root, target, path, out);
        }
        if let Some(properties) = object.get("properties").and_then(Value::as_object) {
            for (name, sub) in properties {
                if sub.get("deprecated") == Some(&Value::Bool(true)) {
                    continue;
                }
                path.push(name.clone());
                out.push(path.clone());
                walk(root, sub, path, out);
                path.pop();
            }
        }
        if let Some(sub) = object.get("additionalProperties").filter(|s| s.is_object()) {
            path.push("*".to_string());
            out.push(path.clone());
            walk(root, sub, path, out);
            path.pop();
        }
        if let Some(sub) = object.get("items").filter(|s| s.is_object()) {
            path.push("[]".to_string());
            walk(root, sub, path, out);
            path.pop();
        }
        for key in ["allOf", "anyOf", "oneOf"] {
            for sub in object
                .get(key)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                walk(root, sub, path, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut Vec::new(), &mut out);
    out.sort();
    out.dedup();
    out
}

/// Whether `value` has `path`, as [`property_paths`] writes one.
fn has_path(value: &Value, path: &[String]) -> bool {
    let Some((first, rest)) = path.split_first() else {
        return true;
    };
    match first.as_str() {
        "*" => value
            .as_object()
            .is_some_and(|m| m.values().any(|v| has_path(v, rest))),
        "[]" => value
            .as_array()
            .is_some_and(|a| a.iter().any(|v| has_path(v, rest))),
        key => value
            .as_object()
            .and_then(|m| m.get(key))
            .is_some_and(|v| has_path(v, rest)),
    }
}

#[test]
fn every_property_of_the_schema_is_in_an_all_keys_fixture() {
    for kind in SettingsSchema::ALL {
        let fixtures: Vec<Value> = all_keys_fixtures(kind)
            .iter()
            .map(|p| json_of(&read(p)))
            .collect();
        let paths = property_paths(&schema(kind));
        assert!(paths.len() > 20, "{kind:?}: only {} paths", paths.len());
        let missing: Vec<String> = paths
            .iter()
            .filter(|path| !fixtures.iter().any(|f| has_path(f, path)))
            .map(|path| path.join("."))
            .collect();
        assert!(
            missing.is_empty(),
            "{kind:?}: the all-keys fixture lacks {missing:?}; add each key to {:?}",
            all_keys_fixtures(kind)
        );
    }
}

#[test]
fn the_coverage_walk_finds_a_key_missing_from_a_fixture() {
    // The walk the test above makes, on a fixture without `[agents] short_cache`.
    let schema = schema(SettingsSchema::Pipeline);
    let fixture = json_of(&read(&all_keys_fixtures(SettingsSchema::Pipeline)[0]));
    let mut without = fixture.clone();
    without["agents"]
        .as_object_mut()
        .unwrap()
        .remove("short_cache");
    let path = vec!["agents".to_string(), "short_cache".to_string()];
    assert!(property_paths(&schema).contains(&path));
    assert!(has_path(&fixture, &path));
    assert!(!has_path(&without, &path));
}

#[test]
fn every_old_setting_name_is_in_the_schema_and_marked_deprecated() {
    for rename in RENAMES {
        let kind = match rename.file {
            SettingsFile::Pipeline => SettingsSchema::Pipeline,
            SettingsFile::Verify => SettingsSchema::Verify,
        };
        let schema = schema(kind);
        let pointer = table_pointer(&schema, rename.table).expect("the table is in the schema");
        let properties = &schema.pointer(&pointer).unwrap()["properties"];
        assert!(
            properties.get(rename.new).is_some(),
            "{kind:?}: no `{}`",
            rename.new
        );
        assert_eq!(
            properties[rename.old]["deprecated"],
            Value::Bool(true),
            "{kind:?}: `{}` is not a deprecated property of {:?}",
            rename.old,
            rename.table
        );
    }
}

#[test]
fn an_old_name_fits_alone_and_not_with_its_new_name() {
    let pipeline = SettingsSchema::Pipeline;
    assert_fits_and_reads(pipeline, "[ci]\npr_checks = false\n", "pr_checks");
    assert_fits_and_reads(pipeline, "[resources]\nui-test = \"gpu\"\n", "resources");
    assert_fits_and_reads(
        pipeline,
        "[[queue.hold_merge]]\nbase = \"release/*\"\nreason = \"QA\"\n",
        "base",
    );
    assert_both_refuse(pipeline, "[ci]\npr_checks = false\nruns_on_prs = false\n");
    assert_both_refuse(pipeline, "[[queue.hold_merge]]\nreason = \"QA\"\n");

    let verify = SettingsSchema::Verify;
    assert_fits_and_reads(verify, "after_review = \"quick\"\n", "after_review");
    assert_fits_and_reads(verify, "[review]\ncode = \"listed\"\n", "code");
    assert_fits_and_reads(verify, "[review]\ndetect_diff = \"full\"\n", "detect_diff");
    assert_fits_and_reads(verify, "[flaky]\nbudget_secs = 90\n", "budget_secs");
    assert_both_refuse(
        verify,
        "after_review = \"quick\"\nchecks_after_review = \"quick\"\n",
    );
    // An old name takes only the old values.
    assert_both_refuse(verify, "[review]\ncode = \"if-listed\"\n");
    assert_both_refuse(verify, "[flaky]\nbudget_secs = \"90s\"\n");
}

#[test]
fn fixes_and_its_old_names_fit_as_the_readers_take_them() {
    for (kind, table) in [
        (SettingsSchema::Pipeline, "[queue.agent]"),
        (SettingsSchema::Config, "[queue.watch_modes.night]"),
    ] {
        for value in ["\"none\"", "{ attempts = 2, longest = \"30m\" }"] {
            let text = format!("{table}\nfixes = {value}\n");
            assert_fits_and_reads(kind, &text, &text);
        }
        let old = format!("{table}\nfix_attempts = 2\nfix_hours = 0\n");
        assert_fits_and_reads(kind, &old, &old);
        for bad in [
            "fixes = { attempts = 1 }",
            "fixes = { longest = \"1h\" }",
            "fixes = { attempts = 0, longest = \"1h\" }",
            "fixes = { attempts = 1, longest = 1 }",
            "fixes = \"never\"",
            "fix_hours = 1\nfixes = \"none\"",
            "fix_attempts = -1",
        ] {
            assert_both_refuse(kind, &format!("{table}\n{bad}\n"));
        }
    }
    let schema = schema(SettingsSchema::Config);
    let properties = &schema["definitions"]["WatchModeTable"]["properties"];
    for old in crate::queue::watch::OLD_FIX_KEYS {
        assert_eq!(properties[old]["deprecated"], Value::Bool(true), "{old}");
    }
}

#[test]
fn the_config_schema_holds_no_path_of_this_machine() {
    let text = render(SettingsSchema::Config);
    assert!(text.contains("\"default\": \"~/.conductor/workspaces\""));
    let home = crate::config::conductor_dir().display().to_string();
    assert!(!text.contains(&home), "{home} is in the schema");
}
