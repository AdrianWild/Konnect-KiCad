//! Schematic title block: read and edit the `(title_block …)` of one sheet
//! file — title, date, revision, company and the nine comment lines.
//!
//! File-editing only, like the rest of the schematic toolsets. The block is a
//! direct child of the root `(kicad_sch …)`; nothing else in the file is
//! re-serialized. Every response is read back from the committed file.
//!
//! A title block belongs to one `.kicad_sch` file. In a hierarchical design
//! each sheet file carries its own, so callers set it per sheet.

use crate::mcp::error::ToolErrorKind;
use crate::mcp::protocol::CallToolResult;
use crate::tool;
use crate::tools::{get_path, invalid_arg, ToolContext, ToolDef};
use konnect_sexp::writer::{find_direct_child_blocks, write_atomic_if_unchanged};
use konnect_sexp::{parse_sexp, read_consistent};
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// KiCad's title block has comment lines 1 through 9.
const MAX_COMMENT: u32 = 9;

/// The four named entries, as (argument name, S-expression tag).
const NAMED: &[(&str, &str)] = &[
    ("title", "title"),
    ("date", "date"),
    ("revision", "rev"),
    ("company", "company"),
];

pub(super) fn tools() -> Vec<ToolDef> {
    vec![
        tool!(
            "get_schematic_title_block",
            "Read one schematic sheet file's title block: title, date, revision, company \
             and comment lines 1-9. Entries the file does not carry are reported as empty \
             strings; `present` says whether the file has a title block at all.",
            json!({
                "type": "object",
                "properties": {
                    "schematic": { "type": "string", "description": "Path to the .kicad_sch file" }
                },
                "required": ["schematic"]
            }),
            |args, ctx| async move { handle_get_schematic_title_block(args, ctx).await }
        ),
        tool!(
            "set_schematic_title_block",
            "Set entries of one schematic sheet file's title block. An omitted entry is left \
             as it is; an empty string clears it. The block is created if the file has none \
             and removed if every entry ends up empty. A title block belongs to one \
             .kicad_sch file — in a hierarchical design set it on each sheet file that \
             should show it. Text variables such as ${ISSUE_DATE} are stored verbatim. \
             Returns the title block read back from the saved file.",
            json!({
                "type": "object",
                "properties": {
                    "schematic": { "type": "string", "description": "Path to the .kicad_sch file" },
                    "title": { "type": "string", "description": "Sheet title" },
                    "date": { "type": "string", "description": "Issue date, free text (KiCad's own picker writes YYYY-MM-DD)" },
                    "revision": { "type": "string", "description": "Revision, e.g. 'B' or '1.2'" },
                    "company": { "type": "string", "description": "Company name" },
                    "comments": {
                        "type": "object",
                        "description": "Comment lines keyed by number '1'-'9', e.g. {\"1\": \"Released for fabrication\", \"3\": \"\"}. Lines not named are left as they are.",
                        "properties": {
                            "1": { "type": "string" }, "2": { "type": "string" }, "3": { "type": "string" },
                            "4": { "type": "string" }, "5": { "type": "string" }, "6": { "type": "string" },
                            "7": { "type": "string" }, "8": { "type": "string" }, "9": { "type": "string" }
                        }
                    }
                },
                "required": ["schematic"]
            }),
            |args, ctx| async move { handle_set_schematic_title_block(args, ctx).await }
        ),
    ]
}

/// The entries of a title block. An absent entry and an empty one are the same
/// thing to KiCad, which never writes an empty entry, so neither is stored.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct TitleBlock {
    named: BTreeMap<&'static str, String>,
    comments: BTreeMap<u32, String>,
}

impl TitleBlock {
    fn is_empty(&self) -> bool {
        self.named.is_empty() && self.comments.is_empty()
    }

