//! ApplyPatch tool: multi-hunk, multi-file patch application.
//!
//! Accepts a free-form patch body in a compact "Begin Patch" dialect
//! (compatible with common coding-agent patch formats) and applies
//! updates/adds/deletes under the working directory.
//!
//! This is the engine-track tool tracked as issue #407 — separate from
//! the modern TUI workstream.

use async_trait::async_trait;
use serde_json::json;
use std::path::PathBuf;

use super::{Tool, ToolContext, ToolResult};
use crate::error::ToolError;
use crate::permissions::{PermissionChecker, PermissionDecision, write_destination};

/// Apply a multi-file patch in one tool call.
pub struct ApplyPatchTool;

#[async_trait]
impl Tool for ApplyPatchTool {
    fn name(&self) -> &'static str {
        "ApplyPatch"
    }

    fn description(&self) -> &'static str {
        "Apply a multi-hunk patch to one or more files. Prefer this over \
         multiple FileEdit calls when changing several locations or files. \
         Patch dialect:\n\
         *** Begin Patch\n\
         *** Update File: relative/or/absolute/path\n\
         @@\n\
          context\n\
         -old line\n\
         +new line\n\
         *** Add File: path\n\
         +line1\n\
         +line2\n\
         *** Delete File: path\n\
         *** End Patch"
    }

    fn prompt(&self) -> String {
        "Use ApplyPatch for multi-hunk or multi-file edits. Each file section \
         starts with `*** Update File:`, `*** Add File:`, or `*** Delete File:`. \
         Hunks use unified-diff style lines (` `, `-`, `+`) optionally preceded \
         by `@@`. Always include enough context lines so the old block is unique \
         in the file."
            .to_string()
    }

    fn input_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "required": ["patch"],
            "properties": {
                "patch": {
                    "type": "string",
                    "description": "Full patch body (Begin Patch … End Patch)"
                }
            }
        })
    }

    fn is_read_only(&self) -> bool {
        false
    }

    fn is_destructive(&self) -> bool {
        // Can delete files via *** Delete File:
        true
    }

    fn get_path(&self, input: &serde_json::Value) -> Option<PathBuf> {
        let patch = input.get("patch").and_then(|v| v.as_str())?;
        parse_patch(patch)
            .ok()
            .and_then(|ops| ops.into_iter().next().map(|o| o.path))
    }

    /// One patch can touch many files, and `get_path` reports only the
    /// first. A durable grant must bind to every file the patch lands
    /// on, or the rest ride along on an approval that never named them.
    fn grant_destinations(&self, input: &serde_json::Value) -> Vec<PathBuf> {
        let Some(patch) = input.get("patch").and_then(|v| v.as_str()) else {
            return Vec::new();
        };
        parse_patch(patch)
            .map(|ops| ops.into_iter().map(|o| o.path).collect())
            .unwrap_or_default()
    }

    async fn check_permissions(
        &self,
        input: &serde_json::Value,
        checker: &PermissionChecker,
    ) -> PermissionDecision {
        let patch = match input.get("patch").and_then(|v| v.as_str()) {
            Some(p) => p,
            None => {
                return PermissionDecision::Deny("ApplyPatch requires 'patch'".into());
            }
        };
        let ops = match parse_patch(patch) {
            Ok(o) => o,
            Err(e) => return PermissionDecision::Deny(e),
        };
        // Check *every* path before returning Ask. Returning on the first
        // Ask would skip later protected-dir Deny checks (e.g. src/a.rs
        // then .git/config), so the user could approve a prompt that then
        // writes into a blocked path when call() applies all ops.
        let mut any_ask: Option<String> = None;
        for op in &ops {
            let path_str = op.path.to_string_lossy();
            let synthetic = json!({ "file_path": path_str });
            match checker.check(self.name(), &synthetic) {
                PermissionDecision::Allow => {}
                PermissionDecision::Deny(reason) => return PermissionDecision::Deny(reason),
                PermissionDecision::Ask(prompt) => {
                    if any_ask.is_none() {
                        any_ask = Some(prompt);
                    }
                }
            }
            // Deny-parity with the single-file edit tools: rules match tool
            // names exactly, so a user rule like `{tool: "FileEdit",
            // pattern: "*.env", Deny}` would otherwise not block the same
            // edit routed through a patch. Only the Deny outcome is
            // borrowed — FileEdit's Ask/Allow may come from mode defaults
            // and must not override an explicit ApplyPatch Allow rule.
            for edit_tool in ["FileEdit", "FileWrite"] {
                if let PermissionDecision::Deny(reason) = checker.check(edit_tool, &synthetic) {
                    return PermissionDecision::Deny(format!(
                        "{reason} (via {edit_tool} rule parity)"
                    ));
                }
            }
        }
        if let Some(prompt) = any_ask {
            PermissionDecision::Ask(prompt)
        } else {
            PermissionDecision::Allow
        }
    }

    async fn call(
        &self,
        input: serde_json::Value,
        ctx: &ToolContext,
    ) -> Result<ToolResult, ToolError> {
        let patch = input
            .get("patch")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidInput("'patch' is required".into()))?;

        let ops = parse_patch(patch).map_err(ToolError::InvalidInput)?;
        if ops.is_empty() {
            return Err(ToolError::InvalidInput(
                "patch contained no file operations".into(),
            ));
        }

        // Every destination is checked before anything is written, so a
        // refused patch is not applied in part.
        let destinations = ops
            .iter()
            .map(|op| write_destination(&ctx.cwd, &op.path))
            .collect::<Result<Vec<_>, _>>()
            .map_err(ToolError::PermissionDenied)?;

        let mut report = Vec::new();
        for (op, abs) in ops.into_iter().zip(destinations) {
            match op.kind {
                OpKind::Update { hunks } => {
                    let before = tokio::fs::read_to_string(&abs).await.map_err(|e| {
                        ToolError::ExecutionFailed(format!("read {}: {e}", abs.display()))
                    })?;
                    let after = apply_hunks(&before, &hunks).map_err(|e| {
                        ToolError::ExecutionFailed(format!("{}: {e}", abs.display()))
                    })?;
                    if let Some(parent) = abs.parent() {
                        tokio::fs::create_dir_all(parent).await.map_err(|e| {
                            ToolError::ExecutionFailed(format!(
                                "create dir {}: {e}",
                                parent.display()
                            ))
                        })?;
                    }
                    tokio::fs::write(&abs, &after).await.map_err(|e| {
                        ToolError::ExecutionFailed(format!("write {}: {e}", abs.display()))
                    })?;
                    report.push(format!("updated {}", op.path.display()));
                }
                OpKind::Add { content } => {
                    // Refuse silent overwrite: Update requires a unique old
                    // block; Add must fail when the target already exists so
                    // a path typo or stale patch cannot wipe a source file.
                    if abs.exists() {
                        return Err(ToolError::ExecutionFailed(format!(
                            "Add File refused: {} already exists (use Update File or Delete first)",
                            abs.display()
                        )));
                    }
                    if let Some(parent) = abs.parent() {
                        tokio::fs::create_dir_all(parent).await.map_err(|e| {
                            ToolError::ExecutionFailed(format!(
                                "create dir {}: {e}",
                                parent.display()
                            ))
                        })?;
                    }
                    tokio::fs::write(&abs, &content).await.map_err(|e| {
                        ToolError::ExecutionFailed(format!("write {}: {e}", abs.display()))
                    })?;
                    report.push(format!("added {}", op.path.display()));
                }
                OpKind::Delete => {
                    if abs.exists() {
                        tokio::fs::remove_file(&abs).await.map_err(|e| {
                            ToolError::ExecutionFailed(format!("delete {}: {e}", abs.display()))
                        })?;
                        report.push(format!("deleted {}", op.path.display()));
                    } else {
                        report.push(format!("skip delete (missing) {}", op.path.display()));
                    }
                }
            }
        }

        Ok(ToolResult::success(format!(
            "ApplyPatch OK ({}):\n{}",
            report.len(),
            report.join("\n")
        )))
    }
}

