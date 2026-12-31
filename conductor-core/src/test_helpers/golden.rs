//! Golden files for outward JSON shapes (#4017): what a surface returns, stored pretty-printed
//! in `<crate>/tests/snapshots/<test file>__<name>.snap`. The test file is a test binary of its
//! own or a module of the crate's `tests/all/main.rs` (#4707).
//!
//! The layout and the `.snap.new` file of a mismatch are insta's, so the pipeline's
//! `precheck-tests.sh` picks them up. The comparison is our own: it walks both trees and names
//! the surface and the field that changed. `UPDATE_GOLDEN=1` rewrites the files on purpose
//! (`docs/development.md`, *Queue contract goldens*). A second test of the same files reads them
//! with [`Goldens::compare_only`], which never writes.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use regex_lite::{Captures, Regex};
use serde_json::Value;

/// What an ID shows as in a golden file: ULID to a name such as `<item alpha#3>`.
pub type IdNames = BTreeMap<String, String>;

/// The most difference lines a failure prints.
const MAX_LINES: usize = 40;

#[derive(Debug, Clone, Copy)]
struct Mode {
    /// Rewrite the golden files instead of comparing.
    update: bool,
    /// Write a `.snap.new` file next to a golden that doesn't match.
    write_new: bool,
}

impl Mode {
    fn from_env() -> Self {
        Mode {
            update: std::env::var("UPDATE_GOLDEN").is_ok_and(|v| v == "1"),
            write_new: std::env::var_os("CI").is_none(),
        }
    }
}

/// The golden files one test checks. Every check runs before [`Goldens::finish`] fails, so one
/// run reports (and writes the `.snap.new` file of) every golden that changed.
pub struct Goldens {
    dir: PathBuf,
    krate: String,
    test_file: String,
    names: IdNames,
    mode: Mode,
    /// Another test file owns the files: see [`Goldens::compare_only`].
    borrowed: bool,
    problems: Vec<String>,
    finished: bool,
}

impl Goldens {
    /// The goldens of test file `test_file` (without `.rs`) of the crate at `manifest_dir`
    /// (`env!("CARGO_MANIFEST_DIR")`).
    pub fn new(manifest_dir: impl AsRef<Path>, test_file: &str) -> Self {
        Self::with_mode(manifest_dir.as_ref(), test_file, Mode::from_env())
    }

    /// The goldens that test file `test_file` of the crate at `manifest_dir` owns, for another
    /// test to compare with. Nothing is written there, whatever `UPDATE_GOLDEN` says.
    pub fn compare_only(manifest_dir: impl AsRef<Path>, test_file: &str) -> Self {
        let mode = Mode {
            update: false,
            write_new: false,
        };
        let mut goldens = Self::with_mode(manifest_dir.as_ref(), test_file, mode);
        goldens.borrowed = true;
        goldens
    }

    fn with_mode(manifest_dir: &Path, test_file: &str, mode: Mode) -> Self {
        Goldens {
            dir: manifest_dir.join("tests").join("snapshots"),
            krate: manifest_dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            test_file: test_file.to_string(),
            names: IdNames::new(),
            mode,
            borrowed: false,
            problems: Vec::new(),
            finished: false,
        }
    }

    /// Also show the IDs of `names` by name. Called once per seeded database.
    pub fn know(&mut self, names: &IdNames) {
        self.names
            .extend(names.iter().map(|(id, name)| (id.clone(), name.clone())));
    }

