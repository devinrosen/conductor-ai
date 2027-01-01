//! The shapes of conductor's own schemas in the OpenAPI description (#4279), as runkon gives
//! its own (runkon/runkon#505), so that a generated client can read every answer.
//!
//! utoipa's derive writes a tagged enum as a `oneOf` of inline objects without a
//! `discriminator`, and an `Option` of a named type as a `oneOf` with a `null` branch. A client
//! generator then invents names for the branches, and some drop such fields. [`OwnShapes`]
//! rewrites the derived components, with no change to the JSON on the wire:
//!
//! - a `oneOf` with a `null` branch, at any depth, is `anyOf [the other branch, null]`;
//! - a tagged enum is a `oneOf` of `$ref`s to the named variant schemas `{Enum}{Variant}`, with
//!   a `discriminator` on the tag and a `mapping` from each tag value to its variant;
//! - an externally tagged enum (`Wait`) names each variant that is an object with one required
//!   field `{Enum}{Field}`; plain text variants stay inline;
//! - every enum's description says that a client must accept a value it doesn't know.
//!
//! An `Option` field that is left out of the JSON when it is `None` is declared at the field,
//! with `schema(nullable = false)` beside its `skip_serializing_if`: a plain `$ref` outside
//! `required`.

use std::collections::BTreeMap;

use utoipa::openapi::schema::{
    AdditionalProperties, AnyOf, ArrayItems, Discriminator, Object, OneOf, Schema, SchemaType, Type,
};
use utoipa::openapi::{Ref, RefOr};
use utoipa::Modify;

/// Reshapes the components of conductor's own document. It runs before runkon's routes are
/// merged in, so it sees conductor's schemas and the runkon ones they refer to, which runkon
/// has shaped already and which it leaves as they are.
pub(crate) struct OwnShapes;

impl Modify for OwnShapes {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        if let Some(components) = &mut openapi.components {
            shape_components(&mut components.schemas);
        }
    }
}

/// [`OwnShapes`] on a set of components.
pub(crate) fn shape_components(schemas: &mut BTreeMap<String, RefOr<Schema>>) {
    let mut variants: Vec<(String, RefOr<Schema>)> = Vec::new();
    for (name, schema) in schemas.iter_mut() {
        any_of_null(schema);
        if let RefOr::T(Schema::OneOf(one)) = schema {
            name_variants(name, one, &mut variants);
        }
        shape(schema);
        for_unknown_values(schema);
    }
    for (name, mut variant) in variants {
        shape(&mut variant);
        match schemas.get(&name) {
            Some(existing) if *existing != variant => {
                panic!("the variant schema {name} would replace a different schema of that name")
            }
            Some(_) => {}
            None => {
                schemas.insert(name, variant);
            }
        }
    }
}

/// `text` in PascalCase: each run of letters and digits starts with a capital, and the
/// characters between them (`_`, `.`, `-`) are dropped. `queue_item` is `QueueItem`.
fn pascal(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut upper = true;
    for c in text.chars() {
        if c.is_alphanumeric() {
            if upper {
                out.extend(c.to_uppercase());
            } else {
                out.push(c);
            }
            upper = false;
        } else {
            upper = true;
        }
    }
    out
}

fn null() -> RefOr<Schema> {
    let mut object = Object::new();
    object.schema_type = SchemaType::Type(Type::Null);
    RefOr::T(Schema::Object(object))
}

fn is_null(schema: &RefOr<Schema>) -> bool {
    matches!(schema, RefOr::T(Schema::Object(o))
        if matches!(o.schema_type, SchemaType::Type(Type::Null)) && o.properties.is_empty())
}

/// Replaces each variant of the enum `one` that can be named with a `$ref` to it, pushed on
/// `variants`, and adds the `discriminator` when the enum is tagged. A variant that is a `$ref`
/// already, and an enum with a discriminator, are left as they are.
fn name_variants(name: &str, one: &mut OneOf, variants: &mut Vec<(String, RefOr<Schema>)>) {
    if one.discriminator.is_some() {
        return;
    }
    let tag = common_tag(&one.items);
    let mut mapping = BTreeMap::new();
    let mut names = Vec::new();
    for branch in &mut one.items {
        if matches!(branch, RefOr::Ref(_)) {
            continue;
        }
        let named = match &tag {
            Some(tag) => tags(branch)
                .into_iter()
                .find(|(key, _)| key == tag)
                .map(|(_, value)| (pascal(&value), Some(value))),
            None => only_field(branch).map(|field| (pascal(&field), None)),
        };
        let Some((suffix, value)) = named else {
            continue;
        };
        let variant = format!("{name}{suffix}");
        assert!(
            !names.contains(&variant),
            "two variants of {name} would both be named {variant}"
        );
        names.push(variant.clone());
        let reference = Ref::from_schema_name(variant.clone());
        if let Some(value) = value {
            mapping.insert(value, reference.ref_location.clone());
        }
        let schema = std::mem::replace(branch, RefOr::Ref(reference));
        variants.push((variant, schema));
    }
    if let Some(tag) = tag {
        let mut discriminator = Discriminator::new(tag);
        discriminator.mapping = mapping;
        one.discriminator = Some(discriminator);
    }
}