#[derive(Debug)]
enum OpKind {
    Update { hunks: Vec<Hunk> },
    Add { content: String },
    Delete,
}

#[derive(Debug)]
struct FileOp {
    path: PathBuf,
    kind: OpKind,
}

#[derive(Debug, Clone)]
struct Hunk {
    /// Lines of the old block (context + removals), without `-`/` ` prefixes
    /// for removals we store the raw body; see apply_hunks.
    old_lines: Vec<String>,
    new_lines: Vec<String>,
}

/// Paths referenced by a Begin Patch body (best-effort; empty on parse error).
///
/// Used by the query loop to fire per-file `FileChanged` hooks after a
/// successful `ApplyPatch` (the tool input is a single `patch` string, not
/// `file_path`).
pub fn paths_from_patch(patch: &str) -> Vec<PathBuf> {
    parse_patch(patch)
        .map(|ops| ops.into_iter().map(|o| o.path).collect())
        .unwrap_or_default()
}

fn parse_patch(patch: &str) -> Result<Vec<FileOp>, String> {
    let mut ops = Vec::new();
    let mut lines = patch.lines().peekable();

    // Optional envelope.
    while let Some(line) = lines.peek() {
        let t = line.trim();
        if t.is_empty() || t.starts_with("*** Begin Patch") {
            lines.next();
            continue;
        }
        break;
    }

    while let Some(line) = lines.next() {
        let t = line.trim();
        if t.is_empty() || t.starts_with("*** End Patch") {
            continue;
        }

        if let Some(path) = t.strip_prefix("*** Update File:") {
            let path = PathBuf::from(path.trim());
            let hunks = parse_update_hunks(&mut lines)?;
            ops.push(FileOp {
                path,
                kind: OpKind::Update { hunks },
            });
        } else if let Some(path) = t.strip_prefix("*** Add File:") {
            let path = PathBuf::from(path.trim());
            let content = parse_add_body(&mut lines);
            ops.push(FileOp {
                path,
                kind: OpKind::Add { content },
            });
        } else if let Some(path) = t.strip_prefix("*** Delete File:") {
            let path = PathBuf::from(path.trim());
            ops.push(FileOp {
                path,
                kind: OpKind::Delete,
            });
        } else if t.starts_with("--- ") {
            // Unified-diff header path: --- a/foo  /  +++ b/foo
            let old = t.trim_start_matches("--- ").trim();
            let old = old
                .strip_prefix("a/")
                .unwrap_or(old)
                .split_whitespace()
                .next()
                .unwrap_or(old);
            // Expect +++ line
            let plus = lines
                .next()
                .and_then(|line| line.strip_prefix("+++ "))
                .ok_or("expected +++ file header after ---")?
                .trim();
            let new = plus.strip_prefix("b/").unwrap_or(plus);
            let new = new.split_whitespace().next().unwrap_or(new);
            let path = if new != "/dev/null" && !new.is_empty() {
                PathBuf::from(new)
            } else {
                PathBuf::from(old)
            };
            if new == "/dev/null" {
                ops.push(FileOp {
                    path,
                    kind: OpKind::Delete,
                });
                // drain hunks until next file header
                drain_until_file_header(&mut lines);
            } else if old == "/dev/null" {
                let content = parse_unified_add_body(&mut lines);
                ops.push(FileOp {
                    path,
                    kind: OpKind::Add { content },
                });
            } else {
                let hunks = parse_update_hunks(&mut lines)?;
                ops.push(FileOp {
                    path,
                    kind: OpKind::Update { hunks },
                });
            }
        } else {
            return Err(format!("unrecognized patch line: {t}"));
        }
    }

    Ok(ops)
}

