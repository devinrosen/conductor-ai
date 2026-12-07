//! Agent briefs expand `{{prior_contexts}}` at most once (#3622): the value holds every
//! earlier step's context, so each extra use multiplies the prompt's size.
use super::*;

const PLACEHOLDER: &str = "{{prior_contexts}}";

fn agents_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../.conductor/agents")
}

#[test]
fn every_agent_brief_uses_prior_contexts_at_most_once() {
    let mut checked = 0;
    for entry in std::fs::read_dir(agents_dir()).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let uses = std::fs::read_to_string(&path)
            .unwrap()
            .matches(PLACEHOLDER)
            .count();
        assert!(
            uses <= 1,
            "{} uses {PLACEHOLDER} {uses} times; expand it once and refer back in prose",
            path.display()
        );
        checked += 1;
    }
    assert!(checked > 0, "no agent briefs found");
}

#[test]
fn rendered_triage_reviews_contains_prior_contexts_once() {
    let brief = std::fs::read_to_string(agents_dir().join("triage-reviews.md")).unwrap();
    let sentinel = "SENTINEL-PRIOR-CONTEXTS";
    let vars = HashMap::from([("prior_contexts", sentinel)]);
    let rendered = substitute_variables(&brief, &vars);
    assert_eq!(rendered.matches(sentinel).count(), 1);
}
