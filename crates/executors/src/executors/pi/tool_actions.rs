//! Maps Pi tool calls onto kanban `ActionType`s.
//!
//! Pi's built-in tools: `bash`, `read`, `edit`, `write`, plus optional `grep`,
//! `find` and `ls`. Everything else (extension and MCP tools) becomes a generic tool.

use serde_json::Value;
use workspace_utils::{
    diff::{create_unified_diff, normalize_unified_diff},
    path::make_path_relative,
};

use crate::logs::{
    ActionType, CommandExitStatus, CommandRunResult, FileChange, ToolResult,
    utils::shell_command_parsing::CommandCategory,
};

fn string_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn relative_path(args: &Value, worktree_path: &str) -> String {
    make_path_relative(string_arg(args, "path").unwrap_or_default(), worktree_path)
}

/// The action shown when a tool starts, built from the call arguments.
///
/// ```ignore
/// let action = action_for_tool("bash", &json!({"command": "ls"}), "/work");
/// assert!(matches!(action, ActionType::CommandRun { .. }));
/// ```
pub fn action_for_tool(tool_name: &str, args: &Value, worktree_path: &str) -> ActionType {
    match tool_name {
        "bash" => {
            let command = string_arg(args, "command").unwrap_or_default().to_string();
            ActionType::CommandRun {
                category: CommandCategory::from_command(&command),
                command,
                result: None,
            }
        }
        "read" => ActionType::FileRead {
            path: relative_path(args, worktree_path),
        },
        "write" => ActionType::FileEdit {
            path: relative_path(args, worktree_path),
            changes: vec![FileChange::Write {
                content: string_arg(args, "content").unwrap_or_default().to_string(),
            }],
        },
        "edit" => {
            let path = relative_path(args, worktree_path);
            let changes = edit_changes(&path, args);
            ActionType::FileEdit { path, changes }
        }
        "grep" => ActionType::Search {
            query: string_arg(args, "pattern").unwrap_or_default().to_string(),
        },
        "find" => ActionType::Search {
            query: ["pattern", "name", "path"]
                .iter()
                .find_map(|key| string_arg(args, key))
                .unwrap_or_default()
                .to_string(),
        },
        "ls" => ActionType::Search {
            query: string_arg(args, "path").unwrap_or(".").to_string(),
        },
        _ => ActionType::Tool {
            tool_name: tool_name.to_string(),
            arguments: Some(args.clone()),
            result: None,
        },
    }
}

fn edit_changes(path: &str, args: &Value) -> Vec<FileChange> {
    args.get("edits")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|edit| FileChange::Edit {
            unified_diff: create_unified_diff(
                path,
                string_arg(edit, "oldText").unwrap_or_default(),
                string_arg(edit, "newText").unwrap_or_default(),
            ),
            has_line_numbers: false,
        })
        .collect()
}

/// Short text shown as the entry content next to the tool name.
pub fn entry_content(tool_name: &str, action: &ActionType) -> String {
    match action {
        ActionType::CommandRun { command, .. } => command.clone(),
        ActionType::FileRead { path } | ActionType::FileEdit { path, .. } => path.clone(),
        ActionType::Search { query } => query.clone(),
        _ => tool_name.to_string(),
    }
}