fn starts_file_section(lines: &std::iter::Peekable<std::str::Lines<'_>>) -> bool {
    let mut lookahead = lines.clone();
    let Some(line) = lookahead.next() else {
        return false;
    };
    line.trim_end().starts_with("*** ")
        || (line.starts_with("--- ")
            && lookahead
                .next()
                .is_some_and(|next| next.starts_with("+++ ")))
}

fn drain_until_file_header(lines: &mut std::iter::Peekable<std::str::Lines<'_>>) {
    while lines.peek().is_some() && !starts_file_section(lines) {
        lines.next();
    }
}

fn parse_add_body(lines: &mut std::iter::Peekable<std::str::Lines<'_>>) -> String {
    let mut out = String::new();
    while lines.peek().is_some() && !starts_file_section(lines) {
        let body = lines.next().unwrap();
        let content = if let Some(rest) = body.strip_prefix('+') {
            rest
        } else if body.starts_with("@@") {
            continue;
        } else {
            body
        };
        out.push_str(content);
        out.push('\n');
    }
    out
}

fn parse_unified_add_body(lines: &mut std::iter::Peekable<std::str::Lines<'_>>) -> String {
    parse_add_body(lines)
}

fn parse_update_hunks(
    lines: &mut std::iter::Peekable<std::str::Lines<'_>>,
) -> Result<Vec<Hunk>, String> {
    let mut hunks = Vec::new();
    let mut cur_old = Vec::new();
    let mut cur_new = Vec::new();
    let mut in_hunk = false;

    let flush = |old: &mut Vec<String>, new: &mut Vec<String>, hunks: &mut Vec<Hunk>| {
        if !old.is_empty() || !new.is_empty() {
            hunks.push(Hunk {
                old_lines: std::mem::take(old),
                new_lines: std::mem::take(new),
            });
        }
    };

    while lines.peek().is_some() && !starts_file_section(lines) {
        let line = lines.next().unwrap();

        if line.starts_with("@@") {
            if in_hunk {
                flush(&mut cur_old, &mut cur_new, &mut hunks);
            }
            in_hunk = true;
            continue;
        }

        // Implicit single hunk when no @@ is present.
        if !in_hunk
            && (line.starts_with(' ')
                || line.starts_with('+')
                || line.starts_with('-')
                || line == "+")
        {
            in_hunk = true;
        }

        if !in_hunk {
            if line.trim().is_empty() {
                continue;
            }
            return Err(format!("expected hunk line, got: {line}"));
        }

        if let Some(rest) = line.strip_prefix('-') {
            cur_old.push(rest.to_string());
        } else if let Some(rest) = line.strip_prefix('+') {
            cur_new.push(rest.to_string());
        } else if let Some(rest) = line.strip_prefix(' ') {
            cur_old.push(rest.to_string());
            cur_new.push(rest.to_string());
        } else if line.trim().is_empty() {
            // blank context
            cur_old.push(String::new());
            cur_new.push(String::new());
        } else {
            // Treat as context without prefix.
            cur_old.push(line.to_string());
            cur_new.push(line.to_string());
        }
    }
    flush(&mut cur_old, &mut cur_new, &mut hunks);
    if hunks.is_empty() {
        return Err("update file section had no hunks".into());
    }
    Ok(hunks)
}

