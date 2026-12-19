//! Claude Code: hooks in `~/.claude/settings.json`, the user-scope MCP server in
//! `~/.claude.json`.

use super::{edit_json, set_hook_group, set_json_server, AgentReport, Ctx, Owner};
use crate::hook::{Event, EVENTS};
use crate::Result;
use serde_json::json;

pub(super) fn configure(ctx: &Ctx, r: &mut AgentReport) -> Result<Owner> {
    let mut notes = vec![];
    let settings = ctx.home.join(".claude/settings.json");
    edit_json(ctx, &settings, r, |doc| {
        if !ctx.remove && doc["disableAllHooks"] == true {
            notes.push("Claude Code has disableAllHooks set; its hooks will not run".into());
        }
        for e in EVENTS {
            let timeout = match e {
                Event::SessionEnd => 1,
                Event::PermissionRequest => 2,
                _ => 5,
            };
            let group = if ctx.remove {
                None
            } else if ctx.windows {
                // With `args` Claude Code starts the program itself: no shell reads the path.
                Some(json!({"hooks": [{"type": "command", "command": ctx.exe,
                        "args": ["hook", "claude", e.arg()], "timeout": timeout}]}))
            } else {
                Some(json!({"hooks": [{"type": "command",
                        "command": ctx.hook_command("claude", e.arg())?, "timeout": timeout}]}))
            };
            set_hook_group(ctx, doc, e.name(), group)?;
        }
        Ok(())
    })?;
    r.notes.append(&mut notes);
    // An older one does not know `args`. Said when they are written.
    if ctx.windows && !ctx.remove && r.wrote.contains(&settings) {
        r.notes.push("needs Claude Code 2.1.139 or later".into());
    }
    let config = ctx.home.join(".claude.json");
    let mut owner = Owner::Absent;
    edit_json(ctx, &config, r, |doc| {
        let entry = json!({"command": ctx.exe, "args": ctx.mcp_args()});
        owner = set_json_server(ctx, doc, "mcpServers", entry)?;
        Ok(())
    })?;
    super::skill(ctx, &ctx.home.join(".claude"), r)?;
    Ok(owner)
}