/// Text of a Pi tool result: all `content[].text` blocks joined.
pub fn result_text(result: &Value) -> String {
    result
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|block| string_arg(block, "text"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Show streamed output of a running command; other tools have nothing to stream.
pub fn apply_partial_result(action: &mut ActionType, partial_result: &Value) {
    if let ActionType::CommandRun { result, .. } = action {
        let output = result_text(partial_result);
        if !output.is_empty() {
            *result = Some(CommandRunResult {
                exit_status: None,
                output: Some(output),
            });
        }
    }
}

/// Fold the final tool result into the action.
pub fn apply_final_result(action: &mut ActionType, tool_result: &Value, is_error: bool) {
    let text = result_text(tool_result);
    match action {
        ActionType::CommandRun { result, .. } => {
            let exit_code = tool_result
                .pointer("/structuredContent/exit_code")
                .and_then(Value::as_i64)
                .and_then(|code| i32::try_from(code).ok());
            *result = Some(CommandRunResult {
                exit_status: exit_code.map(|code| CommandExitStatus::ExitCode { code }),
                output: (!text.is_empty()).then_some(text),
            });
        }
        ActionType::FileEdit { path, changes } => {
            if let Some(patch) = tool_result
                .pointer("/details/patch")
                .and_then(Value::as_str)
                .filter(|_| !is_error)
            {
                *changes = vec![FileChange::Edit {
                    unified_diff: normalize_unified_diff(path, patch),
                    has_line_numbers: true,
                }];
            }
        }
        ActionType::Tool { result, .. } => {
            if !text.is_empty() {
                *result = Some(ToolResult::markdown(text));
            } else if !tool_result.is_null() {
                *result = Some(ToolResult::json(tool_result.clone()));
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const WORKTREE: &str = "/tmp/pi-probe";

    // Tool arguments below are copied from a probe of pi 1.7.0.
    #[test]
    fn bash_is_a_command_run() {
        let action = action_for_tool(
            "bash",
            &json!({"command": "cat a.txt", "timeout": 10}),
            WORKTREE,
        );
        let ActionType::CommandRun {
            command,
            result,
            category,
        } = action
        else {
            panic!("expected command run");
        };
        assert_eq!(command, "cat a.txt");
        assert!(result.is_none());
        assert_eq!(category, CommandCategory::Read);
    }

    #[test]
    fn read_uses_a_worktree_relative_path() {
        let action = action_for_tool(
            "read",
            &json!({"limit": null, "offset": null, "path": "/tmp/pi-probe/src/a.txt"}),
            WORKTREE,
        );
        assert!(matches!(action, ActionType::FileRead { path } if path == "src/a.txt"));
    }

    #[test]
    fn write_is_a_file_write() {
        let action = action_for_tool(
            "write",
            &json!({"content": "one\ntwo\n", "path": "b.txt"}),
            WORKTREE,
        );
        let ActionType::FileEdit { path, changes } = action else {
            panic!("expected file edit");
        };
        assert_eq!(path, "b.txt");
        assert!(matches!(&changes[..], [FileChange::Write { content }] if content == "one\ntwo\n"));
    }

    #[test]
    fn edit_builds_one_diff_per_replacement_and_prefers_the_final_patch() {
        let mut action = action_for_tool(
            "edit",
            &json!({"edits": [{"newText": "three", "oldText": "two"}], "path": "b.txt"}),
            WORKTREE,
        );
        let ActionType::FileEdit { changes, .. } = &action else {
            panic!("expected file edit");
        };
        assert_eq!(changes.len(), 1);

        let end_result = json!({
            "content": [{"type": "text", "text": "Successfully replaced 1 block(s) in b.txt."}],
            "details": {"diff": " 1 one\n-2 two\n+2 three", "patch": "--- b.txt\n+++ b.txt\n@@ -1,2 +1,2 @@\n one\n-two\n+three\n", "firstChangedLine": 2}
        });
        apply_final_result(&mut action, &end_result, false);
        let ActionType::FileEdit { changes, .. } = &action else {
            panic!("expected file edit");
        };
        let [
            FileChange::Edit {
                unified_diff,
                has_line_numbers,
            },
        ] = &changes[..]
        else {
            panic!("expected one edit");
        };
        assert!(*has_line_numbers);
        assert!(unified_diff.contains("-two") && unified_diff.contains("+three"));
    }

    #[test]
    fn search_tools_map_to_search() {
        assert!(matches!(
            action_for_tool("grep", &json!({"pattern": "three", "path": "."}), WORKTREE),
            ActionType::Search { query } if query == "three"
        ));
        assert!(matches!(
            action_for_tool("find", &json!({"pattern": "*.rs"}), WORKTREE),
            ActionType::Search { query } if query == "*.rs"
        ));
        assert!(matches!(
            action_for_tool("ls", &json!({}), WORKTREE),
            ActionType::Search { query } if query == "."
        ));
    }

    #[test]
    fn unknown_tools_keep_their_arguments_and_textual_result() {
        let mut action = action_for_tool("web_search", &json!({"queries": ["pi"]}), WORKTREE);
        apply_final_result(
            &mut action,
            &json!({"content": [{"type": "text", "text": "found it"}]}),
            false,
        );
        let ActionType::Tool {
            tool_name,
            arguments,
            result,
        } = action
        else {
            panic!("expected generic tool");
        };
        assert_eq!(tool_name, "web_search");
        assert_eq!(arguments, Some(json!({"queries": ["pi"]})));
        assert_eq!(result.unwrap().value, json!("found it"));
    }

    #[test]
    fn command_result_carries_output_and_exit_code() {
        let mut action = action_for_tool("bash", &json!({"command": "ls"}), WORKTREE);
        apply_partial_result(
            &mut action,
            &json!({"content": [{"type": "text", "text": "a.txt\n"}], "details": {}}),
        );
        let ActionType::CommandRun { result, .. } = &action else {
            panic!("expected command run");
        };
        assert_eq!(result.as_ref().unwrap().output.as_deref(), Some("a.txt\n"));

        apply_final_result(
            &mut action,
            &json!({
                "content": [{"type": "text", "text": "a.txt\nb.txt\n"}],
                "structuredContent": {"output": "a.txt\nb.txt\n", "truncated": false, "exit_code": 0, "wall_time_seconds": 0}
            }),
            false,
        );
        let ActionType::CommandRun { result, .. } = &action else {
            panic!("expected command run");
        };
        let result = result.as_ref().unwrap();
        assert_eq!(result.output.as_deref(), Some("a.txt\nb.txt\n"));
        assert!(matches!(
            result.exit_status,
            Some(CommandExitStatus::ExitCode { code: 0 })
        ));
    }
}
