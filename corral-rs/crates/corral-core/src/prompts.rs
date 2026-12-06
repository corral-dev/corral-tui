//! Canonical human-prompt classification shared across `corral-remote`
//! (`session.userPrompts`) and `corral-tui` (`Your prompts` HUD and preview
//! anchors).
//!
//! Keeping a single Rust source of truth prevents drift between the terminal
//! UI and Apple Mac/iPhone clients. Corral's own cross-runtime handoff
//! prompts are deliberately treated as human prompts (never filtered here).

const INJECTED_EXACT: &[&str] = &["Implement the plan.", "只回复 OK。", "只回复 RESUMED。"];

const INJECTED_PREFIXES: &[&str] = &[
    "<turn_aborted>",
    "<subagent_notification>",
    "<skill>",
    "<local-command",
    "<command-name>",
    "<command-message>",
    "<system-reminder>",
    "<environment_context>",
    "<user_info>",
    "<user_action>",
    "<task-notification>",
    "<codex_internal_context",
    "<recommended_plugins>",
    "<codex_delegation>",
    "# AGENTS.md instructions",
    "你是 OpenConductor 的",
    "你将看到一批编程助手会话的摘录",
    "No response requested.",
    "Reply with exactly:",
    "【权威对话账本",
    "先按项目现有规则完成 build/test/lint",
    "对本仓库当前的 git diff 做一次 code review",
    "Briefly inform",
];

const INJECTED_SUBSTRINGS: &[&str] = &[
    "Implement the plan as specified, it is attached for your reference",
    "Do NOT edit the plan file itself",
    "To-do's from the plan have already been created",
    "Briefly inform the user about the task result",
    "【本轮回复契约】",
];

/// Returns `true` when a `user`-role turn was injected by a runtime or
/// orchestrator rather than typed by a human.
///
/// Empty/whitespace-only text returns `false`; callers that want displayable
/// human prompts should use [`is_human_user_prompt`].
pub fn is_injected_user_prompt(text: &str) -> bool {
    let raw = text.trim();
    if raw.is_empty() {
        return false;
    }
    if INJECTED_EXACT.contains(&raw) {
        return true;
    }
    if raw.starts_with("原始任务：")
        && (raw.contains("用户最新补充") || raw.contains("【本轮回复契约】"))
    {
        return true;
    }
    if INJECTED_PREFIXES.iter().any(|p| raw.starts_with(p)) {
        return true;
    }
    INJECTED_SUBSTRINGS.iter().any(|m| raw.contains(m))
}

/// Returns `true` when a message should appear in `Your prompts` across TUI,
/// Mac, and iPhone: `role == "user"`, non-empty trimmed body, and not a
/// runtime-injected prompt.
pub fn is_human_user_prompt(role: &str, text: &str) -> bool {
    role.trim().eq_ignore_ascii_case("user")
        && !text.trim().is_empty()
        && !is_injected_user_prompt(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_real_human_prompts_including_goal_and_handoff() {
        assert!(is_human_user_prompt(
            "user",
            "/goal corral 现在上下游切换到rust版本之后 会话状态都有问题"
        ));
        assert!(is_human_user_prompt("user", "$doc-update"));
        assert!(is_human_user_prompt(
            "user",
            "Task: relay\n\nYou are picking up a session from Codex."
        ));
        assert!(is_human_user_prompt(
            "user",
            "你正在接力一个来自 Claude Code 的会话"
        ));
        assert!(is_human_user_prompt("USER", "  fix the build  "));
    }

    #[test]
    fn filters_non_user_empty_and_injected_prompts() {
        assert!(!is_human_user_prompt("assistant", "hello"));
        assert!(!is_human_user_prompt("user", "   \n\t  "));

        for injected in [
            "Implement the plan.",
            "只回复 OK。",
            "只回复 RESUMED。",
            "原始任务：修复问题\n用户最新补充：继续",
            "<skill>foo</skill>",
            "<turn_aborted>interrupted</turn_aborted>",
            "<subagent_notification>done</subagent_notification>",
            "<system-reminder>keep going</system-reminder>",
            "<environment_context>cwd</environment_context>",
            "<local-command-caveat>x</local-command-caveat>",
            "<codex_internal_context>abc</codex_internal_context>",
            "# AGENTS.md instructions for repo",
            "你是 OpenConductor 的调度器",
            "No response requested.",
            "Reply with exactly: OK",
            "【权威对话账本】",
            "Please check this.\nDo NOT edit the plan file itself.",
            "Briefly inform the user about the task result.",
            "abc 【本轮回复契约】 xyz",
        ] {
            assert!(
                is_injected_user_prompt(injected),
                "expected injected: {injected}"
            );
            assert!(
                !is_human_user_prompt("user", injected),
                "expected filtered out of human prompts: {injected}"
            );
        }
    }
}
