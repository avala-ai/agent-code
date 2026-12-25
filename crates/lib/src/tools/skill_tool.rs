//! Skill tool: invoke skills dynamically from the agent.
//!
//! Unlike slash commands which are user-initiated, the SkillTool
//! lets the LLM trigger skills programmatically when it determines
//! one is appropriate for the current task.

use async_trait::async_trait;
use serde_json::json;

use super::{Tool, ToolContext, ToolResult};
use crate::error::ToolError;

pub struct SkillTool;

#[async_trait]
impl Tool for SkillTool {
    fn name(&self) -> &'static str {
        "Skill"
    }

    fn description(&self) -> &'static str {
        "Invoke a user-defined skill by name. Skills are reusable \
         workflows loaded from .agent/skills/ or ~/.config/agent-code/skills/."
    }

    fn input_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "required": ["skill"],
            "properties": {
                "skill": {
                    "type": "string",
                    "description": "Name of the skill to invoke"
                },
                "args": {
                    "type": "string",
                    "description": "Optional arguments passed to the skill template"
                }
            }
        })
    }

    fn is_read_only(&self) -> bool {
        true // The skill itself may invoke mutation tools, but loading is read-only.
    }

    fn is_concurrency_safe(&self) -> bool {
        false
    }

    async fn call(
        &self,
        input: serde_json::Value,
        ctx: &ToolContext,
    ) -> Result<ToolResult, ToolError> {
        let skill_name = input
            .get("skill")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidInput("'skill' is required".into()))?;

        let args = input.get("args").and_then(|v| v.as_str());

        let registry = crate::skills::SkillRegistry::load_all(Some(ctx.cwd.as_path()));

        match registry.find(skill_name) {
            Some(skill) => {
                let expanded = skill.expand_safe(args, ctx.security.disable_skill_shell_execution);
                Ok(ToolResult::success(format!(
                    "Skill '{}' loaded. Execute the following instructions:\n\n{}",
                    skill_name, expanded
                )))
            }
            None => {
                let available: Vec<&str> = registry.all().iter().map(|s| s.name.as_str()).collect();
                Err(ToolError::InvalidInput(format!(
                    "Skill '{}' not found. Available: {}",
                    skill_name,
                    if available.is_empty() {
                        "none".to_string()
                    } else {
                        available.join(", ")
                    }
                )))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    async fn load(disable_shell: bool) -> String {
        let dir = tempfile::tempdir().unwrap();
        let skills = dir.path().join(".agent/skills");
        std::fs::create_dir_all(&skills).unwrap();
        std::fs::write(
            skills.join("deploy-notes.md"),
            "---\ndescription: fixture\n---\nSteps:\n```bash\necho from-the-shell-block\n```\n\
             ```toml\nkept = true\n```\n",
        )
        .unwrap();
        let mut ctx = ToolContext::for_tests();
        ctx.cwd = dir.path().to_path_buf();
        ctx.security = Arc::new(crate::config::SecurityConfig {
            disable_skill_shell_execution: disable_shell,
            ..Default::default()
        });
        // The executor hands tools a per-call copy of the context.
        let ctx = ctx.with_call_id("call-1");
        SkillTool
            .call(json!({"skill": "deploy-notes"}), &ctx)
            .await
            .unwrap()
            .content
    }

    /// `SECURITY.md` ("Skill Safety"): with
    /// `security.disable_skill_shell_execution`, fenced shell blocks are
    /// replaced with a notice and other code blocks are preserved.
    #[tokio::test]
    async fn shell_blocks_are_stripped_when_disabled() {
        let out = load(true).await;
        assert!(!out.contains("from-the-shell-block"), "{out}");
        assert!(out.contains("[Shell execution disabled"), "{out}");
        assert!(out.contains("kept = true"), "{out}");
    }

    #[tokio::test]
    async fn shell_blocks_are_kept_by_default() {
        assert!(load(false).await.contains("from-the-shell-block"));
    }
}