    fn to_json(&self) -> Value {
        let mut comments = serde_json::Map::new();
        for number in 1..=MAX_COMMENT {
            comments.insert(
                number.to_string(),
                json!(self.comments.get(&number).cloned().unwrap_or_default()),
            );
        }
        let entry = |tag: &str| self.named.get(tag).cloned().unwrap_or_default();
        json!({
            "title": entry("title"),
            "date": entry("date"),
            "revision": entry("rev"),
            "company": entry("company"),
            "comments": comments
        })
    }

    /// Serialize in KiCad's own order, at the file's indentation.
    fn to_sexp(&self, indent: &str) -> String {
        let mut out = format!("{indent}(title_block\n");
        for (_, tag) in NAMED {
            if let Some(value) = self.named.get(tag) {
                out.push_str(&format!("{indent}{indent}({tag} {})\n", quote(value)));
            }
        }
        for (number, value) in &self.comments {
            out.push_str(&format!(
                "{indent}{indent}(comment {number} {})\n",
                quote(value)
            ));
        }
        out.push_str(&format!("{indent})"));
        out
    }
}

/// Quote a string the way KiCad's S-expression writer does.
fn quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// The root's direct children, located once per call. Every lookup below is
/// a scan of this short list rather than another pass over the whole file.
struct RootChildren<'a> {
    content: &'a str,
    ranges: Vec<(usize, usize)>,
}

impl<'a> RootChildren<'a> {
    fn of(content: &'a str) -> Self {
        Self {
            content,
            ranges: find_direct_child_blocks(content, "kicad_sch"),
        }
    }

    /// Byte range of the first direct child with this tag.
    fn range(&self, tag: &str) -> Option<(usize, usize)> {
        let open = format!("({tag}");
        self.ranges.iter().copied().find(|(start, end)| {
            let block = &self.content[*start..*end];
            block.starts_with(&open)
                && block[open.len()..]
                    .chars()
                    .next()
                    .is_some_and(|next| next.is_whitespace() || next == ')')
        })
    }

    /// The whitespace KiCad indents root children with in this file: a tab in
    /// KiCad 8+ files, two spaces in older ones.
    fn indent(&self) -> String {
        for tag in ["paper", "uuid", "lib_symbols", "generator"] {
            if let Some((start, _)) = self.range(tag) {
                let line_start = self.content[..start].rfind('\n').map_or(0, |at| at + 1);
                let indent = &self.content[line_start..start];
                if !indent.is_empty() && indent.chars().all(|ch| ch == ' ' || ch == '\t') {
                    return indent.to_string();
                }
            }
        }
        "\t".to_string()
    }

    /// The file's line ending: CRLF when it uses one, LF otherwise.
    fn newline(&self) -> &'static str {
        if self.content.contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        }
    }
}

/// Why an existing title block cannot be edited safely.
#[derive(Debug, PartialEq, Eq)]
enum TitleBlockError {
    NotSexp(String),
    /// The block holds an entry this tool does not model; rewriting the block
    /// would drop it.
    UnknownEntry(String),
}

impl std::fmt::Display for TitleBlockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotSexp(why) => write!(f, "title block is not valid S-expression: {why}"),
            Self::UnknownEntry(tag) => write!(
                f,
                "title block has an entry this tool does not model ('{tag}'); rewriting the block would drop it"
            ),
        }
    }
}

fn parse_title_block(root: &RootChildren<'_>) -> Result<Option<TitleBlock>, TitleBlockError> {
    let Some((start, end)) = root.range("title_block") else {
        return Ok(None);
    };
    let node = parse_sexp(&root.content[start..end])
        .map_err(|error| TitleBlockError::NotSexp(error.to_string()))?;
    let mut block = TitleBlock::default();
    for child in node.children().unwrap_or(&[]) {
        // The head atom `title_block` is a child too; only lists are entries.
        let Some(tag) = child.head() else { continue };
        if let Some((_, known)) = NAMED.iter().find(|(_, known)| *known == tag) {
            let value = child.get(1).and_then(|value| value.as_str()).unwrap_or("");
            if !value.is_empty() {
                block.named.insert(known, value.to_string());
            }
        } else if tag == "comment" {
            let number = child
                .get(1)
                .and_then(|value| value.as_str())
                .and_then(|value| value.parse::<u32>().ok())
                .filter(|number| (1..=MAX_COMMENT).contains(number));
            let Some(number) = number else {
                return Err(TitleBlockError::UnknownEntry("comment".to_string()));
            };
            let value = child.get(2).and_then(|value| value.as_str()).unwrap_or("");
            if !value.is_empty() {
                block.comments.insert(number, value.to_string());
            }
        } else {
            return Err(TitleBlockError::UnknownEntry(tag.to_string()));
        }
    }
    Ok(Some(block))
}

