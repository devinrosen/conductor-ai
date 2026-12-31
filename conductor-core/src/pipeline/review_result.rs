//! What the `submit-review` step has to print (#4729), behind `conductor pipeline review-result`.
//! The review stop and `check-pr-ready.sh` count a person's approval by these fields, so a repo's
//! override, in any language, has to give them. `pipeline/review-result.schema.json` says the same
//! for people and editors, and a test keeps the two in step.

use std::path::Path;

use serde_json::Value;

use super::review_state::model::{prefix_chars, to_jq_json};
use super::verify_run::{find_script, result::flow_output_json};

/// The step's script, without its ending.
const SCRIPT: &str = "submit-review";
/// The most characters of a wrong value a message shows.
const SHOWN_MAX: usize = 100;

const EVENTS: [&str; 3] = ["APPROVE", "REQUEST_CHANGES", "COMMENT"];

/// What a field's value has to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Expected {
    IdOrNull,
    UrlOrNull,
    Event,
    Commit,
    Bool,
}

/// The fields, in the order they are checked: the name, whether it has to be there, and its value.
/// Other fields are allowed.
const FIELDS: [(&str, bool, Expected); 7] = [
    ("review_id", true, Expected::IdOrNull),
    ("review_url", false, Expected::UrlOrNull),
    ("event", false, Expected::Event),
    ("reviewed_sha", true, Expected::Commit),
    ("incomplete", true, Expected::Bool),
    ("stale", false, Expected::Bool),
    ("overall_approved", false, Expected::Bool),
];

impl Expected {
    fn fits(self, value: &Value) -> bool {
        match self {
            Self::IdOrNull => value.is_null() || value.is_u64(),
            Self::UrlOrNull => value.is_null() || value.is_string(),
            Self::Event => value.as_str().is_some_and(|event| EVENTS.contains(&event)),
            Self::Commit => value
                .as_str()
                .is_some_and(|sha| sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())),
            Self::Bool => value.is_boolean(),
        }
    }

    fn describe(self) -> String {
        match self {
            Self::IdOrNull => "a whole number or null".to_string(),
            Self::UrlOrNull => "a string or null".to_string(),
            Self::Event => format!("one of {}", EVENTS.join(", ")),
            Self::Commit => "a 40-character commit".to_string(),
            Self::Bool => "true or false".to_string(),
        }
    }
}

/// Check what `submit-review` printed, a FLOW_OUTPUT block or its JSON. The error is one line: the
/// script with its layer, then the first field that doesn't fit.
pub fn check_review_result(output: &str, repo: &Path) -> Result<(), String> {
    misfit(output).map_or(Ok(()), |what| Err(format!("{}: {what}", script(repo))))
}

/// `<file name> (<layer>)` of the script the step runs in `repo`.
fn script(repo: &Path) -> String {
    let found = find_script(SCRIPT, repo).ok();
    let name = found
        .as_ref()
        .and_then(|script| script.path.as_ref()?.file_name())
        .map_or(SCRIPT.to_string(), |name| {
            name.to_string_lossy().into_owned()
        });
    let layer = found.map_or("unknown".to_string(), |script| script.layer);
    format!("{name} ({layer})")
}

fn misfit(output: &str) -> Option<String> {
    let Ok(Value::Object(result)) = serde_json::from_str(flow_output_json(output)) else {
        return Some("expected a FLOW_OUTPUT block with a JSON object".to_string());
    };
    FIELDS.iter().find_map(|(name, required, expected)| {
        let got = match result.get(*name) {
            Some(value) if expected.fits(value) => return None,
            Some(value) => prefix_chars(&to_jq_json(value), SHOWN_MAX),
            None if *required => "nothing".to_string(),
            None => return None,
        };
        Some(format!(
            "`{name}`: expected {}, got {got}",
            expected.describe()
        ))
    })
}

#[cfg(test)]
mod tests;