    /// Compare `actual`, which `surface` returned, with the golden file `name`.
    pub fn check(&mut self, name: &str, surface: &str, actual: &Value) {
        // `precheck-tests.sh` splits the file name at its last `__`.
        assert!(!name.contains("__"), "golden name {name:?} contains '__'");
        let actual = normalise(actual, &self.names);
        let path = self.dir.join(format!("{}__{name}.snap", self.test_file));
        let pending = self
            .dir
            .join(format!("{}__{name}.snap.new", self.test_file));
        if self.mode.update {
            write(&path, &actual);
            let _ = std::fs::remove_file(&pending);
            return;
        }
        let golden = std::fs::read_to_string(&path)
            .map_err(|e| e.to_string())
            .and_then(|text| serde_json::from_str::<Value>(&text).map_err(|e| e.to_string()));
        let mut lines = Vec::new();
        match golden {
            Ok(golden) => diff("", &golden, &actual, &mut lines),
            Err(e) => lines.push(format!("no readable golden file {}: {e}", path.display())),
        }
        if lines.is_empty() {
            if !self.borrowed {
                let _ = std::fs::remove_file(&pending);
            }
            return;
        }
        if self.mode.write_new {
            write(&pending, &actual);
        }
        self.problems
            .extend(lines.into_iter().map(|line| format!("{surface}: {line}")));
    }

    /// Panic with every difference found, if there is one.
    pub fn finish(mut self) {
        let problems = self.take_problems();
        if problems.is_empty() {
            return;
        }
        let cut = problems.len().saturating_sub(MAX_LINES);
        let more = if cut > 0 {
            format!("\n... and {cut} more")
        } else {
            String::new()
        };
        let update = self.update_command();
        let advice = if self.borrowed {
            format!(
                "{} owns these files and this test only compares with them: its output must \
                 match them. If the change is intended, update them with:\n  {update}\nthen make \
                 this output match.",
                self.krate
            )
        } else {
            format!(
                "These outputs are a contract. If the change is intended, update them with:\n  \
                 {update}\nand review the diff."
            )
        };
        panic!(
            "{} difference(s) from the golden files:\n{}{more}\n\n{advice}",
            problems.len(),
            problems[..problems.len() - cut].join("\n"),
        );
    }

    /// The command that rewrites these files: their test binary, or their module of a program
    /// that holds several files. The test file is resolved as the verify run resolves it.
    fn update_command(&self) -> String {
        use crate::pipeline::verify_run::{snapshot_tests, SnapshotTests};
        let krate_dir = self
            .dir
            .parent()
            .and_then(Path::parent)
            .unwrap_or(&self.dir);
        let tests = match snapshot_tests(krate_dir, &self.test_file) {
            SnapshotTests::Program(name) => name,
            SnapshotTests::Module { program, module } => format!("{program} {module}::"),
        };
        format!(
            "UPDATE_GOLDEN=1 cargo test -p {} --test {tests}",
            self.krate
        )
    }

    fn take_problems(&mut self) -> Vec<String> {
        self.finished = true;
        std::mem::take(&mut self.problems)
    }
}

impl Drop for Goldens {
    fn drop(&mut self) {
        if !self.finished && !std::thread::panicking() {
            panic!("Goldens dropped without finish(): its differences were never reported");
        }
    }
}

fn write(path: &Path, value: &Value) {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).unwrap();
    }
    let text = serde_json::to_string_pretty(value).unwrap();
    std::fs::write(path, format!("{text}\n"))
        .unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
}

/// `value` with its object keys sorted and the IDs and times in its strings replaced. Nothing
/// else is changed.
fn normalise(value: &Value, names: &IdNames) -> Value {
    let time = Regex::new(
        r"\d{4}-\d{2}-\d{2}(T\d{2}:\d{2}:\d{2}(\.\d+)?(Z|[+-]\d{2}:\d{2})| \d{2}:\d{2}:\d{2})",
    )
    .unwrap();
    // The local time in `conductor queue fixing`'s message.
    let until = Regex::new(r"\buntil \d{2}:\d{2}\b").unwrap();
    let ulid = Regex::new(r"\b[0-9A-HJKMNP-TV-Z]{26}\b").unwrap();
    let text = |s: &str| -> String {
        let s = time.replace_all(s, "<time>");
        let s = until.replace_all(&s, "until <time>");
        ulid.replace_all(&s, |c: &Captures| {
            names
                .get(&c[0])
                .cloned()
                .unwrap_or_else(|| "<ulid>".to_string())
        })
        .into_owned()
    };
    normalise_with(value, &text)
}

