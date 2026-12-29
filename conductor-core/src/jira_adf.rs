//! Atlassian Document Format (ADF) to Markdown.
//!
//! `acli jira workitem search --json` gives a Jira description as an ADF
//! document. [`adf_to_markdown`] turns it into the Markdown a ticket body
//! holds. Known nodes keep their formatting; any other node keeps its text, so
//! nothing is dropped in silence. Malformed input never panics: a node without
//! a `type`, `content` or `attrs` gives its plain text, or nothing.

use serde_json::Value;

/// Node kinds that ADF puts in inline content. A run of them among blocks is
/// rendered as one paragraph.
const INLINE_KINDS: &[&str] = &[
    "text",
    "hardBreak",
    "mention",
    "emoji",
    "inlineCard",
    "date",
    "status",
    "mediaInline",
    "placeholder",
    "inlineExtension",
];

/// Render an ADF document (or any ADF node) as Markdown.
pub(crate) fn adf_to_markdown(doc: &Value) -> String {
    render_block(doc).trim_end().to_string()
}

fn node_type(node: &Value) -> &str {
    node.get("type").and_then(Value::as_str).unwrap_or("")
}

fn children(node: &Value) -> &[Value] {
    node.get("content")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

/// A non-empty string attribute of `node`.
fn attr_str<'a>(node: &'a Value, key: &str) -> Option<&'a str> {
    node.get("attrs")
        .and_then(|a| a.get(key))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

/// The text of `node` and all its descendants, without formatting.
fn plain_text(node: &Value) -> String {
    match node_type(node) {
        "text" => node
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        "hardBreak" => "\n".to_string(),
        _ => children(node).iter().map(plain_text).collect(),
    }
}

/// Render a list of block nodes, each to its own string. Consecutive inline
/// nodes found among them are rendered together as one paragraph. Empty
/// blocks are left out.
fn render_blocks(nodes: &[Value]) -> Vec<String> {
    fn flush(run: &mut Vec<&Value>, blocks: &mut Vec<String>) {
        if run.is_empty() {
            return;
        }
        let text = render_inline(run.drain(..));
        let text = text.trim_end();
        if !text.is_empty() {
            blocks.push(text.to_string());
        }
    }

    let mut blocks = Vec::new();
    let mut run: Vec<&Value> = Vec::new();
    for node in nodes {
        if INLINE_KINDS.contains(&node_type(node)) {
            run.push(node);
            continue;
        }
        flush(&mut run, &mut blocks);
        let block = render_block(node);
        if !block.is_empty() {
            blocks.push(block);
        }
    }
    flush(&mut run, &mut blocks);
    blocks
}

