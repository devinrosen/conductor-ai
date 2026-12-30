//! The JSON Schemas of `.conductor/pipeline.toml`, `.conductor/verify.toml` and
//! `~/.conductor/config.toml` (#4425), so that an editor completes and checks them.
//!
//! Each is made from the Rust types that read the file: `pipeline.toml` from
//! [`crate::pipeline::pin`]'s `PipelineConfig`, `config.toml` from [`crate::config::Config`], and
//! `verify.toml`, which a hand-written parser reads, from the types of
//! `pipeline::verify_config::schema_model`. A field's doc comment is its description, and a
//! serde default or an enum's values are in the schema. They are draft-07, which the TOML
//! language server Taplo, and the editor extensions built on it, read.
//!
//! `cargo run --bin gen-config-schemas` writes them to `docs/schemas/`, and a test fails when
//! the committed files are out of date. `conductor pipeline schema <pipeline|verify|config>`
//! prints the one of the running conductor, and reads no settings file.
//!
//! The old setting names (#4605, [`setting_names::RENAMES`]) are added here, because schemars
//! doesn't read serde's `alias`: each is a property of its own, marked deprecated, which the
//! schema refuses together with its new name, as the reader does.

use std::path::{Path, PathBuf};

use schemars::generate::SchemaSettings;
use serde_json::{json, Map, Value};

use crate::pipeline::setting_names::{self, SettingsFile};

/// One of the three settings files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsSchema {
    /// `.conductor/pipeline.toml`.
    Pipeline,
    /// `.conductor/verify.toml`.
    Verify,
    /// `~/.conductor/config.toml`.
    Config,
}

/// The command that writes the committed schemas.
pub const REGENERATE: &str = "cargo run --bin gen-config-schemas";

impl SettingsSchema {
    /// The three, in the order the files are written.
    pub const ALL: [SettingsSchema; 3] = [
        SettingsSchema::Pipeline,
        SettingsSchema::Verify,
        SettingsSchema::Config,
    ];

    /// `pipeline`, `verify` or `config`: the name `conductor pipeline schema` takes, and the
    /// committed file's name without `.json`.
    pub fn name(self) -> &'static str {
        match self {
            SettingsSchema::Pipeline => "pipeline",
            SettingsSchema::Verify => "verify",
            SettingsSchema::Config => "config",
        }
    }

    /// The settings file the schema is for, as a person finds it.
    pub fn settings_file(self) -> &'static str {
        match self {
            SettingsSchema::Pipeline => SettingsFile::Pipeline.path(),
            SettingsSchema::Verify => SettingsFile::Verify.path(),
            SettingsSchema::Config => "~/.conductor/config.toml",
        }
    }

    /// The file of [`setting_names::RENAMES`] whose old names the schema takes, if any.
    fn renames(self) -> Option<SettingsFile> {
        match self {
            SettingsSchema::Pipeline => Some(SettingsFile::Pipeline),
            SettingsSchema::Verify => Some(SettingsFile::Verify),
            SettingsSchema::Config => None,
        }
    }
}

/// The JSON Schema of `kind`'s file.
pub fn schema(kind: SettingsSchema) -> Value {
    let generator = SchemaSettings::draft07().into_generator();
    let root = match kind {
        SettingsSchema::Pipeline => {
            generator.into_root_schema_for::<crate::pipeline::pin::PipelineConfig>()
        }
        SettingsSchema::Verify => generator
            .into_root_schema_for::<crate::pipeline::verify_config::schema_model::VerifyToml>(),
        SettingsSchema::Config => generator.into_root_schema_for::<crate::config::Config>(),
    };
    let mut value = root.to_value();
    if let Some(object) = value.as_object_mut() {
        object.insert("title".to_string(), json!(kind.settings_file()));
    }
    strip_table_defaults(&mut value);
    if let Some(file) = kind.renames() {
        add_old_names(&mut value, file);
    }
    if kind == SettingsSchema::Config {
        add_old_fix_keys(&mut value);
    }
    value
}

/// [`schema`] as the committed file has it: pretty JSON with a final newline.
pub fn render(kind: SettingsSchema) -> String {
    let mut text = serde_json::to_string_pretty(&schema(kind)).expect("a schema is JSON");
    text.push('\n');
    text
}

/// The committed schemas, `docs/schemas/<name>.json`, with what each must hold.
pub fn generated_files() -> Vec<(PathBuf, String)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/schemas");
    SettingsSchema::ALL
        .into_iter()
        .map(|kind| (dir.join(format!("{}.json", kind.name())), render(kind)))
        .collect()
}

/// The keys of a schema object whose values are schemas, each a map of names to schemas.
const SCHEMA_MAPS: [&str; 2] = ["properties", "definitions"];
/// The keys of a schema object whose value is one schema.
const SCHEMA_ONE: [&str; 3] = ["additionalProperties", "items", "not"];
/// The keys of a schema object whose value is a list of schemas.
const SCHEMA_LISTS: [&str; 3] = ["allOf", "anyOf", "oneOf"];

/// Drop the `default` of a table and of an unset option: a table's default is every key's,
/// which the keys show one by one, and it may hold this machine's paths (`[general]
/// workspace_root`). A default of `null` means "unset", which TOML can't write.
fn strip_table_defaults(schema: &mut Value) {
    let Some(object) = schema.as_object_mut() else {
        return;
    };
    if object
        .get("default")
        .is_some_and(|d| d.is_null() || d.is_object())
    {
        object.remove("default");
    }
    for key in SCHEMA_MAPS {
        if let Some(map) = object.get_mut(key).and_then(Value::as_object_mut) {
            map.values_mut().for_each(strip_table_defaults);
        }
    }
    for key in SCHEMA_ONE {
        if let Some(sub) = object.get_mut(key) {
            strip_table_defaults(sub);
        }
    }
    for key in SCHEMA_LISTS {
        if let Some(list) = object.get_mut(key).and_then(Value::as_array_mut) {
            list.iter_mut().for_each(strip_table_defaults);
        }
    }
}