/// Rewrite the document so its title block equals `block`, keeping the file's
/// own indentation and line endings and touching nothing else.
fn apply_title_block(root: &RootChildren<'_>, block: &TitleBlock) -> anyhow::Result<String> {
    let content = root.content;
    let indent = root.indent();
    let newline = root.newline();
    let rendered = || block.to_sexp(&indent).replace('\n', newline);
    let mut out = content.to_string();
    match root.range("title_block") {
        Some((start, end)) => {
            // Replace or remove the block together with its own indentation,
            // when it sits alone on its line.
            let line_start = content[..start].rfind('\n').map_or(0, |at| at + 1);
            let alone = content[line_start..start].trim().is_empty();
            if block.is_empty() {
                // Take the line break that precedes the block with it (both
                // bytes of a CRLF), so no blank line is left behind.
                let from = if alone {
                    let before = &content[..line_start];
                    before
                        .strip_suffix("\r\n")
                        .or_else(|| before.strip_suffix('\n'))
                        .map_or(line_start, str::len)
                } else {
                    start
                };
                out.replace_range(from..end, "");
            } else {
                let from = if alone { line_start } else { start };
                out.replace_range(from..end, &rendered());
            }
        }
        None => {
            if block.is_empty() {
                return Ok(out);
            }
            // KiCad writes the title block right after the paper size; a file
            // with no paper node gets it after the root uuid.
            let anchor = root
                .range("paper")
                .or_else(|| root.range("uuid"))
                .map(|(_, end)| end)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "schematic has neither a (paper …) nor a (uuid …) header to place the title block after"
                    )
                })?;
            out.insert_str(anchor, &format!("{newline}{}", rendered()));
        }
    }
    Ok(out)
}

/// Text as it will be stored: KiCad's writer has no carriage returns, so a
/// CRLF in a value is the line break it means and a lone CR is dropped. Done
/// before the edit is planned, so the read-back compares like with like.
fn normalized(value: &str) -> String {
    value.replace("\r\n", "\n").replace('\r', "")
}

fn title_block_refusal(path: &std::path::Path, error: &TitleBlockError) -> CallToolResult {
    let reason = error.to_string();
    CallToolResult::error_kind(
        ToolErrorKind::HandlerError {
            reason: reason.clone(),
        },
        format!(
            "Cannot use the title block of {}: {reason}. Nothing was written.",
            path.display()
        ),
    )
}

fn is_schematic(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("kicad_sch"))
}

async fn handle_get_schematic_title_block(
    args: &Value,
    _ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let sch_path = get_path(args, "schematic")?;
    if !is_schematic(&sch_path) {
        return Ok(invalid_arg("schematic", "must be a .kicad_sch file"));
    }
    let content = read_consistent(&sch_path)?;
    let block = match parse_title_block(&RootChildren::of(&content)) {
        Ok(block) => block,
        Err(error) => return Ok(title_block_refusal(&sch_path, &error)),
    };
    let mut result = block.clone().unwrap_or_default().to_json();
    result["schematic"] = json!(sch_path.display().to_string());
    result["present"] = json!(block.is_some());
    Ok(CallToolResult::json(&result))
}