fn apply_hunks(before: &str, hunks: &[Hunk]) -> Result<String, String> {
    let mut content = before.to_string();
    // Normalize to \n for matching; preserve original EOL style on write.
    let uses_crlf = content.contains("\r\n");
    if uses_crlf {
        content = content.replace("\r\n", "\n");
    }

    let unterminated = !content.is_empty() && !content.ends_with('\n');
    if unterminated {
        content.push('\n');
    }

    for (i, hunk) in hunks.iter().enumerate() {
        let old_block = join_lines(&hunk.old_lines);
        let new_block = join_lines(&hunk.new_lines);
        if old_block.is_empty() && new_block.is_empty() {
            continue;
        }
        if old_block.is_empty() {
            // Pure insertion at EOF if no old context.
            content.push_str(&new_block);
            continue;
        }
        // Check each line start so overlapping context blocks count as ambiguous.
        let matches: Vec<usize> = std::iter::once(0)
            .chain(content.match_indices('\n').map(|(index, _)| index + 1))
            .filter(|&index| content[index..].starts_with(&old_block))
            .collect();
        if matches.is_empty() {
            return Err(format!(
                "hunk {} old block not found ({} lines). Re-read the file and retry.",
                i + 1,
                hunk.old_lines.len()
            ));
        }
        if matches.len() > 1 {
            return Err(format!(
                "hunk {} old block matched {} times; add more context.",
                i + 1,
                matches.len()
            ));
        }
        let idx = matches[0];
        content.replace_range(idx..idx + old_block.len(), &new_block);
    }

    if unterminated {
        content.pop();
    }
    if uses_crlf {
        content = content.replace('\n', "\r\n");
    }
    Ok(content)
}