/// The JSON pointer of the object schema that `pointer` stands for: through a `$ref`, the
/// items of an array (a list of rules, `[[queue.hold_merge]]`) and the branch of an `anyOf`
/// that isn't `null` (an optional table). `None` when it isn't a table.
fn table_at(root: &Value, mut pointer: String) -> Option<String> {
    for _ in 0..16 {
        let schema = root.pointer(&pointer)?;
        if schema.get("properties").is_some() {
            return Some(pointer);
        }
        if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
            pointer = reference.strip_prefix('#')?.to_string();
            continue;
        }
        if schema.get("items").is_some_and(Value::is_object) {
            pointer.push_str("/items");
            continue;
        }
        let branch = SCHEMA_LISTS.into_iter().find_map(|key| {
            let list = schema.get(key)?.as_array()?;
            let i = list.iter().position(|s| s != &json!({ "type": "null" }))?;
            Some(format!("{key}/{i}"))
        })?;
        pointer = format!("{pointer}/{branch}");
    }
    None
}

/// The pointer of the table `table` (outermost first, the root when empty) in `root`.
pub(crate) fn table_pointer(root: &Value, table: &[&str]) -> Option<String> {
    let mut pointer = table_at(root, String::new())?;
    for name in table {
        pointer = table_at(root, format!("{pointer}/properties/{name}"))?;
    }
    Some(pointer)
}

/// Add each old name of `file` (#4605) to its table, as a copy of its new name's schema marked
/// deprecated unless the types have it already (verify's model, whose old names take old
/// values), and refuse the two names together, as the reader does. An old name stands in for
/// a required new one.
fn add_old_names(root: &mut Value, file: SettingsFile) {
    for rename in setting_names::RENAMES.iter().filter(|r| r.file == file) {
        let pointer = table_pointer(root, rename.table).unwrap_or_else(|| {
            panic!(
                "the schema of {} has no table {:?} for `{}`",
                file.path(),
                rename.table,
                rename.old
            )
        });
        let table = root
            .pointer_mut(&pointer)
            .and_then(Value::as_object_mut)
            .expect("table_pointer points at an object");
        let properties = table
            .get_mut("properties")
            .and_then(Value::as_object_mut)
            .expect("a table has properties");
        let new = properties.get(rename.new).cloned().unwrap_or_else(|| {
            panic!(
                "the schema of {} has no `{}` for its old name `{}`",
                file.path(),
                rename.new,
                rename.old
            )
        });
        let schema = if rename.part {
            part_name_schema(rename.new)
        } else {
            old_name_schema(new, rename.new)
        };
        add_old_name(table, rename.old, rename.new, schema);
    }
}

/// Add the old name `old` of `new` to `table`, as `schema` unless the types have it already,
/// and refuse the two names together, as the reader does. An old name stands in for a required
/// new one.
fn add_old_name(table: &mut Map<String, Value>, old: &str, new: &str, schema: Value) {
    let properties = table
        .get_mut("properties")
        .and_then(Value::as_object_mut)
        .expect("a table has properties");
    if !properties.contains_key(old) {
        properties.insert(old.to_string(), schema);
    }
    let mut rules = vec![json!({ "not": { "required": [old, new] } })];
    if let Some(required) = table.get_mut("required").and_then(Value::as_array_mut) {
        if let Some(i) = required.iter().position(|n| n == new) {
            required.remove(i);
            rules.push(json!({
                "anyOf": [{ "required": [new] }, { "required": [old] }]
            }));
        }
        if required.is_empty() {
            table.remove("required");
        }
    }
    let all_of = table
        .entry("allOf")
        .or_insert_with(|| Value::Array(Vec::new()));
    if let Some(list) = all_of.as_array_mut() {
        list.extend(rules);
    }
}

/// The old names of `fixes` in config.toml's `[queue.watch_modes.<name>]` (#4629), which has no
/// table of renames: added to its table as pipeline.toml's are from theirs.
fn add_old_fix_keys(root: &mut Value) {
    let table = root
        .pointer_mut("/definitions/WatchModeTable")
        .and_then(Value::as_object_mut)
        .expect("the config schema has WatchModeTable");
    for old in crate::queue::watch::OLD_FIX_KEYS {
        add_old_name(table, old, "fixes", part_name_schema("fixes"));
    }
}

/// The schema of an old name that is a part of `new_name` (a [`setting_names::Rename::part`]):
/// a whole number, 0 meaning `"none"`, marked deprecated.
fn part_name_schema(new_name: &str) -> Value {
    json!({
        "description": format!(
            "Old name of a part of `{new_name}`; still read, 0 meaning \"none\". Don't set it \
             with `{new_name}`."
        ),
        "type": "integer",
        "minimum": 0,
        "maximum": u32::MAX,
        "deprecated": true,
    })
}

/// The schema of an old name: its new name's, `new`, marked deprecated.
fn old_name_schema(new: Value, new_name: &str) -> Value {
    let mut schema = match new {
        Value::Object(mut object) => {
            // A `$ref` takes no siblings in draft-07, so a bare one is wrapped.
            if let Some(reference) = object.remove("$ref") {
                object.insert("allOf".to_string(), json!([{ "$ref": reference }]));
            }
            object
        }
        _ => Map::new(),
    };
    schema.insert(
        "description".to_string(),
        json!(format!(
            "Old name of `{new_name}`; still read. Don't set both."
        )),
    );
    schema.insert("deprecated".to_string(), json!(true));
    Value::Object(schema)
}

#[cfg(test)]
mod tests;