fn normalise_with(value: &Value, text: &dyn Fn(&str) -> String) -> Value {
    match value {
        Value::String(s) => Value::String(text(s)),
        Value::Array(items) => items.iter().map(|v| normalise_with(v, text)).collect(),
        Value::Object(fields) => {
            let sorted: BTreeMap<&String, &Value> = fields.iter().collect();
            Value::Object(
                sorted
                    .into_iter()
                    .map(|(k, v)| (k.clone(), normalise_with(v, text)))
                    .collect(),
            )
        }
        other => other.clone(),
    }
}

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn join(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_string()
    } else {
        format!("{path}.{key}")
    }
}

/// One line per difference between `golden` and `actual`, each starting with the field's path.
fn diff(path: &str, golden: &Value, actual: &Value, out: &mut Vec<String>) {
    let at = if path.is_empty() { "(root)" } else { path };
    match (golden, actual) {
        (Value::Object(g), Value::Object(a)) => {
            for (key, golden) in g {
                match a.get(key) {
                    Some(actual) => diff(&join(path, key), golden, actual, out),
                    None => out.push(format!(
                        "{}: missing (golden has type {})",
                        join(path, key),
                        type_name(golden)
                    )),
                }
            }
            for (key, actual) in a.iter().filter(|(key, _)| !g.contains_key(*key)) {
                out.push(format!(
                    "{}: new field (type {})",
                    join(path, key),
                    type_name(actual)
                ));
            }
        }
        (Value::Array(g), Value::Array(a)) => {
            if g.len() != a.len() {
                out.push(format!(
                    "{at}: array length changed: {} -> {}",
                    g.len(),
                    a.len()
                ));
            }
            for (i, (golden, actual)) in g.iter().zip(a).enumerate() {
                diff(&format!("{path}[{i}]"), golden, actual, out);
            }
        }
        _ if type_name(golden) != type_name(actual) => out.push(format!(
            "{at}: type changed: {} -> {}",
            type_name(golden),
            type_name(actual)
        )),
        _ if golden != actual => out.push(format!(
            "{at}: value changed: {} -> {}",
            short(golden),
            short(actual)
        )),
        _ => {}
    }
}

fn short(value: &Value) -> String {
    const MAX: usize = 160;
    let text = value.to_string();
    if text.chars().count() <= MAX {
        return text;
    }
    let cut: String = text.chars().take(MAX).collect();
    format!("{cut}...")
}

/// Assert that every key in `values`, all from `surface`, has a value other than null somewhere,
/// and every array an element: a field that is null in every golden could change its type
/// unnoticed. Array elements count together (`items[].check.note`). `allow` names the paths that
/// can't be set.
pub fn assert_every_field_seen(surface: &str, values: &[&Value], allow: &[&str]) {
    let mut seen = BTreeMap::new();
    for value in values {
        record_seen("", value, &mut seen);
    }
    let unseen: Vec<&str> = seen
        .iter()
        .filter(|(path, seen)| !**seen && !allow.contains(&path.as_str()))
        .map(|(path, _)| path.as_str())
        .collect();
    assert!(
        unseen.is_empty(),
        "{surface}: null or empty in every golden, so a type change would go unnoticed: {}",
        unseen.join(", ")
    );
}