fn render_block(node: &Value) -> String {
    match node_type(node) {
        "paragraph" => render_inline(children(node)).trim_end().to_string(),
        "heading" => {
            let level = node
                .get("attrs")
                .and_then(|a| a.get("level"))
                .and_then(Value::as_u64)
                .unwrap_or(1)
                .clamp(1, 6) as usize;
            let text = render_inline(children(node)).replace("  \n", " ");
            format!("{} {}", "#".repeat(level), text.trim())
                .trim_end()
                .to_string()
        }
        "bulletList" => render_list(node, None),
        "orderedList" => {
            let start = node
                .get("attrs")
                .and_then(|a| a.get("order"))
                .and_then(Value::as_u64)
                .unwrap_or(1);
            render_list(node, Some(start))
        }
        "codeBlock" => {
            let code = plain_text(node);
            let code = code.trim_end_matches('\n');
            let lang = attr_str(node, "language").unwrap_or("");
            let fence = "`".repeat((longest_backtick_run(code) + 1).max(3));
            format!("{fence}{lang}\n{code}\n{fence}")
        }
        "blockquote" => render_blocks(children(node))
            .join("\n\n")
            .lines()
            .map(|line| {
                if line.is_empty() {
                    ">".to_string()
                } else {
                    format!("> {line}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        "rule" => "---".to_string(),
        "table" => render_table(node),
        "media" | "mediaInline" => attachment(node),
        "mediaSingle" | "mediaGroup" => render_blocks(children(node)).join("\n"),
        // `doc`, a stray `listItem` and any unknown kind (`panel`, `expand`,
        // `taskList`, …): keep the children, or else the text.
        _ => {
            let kids = children(node);
            if !kids.is_empty() {
                let rendered = render_blocks(kids).join("\n\n");
                if !rendered.is_empty() {
                    return rendered;
                }
            }
            attr_str(node, "text")
                .map(str::to_string)
                .unwrap_or_else(|| plain_text(node))
        }
    }
}

/// Render a bullet list (`start` is `None`) or an ordered list counting from
/// `start`. Items are tight; an item's further lines, nested lists included,
/// are indented to the width of its marker.
fn render_list(node: &Value, start: Option<u64>) -> String {
    let mut number = start;
    let mut items = Vec::new();
    for item in children(node) {
        let marker = match number {
            Some(n) => {
                number = Some(n + 1);
                format!("{n}. ")
            }
            None => "- ".to_string(),
        };
        let body = if node_type(item) == "listItem" {
            render_blocks(children(item)).join("\n")
        } else {
            render_block(item)
        };
        let indent = " ".repeat(marker.len());
        let mut rendered = String::new();
        for (i, line) in body.lines().enumerate() {
            if i == 0 {
                rendered.push_str(&marker);
            } else {
                rendered.push('\n');
                if !line.is_empty() {
                    rendered.push_str(&indent);
                }
            }
            rendered.push_str(line);
        }
        if rendered.is_empty() {
            rendered.push_str(marker.trim_end());
        }
        items.push(rendered);
    }
    items.join("\n")
}

/// Render a table as a GFM table. The first row is the header, because GFM
/// needs one; shorter rows are padded with empty cells.
fn render_table(node: &Value) -> String {
    let rows: Vec<Vec<String>> = children(node)
        .iter()
        .map(|row| children(row).iter().map(render_cell).collect::<Vec<_>>())
        .filter(|row| !row.is_empty())
        .collect();
    let width = rows.iter().map(Vec::len).max().unwrap_or(0);
    if width == 0 {
        return String::new();
    }
    let line = |cells: &[String]| {
        let mut cells = cells.to_vec();
        cells.resize(width, String::new());
        format!("| {} |", cells.join(" | "))
    };
    let mut lines = vec![line(&rows[0]), line(&vec!["---".to_string(); width])];
    lines.extend(rows[1..].iter().map(|row| line(row)));
    lines.join("\n")
}

/// A table cell on one line: its blocks and hard breaks become `<br>`, other
/// newlines a space, and `|` is escaped.
fn render_cell(cell: &Value) -> String {
    render_blocks(children(cell))
        .join("<br>")
        .replace("  \n", "<br>")
        .replace('\n', " ")
        .replace('|', "\\|")
}

fn attachment(node: &Value) -> String {
    match attr_str(node, "alt")
        .or_else(|| attr_str(node, "fileName"))
        .or_else(|| attr_str(node, "name"))
    {
        Some(name) => format!("[attachment: {name}]"),
        None => "[attachment]".to_string(),
    }
}

fn render_inline<'a>(nodes: impl IntoIterator<Item = &'a Value>) -> String {
    nodes.into_iter().map(render_inline_node).collect()
}

fn render_inline_node(node: &Value) -> String {
    match node_type(node) {
        "text" => render_text(node),
        "hardBreak" => "  \n".to_string(),
        "mention" => match attr_str(node, "text") {
            Some(text) if text.starts_with('@') => text.to_string(),
            Some(text) => format!("@{text}"),
            None => format!("@{}", attr_str(node, "id").unwrap_or("unknown")),
        },
        "emoji" => attr_str(node, "text")
            .or_else(|| attr_str(node, "shortName"))
            .unwrap_or("")
            .to_string(),
        "inlineCard" => attr_str(node, "url")
            .map(|url| format!("<{url}>"))
            .unwrap_or_default(),
        "media" | "mediaInline" => attachment(node),
        // `date`, `status` and unknown kinds: their text, without formatting.
        _ => attr_str(node, "text")
            .map(str::to_string)
            .unwrap_or_else(|| plain_text(node)),
    }
}

/// A text node with its marks: code, then strong, em and strike, then the
/// link around them all. Unknown marks are ignored and the text kept.
/// Whitespace at the ends stays outside the emphasis, where Markdown needs it.
fn render_text(node: &Value) -> String {
    let text = node.get("text").and_then(Value::as_str).unwrap_or("");
    let marks = node
        .get("marks")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if marks.is_empty() {
        return text.to_string();
    }
    let core = text.trim();
    if core.is_empty() {
        return text.to_string();
    }
    let lead = &text[..text.len() - text.trim_start().len()];
    let trail = &text[text.trim_end().len()..];

    let has = |kind: &str| marks.iter().any(|m| node_type(m) == kind);
    let mut s = core.to_string();
    if has("code") {
        s = code_span(&s);
    }
    if has("strong") {
        s = format!("**{s}**");
    }
    if has("em") {
        s = format!("*{s}*");
    }
    if has("strike") {
        s = format!("~~{s}~~");
    }
    if let Some(href) = marks
        .iter()
        .find(|m| node_type(m) == "link")
        .and_then(|m| attr_str(m, "href"))
    {
        s = format!("[{s}]({href})");
    }
    format!("{lead}{s}{trail}")
}

/// Inline code, with a fence longer than any run of backticks in `s`.
fn code_span(s: &str) -> String {
    let fence = "`".repeat(longest_backtick_run(s) + 1);
    let pad = if s.starts_with('`') || s.ends_with('`') {
        " "
    } else {
        ""
    };
    format!("{fence}{pad}{s}{pad}{fence}")
}

fn longest_backtick_run(s: &str) -> usize {
    let mut longest = 0;
    let mut current = 0;
    for c in s.chars() {
        if c == '`' {
            current += 1;
            longest = longest.max(current);
        } else {
            current = 0;
        }
    }
    longest
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn doc(content: Value) -> Value {
        json!({ "type": "doc", "version": 1, "content": content })
    }

    fn t(text: &str) -> Value {
        json!({ "type": "text", "text": text })
    }

    fn marked(text: &str, marks: Value) -> Value {
        json!({ "type": "text", "text": text, "marks": marks })
    }

    fn p(content: Value) -> Value {
        json!({ "type": "paragraph", "content": content })
    }

    fn li(content: Value) -> Value {
        json!({ "type": "listItem", "content": content })
    }

    fn md(content: Value) -> String {
        adf_to_markdown(&doc(content))
    }

    #[test]
    fn paragraphs_are_separated_by_a_blank_line() {
        assert_eq!(
            md(json!([p(json!([t("One")])), p(json!([t("Two")]))])),
            "One\n\nTwo"
        );
    }

    #[test]
    fn headings_take_their_level_clamped_to_six() {
        let content = json!([
            { "type": "heading", "attrs": { "level": 1 }, "content": [t("Title")] },
            { "type": "heading", "attrs": { "level": 3 }, "content": [t("Sub")] },
            { "type": "heading", "attrs": { "level": 9 }, "content": [t("Deep")] },
        ]);
        assert_eq!(md(content), "# Title\n\n### Sub\n\n###### Deep");
    }

    #[test]
    fn bullet_list_items_are_tight() {
        let content = json!([{ "type": "bulletList", "content": [
            li(json!([p(json!([t("a")]))])),
            li(json!([p(json!([t("b")]))])),
        ]}]);
        assert_eq!(md(content), "- a\n- b");
    }

    #[test]
    fn ordered_list_counts_from_its_order() {
        let from_three = json!([{ "type": "orderedList", "attrs": { "order": 3 }, "content": [
            li(json!([p(json!([t("a")]))])),
            li(json!([p(json!([t("b")]))])),
        ]}]);
        assert_eq!(md(from_three), "3. a\n4. b");

        let from_one =
            json!([{ "type": "orderedList", "content": [li(json!([p(json!([t("x")]))]))] }]);
        assert_eq!(md(from_one), "1. x");
    }

    #[test]
    fn nested_lists_are_indented_under_their_item() {
        let content = json!([{ "type": "orderedList", "content": [
            li(json!([
                p(json!([t("one")])),
                { "type": "bulletList", "content": [
                    li(json!([
                        p(json!([t("a")])),
                        { "type": "bulletList", "content": [li(json!([p(json!([t("deep")]))]))] },
                    ])),
                ]},
            ])),
            li(json!([p(json!([t("two")]))])),
        ]}]);
        assert_eq!(md(content), "1. one\n   - a\n     - deep\n2. two");
    }

    #[test]
    fn code_block_with_and_without_a_language() {
        let with = json!([{ "type": "codeBlock", "attrs": { "language": "rust" }, "content": [t("fn main() {}")] }]);
        assert_eq!(md(with), "```rust\nfn main() {}\n```");

        let without = json!([{ "type": "codeBlock", "content": [t("plain\ntext")] }]);
        assert_eq!(md(without), "```\nplain\ntext\n```");
    }

    #[test]
    fn link_mark_becomes_a_markdown_link() {
        let content = json!([p(json!([
            t("See "),
            marked(
                "docs",
                json!([{ "type": "link", "attrs": { "href": "https://x.test/d" } }])
            ),
        ]))]);
        assert_eq!(md(content), "See [docs](https://x.test/d)");
    }

    #[test]
    fn hard_break_is_a_markdown_line_break() {
        let content = json!([p(json!([t("a"), { "type": "hardBreak" }, t("b")]))]);
        assert_eq!(md(content), "a  \nb");

        let in_list = json!([{ "type": "bulletList", "content": [
            li(json!([p(json!([t("a"), { "type": "hardBreak" }, t("b")]))])),
        ]}]);
        assert_eq!(md(in_list), "- a  \n  b");
    }

    #[test]
    fn each_mark_has_its_markdown() {
        let content = json!([p(json!([
            marked("bold", json!([{ "type": "strong" }])),
            t(" "),
            marked("italic", json!([{ "type": "em" }])),
            t(" "),
            marked("code", json!([{ "type": "code" }])),
            t(" "),
            marked("gone", json!([{ "type": "strike" }])),
        ]))]);
        assert_eq!(md(content), "**bold** *italic* `code` ~~gone~~");
    }

    #[test]
    fn inline_code_with_a_backtick_takes_a_longer_fence() {
        let content = json!([p(json!([marked("a`b", json!([{ "type": "code" }]))]))]);
        assert_eq!(md(content), "``a`b``");
    }

    #[test]
    fn combined_marks_put_the_link_outside() {
        let content = json!([p(json!([marked(
            "x",
            json!([{ "type": "link", "attrs": { "href": "https://u.test" } }, { "type": "strong" }])
        )]))]);
        assert_eq!(md(content), "[**x**](https://u.test)");
    }

    #[test]
    fn whitespace_stays_outside_emphasis() {
        let content = json!([p(json!([
            t("a"),
            marked(" b ", json!([{ "type": "strong" }])),
            t("c")
        ]))]);
        assert_eq!(md(content), "a **b** c");
    }

    #[test]
    fn blockquote_prefixes_every_line() {
        let content = json!([{ "type": "blockquote", "content": [
            p(json!([t("one")])),
            p(json!([t("two")])),
        ]}]);
        assert_eq!(md(content), "> one\n>\n> two");
    }

    #[test]
    fn rule_is_three_dashes() {
        let content = json!([p(json!([t("a")])), { "type": "rule" }, p(json!([t("b")]))]);
        assert_eq!(md(content), "a\n\n---\n\nb");
    }

    #[test]
    fn mentions_are_at_names() {
        let content = json!([p(json!([
            t("hi "),
            { "type": "mention", "attrs": { "id": "1", "text": "@Alice" } },
            t(" "),
            { "type": "mention", "attrs": { "id": "2", "text": "Bob" } },
            t(" "),
            { "type": "mention", "attrs": { "id": "abc123" } },
        ]))]);
        assert_eq!(md(content), "hi @Alice @Bob @abc123");
    }

    #[test]
    fn emoji_is_its_text_or_short_name() {
        let content = json!([p(json!([
            { "type": "emoji", "attrs": { "shortName": ":grinning:", "text": "😀" } },
            t(" "),
            { "type": "emoji", "attrs": { "shortName": ":smile:" } },
        ]))]);
        assert_eq!(md(content), "😀 :smile:");
    }

    #[test]
    fn table_is_a_gfm_table() {
        let cell =
            |kind: &str, text: &str| json!({ "type": kind, "content": [p(json!([t(text)]))] });
        let content = json!([{ "type": "table", "content": [
            { "type": "tableRow", "content": [cell("tableHeader", "Name"), cell("tableHeader", "Notes")] },
            { "type": "tableRow", "content": [cell("tableCell", "a|b"), cell("tableCell", "x")] },
            { "type": "tableRow", "content": [cell("tableCell", "only")] },
            { "type": "tableRow", "content": [
                { "type": "tableCell", "content": [p(json!([t("l1"), { "type": "hardBreak" }, t("l2")])), p(json!([t("p2")]))] },
                cell("tableCell", "y"),
            ]},
        ]}]);
        assert_eq!(
            md(content),
            "| Name | Notes |\n| --- | --- |\n| a\\|b | x |\n| only |  |\n| l1<br>l2<br>p2 | y |"
        );
    }

    #[test]
    fn media_becomes_an_attachment_line() {
        let with_alt = json!([{ "type": "mediaSingle", "content": [
            { "type": "media", "attrs": { "id": "m1", "type": "file", "alt": "diagram.png" } },
        ]}]);
        assert_eq!(md(with_alt), "[attachment: diagram.png]");

        let with_file_name = json!([{ "type": "mediaGroup", "content": [
            { "type": "media", "attrs": { "id": "m2", "fileName": "spec.pdf" } },
            { "type": "media", "attrs": { "id": "m3" } },
        ]}]);
        assert_eq!(md(with_file_name), "[attachment: spec.pdf]\n[attachment]");

        let nameless = json!([{ "type": "mediaSingle", "content": [{ "type": "media" }] }]);
        assert_eq!(md(nameless), "[attachment]");

        let inline = json!([p(json!([
            t("see "),
            { "type": "mediaInline", "attrs": { "fileName": "a.txt" } },
        ]))]);
        assert_eq!(md(inline), "see [attachment: a.txt]");
    }

    #[test]
    fn unknown_block_keeps_its_text() {
        let panel = json!([{ "type": "panel", "attrs": { "panelType": "info" }, "content": [
            p(json!([t("Careful")])),
            { "type": "bulletList", "content": [li(json!([p(json!([t("x")]))]))] },
        ]}]);
        assert_eq!(md(panel), "Careful\n\n- x");

        let leaf = json!([{ "type": "extension", "attrs": { "text": "ext text" } }]);
        assert_eq!(md(leaf), "ext text");
    }

    #[test]
    fn unknown_inline_node_keeps_its_text() {
        let content = json!([p(json!([
            t("State: "),
            { "type": "status", "attrs": { "text": "IN PROGRESS", "color": "blue" } },
            t(" "),
            { "type": "futureInline", "content": [t("inner")] },
            { "type": "inlineCard", "attrs": { "url": "https://card.test" } },
        ]))]);
        assert_eq!(md(content), "State: IN PROGRESS inner<https://card.test>");
    }

    #[test]
    fn unknown_mark_keeps_the_text_unformatted() {
        let content = json!([p(json!([marked(
            "under",
            json!([{ "type": "underline" }, { "type": "textColor", "attrs": { "color": "#f00" } }])
        )]))]);
        assert_eq!(md(content), "under");
    }

    #[test]
    fn malformed_input_does_not_panic() {
        assert_eq!(adf_to_markdown(&json!("a string")), "");
        assert_eq!(adf_to_markdown(&json!(null)), "");
        assert_eq!(adf_to_markdown(&json!({ "type": "doc" })), "");
        let messy = json!({ "type": "doc", "content": [
            42,
            { "type": "paragraph", "content": "oops" },
            { "content": [t("no type")] },
            { "type": "heading", "attrs": { "level": "two" }, "content": [t("H")] },
            { "type": "text", "text": 7 },
            { "type": "orderedList", "attrs": { "order": -1 }, "content": [li(json!([]))] },
        ]});
        assert_eq!(adf_to_markdown(&messy), "no type\n\n# H\n\n1.");
    }
}
