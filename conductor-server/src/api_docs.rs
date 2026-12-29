//! The API reference kept in git: the OpenAPI document and a one-page route table, both
//! rendered from [`ApiDoc`] (#3851). The `gen-api-docs` binary writes them, and a test here
//! fails when a committed copy is out of date.

use std::fmt::Write;
use std::path::{Path, PathBuf};

use serde_json::Value;
use utoipa::OpenApi;

use crate::error::{NO_SUCH_ROUTE, STATUS_CODES};
use crate::openapi::ApiDoc;
use crate::queue_routes;
use crate::routes::tickets;

/// The command that writes both files.
pub const REGENERATE: &str = "cargo run --bin gen-api-docs";

/// Stands in for conductor's version in the committed document, so that a release doesn't make
/// it out of date.
const PLACEHOLDER_VERSION: &str = "unversioned";

/// The extension that marks an operation that accepts only requests from localhost.
pub const LOCALHOST_ONLY: &str = "x-localhost-only";

/// The committed files, as `(path, content)`.
pub fn generated_files() -> [(PathBuf, String); 2] {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/api");
    let openapi = ApiDoc::openapi();
    [
        (dir.join("openapi.json"), render_document(&openapi)),
        (dir.join("routes.md"), render_routes(&openapi)),
    ]
}

/// One operation of an OpenAPI document.
pub(crate) struct DocumentedOperation<'a> {
    /// In lower case, as in the document.
    pub method: &'a str,
    pub path: &'a str,
    pub value: &'a Value,
}

/// The operations of `doc`, by path and then by method.
pub(crate) fn operations(doc: &Value) -> impl Iterator<Item = DocumentedOperation<'_>> {
    doc["paths"]
        .as_object()
        .into_iter()
        .flatten()
        .flat_map(|(path, item)| {
            item.as_object()
                .into_iter()
                .flatten()
                .map(move |(method, value)| DocumentedOperation {
                    method,
                    path,
                    value,
                })
        })
}

fn to_value(openapi: &utoipa::openapi::OpenApi) -> Value {
    serde_json::to_value(openapi).expect("an OpenAPI document is valid JSON")
}

/// The document as pretty-printed JSON with sorted keys and a fixed version.
fn render_document(openapi: &utoipa::openapi::OpenApi) -> String {
    let mut doc = to_value(openapi);
    doc["info"]["version"] = PLACEHOLDER_VERSION.into();
    // `{:#}` pretty-prints. A `Value`'s keys are sorted.
    format!("{doc:#}\n")
}

/// The route table, as markdown.
fn render_routes(openapi: &utoipa::openapi::OpenApi) -> String {
    let mut out = format!(
        "# API routes\n\
         \n\
         <!-- Generated from the route code: don't edit. Run `{REGENERATE}` instead. -->\n\
         \n\
         The routes of `conductor server run`. Parameters, bodies and errors are in \
         [openapi.json](openapi.json). Both files are generated with `{REGENERATE}`.\n\
         \n\
         - **No login:** anyone who can reach the server's port can call the API while the server \
         has never had a server key. Once it has had one, every route but `/health` needs a key \
         in use (`Authorization: Bearer <key>`). By default the server listens on 127.0.0.1 only.\n\
         - **Localhost only:** the route refuses a request whose connection comes from another \
         machine. A proxy on the same machine, such as `tailscale serve`, connects from \
         localhost, so the requests it forwards are accepted.\n\
         - **Localhost only without a key:** the same while the server has never had a key. Once \
         it has one (`conductor server key create <name>`), a request that brings a key in use may \
         come from any machine.\n\
         \n\
         | Method | Path | What it does | Effect | Who may call it |\n\
         |---|---|---|---|---|\n"
    );
    let doc = to_value(openapi);
    for op in operations(&doc) {
        let summary = op.value["summary"].as_str().unwrap_or_default();
        let effect = if op.method == "get" {
            "reads"
        } else {
            "**changes**"
        };
        let callers = if op.value[LOCALHOST_ONLY] != true {
            "anyone who can reach the server"
        } else if op.path.starts_with(queue_routes::LIST) || op.path == tickets::SYNC {
            "**localhost only** without a key"
        } else {
            "**localhost only**"
        };
        writeln!(
            out,
            "| {} | `{}` | {} | {effect} | {callers} |",
            op.method.to_uppercase(),
            op.path,
            summary.replace('|', "\\|"),
        )
        .expect("writing to a String");
    }
    out.push_str(&render_error_codes());
    out
}

