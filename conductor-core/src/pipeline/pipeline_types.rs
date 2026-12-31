//! The JSON Schemas of the merge check's two documents, the facts ([`PrFacts`]) and the rules'
//! decision ([`Decision`]), and the Python module with their types, which the rules import (#4126).
//!
//! All three are made from the Rust types. `cargo run --bin gen-pipeline-types` writes them, and a
//! test fails when the committed files are out of date.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use schemars::generate::SchemaSettings;
use schemars::JsonSchema;
use serde_json::Value;

use super::pr_facts::PrFacts;
use super::pr_ready::Decision;

/// The command that writes the committed files.
pub const REGENERATE: &str = "cargo run --bin gen-pipeline-types";

const PYTHON_HEADER: &str = r#""""The types of the merge check's facts and decision (#4126).

Generated from the Rust types by `cargo run --bin gen-pipeline-types`. Don't edit it.
"""

from __future__ import annotations

from typing import Any, List, Literal, Optional, TypedDict, Union
"#;

/// The JSON Schema of a document as conductor writes it: every key is there, unless it is left out
/// when it is empty.
fn schema<T: JsonSchema>() -> Value {
    SchemaSettings::draft07()
        .for_serialize()
        .into_generator()
        .into_root_schema_for::<T>()
        .to_value()
}

/// The committed files, from the repo's root, with what each must hold.
pub fn generated_files() -> Vec<(PathBuf, String)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let facts = schema::<PrFacts>();
    let decision = schema::<Decision>();
    let module = python_module(&[&facts, &decision]);
    vec![
        (root.join("pipeline/pr-facts.schema.json"), pretty(&facts)),
        (
            root.join("pipeline/pr-ready-decision.schema.json"),
            pretty(&decision),
        ),
        (root.join(".conductor/scripts/pr_ready_types.py"), module),
    ]
}

fn pretty(schema: &Value) -> String {
    let mut text = serde_json::to_string_pretty(schema).expect("a schema is JSON");
    text.push('\n');
    text
}

/// A type for each schema and each of its definitions, sorted by name.
fn python_module(schemas: &[&Value]) -> String {
    let mut types: BTreeMap<&str, &Value> = BTreeMap::new();
    for schema in schemas {
        let definitions = schema["definitions"].as_object().into_iter().flatten();
        let named = definitions.map(|(name, value)| (name.as_str(), value));
        let root = schema["title"].as_str().map(|title| (title, *schema));
        for (name, value) in named.chain(root) {
            if let Some(other) = types.insert(name, value) {
                assert_eq!(other, value, "two documents have a different {name}");
            }
        }
    }
    let mut out = PYTHON_HEADER.to_string();
    for (name, schema) in types {
        push_type(&mut out, name, schema);
    }
    out
}

/// An enum is a `Literal`, one with data a `Union` of a class for each kind, and a struct a class.
fn push_type(out: &mut String, name: &str, schema: &Value) {
    let names = strings(schema);
    if !names.is_empty() {
        out.push_str("\n\n");
        push_comment(out, "", schema);
        out.push_str(&format!("{name} = {}\n", literal(&names)));
        return;
    }
    let Some(variants) = schema["oneOf"].as_array() else {
        push_class(out, name, schema);
        return;
    };
    let mut classes = Vec::new();
    for variant in variants {
        let kind = strings(&variant["properties"]["kind"]).concat();
        let class = format!("{name}{}", pascal_case(&kind));
        push_class(out, &class, variant);
        classes.push(class);
    }
    out.push_str("\n\n");
    push_comment(out, "", schema);
    out.push_str(&format!("{name} = Union[{}]\n", classes.join(", ")));
}

/// A `TypedDict`. The keys that can be left out are in a class of their own, which it extends:
/// Python 3.9 has no `NotRequired`.
fn push_class(out: &mut String, name: &str, schema: &Value) {
    let required: Vec<&str> = schema["required"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let fields = schema["properties"].as_object().into_iter().flatten();
    let (always, optional): (Vec<_>, Vec<_>) =
        fields.partition(|(key, _)| required.contains(&key.as_str()));
    let mut base = "TypedDict".to_string();
    if !optional.is_empty() {
        base = format!("_{name}Optional");
        out.push_str(&format!("\n\nclass {base}(TypedDict, total=False):\n"));
        push_fields(out, &optional);
    }
    out.push_str("\n\n");
    push_comment(out, "", schema);
    out.push_str(&format!("class {name}({base}):\n"));
    push_fields(out, &always);
}

fn push_fields(out: &mut String, fields: &[(&String, &Value)]) {
    for (key, schema) in fields {
        push_comment(out, "    ", schema);
        out.push_str(&format!("    {key}: {}\n", python_type(schema)));
    }
}

fn push_comment(out: &mut String, indent: &str, schema: &Value) {
    for line in schema["description"].as_str().unwrap_or_default().lines() {
        out.push_str(format!("{indent}# {line}").trim_end());
        out.push('\n');
    }
}

/// The type of a field's value.
fn python_type(schema: &Value) -> String {
    if let Some(reference) = schema["$ref"].as_str() {
        return reference.rsplit('/').next().unwrap_or_default().to_string();
    }
    let names = strings(schema);
    if !names.is_empty() {
        return literal(&names);
    }
    // A reference with a description is an `allOf`, one that can be null an `anyOf`.
    let parts = schema["allOf"].as_array().or(schema["anyOf"].as_array());
    if let Some(parts) = parts {
        let (null, types): (Vec<&Value>, Vec<&Value>) =
            parts.iter().partition(|part| part["type"] == "null");
        let types: Vec<String> = types.into_iter().map(python_type).collect();
        return nullable(types.join(", "), !null.is_empty());
    }
    let types: Vec<&str> = match &schema["type"] {
        Value::Array(types) => types.iter().filter_map(Value::as_str).collect(),
        one => one.as_str().into_iter().collect(),
    };
    let name = match types.first() {
        Some(&"string") => "str".to_string(),
        Some(&"integer") => "int".to_string(),
        Some(&"boolean") => "bool".to_string(),
        Some(&"array") => format!("List[{}]", python_type(&schema["items"])),
        _ => return "Any".to_string(),
    };
    nullable(name, types.contains(&"null"))
}

fn nullable(name: String, null: bool) -> String {
    if null {
        format!("Optional[{name}]")
    } else {
        name
    }
}

/// The values of an enum of strings; none for any other schema.
fn strings(schema: &Value) -> Vec<&str> {
    if let Some(value) = schema["const"].as_str() {
        return vec![value];
    }
    if let Some(values) = schema["enum"].as_array() {
        return values.iter().filter_map(Value::as_str).collect();
    }
    let parts = schema["oneOf"].as_array().into_iter().flatten();
    parts.flat_map(strings).collect()
}

fn literal(names: &[&str]) -> String {
    let quoted: Vec<String> = names.iter().map(|name| format!("\"{name}\"")).collect();
    format!("Literal[{}]", quoted.join(", "))
}

/// `new_commits` as `NewCommits`.
fn pascal_case(name: &str) -> String {
    name.split('_')
        .map(|word| {
            let (first, rest) = word.split_at(word.len().min(1));
            first.to_uppercase() + rest
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_committed_files_are_up_to_date() {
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
    fn a_key_that_can_be_left_out_and_a_tagged_kind_have_their_python_types() {
        let module = python_module(&[&schema::<PrFacts>(), &schema::<Decision>()]);
        for part in [
            "class _DecisionOptional(TypedDict, total=False):\n",
            "class Decision(_DecisionOptional):\n",
            "class CoversHeadNewCommits(TypedDict):\n",
            "    kind: Literal[\"new_commits\"]\n",
            "    checks: Optional[Checks]\n",
            "    earlier_acceptances: List[Optional[EarlierAcceptance]]\n",
            "    ended_acceptances: List[Optional[EndedAcceptance]]\n",
            "PrState = Literal[\"open\", \"closed\", \"merged\"]\n",
        ] {
            assert!(module.contains(part), "no {part:?} in:\n{module}");
        }
    }
}