/// The tag every branch has: a required property whose schema is one text value.
fn common_tag(branches: &[RefOr<Schema>]) -> Option<String> {
    let first = branches.first()?;
    let all = branches.iter().map(tags).collect::<Vec<_>>();
    tags(first)
        .into_iter()
        .map(|(key, _)| key)
        .find(|key| all.iter().all(|t| t.iter().any(|(k, _)| k == key)))
}

/// The properties of a variant that could be its tag, with their one value. A newtype variant
/// of a tagged enum is an `allOf` of its type and an object with the tag.
fn tags(branch: &RefOr<Schema>) -> Vec<(String, String)> {
    match branch {
        RefOr::T(Schema::Object(object)) => object_tags(object),
        RefOr::T(Schema::AllOf(all)) => all
            .items
            .iter()
            .flat_map(|item| match item {
                RefOr::T(Schema::Object(object)) => object_tags(object),
                _ => Vec::new(),
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn object_tags(object: &Object) -> Vec<(String, String)> {
    object
        .properties
        .iter()
        .filter(|(key, _)| object.required.contains(key))
        .filter_map(|(key, property)| match property {
            RefOr::T(Schema::Object(p))
                if matches!(p.schema_type, SchemaType::Type(Type::String)) =>
            {
                match p.enum_values.as_deref() {
                    Some([value]) => value.as_str().map(|v| (key.clone(), v.to_owned())),
                    _ => None,
                }
            }
            _ => None,
        })
        .collect()
}

/// The one field of a variant of an externally tagged enum that is an object: the variant's
/// name, required.
fn only_field(branch: &RefOr<Schema>) -> Option<String> {
    let RefOr::T(Schema::Object(object)) = branch else {
        return None;
    };
    let is_object = matches!(object.schema_type, SchemaType::Type(Type::Object));
    let (key, _) = object.properties.iter().next()?;
    (is_object && object.properties.len() == 1 && object.required == [key.clone()])
        .then(|| key.clone())
}

/// Rewrites every nullable `oneOf` below `schema`, and `schema` itself.
fn shape(schema: &mut RefOr<Schema>) {
    any_of_null(schema);
    let RefOr::T(inner) = schema else {
        return;
    };
    match inner {
        Schema::Object(object) => {
            for property in object.properties.values_mut() {
                shape(property);
            }
            if let Some(AdditionalProperties::RefOr(values)) =
                object.additional_properties.as_deref_mut()
            {
                shape(values);
            }
        }
        Schema::Array(array) => {
            if let ArrayItems::RefOrSchema(items) = &mut array.items {
                shape(items);
            }
        }
        Schema::AllOf(all) => all.items.iter_mut().for_each(shape),
        Schema::OneOf(one) => one.items.iter_mut().for_each(shape),
        Schema::AnyOf(any) => any.items.iter_mut().for_each(shape),
        _ => {}
    }
}

/// `oneOf [null, X]` (either order) as `anyOf [X, null]`, with the description, default and
/// examples on the `anyOf`. A description utoipa put on the `$ref` moves up to it.
fn any_of_null(schema: &mut RefOr<Schema>) {
    let RefOr::T(Schema::OneOf(one)) = schema else {
        return;
    };
    if one.items.len() != 2 || one.discriminator.is_some() {
        return;
    }
    let Some(null_at) = one.items.iter().position(is_null) else {
        return;
    };
    if is_null(&one.items[1 - null_at]) {
        return;
    }
    let mut other = one.items.remove(1 - null_at);
    let mut any = AnyOf::new();
    any.description = one.description.take().or_else(|| match &mut other {
        RefOr::Ref(reference) if !reference.description.is_empty() => {
            Some(std::mem::take(&mut reference.description))
        }
        _ => None,
    });
    any.default = one.default.take();
    any.example = one.example.take();
    any.examples = std::mem::take(&mut one.examples);
    any.extensions = one.extensions.take();
    any.items = vec![other, null()];
    *schema = RefOr::T(Schema::AnyOf(any));
}

/// Whether `description` says that a client must accept a value it doesn't know.
fn says_unknown_values_are_accepted(description: Option<&str>) -> bool {
    description.is_some_and(|d| d.contains("must accept") && d.contains("doesn't know"))
}

/// Appends to the description of an enum, text values or a `oneOf`, that a client must accept
/// a value it doesn't know, unless it says so already.
fn for_unknown_values(schema: &mut RefOr<Schema>) {
    let (description, sentence) = match schema {
        RefOr::T(Schema::Object(object))
            if object.enum_values.as_ref().is_some_and(|v| !v.is_empty()) =>
        {
            (
                &mut object.description,
                "A client must accept a value it doesn't know.".to_string(),
            )
        }
        RefOr::T(Schema::OneOf(one)) => {
            let sentence = match &one.discriminator {
                Some(d) => format!(
                    "A client must accept a `{}` it doesn't know.",
                    d.property_name
                ),
                None => "A client must accept a variant it doesn't know.".to_string(),
            };
            (&mut one.description, sentence)
        }
        _ => return,
    };
    if says_unknown_values_are_accepted(description.as_deref()) {
        return;
    }
    *description = Some(match description.take() {
        Some(text) if !text.is_empty() => format!("{text}\n\n{sentence}"),
        _ => sentence,
    });
}

#[cfg(test)]
mod tests {
    use runkon_test_support::openapi::{assert_lint_clean, lint};
    use serde::Serialize;
    use serde_json::{json, Value};
    use utoipa::{PartialSchema, ToSchema};

    use super::*;

    /// A document with `schemas` as its components.
    fn doc(schemas: Value) -> Value {
        json!({ "components": { "schemas": schemas } })
    }

    /// `schemas` after [`shape_components`], as a document.
    fn shaped(schemas: Vec<(&str, RefOr<Schema>)>) -> Value {
        let mut schemas: BTreeMap<String, RefOr<Schema>> = schemas
            .into_iter()
            .map(|(name, schema)| (name.to_string(), schema))
            .collect();
        shape_components(&mut schemas);
        doc(serde_json::to_value(&schemas).expect("the components serialize"))
    }

    /// Whether some problem of `document` has all of `parts`.
    #[track_caller]
    fn assert_found(document: &Value, parts: &[&str]) {
        let problems = lint(document);
        assert!(
            problems
                .iter()
                .any(|problem| parts.iter().all(|part| problem.contains(part))),
            "no problem with {parts:?} in {problems:#?}"
        );
    }

    const ACCEPTS: &str = "A client must accept a value it doesn't know.";

    /// A field that is `oneOf [null, $ref]`, as utoipa derives an `Option` of a named type.
    fn null_branch() -> Value {
        doc(json!({
            "Inner": { "type": "object", "properties": { "a": { "type": "string" } } },
            "Outer": {
                "type": "object",
                "properties": {
                    "inner": {
                        "oneOf": [
                            { "type": "null" },
                            { "$ref": "#/components/schemas/Inner", "description": "The inner." },
                        ],
                    },
                },
            },
        }))
    }

    /// A tagged enum as utoipa derives it: inline objects, no discriminator.
    fn unnamed_variants() -> Value {
        doc(json!({
            "Shape": {
                "description": format!("A shape. {ACCEPTS}"),
                "oneOf": [
                    {
                        "type": "object",
                        "description": "A circle.",
                        "properties": {
                            "kind": { "type": "string", "enum": ["circle"] },
                            "radius": { "type": "integer" },
                        },
                        "required": ["kind", "radius"],
                    },
                    {
                        "type": "object",
                        "properties": { "kind": { "type": "string", "enum": ["dot"] } },
                        "required": ["kind"],
                    },
                ],
            },
        }))
    }

    /// Two variants of a `kind` tag: named, but with no discriminator, or `mapping` as given.
    fn tagged_refs(discriminator: Option<Value>) -> Value {
        let variant = |value: &str| {
            json!({
                "type": "object",
                "properties": { "kind": { "type": "string", "enum": [value] } },
                "required": ["kind"],
            })
        };
        let mut shape = json!({
            "description": format!("A shape. {ACCEPTS}"),
            "oneOf": [
                { "$ref": "#/components/schemas/ShapeA" },
                { "$ref": "#/components/schemas/ShapeB" },
            ],
        });
        if let Some(discriminator) = discriminator {
            shape["discriminator"] = discriminator;
        }
        doc(json!({ "Shape": shape, "ShapeA": variant("a"), "ShapeB": variant("b") }))
    }

    #[test]
    fn lint_fails_on_a_one_of_with_a_null_branch_and_names_the_field() {
        assert_found(
            &null_branch(),
            &["Outer.inner", "a oneOf with a null branch"],
        );
    }

    #[test]
    fn lint_fails_on_an_unnamed_object_variant_and_names_it() {
        assert_found(
            &unnamed_variants(),
            &["Shape.oneOf[0]", "an unnamed object as a branch of a oneOf"],
        );
    }

    #[test]
    fn lint_fails_on_variants_sharing_a_tag_without_a_discriminator() {
        assert_found(
            &tagged_refs(None),
            &["Shape", "tagged on `kind` without a discriminator"],
        );
    }

    #[test]
    fn lint_fails_on_a_mapping_that_misses_a_variant() {
        let partial = json!({
            "propertyName": "kind",
            "mapping": { "a": "#/components/schemas/ShapeA" },
        });
        assert_found(
            &tagged_refs(Some(partial)),
            &["Shape", "mapping doesn't take `kind: b`", "ShapeB"],
        );
    }

    #[test]
    fn a_well_shaped_document_lints_clean() {
        let full = json!({
            "propertyName": "kind",
            "mapping": {
                "a": "#/components/schemas/ShapeA",
                "b": "#/components/schemas/ShapeB",
            },
        });
        assert_lint_clean(&tagged_refs(Some(full)));
    }

    #[derive(Serialize, ToSchema)]
    #[allow(dead_code)]
    struct Inner {
        a: String,
    }

    #[derive(Serialize, ToSchema)]
    #[allow(dead_code)]
    struct Outer {
        /// The inner.
        inner: Option<Inner>,
        /// Left out when there is none.
        #[serde(skip_serializing_if = "Option::is_none")]
        #[schema(nullable = false)]
        hidden: Option<Inner>,
    }

    /// A shape.
    #[derive(Serialize, ToSchema)]
    #[serde(tag = "kind", rename_all = "snake_case")]
    #[allow(dead_code)]
    enum Shape {
        /// A circle.
        Circle {
            radius: u32,
        },
        /// A shape that wraps another type.
        Wraps(Inner),
        Dot,
    }

    #[derive(Serialize, ToSchema)]
    #[serde(rename_all = "snake_case")]
    #[allow(dead_code)]
    enum External {
        Item(Inner),
        Front,
    }

    /// A color.
    #[derive(Serialize, ToSchema)]
    #[serde(rename_all = "snake_case")]
    #[allow(dead_code)]
    enum Color {
        Red,
        Blue,
    }

    fn shapes() -> Vec<(&'static str, RefOr<Schema>)> {
        vec![("Inner", Inner::schema()), ("Shape", Shape::schema())]
    }

    #[test]
    fn a_null_branch_becomes_any_of_and_a_left_out_field_stays_a_plain_ref() {
        // utoipa derives an Option of a named type as `oneOf [null, $ref]`: the lint's case.
        let derived = doc(json!({
            "Inner": Inner::schema(),
            "Outer": Outer::schema(),
        }));
        assert_found(&derived, &["Outer.inner", "a oneOf with a null branch"]);

        let after = shaped(vec![("Inner", Inner::schema()), ("Outer", Outer::schema())]);
        assert_lint_clean(&after);
        let outer = &after["components"]["schemas"]["Outer"];
        assert_eq!(
            outer["properties"]["inner"],
            json!({
                "anyOf": [{ "$ref": "#/components/schemas/Inner" }, { "type": "null" }],
                "description": "The inner.",
            })
        );
        assert_eq!(
            outer["properties"]["hidden"],
            json!({
                "$ref": "#/components/schemas/Inner",
                "description": "Left out when there is none.",
            })
        );
        let required = outer["required"].as_array().cloned().unwrap_or_default();
        assert!(!required.contains(&json!("hidden")), "{required:?}");
        assert!(!required.contains(&json!("inner")), "{required:?}");
    }

    #[test]
    fn a_tagged_enum_gets_named_variants_and_a_discriminator() {
        let derived = doc(json!({ "Inner": Inner::schema(), "Shape": Shape::schema() }));
        assert_found(&derived, &["Shape.oneOf[0]", "an unnamed object"]);

        let after = shaped(shapes());
        assert_lint_clean(&after);
        let schemas = &after["components"]["schemas"];
        assert_eq!(
            schemas["Shape"]["oneOf"],
            json!([
                { "$ref": "#/components/schemas/ShapeCircle" },
                { "$ref": "#/components/schemas/ShapeWraps" },
                { "$ref": "#/components/schemas/ShapeDot" },
            ])
        );
        assert_eq!(
            schemas["Shape"]["discriminator"],
            json!({
                "propertyName": "kind",
                "mapping": {
                    "circle": "#/components/schemas/ShapeCircle",
                    "wraps": "#/components/schemas/ShapeWraps",
                    "dot": "#/components/schemas/ShapeDot",
                },
            })
        );
        assert_eq!(
            schemas["Shape"]["description"],
            "A shape.\n\nA client must accept a `kind` it doesn't know."
        );
        assert_eq!(schemas["ShapeCircle"]["description"], "A circle.");
        let required = schemas["ShapeCircle"]["required"]
            .as_array()
            .expect("required");
        assert!(required.contains(&json!("kind")) && required.contains(&json!("radius")));
        assert_eq!(
            schemas["ShapeWraps"]["allOf"][0]["$ref"],
            "#/components/schemas/Inner"
        );
        assert_eq!(schemas["ShapeDot"]["required"], json!(["kind"]));
    }

    #[test]
    fn an_external_enum_names_its_object_variants_and_keeps_text_inline() {
        let after = shaped(vec![
            ("Inner", Inner::schema()),
            ("External", External::schema()),
        ]);
        assert_lint_clean(&after);
        let schemas = &after["components"]["schemas"];
        assert_eq!(schemas["External"]["discriminator"], Value::Null);
        let branches = schemas["External"]["oneOf"].as_array().expect("a oneOf");
        assert_eq!(branches[0]["$ref"], "#/components/schemas/ExternalItem");
        assert_eq!(branches[1]["enum"], json!(["front"]));
        assert_eq!(schemas["ExternalItem"]["required"], json!(["item"]));
        assert_eq!(
            schemas["ExternalItem"]["properties"]["item"]["$ref"],
            "#/components/schemas/Inner"
        );
    }

    #[test]
    fn an_enum_description_says_unknown_values_are_accepted() {
        let derived = doc(json!({ "Color": Color::schema() }));
        assert_found(&derived, &["Color", "must accept a value it doesn't know"]);

        let after = shaped(vec![("Color", Color::schema())]);
        assert_lint_clean(&after);
        assert_eq!(
            after["components"]["schemas"]["Color"]["description"],
            format!("A color.\n\n{ACCEPTS}")
        );
    }

    #[test]
    fn the_pass_is_idempotent() {
        let mut schemas: BTreeMap<String, RefOr<Schema>> = shapes()
            .into_iter()
            .chain([("Color", Color::schema()), ("Outer", Outer::schema())])
            .map(|(name, schema)| (name.to_string(), schema))
            .collect();
        shape_components(&mut schemas);
        let once = schemas.clone();
        shape_components(&mut schemas);
        assert!(schemas == once, "a second pass changed the schemas");
    }

    #[test]
    #[should_panic(expected = "ShapeDot")]
    fn a_variant_name_that_is_taken_panics() {
        let mut schemas = shapes();
        schemas.push(("ShapeDot", Color::schema()));
        shaped(schemas);
    }
}

/// The description the server serves, and the one committed in `docs/api/`, against the lint,
/// and the JSON of every variant of conductor's enums against what it was before #4279.
#[cfg(test)]
mod description {
    use conductor_core::queue::start_hold::TicketHold;
    use conductor_core::server_keys::KeyRole;
    use conductor_core::waits::{
        ActionKind, Claimant, PersonRequest, PersonRequestKind, RequestAction, ResourceWait,
        Subject, Wait,
    };
    use conductor_core::workflow::BlockedOn;
    use runkon_test_support::openapi::{assert_lint_clean, assert_wire, check, schema};
    use serde_json::{json, Value};
    use utoipa::OpenApi;

    use crate::openapi::ApiDoc;
    use crate::routes::caller::CallerResponse;

    /// The description as the server builds it.
    fn api() -> Value {
        serde_json::to_value(ApiDoc::openapi()).expect("the description serializes")
    }

    /// `docs/api/openapi.json` as committed.
    fn committed() -> Value {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../docs/api/openapi.json");
        let text = std::fs::read_to_string(path).expect("docs/api/openapi.json reads");
        serde_json::from_str(&text).expect("docs/api/openapi.json is JSON")
    }

    #[test]
    fn the_committed_description_passes_the_lint() {
        assert_lint_clean(&committed());
    }

    #[test]
    fn holder_has_a_discriminator_on_kind_with_a_named_schema_for_each_variant() {
        let api = committed();
        let holder = schema(&api, "Holder");
        assert_eq!(holder["discriminator"]["propertyName"], "kind", "{holder}");
        let mapping = holder["discriminator"]["mapping"]
            .as_object()
            .expect("a mapping");
        let branches = holder["oneOf"].as_array().expect("a oneOf");
        assert_eq!(mapping.len(), branches.len(), "{holder}");
        for (value, target) in [
            ("run", "HolderRun"),
            ("queue_item", "HolderQueueItem"),
            ("process", "HolderProcess"),
        ] {
            let reference = format!("#/components/schemas/{target}");
            assert_eq!(mapping[value], reference.as_str(), "{holder}");
            assert!(
                branches.iter().any(|b| b["$ref"] == reference.as_str()),
                "{holder}"
            );
            assert!(schema(&api, target).is_object(), "{target}");
        }
    }

    #[test]
    fn conductors_tagged_enums_have_named_variants_and_a_discriminator() {
        let api = committed();
        for (name, tag) in [
            ("ActionKind", "action"),
            ("BlockedOn", "type"),
            ("CallerResponse", "kind"),
            ("Claimant", "type"),
            ("PersonRequestKind", "kind"),
            ("ResourceWait", "kind"),
            ("Subject", "type"),
            ("TicketHold", "kind"),
        ] {
            let enum_ = schema(&api, name);
            assert_eq!(enum_["discriminator"]["propertyName"], tag, "{name}");
            for branch in enum_["oneOf"].as_array().expect("a oneOf") {
                let target = branch["$ref"].as_str().expect("a named variant");
                let variant = target.trim_start_matches("#/components/schemas/");
                assert!(variant.starts_with(name), "{name}: {variant}");
            }
        }
        let wait = schema(&api, "Wait");
        assert_eq!(
            wait["oneOf"],
            json!([
                { "$ref": "#/components/schemas/WaitPerson" },
                { "$ref": "#/components/schemas/WaitResource" },
            ])
        );
        assert_eq!(schema(&api, "WaitPerson")["required"], json!(["person"]));
        assert_eq!(
            schema(&api, "WaitResource")["required"],
            json!(["resource"])
        );
    }

    #[test]
    fn the_introduction_and_each_enum_say_unknown_values_must_be_accepted() {
        let api = committed();
        let intro = api["info"]["description"]
            .as_str()
            .expect("an introduction");
        assert!(intro.contains("**Values that may grow.**"), "{intro}");
        assert!(
            intro.contains(
                "a client must accept a value, a `type` or `kind`, or a variant it \
                            doesn't know"
            ),
            "{intro}"
        );
        for name in [
            "ActionKind",
            "BlockedOn",
            "CallerResponse",
            "Claimant",
            "PersonRequestKind",
            "ResourceWait",
            "Subject",
            "TicketHold",
            "Wait",
            "Holder",
            // Text values: conductor's, and one of runkon's.
            "KeyRole",
            "WorkflowRunStatus",
        ] {
            let description = schema(&api, name)["description"].as_str().unwrap_or("");
            assert!(
                description.contains("must accept") && description.contains("doesn't know"),
                "{name}: {description}"
            );
        }
    }

    /// The JSON of each value is the JSON before #4279, written out, and matches the schema.
    fn wire<T: serde::Serialize + serde::de::DeserializeOwned>(name: &str, cases: Vec<(T, Value)>) {
        let api = api();
        for (value, json) in cases {
            assert_wire(&api, name, &value, json);
        }
    }

    #[test]
    fn action_kind_json_is_unchanged() {
        wire(
            "ActionKind",
            vec![
                (ActionKind::Approve, json!({ "action": "approve" })),
                (ActionKind::Reject, json!({ "action": "reject" })),
                (
                    ActionKind::Retry {
                        options: vec!["resume".into()],
                    },
                    json!({ "action": "retry", "options": ["resume"] }),
                ),
                (
                    ActionKind::CloseAsFixed,
                    json!({ "action": "close_as_fixed" }),
                ),
                (ActionKind::StartAnyway, json!({ "action": "start_anyway" })),
                (
                    ActionKind::AnswerOnTicket {
                        url: "https://example.com/1".into(),
                    },
                    json!({ "action": "answer_on_ticket", "url": "https://example.com/1" }),
                ),
                (ActionKind::Reply, json!({ "action": "reply" })),
                (ActionKind::Dismiss, json!({ "action": "dismiss" })),
            ],
        );
    }

    #[test]
    fn blocked_on_json_is_unchanged() {
        wire(
            "BlockedOn",
            vec![
                (
                    BlockedOn::HumanApproval {
                        gate_name: "approve".into(),
                        prompt: Some("Ship?".into()),
                        options: vec!["yes".into()],
                    },
                    json!({
                        "type": "human_approval",
                        "gate_name": "approve",
                        "prompt": "Ship?",
                        "options": ["yes"],
                    }),
                ),
                (
                    BlockedOn::HumanReview {
                        gate_name: "review".into(),
                        prompt: None,
                        options: vec![],
                    },
                    json!({
                        "type": "human_review",
                        "gate_name": "review",
                        "prompt": null,
                        "options": [],
                    }),
                ),
                (
                    BlockedOn::PrApproval {
                        gate_name: "pr".into(),
                        approvals_needed: 1,
                    },
                    json!({ "type": "pr_approval", "gate_name": "pr", "approvals_needed": 1 }),
                ),
                (
                    BlockedOn::PrChecks {
                        gate_name: "checks".into(),
                    },
                    json!({ "type": "pr_checks", "gate_name": "checks" }),
                ),
                (
                    BlockedOn::Gate {
                        gate_name: "custom".into(),
                        gate_type: "resolver".into(),
                        prompt: None,
                        options: vec![],
                    },
                    json!({
                        "type": "gate",
                        "gate_name": "custom",
                        "gate_type": "resolver",
                        "prompt": null,
                        "options": [],
                    }),
                ),
            ],
        );
    }

    /// `CallerResponse` is only written, so it is checked one way.
    #[test]
    fn caller_response_json_is_unchanged() {
        let api = api();
        let reference = json!({ "$ref": "#/components/schemas/CallerResponse" });
        for (value, expected) in [
            (
                CallerResponse::Key {
                    id: "01KEY".into(),
                    name: "phone".into(),
                    role: KeyRole::Person,
                },
                json!({ "kind": "key", "id": "01KEY", "name": "phone", "role": "person" }),
            ),
            (CallerResponse::OpenServer, json!({ "kind": "open_server" })),
        ] {
            let written = serde_json::to_value(&value).expect("serializes");
            assert_eq!(written, expected, "CallerResponse: the JSON changed");
            check(&api, &reference, &written, "CallerResponse");
        }
    }

    #[test]
    fn claimant_json_is_unchanged() {
        wire(
            "Claimant",
            vec![
                (
                    Claimant::Person {
                        name: Some("Ana".into()),
                    },
                    json!({ "type": "person", "name": "Ana" }),
                ),
                (
                    Claimant::Person { name: None },
                    json!({ "type": "person", "name": null }),
                ),
                (
                    Claimant::Agent {
                        session: "s1".into(),
                    },
                    json!({ "type": "agent", "session": "s1" }),
                ),
            ],
        );
    }

    #[test]
    fn person_request_kind_json_is_unchanged() {
        use PersonRequestKind::*;
        let bare = |kind: PersonRequestKind, tag: &str| (kind, json!({ "kind": tag }));
        wire(
            "PersonRequestKind",
            vec![
                bare(PlanDecisions, "plan_decisions"),
                bare(ReviewStopped, "review_stopped"),
                bare(ReviewPushback, "review_pushback"),
                bare(Release, "release"),
                (
                    MergeSignOff { criteria_count: 2 },
                    json!({ "kind": "merge_sign_off", "criteria_count": 2 }),
                ),
                (
                    MergeCheck { criteria_count: 1 },
                    json!({ "kind": "merge_check", "criteria_count": 1 }),
                ),
                bare(MergeConfirm, "merge_confirm"),
                bare(Gate, "gate"),
                bare(NotReady, "not_ready"),
                bare(Failed, "failed"),
                bare(AlreadyFixed, "already_fixed"),
                bare(Question, "question"),
                bare(BranchSuitesFailed, "branch_suites_failed"),
                bare(ScriptWait, "script_wait"),
                bare(Permission, "permission"),
            ],
        );
    }

    #[test]
    fn resource_wait_json_is_unchanged() {
        use ResourceWait::*;
        let at = "2026-12-30T12:00:00Z";
        wire(
            "ResourceWait",
            vec![
                (
                    Usage {
                        resets_at: at.into(),
                    },
                    json!({ "kind": "usage", "resets_at": at }),
                ),
                (
                    Slot {
                        after_step: "implement".into(),
                        pool: "agent".into(),
                        step: "implement".into(),
                        answered_gate: None,
                    },
                    json!({
                        "kind": "slot",
                        "after_step": "implement",
                        "pool": "agent",
                        "step": "implement",
                        "answered_gate": null,
                    }),
                ),
                (
                    Merge {
                        ticket: "repo#1".into(),
                        pr: Some(12),
                    },
                    json!({ "kind": "merge", "ticket": "repo#1", "pr": 12 }),
                ),
                (
                    Blocker {
                        tickets: vec!["repo#2".into()],
                    },
                    json!({ "kind": "blocker", "tickets": ["repo#2"] }),
                ),
                (PrChecks, json!({ "kind": "pr_checks" })),
                (
                    InLine { position: 3 },
                    json!({ "kind": "in_line", "position": 3 }),
                ),
                (RunnerStopped, json!({ "kind": "runner_stopped" })),
                (
                    QueuePaused {
                        reason: Some("deploy".into()),
                        until: None,
                    },
                    json!({ "kind": "queue_paused", "reason": "deploy", "until": null }),
                ),
                (
                    StartHeld {
                        reason: "held".into(),
                    },
                    json!({ "kind": "start_held", "reason": "held" }),
                ),
                (
                    TransientRetry { at: at.into() },
                    json!({ "kind": "transient_retry", "at": at }),
                ),
                (
                    BaseConflict {
                        files: vec!["a.rs".into()],
                    },
                    json!({ "kind": "base_conflict", "files": ["a.rs"] }),
                ),
                (
                    Paused {
                        by: "someone".into(),
                        reason: None,
                        since: at.into(),
                        step: "review".into(),
                    },
                    json!({
                        "kind": "paused",
                        "by": "someone",
                        "reason": null,
                        "since": at,
                        "step": "review",
                    }),
                ),
            ],
        );
    }

    #[test]
    fn subject_json_is_unchanged() {
        wire(
            "Subject",
            vec![
                (
                    Subject::Run { id: "r1".into() },
                    json!({ "type": "run", "id": "r1" }),
                ),
                (
                    Subject::QueueItem { id: "q1".into() },
                    json!({ "type": "queue_item", "id": "q1" }),
                ),
                (
                    Subject::AgentRun { id: "a1".into() },
                    json!({ "type": "agent_run", "id": "a1" }),
                ),
                (
                    Subject::Branch {
                        repo_id: "repo".into(),
                        base: "main".into(),
                    },
                    json!({ "type": "branch", "repo_id": "repo", "base": "main" }),
                ),
            ],
        );
    }

    #[test]
    fn ticket_hold_json_is_unchanged() {
        wire(
            "TicketHold",
            vec![
                (TicketHold::NeedsTriage, json!({ "kind": "needs_triage" })),
                (
                    TicketHold::UntrustedAuthor {
                        author: Some("someone".into()),
                        author_association: None,
                        changed_since_approval: false,
                    },
                    json!({
                        "kind": "untrusted_author",
                        "author": "someone",
                        "author_association": null,
                        "changed_since_approval": false,
                    }),
                ),
            ],
        );
    }

    #[test]
    fn wait_json_is_unchanged() {
        let at = "2026-12-30T12:00:00Z";
        let request = PersonRequest::new(
            PersonRequestKind::Gate,
            Subject::Run { id: "r1".into() },
            None,
            at.into(),
            vec![RequestAction {
                action: ActionKind::Approve,
                does: "Approves the gate.".into(),
            }],
            None,
        );
        wire(
            "Wait",
            vec![
                (
                    Wait::Person(request),
                    json!({
                        "person": {
                            "kind": "gate",
                            "subject": { "type": "run", "id": "r1" },
                            "asker": null,
                            "asks": "Answer the gate the run waits at.",
                            "who": "person",
                            "since": at,
                            "actions": [{ "action": "approve", "does": "Approves the gate." }],
                            "claim": null,
                            "gate": null,
                        },
                    }),
                ),
                (
                    Wait::Resource(ResourceWait::PrChecks),
                    json!({ "resource": { "kind": "pr_checks" } }),
                ),
            ],
        );
    }
}
