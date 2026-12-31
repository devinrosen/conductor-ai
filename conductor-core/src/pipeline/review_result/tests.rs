use serde_json::json;

use super::*;

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

fn result() -> Value {
    json!({
        "markers": [], "context": "Submitted", "review_id": 5, "review_url": "https://example/5",
        "event": "COMMENT", "reviewed_sha": SHA, "incomplete": false, "stale": false,
        "overall_approved": true,
    })
}

fn with(field: &str, value: Value) -> Option<String> {
    let mut result = result();
    result[field] = value;
    misfit(&result.to_string())
}

fn without(field: &str) -> Option<String> {
    let mut result = result();
    result.as_object_mut().unwrap().remove(field);
    misfit(&result.to_string())
}

#[test]
fn a_result_fits_as_json_or_in_a_flow_output_block() {
    let json = result().to_string();
    assert_eq!(misfit(&json), None);
    let block = format!("Posting…\n<<<FLOW_OUTPUT>>>\n{json}\n<<<END_FLOW_OUTPUT>>>\n");
    assert_eq!(misfit(&block), None);
    // A review whose id and URL couldn't be looked up, and an upper-case commit.
    assert_eq!(with("review_id", Value::Null), None);
    assert_eq!(with("review_url", Value::Null), None);
    assert_eq!(with("reviewed_sha", json!(SHA.to_uppercase())), None);
}

#[test]
fn a_misfit_names_the_field_what_it_should_be_and_what_it_is() {
    for (field, value, message) in [
        (
            "review_id",
            json!("5"),
            r#"`review_id`: expected a whole number or null, got "5""#,
        ),
        (
            "review_url",
            json!(5),
            "`review_url`: expected a string or null, got 5",
        ),
        (
            "event",
            json!("approve"),
            r#"`event`: expected one of APPROVE, REQUEST_CHANGES, COMMENT, got "approve""#,
        ),
        (
            "reviewed_sha",
            json!(""),
            r#"`reviewed_sha`: expected a 40-character commit, got """#,
        ),
        (
            "incomplete",
            json!("false"),
            r#"`incomplete`: expected true or false, got "false""#,
        ),
        (
            "stale",
            Value::Null,
            "`stale`: expected true or false, got null",
        ),
        (
            "overall_approved",
            json!([]),
            "`overall_approved`: expected true or false, got []",
        ),
    ] {
        assert_eq!(with(field, value).as_deref(), Some(message));
    }
    let long = with("reviewed_sha", json!("é".repeat(500))).unwrap();
    let cut = format!("got \"{}", "é".repeat(99));
    assert!(long.ends_with(&cut), "{long}");
}

#[test]
fn only_what_the_review_stop_records_has_to_be_there() {
    for (field, required, _) in FIELDS {
        let got = without(field);
        assert_eq!(got.is_some(), required, "{field}");
        assert!(got.is_none_or(|m| m.ends_with(", got nothing")), "{field}");
    }
}

#[test]
fn output_without_an_object_is_a_misfit() {
    for output in ["", "done", "[]", "<<<FLOW_OUTPUT>>>\nnot json\n"] {
        assert_eq!(
            misfit(output).as_deref(),
            Some("expected a FLOW_OUTPUT block with a JSON object"),
            "{output:?}"
        );
    }
}

#[test]
fn the_schema_file_and_the_check_agree() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../pipeline/review-result.schema.json");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let schema: Value = serde_json::from_str(&text).expect("the schema is JSON");
    let properties = schema["properties"].as_object().unwrap();
    assert_eq!(properties.len(), FIELDS.len());
    let required: Vec<&str> = FIELDS
        .iter()
        .filter(|(_, required, _)| *required)
        .map(|(name, ..)| *name)
        .collect();
    assert_eq!(schema["required"], json!(required));
    for (name, _, expected) in FIELDS {
        let property = &properties[name];
        let (key, value) = match expected {
            Expected::IdOrNull => ("type", json!(["integer", "null"])),
            Expected::UrlOrNull => ("type", json!(["string", "null"])),
            Expected::Event => ("enum", json!(EVENTS)),
            Expected::Commit => ("pattern", json!("^[0-9a-fA-F]{40}$")),
            Expected::Bool => ("type", json!("boolean")),
        };
        assert_eq!(property[key], value, "{name}");
    }
}

#[test]
fn the_review_stop_recognises_a_result_by_the_same_fields() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../.conductor/scripts/review-stop.sh");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let line = text
        .lines()
        .find(|l| l.contains("has(\"review_id\", "))
        .expect("review-stop.sh lists the result fields in a has(...) call");
    let inner = line
        .split("has(")
        .nth(1)
        .and_then(|r| r.split(')').next())
        .unwrap();
    let listed: Vec<&str> = inner
        .split(',')
        .map(|s| s.trim().trim_matches('"'))
        .collect();
    let fields: Vec<&str> = FIELDS.iter().map(|(name, ..)| *name).collect();
    assert_eq!(listed, fields);
}