async fn handle_set_schematic_title_block(
    args: &Value,
    _ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let sch_path = get_path(args, "schematic")?;
    if !is_schematic(&sch_path) {
        return Ok(invalid_arg("schematic", "must be a .kicad_sch file"));
    }

    // Read every requested change before touching the file.
    let mut named_changes: Vec<(&'static str, &'static str, String)> = Vec::new();
    for (argument, tag) in [
        ("title", "title"),
        ("date", "date"),
        ("revision", "rev"),
        ("company", "company"),
    ] {
        match args.get(argument) {
            None | Some(Value::Null) => {}
            Some(Value::String(value)) => named_changes.push((argument, tag, normalized(value))),
            Some(_) => return Ok(invalid_arg(argument, "must be a string")),
        }
    }
    let mut comment_changes: Vec<(u32, String)> = Vec::new();
    match args.get("comments") {
        None | Some(Value::Null) => {}
        Some(Value::Object(comments)) => {
            for (key, value) in comments {
                // The canonical spelling only: "01" or "+1" would name line 1
                // a second time and make the result depend on key order.
                let number = match key.parse::<u32>() {
                    Ok(number)
                        if (1..=MAX_COMMENT).contains(&number) && *key == number.to_string() =>
                    {
                        number
                    }
                    _ => {
                        return Ok(invalid_arg(
                            "comments",
                            &format!("'{key}' is not a comment line number 1-{MAX_COMMENT}"),
                        ))
                    }
                };
                let Some(value) = value.as_str() else {
                    return Ok(invalid_arg(&format!("comments.{key}"), "must be a string"));
                };
                comment_changes.push((number, normalized(value)));
            }
        }
        Some(_) => {
            return Ok(invalid_arg(
                "comments",
                "must be an object keyed by comment line number '1'-'9'",
            ))
        }
    }
    if named_changes.is_empty() && comment_changes.is_empty() {
        return Ok(invalid_arg(
            "title",
            "nothing to set: give at least one of title, date, revision, company or comments",
        ));
    }

    let before = read_consistent(&sch_path)?;
    let root = RootChildren::of(&before);
    let existing = match parse_title_block(&root) {
        Ok(existing) => existing,
        Err(error) => return Ok(title_block_refusal(&sch_path, &error)),
    };
    let mut wanted = existing.clone().unwrap_or_default();
    let mut changed_fields = Vec::new();
    for (argument, tag, value) in named_changes {
        let previous = wanted.named.get(tag).cloned().unwrap_or_default();
        if previous != value {
            changed_fields.push(argument.to_string());
        }
        if value.is_empty() {
            wanted.named.remove(tag);
        } else {
            wanted.named.insert(tag, value);
        }
    }
    for (number, value) in comment_changes {
        let previous = wanted.comments.get(&number).cloned().unwrap_or_default();
        if previous != value {
            changed_fields.push(format!("comments.{number}"));
        }
        if value.is_empty() {
            wanted.comments.remove(&number);
        } else {
            wanted.comments.insert(number, value);
        }
    }

    // Restating what the file already says is an honest no-op: write nothing.
    if !changed_fields.is_empty() {
        let after = apply_title_block(&root, &wanted)?;
        // The edit must leave a document KiCad can still parse.
        parse_sexp(&after).map_err(|error| {
            anyhow::anyhow!("refusing to write: edited schematic would not parse ({error})")
        })?;
        write_atomic_if_unchanged(&sch_path, &before, &after)?;
    }

    // Report what the saved file says, not what was asked for.
    let committed = read_consistent(&sch_path)?;
    let observed = match parse_title_block(&RootChildren::of(&committed)) {
        Ok(observed) => observed,
        Err(error) => return Ok(title_block_refusal(&sch_path, &error)),
    };
    if observed.clone().unwrap_or_default() != wanted {
        return Ok(CallToolResult::error_kind(
            ToolErrorKind::HandlerError {
                reason: "title block read back from the saved file differs from the requested edit"
                    .to_string(),
            },
            format!(
                "Title block readback mismatch in {}: inspect the file before retrying.",
                sch_path.display()
            ),
        ));
    }
    let mut result = wanted.to_json();
    result["schematic"] = json!(sch_path.display().to_string());
    result["present"] = json!(observed.is_some());
    result["changed_fields"] = json!(changed_fields);
    Ok(CallToolResult::json(&result))
}