fn join_lines(lines: &[String]) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let mut s = lines.join("\n");
    // Hunks from diffs usually imply a trailing newline when the last
    // changed line is a full line. Keep a trailing newline if the file
    // block was non-empty.
    s.push('\n');
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_util::sync::CancellationToken;

    fn ctx(cwd: PathBuf) -> ToolContext {
        ToolContext::minimal(cwd, CancellationToken::new())
    }

    /// The patch is applied in the session's directory, which is not always
    /// the process working directory that the permission check resolves
    /// against, so the tool checks the paths it is about to write itself.
    #[cfg(unix)]
    #[tokio::test]
    async fn protected_directories_are_checked_in_the_session_directory() {
        let dir = tempfile::tempdir().unwrap();
        assert_ne!(dir.path(), std::env::current_dir().unwrap());
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        std::os::unix::fs::symlink(".git", dir.path().join("link")).unwrap();
        let input = json!({ "patch": "*** Begin Patch\n*** Add File: ok.txt\n+a\n\
                                      *** Add File: link/new\n+b\n*** End Patch" });

        let result = ApplyPatchTool
            .call(input, &ctx(dir.path().to_path_buf()))
            .await;

        assert!(
            !dir.path().join(".git/new").exists(),
            "the patch wrote into .git"
        );
        assert!(
            matches!(result, Err(ToolError::PermissionDenied(_))),
            "{result:?}"
        );
        assert!(
            !dir.path().join("ok.txt").exists(),
            "a refused patch must not be applied in part"
        );
    }

    /// `get_path` reports only the first file, which is enough for a
    /// permission *prompt* but not for a durable grant: every file the
    /// patch lands on has to be in the key, or the rest are covered by
    /// an approval that never named them.
    #[test]
    fn grant_destinations_lists_every_patched_file() {
        let patch = "\
*** Begin Patch
*** Update File: src/a.rs
@@
 fn main() {
-    println!(\"old\");
+    println!(\"new\");
 }
*** Add File: src/b.rs
+pub fn hi() {}
*** Delete File: src/c.rs
*** End Patch
";
        let tool = ApplyPatchTool;
        let input = serde_json::json!({ "patch": patch });

        assert_eq!(
            tool.get_path(&input),
            Some(PathBuf::from("src/a.rs")),
            "the prompt path is still the first file"
        );
        assert_eq!(
            tool.grant_destinations(&input),
            vec![
                PathBuf::from("src/a.rs"),
                PathBuf::from("src/b.rs"),
                PathBuf::from("src/c.rs"),
            ],
            "a durable grant must name every patched file"
        );

        // An unparseable patch grants nothing rather than guessing.
        assert!(
            tool.grant_destinations(&serde_json::json!({ "patch": "junk" }))
                .is_empty()
        );
        assert!(tool.grant_destinations(&serde_json::json!({})).is_empty());
    }

    #[test]
    fn parse_update_and_add() {
        let patch = "\
*** Begin Patch
*** Update File: src/a.rs
@@
 fn main() {
-    println!(\"old\");
+    println!(\"new\");
 }
*** Add File: src/b.rs
+pub fn hi() {}
*** End Patch
";
        let ops = parse_patch(patch).unwrap();
        assert_eq!(ops.len(), 2);
        assert!(matches!(ops[0].kind, OpKind::Update { .. }));
        assert!(matches!(ops[1].kind, OpKind::Add { .. }));
    }

    #[test]
    fn apply_hunk_replaces_unique_block() {
        let before = "fn main() {\n    println!(\"old\");\n}\n";
        let hunks = vec![Hunk {
            old_lines: vec![
                "fn main() {".into(),
                "    println!(\"old\");".into(),
                "}".into(),
            ],
            new_lines: vec![
                "fn main() {".into(),
                "    println!(\"new\");".into(),
                "}".into(),
            ],
        }];
        let after = apply_hunks(before, &hunks).unwrap();
        assert!(after.contains("println!(\"new\")"));
        assert!(!after.contains("println!(\"old\")"));
    }

    #[test]
    fn edit_unterminated_last_line_preserves_line_endings() {
        let hunk = Hunk {
            old_lines: vec!["b".into(), "c".into()],
            new_lines: vec!["b".into(), "C".into()],
        };
        for eol in ["\n", "\r\n"] {
            let before = format!("a{eol}b{eol}c");
            assert_eq!(
                apply_hunks(&before, std::slice::from_ref(&hunk)).unwrap(),
                format!("a{eol}b{eol}C")
            );
        }
    }

    #[tokio::test]
    async fn remove_sql_comment_before_next_unified_diff() {
        let dir = tempfile::tempdir().unwrap();
        let sql = dir.path().join("query.sql");
        let txt = dir.path().join("other.txt");
        std::fs::write(&sql, "select 1\n-- old\n").unwrap();
        std::fs::write(&txt, "old\n").unwrap();
        let patch = "\
--- a/query.sql
+++ b/query.sql
@@
 select 1
--- old
--- a/other.txt
+++ b/other.txt
@@
-old
+new
";
        ApplyPatchTool
            .call(json!({ "patch": patch }), &ctx(dir.path().to_path_buf()))
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(sql).unwrap(), "select 1\n");
        assert_eq!(std::fs::read_to_string(txt).unwrap(), "new\n");
    }

    #[test]
    fn apply_hunk_rejects_mid_line_substring_match() {
        // The old block appears only as a SUFFIX of an indented line. A raw
        // substring match would splice the replacement after the leading
        // spaces, silently corrupting the line — it must report not-found.
        let before = "    let x = 1;\n";
        let hunks = vec![Hunk {
            old_lines: vec!["let x = 1;".into()],
            new_lines: vec!["let x = 2;".into()],
        }];
        let err = apply_hunks(before, &hunks).unwrap_err();
        assert!(err.contains("not found"), "got: {err}");
    }

    #[test]
    fn overlapping_context_is_ambiguous() {
        let hunk = Hunk {
            old_lines: vec!["a".into(), "a".into()],
            new_lines: vec!["changed".into()],
        };
        let error = apply_hunks("a\na\na\n", &[hunk]).unwrap_err();
        assert!(error.contains("matched 2 times"), "{error}");
    }

    #[test]
    fn apply_hunk_ambiguity_ignores_mid_line_hits() {
        // One line-anchored occurrence + one mid-line occurrence: only the
        // anchored one counts, so the hunk applies instead of erroring
        // "matched 2 times".
        let before = "b = a();\na();\n";
        let hunks = vec![Hunk {
            old_lines: vec!["a();".into()],
            new_lines: vec!["c();".into()],
        }];
        let after = apply_hunks(before, &hunks).unwrap();
        assert_eq!(after, "b = a();\nc();\n");
    }

    #[tokio::test]
    async fn apply_patch_updates_file_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.txt");
        std::fs::write(&path, "hello world\n").unwrap();
        let patch = format!(
            "*** Begin Patch\n*** Update File: {}\n@@\n-hello world\n+hello rust\n*** End Patch\n",
            path.display()
        );
        let tool = ApplyPatchTool;
        let result = tool
            .call(json!({ "patch": patch }), &ctx(dir.path().to_path_buf()))
            .await
            .unwrap();
        assert!(!result.is_error, "{}", result.content);
        let body = std::fs::read_to_string(&path).unwrap();
        assert_eq!(body, "hello rust\n");
    }

    #[tokio::test]
    async fn apply_patch_adds_and_deletes() {
        let dir = tempfile::tempdir().unwrap();
        let add_path = "new.txt";
        let del_path = dir.path().join("gone.txt");
        std::fs::write(&del_path, "x\n").unwrap();
        let patch = format!(
            "*** Begin Patch\n\
             *** Add File: {add_path}\n\
             +alpha\n\
             +beta\n\
             *** Delete File: {}\n\
             *** End Patch\n",
            del_path.display()
        );
        let tool = ApplyPatchTool;
        let result = tool
            .call(json!({ "patch": patch }), &ctx(dir.path().to_path_buf()))
            .await
            .unwrap();
        assert!(!result.is_error, "{}", result.content);
        assert_eq!(
            std::fs::read_to_string(dir.path().join(add_path)).unwrap(),
            "alpha\nbeta\n"
        );
        assert!(!del_path.exists());
    }

    #[tokio::test]
    async fn apply_patch_refuses_add_over_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("exists.txt");
        std::fs::write(&path, "original\n").unwrap();
        let patch = format!(
            "*** Begin Patch\n*** Add File: {}\n+wiped\n*** End Patch\n",
            path.display()
        );
        let tool = ApplyPatchTool;
        let err = tool
            .call(json!({ "patch": patch }), &ctx(dir.path().to_path_buf()))
            .await
            .expect_err("Add over existing path must fail");
        let msg = err.to_string();
        assert!(
            msg.contains("already exists") || msg.contains("Add File refused"),
            "unexpected error: {msg}"
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "original\n",
            "existing file must not be overwritten"
        );
    }

    #[test]
    fn paths_from_patch_lists_all_files() {
        let patch = "\
*** Begin Patch
*** Update File: src/a.rs
@@
-old
+new
*** Add File: src/b.rs
+hi
*** Delete File: src/c.rs
*** End Patch
";
        let paths = paths_from_patch(patch);
        assert_eq!(paths.len(), 3);
        assert_eq!(paths[0], PathBuf::from("src/a.rs"));
        assert_eq!(paths[1], PathBuf::from("src/b.rs"));
        assert_eq!(paths[2], PathBuf::from("src/c.rs"));
    }

    #[tokio::test]
    async fn check_permissions_denies_protected_path_even_after_ask_path() {
        // Ask default mode + first path would Ask; second targets .git/.
        // Must Deny without prompting so call() cannot write protected dirs.
        use crate::config::{PermissionMode, PermissionsConfig};
        use crate::permissions::PermissionChecker;

        let checker = PermissionChecker::from_config(&PermissionsConfig {
            default_mode: PermissionMode::Ask,
            rules: vec![],
            allowed_tools: vec![],
            disallowed_tools: vec![],
        });
        let patch = "\
*** Begin Patch
*** Update File: src/a.rs
@@
-old
+new
*** Update File: .git/config
@@
-x
+y
*** End Patch
";
        let decision = ApplyPatchTool
            .check_permissions(&json!({ "patch": patch }), &checker)
            .await;
        match decision {
            PermissionDecision::Deny(msg) => {
                assert!(
                    msg.contains("protected") || msg.contains(".git") || msg.contains("blocked"),
                    "expected protected-path deny, got: {msg}"
                );
            }
            other => panic!("expected Deny for later .git path, got {other:?}"),
        }
    }
}