/// The codes of the errors that have none of their own, as markdown.
fn render_error_codes() -> String {
    let mut out = String::from(
        "\n## Error codes\n\
         \n\
         Every error with a body has `code`, `message` and `ids`; conductor's own routes also \
         have `error`, the same as `message`, which is deprecated. A refusal has a code of its \
         own, listed under its operation in [openapi.json](openapi.json). Every other error has \
         the code of its status:\n\
         \n\
         | Status | `code` | When |\n\
         |---|---|---|\n",
    );
    for (status, code) in STATUS_CODES {
        let reason = status.canonical_reason().unwrap_or_default();
        writeln!(
            out,
            "| {} | `{code}` | {reason}, without a code of its own |",
            status.as_u16()
        )
        .expect("writing to a String");
    }
    writeln!(
        out,
        "| 404 | `{NO_SUCH_ROUTE}` | A path under `/api` that no route has |"
    )
    .expect("writing to a String");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn committed_files_are_current() {
        for (path, expected) in generated_files() {
            let committed = std::fs::read_to_string(&path).unwrap_or_default();
            assert!(
                committed == expected,
                "{} is out of date. Run `{REGENERATE}` and commit the result.",
                path.display()
            );
        }
    }

    /// Tests that depend on the release's version: the release runs them after the version bump
    /// (docs/development.md, "Tests that depend on the version").
    mod release_version {
        use super::*;

        #[test]
        fn version_is_not_in_the_files() {
            let current = ApiDoc::openapi();
            let mut other = ApiDoc::openapi();
            other.info.version = "99.0.0".into();
            assert_eq!(render_document(&current), render_document(&other));
            assert_eq!(render_routes(&current), render_routes(&other));
        }
    }

    /// A dependency that turns on serde_json's `preserve_order` would end the sorting.
    #[test]
    fn document_keys_are_sorted() {
        // The key last seen at each indent of the object being read.
        let mut open: Vec<(usize, String)> = Vec::new();
        let mut compared = 0;
        for line in render_document(&ApiDoc::openapi()).lines() {
            let text = line.trim_start();
            let indent = line.len() - text.len();
            open.retain(|(i, _)| *i <= indent);
            let Some((key, _)) = text
                .strip_prefix('"')
                .and_then(|rest| rest.split_once("\": "))
            else {
                continue;
            };
            if open.last().is_some_and(|(i, _)| *i == indent) {
                let (_, previous) = open.pop().unwrap();
                assert!(previous.as_str() < key, "{key} comes after {previous}");
                compared += 1;
            }
            open.push((indent, key.to_string()));
        }
        assert!(compared > 0);
    }

    #[test]
    fn route_page_lists_the_error_codes() {
        let page = render_routes(&ApiDoc::openapi());
        let (_, codes) = page
            .split_once("## Error codes")
            .expect("an Error codes section");
        for (status, code) in STATUS_CODES {
            let row = format!("| {} | `{code}` |", status.as_u16());
            assert!(codes.contains(&row), "no row {row}");
        }
        assert!(codes.contains("| 404 | `no_such_route` |"), "{codes}");
    }

    #[test]
    fn table_shows_effect_and_callers() {
        let table = render_routes(&ApiDoc::openapi());
        let row = |start: &str| {
            table
                .lines()
                .find(|line| line.starts_with(start))
                .unwrap_or_else(|| panic!("no row {start}"))
        };
        let read = row("| GET | `/api/repos` |");
        assert!(
            read.ends_with("| reads | anyone who can reach the server |"),
            "{read}"
        );
        let local = row("| POST | `/api/workflows/runs/{id}/gate/approve` |");
        assert!(
            local.ends_with("| **changes** | **localhost only** |"),
            "{local}"
        );
        let queue = row("| PUT | `/api/queue/pause` |");
        assert!(
            queue.ends_with("| **changes** | **localhost only** without a key |"),
            "{queue}"
        );
    }
}