#[cfg(test)]
mod tests {
    use super::*;

    const KICAD10: &str = "(kicad_sch\n\t(version 20250114)\n\t(generator \"eeschema\")\n\t(uuid \"11111111-2222-3333-4444-555555555555\")\n\t(paper \"A4\")\n\t(lib_symbols)\n)\n";

    /// The whole-document forms the cases below are written against.
    fn parse_title_block(content: &str) -> Result<Option<TitleBlock>, TitleBlockError> {
        super::parse_title_block(&RootChildren::of(content))
    }

    fn apply_title_block(content: &str, block: &TitleBlock) -> anyhow::Result<String> {
        super::apply_title_block(&RootChildren::of(content), block)
    }

    fn block(pairs: &[(&'static str, &str)], comments: &[(u32, &str)]) -> TitleBlock {
        TitleBlock {
            named: pairs
                .iter()
                .map(|(tag, value)| (*tag, value.to_string()))
                .collect(),
            comments: comments
                .iter()
                .map(|(number, value)| (*number, value.to_string()))
                .collect(),
        }
    }

    #[test]
    fn a_new_block_lands_after_paper_in_kicad_order_and_indentation() {
        let wanted = block(
            &[("company", "Acme"), ("title", "Main"), ("rev", "B")],
            &[(2, "second"), (1, "first")],
        );
        let after = apply_title_block(KICAD10, &wanted).unwrap();
        assert!(after.contains(
            "\t(paper \"A4\")\n\t(title_block\n\t\t(title \"Main\")\n\t\t(rev \"B\")\n\t\t(company \"Acme\")\n\t\t(comment 1 \"first\")\n\t\t(comment 2 \"second\")\n\t)\n\t(lib_symbols)"
        ), "{after}");
        assert_eq!(parse_title_block(&after).unwrap(), Some(wanted));
        parse_sexp(&after).unwrap();
    }

    #[test]
    fn replacing_and_clearing_touch_nothing_else() {
        let first = apply_title_block(KICAD10, &block(&[("title", "One")], &[])).unwrap();
        let second =
            apply_title_block(&first, &block(&[("title", "Two")], &[(9, "nine")])).unwrap();
        assert_eq!(second.matches("(title_block").count(), 1);
        assert!(second.contains("(title \"Two\")") && second.contains("(comment 9 \"nine\")"));
        // Clearing every entry removes the block and restores the original bytes.
        let cleared = apply_title_block(&second, &TitleBlock::default()).unwrap();
        assert_eq!(cleared, KICAD10);
        // Clearing a file that has none writes nothing.
        assert_eq!(
            apply_title_block(KICAD10, &TitleBlock::default()).unwrap(),
            KICAD10
        );
    }

    #[test]
    fn quotes_backslashes_and_newlines_round_trip() {
        let wanted = block(&[("title", "5\" \\ panel\nline two")], &[]);
        let after = apply_title_block(KICAD10, &wanted).unwrap();
        assert!(
            after.contains(r#"(title "5\" \\ panel\nline two")"#),
            "{after}"
        );
        assert_eq!(parse_title_block(&after).unwrap(), Some(wanted));
    }

    #[test]
    fn a_title_block_inside_a_nested_node_is_not_the_sheet_title_block() {
        // Text that merely looks like a title block, inside a string and
        // inside another node, must not be picked up or edited.
        let content = "(kicad_sch\n\t(uuid \"u\")\n\t(paper \"A4\")\n\t(text \"(title_block (title \\\"no\\\"))\")\n\t(lib_symbols (title_block (title \"nested\")))\n)\n";
        assert_eq!(parse_title_block(content).unwrap(), None);
        let after = apply_title_block(content, &block(&[("title", "Real")], &[])).unwrap();
        assert!(after.contains("(title \"nested\")"));
        assert_eq!(
            parse_title_block(&after).unwrap(),
            Some(block(&[("title", "Real")], &[]))
        );
    }

    #[test]
    fn older_two_space_files_keep_their_indentation() {
        let content =
            "(kicad_sch (version 20211123) (generator eeschema)\n\n  (uuid abc)\n\n  (paper \"A4\")\n\n)\n";
        let after = apply_title_block(content, &block(&[("title", "T")], &[])).unwrap();
        assert!(
            after.contains("  (paper \"A4\")\n  (title_block\n    (title \"T\")\n  )"),
            "{after}"
        );
    }

    #[test]
    fn a_real_kicad_title_block_is_read() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/ecc83_multiunit.kicad_sch");
        let content = std::fs::read_to_string(path).unwrap();
        let parsed = parse_title_block(&content)
            .unwrap()
            .expect("fixture has a title block");
        assert!(!parsed.is_empty());
        // Re-applying what is already there reproduces KiCad's own bytes.
        assert_eq!(apply_title_block(&content, &parsed).unwrap(), content);
    }

    #[test]
    fn crlf_files_keep_their_line_endings_through_add_replace_and_remove() {
        let crlf = KICAD10.replace('\n', "\r\n");
        let added = apply_title_block(&crlf, &block(&[("title", "T")], &[(1, "c")])).unwrap();
        assert!(
            !added.replace("\r\n", "").contains('\n'),
            "bare LF written into a CRLF file"
        );
        assert!(!added.contains("\r\r"), "doubled CR");
        assert_eq!(
            parse_title_block(&added).unwrap(),
            Some(block(&[("title", "T")], &[(1, "c")]))
        );
        let replaced = apply_title_block(&added, &block(&[("title", "U")], &[])).unwrap();
        assert!(!replaced.replace("\r\n", "").contains('\n'));
        let removed = apply_title_block(&replaced, &TitleBlock::default()).unwrap();
        assert_eq!(removed, crlf, "removal did not restore the original bytes");
    }

    #[test]
    fn carriage_returns_in_a_value_are_normalized_before_the_edit_is_planned() {
        assert_eq!(normalized("a\r\nb\rc"), "a\nbc");
        // What is planned is what is written, so the read-back agrees.
        let wanted = block(&[("title", &normalized("a\r\nb"))], &[]);
        let after = apply_title_block(KICAD10, &wanted).unwrap();
        assert_eq!(parse_title_block(&after).unwrap(), Some(wanted));
    }

    #[test]
    fn an_entry_this_tool_does_not_model_refuses_instead_of_being_dropped() {
        let content = "(kicad_sch\n\t(uuid \"u\")\n\t(paper \"A4\")\n\t(title_block\n\t\t(title \"T\")\n\t\t(future_thing \"keep me\")\n\t)\n)\n";
        assert_eq!(
            parse_title_block(content),
            Err(TitleBlockError::UnknownEntry("future_thing".to_string()))
        );
        let out_of_range =
            "(kicad_sch\n\t(uuid \"u\")\n\t(title_block\n\t\t(comment 12 \"x\")\n\t)\n)\n";
        assert!(parse_title_block(out_of_range).is_err());
    }

    #[test]
    fn a_last_child_block_and_a_file_without_a_trailing_newline_are_handled() {
        let last = "(kicad_sch\n\t(uuid \"u\")\n\t(paper \"A4\")\n\t(title_block\n\t\t(title \"T\")\n\t)\n)";
        let cleared = apply_title_block(last, &TitleBlock::default()).unwrap();
        assert_eq!(cleared, "(kicad_sch\n\t(uuid \"u\")\n\t(paper \"A4\")\n)");
        parse_sexp(&cleared).unwrap();
        let wanted = block(&[("title", "Ünïcödé (with parens) 日本")], &[]);
        let changed = apply_title_block(last, &wanted).unwrap();
        assert_eq!(parse_title_block(&changed).unwrap(), Some(wanted));
        parse_sexp(&changed).unwrap();
    }
}