fn record_seen(path: &str, value: &Value, seen: &mut BTreeMap<String, bool>) {
    let set = match value {
        Value::Null => false,
        Value::Array(items) => !items.is_empty(),
        _ => true,
    };
    *seen.entry(path.to_string()).or_default() |= set;
    match value {
        Value::Array(items) => {
            for item in items {
                record_seen(&format!("{path}[]"), item, seen);
            }
        }
        Value::Object(fields) => {
            for (key, value) in fields {
                record_seen(&join(path, key), value, seen);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const COMPARE: Mode = Mode {
        update: false,
        write_new: true,
    };
    const UPDATE: Mode = Mode {
        update: true,
        write_new: true,
    };

    fn check(dir: &Path, mode: Mode, actual: &Value) -> Vec<String> {
        let mut goldens = Goldens::with_mode(dir, "bin", mode);
        goldens.check("status", "queue status --json", actual);
        goldens.take_problems()
    }

    fn golden() -> Value {
        json!({"items": [{"id": "a", "gate": {"step": "x"}}], "running": true})
    }

    #[test]
    fn each_kind_of_change_names_the_surface_and_the_field() {
        let dir = tempfile::tempdir().unwrap();
        assert!(check(dir.path(), UPDATE, &golden()).is_empty());
        assert!(check(dir.path(), COMPARE, &golden()).is_empty());
        let pending = dir.path().join("tests/snapshots/bin__status.snap.new");
        assert!(!pending.exists());

        let cases: [(Value, &[&str]); 6] = [
            (
                json!({"items": [{"id": "a", "gate": {"name": "x"}}], "running": true}),
                &[
                    "queue status --json: items[0].gate.step: missing (golden has type string)",
                    "queue status --json: items[0].gate.name: new field (type string)",
                ],
            ),
            (
                json!({"items": [{"id": "a", "gate": {"step": "x"}}]}),
                &["queue status --json: running: missing (golden has type boolean)"],
            ),
            (
                json!({"items": [{"id": "a", "gate": {"step": "x"}, "pr": null}], "running": true}),
                &["queue status --json: items[0].pr: new field (type null)"],
            ),
            (
                json!({"items": [{"id": 1, "gate": {"step": "x"}}], "running": true}),
                &["queue status --json: items[0].id: type changed: string -> number"],
            ),
            (
                json!({"items": [{"id": "b", "gate": {"step": "x"}}], "running": true}),
                &[r#"queue status --json: items[0].id: value changed: "a" -> "b""#],
            ),
            (
                json!({"items": [], "running": true}),
                &["queue status --json: items: array length changed: 1 -> 0"],
            ),
        ];
        for (actual, want) in cases {
            assert_eq!(check(dir.path(), COMPARE, &actual), want);
            assert!(pending.exists());
        }

        // A match clears the leftover.
        assert!(check(dir.path(), COMPARE, &golden()).is_empty());
        assert!(!pending.exists());
    }

    #[test]
    fn a_missing_golden_fails_and_writes_the_new_one() {
        let dir = tempfile::tempdir().unwrap();
        let problems = check(dir.path(), COMPARE, &golden());
        assert_eq!(problems.len(), 1);
        assert!(
            problems[0].starts_with("queue status --json: no readable golden file"),
            "{problems:?}"
        );
        let pending = dir.path().join("tests/snapshots/bin__status.snap.new");
        let text = std::fs::read_to_string(pending).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), golden());
        assert!(text.ends_with("}\n"));
    }

    #[test]
    #[should_panic(expected = "UPDATE_GOLDEN=1 cargo test -p")]
    fn finish_names_the_update_command() {
        let dir = tempfile::tempdir().unwrap();
        let mut goldens = Goldens::with_mode(dir.path(), "bin", COMPARE);
        goldens.check("status", "queue status --json", &golden());
        goldens.finish();
    }

    #[test]
    fn the_update_command_names_the_binary_or_the_module_of_all() {
        let dir = tempfile::tempdir().unwrap();
        let krate = dir.path().join("some-crate");
        let command = || {
            let mut goldens = Goldens::compare_only(&krate, "bin");
            goldens.take_problems();
            goldens.update_command()
        };
        assert_eq!(
            command(),
            "UPDATE_GOLDEN=1 cargo test -p some-crate --test bin"
        );
        std::fs::create_dir_all(krate.join("tests/all")).unwrap();
        std::fs::write(krate.join("tests/all/main.rs"), "").unwrap();
        std::fs::write(krate.join("tests/all/bin.rs"), "").unwrap();
        assert_eq!(
            command(),
            "UPDATE_GOLDEN=1 cargo test -p some-crate --test all bin::"
        );
        // A program of its own with the same name wins over the module, as in the verify run.
        std::fs::write(krate.join("tests/bin.rs"), "").unwrap();
        assert_eq!(
            command(),
            "UPDATE_GOLDEN=1 cargo test -p some-crate --test bin"
        );
    }

    #[test]
    fn compare_only_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert!(check(dir.path(), UPDATE, &golden()).is_empty());
        let path = dir.path().join("tests/snapshots/bin__status.snap");
        let pending = dir.path().join("tests/snapshots/bin__status.snap.new");
        let stored = std::fs::read_to_string(&path).unwrap();
        let compare = |name: &str, actual: &Value| {
            let mut goldens = Goldens::compare_only(dir.path(), "bin");
            goldens.check(name, "host", actual);
            goldens.take_problems()
        };

        let changed = json!({"items": [], "running": true});
        assert_eq!(
            compare("status", &changed),
            ["host: items: array length changed: 1 -> 0"]
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), stored);
        assert!(!pending.exists());

        // A missing golden isn't created.
        assert_eq!(compare("other", &golden()).len(), 1);
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );

        // The owner's leftover stays, even on a match.
        std::fs::write(&pending, "owner's").unwrap();
        assert!(compare("status", &golden()).is_empty());
        assert!(pending.exists());
    }

    #[test]
    #[should_panic(expected = "only compares with them")]
    fn compare_only_says_who_owns_the_files() {
        let dir = tempfile::tempdir().unwrap();
        let mut goldens = Goldens::compare_only(dir.path(), "bin");
        goldens.check("status", "host", &golden());
        goldens.finish();
    }

    #[test]
    #[should_panic(expected = "without finish()")]
    fn forgetting_finish_panics() {
        let dir = tempfile::tempdir().unwrap();
        drop(Goldens::with_mode(dir.path(), "bin", COMPARE));
    }

    #[test]
    fn only_ids_and_times_are_normalised() {
        let names = IdNames::from([(
            "01MA2YST0G6MX42R2M9KSPEA79".to_string(),
            "<item alpha#1>".to_string(),
        )]);
        let actual = json!({
            "id": "01MA2YST0G6MX42R2M9KSPEA79",
            "does": "Runs `x 01MA2YST0G6MX42R2M9KSPEA79 --step 01MA3YA7JM7M5CJAD6B7EG1GDX`.",
            "since": "2026-12-18T10:00:00.123456+00:00",
            "sqlite": "2026-12-18 10:00:00",
            "zulu": "at 2026-12-18T10:00:00Z.",
            "message": "being fixed until 14:30: note",
            "null": null,
            "plain": "12:30 release/1.2.3",
            "number": 3,
        });
        assert_eq!(
            normalise(&actual, &names),
            json!({
                "id": "<item alpha#1>",
                "does": "Runs `x <item alpha#1> --step <ulid>`.",
                "since": "<time>",
                "sqlite": "<time>",
                "zulu": "at <time>.",
                "message": "being fixed until <time>: note",
                "null": null,
                "plain": "12:30 release/1.2.3",
                "number": 3,
            })
        );
    }

    #[test]
    fn a_field_set_in_one_value_counts_for_all() {
        let a = json!({"items": [{"note": null}, {"note": "x"}], "pause": null});
        let b = json!({"items": [], "pause": {"reason": "r"}});
        assert_every_field_seen("s", &[&a, &b], &[]);
        assert_every_field_seen("s", &[&json!({"never": null})], &["never"]);
    }

    #[test]
    #[should_panic(expected = "items[].note, tags")]
    fn a_field_never_set_is_named() {
        let value = json!({"items": [{"note": null}], "tags": []});
        assert_every_field_seen("s", &[&value], &[]);
    }
}
