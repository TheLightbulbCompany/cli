//! Every test runs on a temp home, never the real one.

use super::*;
use serde_json::json;
use std::path::Path;

const EXE: &str = if cfg!(windows) {
    "C:/opt/lb/bin/lightbulb.exe"
} else {
    "/opt/lb/bin/lightbulb"
};
const APP: &str = "/opt/other/bin/other-tool";
const EVENTS: [(&str, &str); 5] = [
    ("SessionStart", "session-start"),
    ("UserPromptSubmit", "user-prompt-submit"),
    ("PostToolUse", "post-tool-use"),
    ("Stop", "stop"),
    ("SessionEnd", "session-end"),
];

fn put(home: &Path, rel: &str, text: &str) {
    let p = home.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}

fn get(home: &Path, rel: &str) -> String {
    fs::read_to_string(home.join(rel)).unwrap_or_default()
}

fn json_at(home: &Path, rel: &str) -> Value {
    serde_json::from_str(&get(home, rel)).unwrap()
}

fn toml_at(home: &Path, rel: &str) -> toml_edit::DocumentMut {
    get(home, rel).parse().unwrap()
}

fn setup(home: &Path, remove: bool) -> Report {
    run(home, Path::new(EXE), None, remove)
}

fn agent<'a>(r: &'a Report, name: &str) -> &'a AgentReport {
    r.agents.iter().find(|a| a.name == name).unwrap()
}

fn cmd(agent: &str, arg: &str) -> String {
    if cfg!(windows) {
        return format!("{EXE} hook {agent} {arg}");
    }
    format!("'{EXE}' hook {agent} {arg}")
}

fn claude_hook(arg: &str, timeout: u64) -> Value {
    if cfg!(windows) {
        return json!({"type": "command", "command": EXE, "args": ["hook", "claude", arg],
            "timeout": timeout});
    }
    json!({"type": "command", "command": cmd("claude", arg), "timeout": timeout})
}

/// A user hook and another app's hook, which setup must keep.
fn others(event: &str) -> Value {
    json!({event: [{"hooks": [{"type": "command", "command": "echo mine"}]},
        {"hooks": [{"type": "command", "command": format!("'{APP}' local-session-hook x")}]}]})
}

/// `path` was backed up holding `original`, and a second run leaves that backup alone.
fn backed_up_once(home: &Path, rel: &str, original: &str) {
    let backup = backup_path(&home.join(rel));
    assert_eq!(fs::read_to_string(&backup).unwrap(), original, "{rel}");
    put(home, rel, &get(home, rel)); // unchanged contents, but a fresh run must not re-back-up
    setup(home, false);
    assert_eq!(fs::read_to_string(&backup).unwrap(), original, "{rel}");
}

#[test]
fn setup_writes_claude_hooks_and_mcp_and_backs_up_once() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    let settings = json!({"model": "opus", "hooks": others("Stop")}).to_string();
    let config = json!({"numStartups": 3, "mcpServers": {"other": {"command": "x"}}}).to_string();
    put(h, ".claude/settings.json", &settings);
    put(h, ".claude.json", &config);

    let r = setup(h, false);
    let claude = agent(&r, "claude");
    assert_ne!(claude.state, State::NotInstalled);
    assert_eq!(
        claude.wrote,
        [
            h.join(".claude/settings.json"),
            h.join(".claude.json"),
            h.join(".claude/skills/lightbulb/SKILL.md")
        ]
    );

    let s = json_at(h, ".claude/settings.json");
    assert_eq!(s["model"], "opus");
    for (event, arg) in EVENTS {
        let timeout = if event == "SessionEnd" { 1 } else { 5 };
        let ours = json!({"hooks": [claude_hook(arg, timeout)]});
        assert!(
            s["hooks"][event].as_array().unwrap().contains(&ours),
            "{event}"
        );
    }
    assert_eq!(s["hooks"]["Stop"].as_array().unwrap().len(), 3);
    let c = json_at(h, ".claude.json");
    assert_eq!(
        c["mcpServers"]["lightbulb"],
        json!({"command": EXE, "args": ["mcp"]})
    );
    assert_eq!(c["mcpServers"]["other"], json!({"command": "x"}));
    assert_eq!(c["numStartups"], 3);

    // Idempotent.
    assert!(agent(&setup(h, false), "claude").wrote.is_empty());
    backed_up_once(h, ".claude/settings.json", &settings);
    backed_up_once(h, ".claude.json", &config);
}

#[test]
fn setup_writes_codex_hooks_and_mcp_and_backs_up_once() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    let hooks = json!({"hooks": others("Stop")}).to_string();
    let config = "# mine\nmodel = \"gpt-5\"\n\n[mcp_servers.other]\ncommand = \"x\" # keep\n";
    put(h, ".codex/hooks.json", &hooks);
    put(h, ".codex/config.toml", config);

    let r = setup(h, false);
    assert_eq!(
        agent(&r, "codex").wrote,
        [
            h.join(".codex/hooks.json"),
            h.join(".codex/config.toml"),
            h.join(".codex/skills/lightbulb/SKILL.md")
        ]
    );
    let doc = json_at(h, ".codex/hooks.json");
    let text = get(h, ".codex/config.toml");
    assert!(text.starts_with(config), "{text}");
    let toml = toml_at(h, ".codex/config.toml");
    let path = h.join(".codex").join("hooks.json");
    for (event, arg) in EVENTS {
        let timeout = if event == "SessionEnd" { 1 } else { 5 };
        let command = cmd("codex", arg);
        let ours = json!({"hooks": [{"type": "command", "command": command, "timeout": timeout, "async": false}]});
        let index = doc["hooks"][event]
            .as_array()
            .unwrap()
            .iter()
            .position(|g| g == &ours)
            .unwrap();
        // The Stop group goes after the two already there.
        assert_eq!(index, if event == "Stop" { 2 } else { 0 });
        let label = arg.replace('-', "_");
        let key = format!("{}:{label}:{index}:0", path.display());
        assert_eq!(
            toml["hooks"]["state"][&key]["trusted_hash"].as_str(),
            Some(codex::trust_hash(&label, &command, timeout, false).as_str())
        );
    }
    let server = &toml["mcp_servers"]["lightbulb"];
    assert_eq!(server["command"].as_str(), Some(EXE));
    assert_eq!(
        server["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect::<Vec<_>>(),
        ["mcp"]
    );
    assert_eq!(
        server["default_tools_approval_mode"].as_str(),
        Some("approve")
    );

    assert!(agent(&setup(h, false), "codex").wrote.is_empty());
    backed_up_once(h, ".codex/hooks.json", &hooks);
    backed_up_once(h, ".codex/config.toml", config);
}

#[test]
fn setup_writes_cursor_hooks_and_mcp_and_backs_up_once() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    let mcp = json!({"mcpServers": {"filesystem": {"command": "npx"}}}).to_string();
    let cli =
        json!({"version": 1, "permissions": {"allow": ["Shell(ls)"], "deny": []}}).to_string();
    put(h, ".cursor/mcp.json", &mcp);
    put(h, ".cursor/cli-config.json", &cli);

    let r = setup(h, false);
    assert_eq!(
        agent(&r, "cursor").wrote,
        [
            h.join(".cursor/hooks.json"),
            h.join(".cursor/mcp.json"),
            h.join(".cursor/cli-config.json")
        ]
    );
    let hooks = json_at(h, ".cursor/hooks.json");
    assert_eq!(hooks["version"], 1);
    for (event, arg) in [
        ("sessionStart", "session-start"),
        ("beforeSubmitPrompt", "user-prompt-submit"),
        ("postToolUse", "post-tool-use"),
        ("stop", "stop"),
        ("sessionEnd", "session-end"),
    ] {
        let mut ours = json!({"command": cmd("cursor", arg), "timeout": 10});
        if event == "postToolUse" {
            ours["matcher"] = json!("*");
        }
        assert_eq!(hooks["hooks"][event], json!([ours]), "{event}");
    }
    let m = json_at(h, ".cursor/mcp.json");
    assert_eq!(
        m["mcpServers"]["lightbulb"],
        json!({"type": "stdio", "command": EXE, "args": ["mcp"]})
    );
    assert_eq!(m["mcpServers"]["filesystem"], json!({"command": "npx"}));
    assert_eq!(
        json_at(h, ".cursor/cli-config.json")["permissions"]["allow"],
        json!(["Shell(ls)", "Mcp(lightbulb:*)"])
    );

    assert!(agent(&setup(h, false), "cursor").wrote.is_empty());
    backed_up_once(h, ".cursor/mcp.json", &mcp);
    backed_up_once(h, ".cursor/cli-config.json", &cli);
    // A file setup created had nothing to back up.
    assert!(!backup_path(&h.join(".cursor/hooks.json")).exists());
}

#[test]
fn cursor_cli_config_is_created_and_removed_with_our_rule() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    fs::create_dir(h.join(".cursor")).unwrap();
    setup(h, false);
    assert_eq!(
        json_at(h, ".cursor/cli-config.json"),
        json!({"version": 1, "permissions": {"allow": ["Mcp(lightbulb:*)"]}})
    );
    setup(h, true);
    assert_eq!(
        json_at(h, ".cursor/cli-config.json")["permissions"]["allow"],
        json!([])
    );
}

#[test]
fn grok_line_says_hooks_need_trusted_folders() {
    let r = AgentReport {
        name: "grok",
        state: State::Connected("lightbulb".into()),
        ..Default::default()
    };
    assert!(r.line().contains("/hooks-trust"), "{}", r.line());
}

#[test]
fn setup_writes_grok_hooks_and_mcp_and_backs_up_once() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    let config = "[cli]\ninstaller = \"npm\"\n\n[permission]\nallow = [ \"Bash(ls)\" ]\n";
    put(h, ".grok/config.toml", config);

    let r = setup(h, false);
    assert_eq!(
        agent(&r, "grok").wrote,
        [
            h.join(".grok/hooks/lightbulb.json"),
            h.join(".grok/config.toml")
        ]
    );
    let hooks = json_at(h, ".grok/hooks/lightbulb.json");
    for (event, arg) in EVENTS {
        let timeout = if event == "SessionEnd" { 3 } else { 10 };
        let mut ours = json!({"hooks": [{"type": "command", "command": cmd("grok", arg), "timeout": timeout}]});
        if event == "PostToolUse" {
            ours["matcher"] = json!("*");
        }
        assert_eq!(hooks["hooks"][event], json!([ours]), "{event}");
    }
    let toml = toml_at(h, ".grok/config.toml");
    let server = &toml["mcp_servers"]["lightbulb"];
    assert_eq!(server["command"].as_str(), Some(EXE));
    assert_eq!(server["enabled"].as_bool(), Some(true));
    let allow: Vec<_> = toml["permission"]["allow"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert_eq!(allow, ["Bash(ls)", "MCPTool(lightbulb__*)"]);
    assert_eq!(toml["cli"]["installer"].as_str(), Some("npm"));

    assert!(agent(&setup(h, false), "grok").wrote.is_empty());
    backed_up_once(h, ".grok/config.toml", config);
}

const OC_PLUGIN: &str = ".config/opencode/plugins/lightbulb.js";
const OC_JSON: &str = ".config/opencode/opencode.json";
const OC_JSONC: &str = ".config/opencode/opencode.jsonc";

fn oc_entry(args: &[&str]) -> Value {
    let mut command = vec![EXE];
    command.extend(args);
    json!({"type": "local", "command": command, "enabled": true})
}

#[test]
fn setup_writes_opencode_plugin_and_mcp_and_backs_up_once() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    let config = json!({"$schema": "https://opencode.ai/config.json",
        "mcp": {"other": {"type": "remote", "url": "https://x/mcp"}}})
    .to_string();
    put(h, OC_JSON, &config);

    let r = setup(h, false);
    let oc = agent(&r, "opencode");
    assert_eq!(oc.state, State::Connected("lightbulb".into()));
    assert_eq!(oc.wrote, [h.join(OC_PLUGIN), h.join(OC_JSON)]);
    assert_eq!(oc.line(), "OpenCode: connected (hooks + tools)");
    let plugin = get(h, OC_PLUGIN);
    for arg in ["session-start", "post-tool-use", "stop", "session-end"] {
        assert!(plugin.contains(&format!("\"{arg}\"")), "{arg}");
    }
    // The executable is only in the JS string literal, never in a comment.
    assert_eq!(plugin.matches(EXE).count(), 1, "{plugin}");
    assert!(
        plugin.contains(&format!("const EXE = \"{EXE}\"")),
        "{plugin}"
    );
    assert!(wired(h, "opencode"));
    let c = json_at(h, OC_JSON);
    assert_eq!(c["mcp"]["lightbulb"], oc_entry(&["mcp"]));
    assert_eq!(
        c["mcp"]["other"],
        json!({"type": "remote", "url": "https://x/mcp"})
    );
    assert_eq!(c["$schema"], "https://opencode.ai/config.json");
    assert_eq!(tools(h, "opencode").as_deref(), Some("lightbulb"));
    assert_eq!(
        status(h, "opencode", ".config/opencode"),
        State::Connected("lightbulb".into())
    );

    assert!(agent(&setup(h, false), "opencode").wrote.is_empty());
    backed_up_once(h, OC_JSON, &config);
    // The plugin is ours alone: never backed up.
    assert!(!backup_path(&h.join(OC_PLUGIN)).exists());
}

#[test]
fn opencode_json_is_created_when_there_is_no_config() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    fs::create_dir_all(h.join(".config/opencode")).unwrap();
    setup(h, false);
    assert_eq!(
        json_at(h, OC_JSON),
        json!({"mcp": {"lightbulb": oc_entry(&["mcp"])}})
    );
    setup(h, true);
    assert_eq!(json_at(h, OC_JSON), json!({}));
    assert!(!h.join(OC_PLUGIN).exists());
}

#[test]
fn a_plain_opencode_jsonc_is_edited_and_no_json_is_made_beside_it() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    let config = "{\n  \"theme\": \"opencode\"\n}\n";
    put(h, OC_JSONC, config);
    let r = setup(h, false);
    assert_eq!(
        agent(&r, "opencode").state,
        State::Connected("lightbulb".into())
    );
    assert!(!h.join(OC_JSON).exists());
    let c = json_at(h, OC_JSONC);
    assert_eq!(c["mcp"]["lightbulb"], oc_entry(&["mcp"]));
    assert_eq!(c["theme"], "opencode");
    assert_eq!(tools(h, "opencode").as_deref(), Some("lightbulb"));
    backed_up_once(h, OC_JSONC, config);
    setup(h, true);
    assert_eq!(json_at(h, OC_JSONC), json!({"theme": "opencode"}));
}

#[test]
fn an_opencode_jsonc_with_comments_is_left_alone_and_the_entry_is_printed() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    let config = "{\n  // mine\n  \"theme\": \"opencode\", /* keep */\n}\n";
    put(h, OC_JSONC, config);
    let r = setup(h, false);
    let oc = agent(&r, "opencode");
    assert!(
        matches!(oc.state, State::Failed { hooks: true, .. }),
        "{oc:?}"
    );
    let snippet = format!("\"lightbulb\": {}", oc_entry(&["mcp"]));
    let line = oc.line();
    assert!(
        line.starts_with("OpenCode: hooks added, but not its tools — ") && line.contains(&snippet),
        "{line}"
    );
    assert!(line.contains("opencode.jsonc"), "{line}");
    assert_eq!(oc.wrote, [h.join(OC_PLUGIN)]);
    assert_eq!(get(h, OC_JSONC), config);
    assert!(!h.join(OC_JSON).exists());
    assert!(!backup_path(&h.join(OC_JSONC)).exists());
    assert_eq!(tools(h, "opencode"), None);

    // Pasted by the person, comments and all: connected, and the file is still not rewritten.
    let pasted =
        format!("{{\n  // mine\n  \"theme\": \"opencode\",\n  \"mcp\": {{ {snippet}, }},\n}}\n");
    put(h, OC_JSONC, &pasted);
    let r = setup(h, false);
    assert_eq!(
        agent(&r, "opencode").state,
        State::Connected("lightbulb".into())
    );
    assert_eq!(get(h, OC_JSONC), pasted);
    assert_eq!(tools(h, "opencode").as_deref(), Some("lightbulb"));

    // Removing cannot take it out either: the person is told to.
    let r = setup(h, true);
    let oc = agent(&r, "opencode");
    assert!(
        matches!(&oc.state, State::Failed { why, .. } if why.contains("take \"lightbulb\" out of \"mcp\"")),
        "{oc:?}"
    );
    assert_eq!(get(h, OC_JSONC), pasted);
    assert!(!h.join(OC_PLUGIN).exists());
}

#[test]
fn an_opencode_jsonc_that_is_not_even_jsonc_is_a_syntax_error() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    put(h, OC_JSONC, "{\n  // mine\n  \"theme\": \n}\n");
    let r = setup(h, false);
    let line = agent(&r, "opencode").line();
    assert!(line.contains("opencode.jsonc has a syntax error"), "{line}");
    assert!(!line.contains("has comments"), "{line}");
    assert_eq!(get(h, OC_JSONC), "{\n  // mine\n  \"theme\": \n}\n");
}

#[test]
fn strip_jsonc_takes_out_comments_and_trailing_commas_only() {
    let text = "{\"a\": \"// not a comment\", /* x */ \"b\": [1, 2,], // y\n \"c\": \"\\\"/*\",}";
    assert_eq!(
        serde_json::from_str::<Value>(&strip_jsonc(text)).unwrap(),
        json!({"a": "// not a comment", "b": [1, 2], "c": "\"/*"})
    );
}

/// Runs `driver` (an ES module; its last argument is the plugin's path) under node with the
/// generated plugin and a fake `lightbulb` that logs each call and offers mail `m1` when asked
/// for mail (at a session's start, a `block` with ids, which the plugin must not ack). `None`
/// when node is not installed. Returns what it printed (JSON) and the log.
fn run_plugin(driver: &str) -> Option<(Value, String)> {
    if std::process::Command::new("node")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("node not installed: plugin smoke test skipped");
        return None;
    }
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    let log = dir.join("calls.log");
    // A path a shell or JS literal could trip on.
    let exe = dir.join("it's a dir").join("lightbulb");
    fs::create_dir(exe.parent().unwrap()).unwrap();
    let exe = fake_lightbulb(dir, exe, &log);
    let exe_s = exe.to_string_lossy();
    let ctx = Ctx {
        home: dir,
        exe: &exe_s,
        server: DEFAULT_SERVER,
        remove: false,
        windows: cfg!(windows),
    };
    fs::write(dir.join("plugin.mjs"), opencode::plugin_js(&ctx)).unwrap();
    // Each call starts a whole node on Windows: more time for those no event waits for.
    let driver = if cfg!(windows) {
        driver.replace("setTimeout(r, 300)", "setTimeout(r, 5000)")
    } else {
        driver.into()
    };
    let out = std::process::Command::new("node")
        .args(["--input-type=module", "-e", &driver])
        .arg(dir.join("plugin.mjs"))
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let printed = serde_json::from_slice(&out.stdout).unwrap();
    Some((printed, fs::read_to_string(&log).unwrap_or_default()))
}

/// The fake program `run_plugin` describes, at `exe`.
#[cfg(unix)]
fn fake_lightbulb(_dir: &Path, exe: PathBuf, log: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    fs::write(
        &exe,
        format!(
            "#!/bin/sh\nin=$(cat)\nprintf '%s %s %s\\n' \"$2\" \"$3\" \"$in\" >> '{log}'\ncase \"$3:$in\" in post-tool-use:*'\"mail\":true'*|stop:*'\"mail\":true'*) echo '{{\"text\":\"mail\",\"ids\":[\"m1\"]}}';; session-start:*'\"mail\":true'*) echo '{{\"text\":\"block\",\"ids\":[\"m1\"]}}';; esac\n",
            log = log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
    exe
}

/// Windows starts no script by its own name, so it is a copy of node: `lightbulb.exe hook ...`
/// then runs the `hook.js` of the folder the driver was started in.
#[cfg(windows)]
fn fake_lightbulb(dir: &Path, exe: PathBuf, log: &Path) -> PathBuf {
    let node = std::process::Command::new("node")
        .args(["-p", "process.execPath"])
        .output()
        .unwrap();
    let exe = exe.with_extension("exe");
    fs::copy(String::from_utf8(node.stdout).unwrap().trim(), &exe).unwrap();
    let log = serde_json::to_string(log).unwrap();
    let script = r#"
const fs = require("node:fs");
const [agent, event] = process.argv.slice(2);
const input = fs.readFileSync(0, "utf8");
fs.appendFileSync(LOG, `${agent} ${event} ${input}\n`);
if (input.includes('"mail":true')) {
  if (event === "post-tool-use" || event === "stop") console.log('{"text":"mail","ids":["m1"]}');
  if (event === "session-start") console.log('{"text":"block","ids":["m1"]}');
}
"#;
    fs::write(dir.join("hook.js"), script.replace("LOG", &log)).unwrap();
    exe
}

/// OpenCode 1.x: the default export's `server()`, with a fake 1.x client.
#[test]
fn the_opencode_plugin_runs_hooks_and_injects_their_text() {
    let driver = r#"
const { default: plugin } = await import("file://" + process.argv.at(-1));
const Lightbulb = plugin.server;
const prompts = [];
// The 1st prompt throws, the 2nd answers with an error (the SDK's default), the rest succeed.
const client = { session: {
  get: async ({ path }) => ({ data: { id: path.id, parentID: path.id === "child2" ? "p" : undefined } }),
  prompt: async (o) => {
    prompts.push(o);
    if (prompts.length === 1) throw new Error("down");
    if (prompts.length === 2) return { error: { name: "BadRequest" } };
    return { data: {} };
  },
} };
const h = await Lightbulb({ client, directory: "/tmp/proj" });
const tool = (id) => h["tool.execute.after"]({ tool: "bash", sessionID: id, callID: "c", args: {} }, {});
const idle = (id) => h.event({ event: { type: "session.idle", properties: { sessionID: id } } });
await h.event({ event: { type: "session.created", properties: { info: { id: "ses_a" } } } });
// ses_b: no chat.message seen (resumed before the plugin loaded), so it is never pushed to.
await h.event({ event: { type: "session.created", properties: { info: { id: "ses_b" } } } });
await h.event({ event: { type: "session.created", properties: { info: { id: "child1", parentID: "ses_a" } } } });
await h["chat.message"](
  { sessionID: "ses_a", agent: "plan", model: { providerID: "p", modelID: "m" }, variant: "high" },
  { message: { sessionID: "ses_a", role: "user", agent: "plan", model: { providerID: "p", modelID: "m" } }, parts: [] },
);
await tool("ses_a"); // prompt throws: no ack
await tool("ses_a"); // prompt answers an error: no ack
// Two tool calls at once: only one is offered the mail; one ack.
await Promise.all([tool("ses_a"), tool("ses_a")]);
await tool("ses_b");
await tool("child1");
await tool("child2");
await idle("ses_a"); // a turn, not awaited by the event; one ack after it
await idle("ses_b");
await new Promise((r) => setTimeout(r, 300));
await h.event({ event: { type: "session.deleted", properties: { info: { id: "ses_a" } } } });
await h.event({ event: { type: "message.updated", properties: {} } });
console.log(JSON.stringify(prompts));
"#;
    let Some((prompts, text)) = run_plugin(driver) else {
        return;
    };
    // Every push keeps the session's own agent and model: mail never switches plan to build.
    let body = |no_reply: bool| {
        let mut b = json!({"parts": [{"type": "text", "text": "mail"}], "agent": "plan",
            "model": {"providerID": "p", "modelID": "m"}, "variant": "high"});
        if no_reply {
            b["noReply"] = json!(true);
        }
        json!({"path": {"id": "ses_a"}, "body": b})
    };
    assert_eq!(
        prompts,
        json!([body(true), body(true), body(true), body(false)])
    );
    // A session with no agent recorded asks for no mail, so it stays in the inbox; only a
    // prompt that went in is acked.
    let call = |arg: &str, id: &str, mail: bool| {
        // A tool call also carries the tool and its args (what `capture` summarises).
        let tool = if arg == "post-tool-use" {
            ",\"tool\":\"bash\",\"args\":{}"
        } else {
            ""
        };
        format!("opencode {arg} {{\"session_id\":\"{id}\",\"cwd\":\"/tmp/proj\",\"mail\":{mail}{tool}}}")
    };
    let ack = r#"opencode ack {"session_id":"ses_a","cwd":"/tmp/proj","mail":false,"ids":["m1"]}"#
        .to_string();
    let mut want = vec![
        call("session-start", "ses_a", false),
        call("session-start", "ses_b", false),
        call("post-tool-use", "ses_a", true),
        call("post-tool-use", "ses_a", true),
        call("post-tool-use", "ses_a", true),
        call("post-tool-use", "ses_a", false),
        ack.clone(),
        call("post-tool-use", "ses_b", false),
        call("stop", "ses_a", true),
        ack,
        call("stop", "ses_b", false),
        call("session-end", "ses_a", false),
    ];
    let mut got: Vec<_> = text.lines().map(String::from).collect();
    // Concurrent calls log in either order.
    got.sort();
    want.sort();
    assert_eq!(got, want, "{text}");
}

/// OpenCode 2.x: loaded the way 2.x loads it (a default `{id, setup}`), driven by a fake 2.x
/// context: events from `ctx.event.subscribe`, `ctx.session.get` and `ctx.session.prompt`.
#[test]
fn the_opencode_plugin_runs_under_opencode_2() {
    let driver = r#"
const mod = await import("file://" + process.argv.at(-1));
// What 2.x's PluginModule schema requires: default {id: string, setup: function}.
if (typeof mod.default?.id !== "string" || typeof mod.default?.setup !== "function") throw new Error("2.x shape");
const prompts = [];
const ev = (type, data) => ({ id: "evt", created: 0, type, data });
const events = [
  ev("session.created", { sessionID: "ses_a", location: { directory: "/tmp/proj" } }),
  ev("session.created", { sessionID: "child1", parentID: "ses_a", location: { directory: "/tmp/proj" } }),
  ev("session.tool.success", { sessionID: "ses_a" }), // prompt throws: no ack
  ev("session.tool.failed", { sessionID: "ses_a" }), // goes in: one ack
  ev("session.tool.success", { sessionID: "child1" }),
  ev("session.tool.success", { sessionID: "child2" }), // a subagent's, seen only by session.get
  ev("session.tool.success", { sessionID: "ses_c" }), // resumed: its folder from session.get
  ev("session.step.started", { sessionID: "ses_a" }),
  ev("session.idle", { sessionID: "ses_a" }),
  ev("session.deleted", { sessionID: "ses_a" }),
];
let drained;
const done = new Promise((r) => (drained = r));
let subscriptions = 0;
const ctx = {
  location: { directory: "/tmp/fallback" },
  session: {
    get: async ({ sessionID }) => ({ id: sessionID, parentID: sessionID === "child2" ? "p" : undefined,
      location: { directory: sessionID === "ses_c" ? "/tmp/other" : "/tmp/proj" } }),
    prompt: async (input) => {
      prompts.push(input);
      if (prompts.length === 1) throw new Error("refused");
      return { id: "msg_1" };
    },
  },
  event: {
    subscribe: ({ signal }) => ({
      [Symbol.asyncIterator]() {
        subscriptions++;
        let i = 0;
        return {
          next: () => {
            if (i < events.length) return Promise.resolve({ done: false, value: events[i++] });
            // Asked for more: every event has been handled.
            drained();
            return new Promise((r) => signal.addEventListener("abort", () => r({ done: true }), { once: true }));
          },
          return: () => Promise.resolve({ done: true }),
        };
      },
    }),
  },
};
const cleanup = await mod.default.setup(ctx);
await done;
await cleanup();
console.log(JSON.stringify({ prompts, subscriptions }));
"#;
    let Some((out, text)) = run_plugin(driver) else {
        return;
    };
    // A 2.x prompt names no agent or model: it runs as the session's own.
    let prompt = |id: &str| json!({"sessionID": id, "text": "mail", "delivery": "steer"});
    assert_eq!(
        out,
        json!({"prompts": [prompt("ses_a"), prompt("ses_a"), prompt("ses_c"), prompt("ses_a")],
            "subscriptions": 1})
    );
    let call = |arg: &str, id: &str, cwd: &str, mail: bool| {
        format!("opencode {arg} {{\"session_id\":\"{id}\",\"cwd\":\"{cwd}\",\"mail\":{mail}}}")
    };
    let ack = |id: &str, cwd: &str| {
        format!("opencode ack {{\"session_id\":\"{id}\",\"cwd\":\"{cwd}\",\"mail\":false,\"ids\":[\"m1\"]}}")
    };
    let want = [
        call("session-start", "ses_a", "/tmp/proj", false),
        call("post-tool-use", "ses_a", "/tmp/proj", true),
        call("post-tool-use", "ses_a", "/tmp/proj", true),
        ack("ses_a", "/tmp/proj"),
        call("post-tool-use", "ses_c", "/tmp/other", true),
        ack("ses_c", "/tmp/other"),
        call("stop", "ses_a", "/tmp/proj", true),
        ack("ses_a", "/tmp/proj"),
        call("session-end", "ses_a", "/tmp/proj", false),
    ];
    assert_eq!(text.lines().collect::<Vec<_>>(), want, "{text}");
}

/// OpenCode 1.x: before each request of a session the plugin adds the block its start hook
/// offered to the system prompt; the hook runs once per session and nothing is acked (the start
/// offers no mail). A subagent's session, or a request with no session, gets none.
#[test]
fn the_opencode_plugin_adds_the_start_block_to_the_system_prompt() {
    let driver = r#"
const { default: plugin } = await import("file://" + process.argv.at(-1));
const client = { session: {
  get: async ({ path }) => ({ data: { id: path.id, parentID: path.id === "child2" ? "p" : undefined } }),
  prompt: async () => ({ data: {} }),
} };
const h = await plugin.server({ client, directory: "/tmp/proj" });
const transform = async (sessionID) => {
  const output = { system: ["base"] };
  await h["experimental.chat.system.transform"]({ sessionID, model: {} }, output);
  return output.system;
};
await h.event({ event: { type: "session.created", properties: { info: { id: "ses_a" } } } });
const systems = [];
// Two requests at once share the one start hook.
systems.push(...(await Promise.all([transform("ses_a"), transform("ses_a")])));
systems.push(await transform("ses_a"));
systems.push(await transform("child2"));
systems.push(await transform(undefined));
await new Promise((r) => setTimeout(r, 300));
console.log(JSON.stringify(systems));
"#;
    let Some((systems, text)) = run_plugin(driver) else {
        return;
    };
    let with = json!(["base", "block"]);
    assert_eq!(systems, json!([with, with, with, ["base"], ["base"]]));
    let call = |arg: &str, mail: bool| {
        format!("opencode {arg} {{\"session_id\":\"ses_a\",\"cwd\":\"/tmp/proj\",\"mail\":{mail}}}")
    };
    assert_eq!(
        text.lines().collect::<Vec<_>>(),
        [
            call("session-start", false).as_str(),
            call("session-start", true).as_str()
        ],
        "{text}"
    );
}

/// OpenCode 2.x: the same through `ctx.session.hook("context")`, which runs before each of a
/// session's requests with its system parts; the registration is disposed at cleanup.
#[test]
fn the_opencode_plugin_adds_the_start_block_under_opencode_2() {
    let driver = r#"
const { default: plugin } = await import("file://" + process.argv.at(-1));
const hooks = {};
let disposed = 0;
const ctx = {
  location: { directory: "/tmp/fallback" },
  session: {
    get: async ({ sessionID }) => ({ id: sessionID, parentID: sessionID === "child2" ? "p" : undefined,
      location: { directory: "/tmp/proj" } }),
    prompt: async () => ({ id: "msg_1" }),
    hook: async (name, callback) => {
      hooks[name] = callback;
      return { dispose: async () => void disposed++ };
    },
  },
  event: { subscribe: ({ signal }) => ({ [Symbol.asyncIterator]: () => ({
    next: () => new Promise((r) => signal.addEventListener("abort", () => r({ done: true }), { once: true })),
    return: () => Promise.resolve({ done: true }),
  }) }) },
};
const cleanup = await plugin.setup(ctx);
const context = async (sessionID) => {
  const event = { sessionID, agent: "build", model: {}, system: [{ type: "text", text: "base" }],
    messages: [], options: {}, tools: {} };
  await hooks.context(event);
  return event.system.map((p) => p.text);
};
const systems = [await context("ses_a"), await context("ses_a"), await context("child2")];
await new Promise((r) => setTimeout(r, 300));
await cleanup();
console.log(JSON.stringify({ systems, disposed }));
"#;
    let Some((out, text)) = run_plugin(driver) else {
        return;
    };
    assert_eq!(
        out,
        json!({"systems": [["base", "block"], ["base", "block"], ["base"]], "disposed": 1})
    );
    assert_eq!(
        text.lines().collect::<Vec<_>>(),
        [r#"opencode session-start {"session_id":"ses_a","cwd":"/tmp/proj","mail":true}"#],
        "{text}"
    );
}

#[test]
fn remove_takes_only_our_entries() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    let app_server = json!({"command": APP, "args": ["serve"]});
    let json_files = [
        (
            ".claude/settings.json",
            json!({"model": "opus", "hooks": others("Stop")}),
        ),
        (".claude.json", json!({"mcpServers": {"other": app_server}})),
        (
            ".codex/hooks.json",
            json!({"hooks": others("SessionStart")}),
        ),
        (
            ".cursor/hooks.json",
            json!({"version": 1, "hooks": {"stop": [{"command": "echo mine"}]}}),
        ),
        (
            ".cursor/mcp.json",
            json!({"mcpServers": {"other": app_server}}),
        ),
        (
            ".cursor/cli-config.json",
            json!({"permissions": {"allow": ["Mcp(other:*)"]}}),
        ),
        (
            ".config/opencode/opencode.json",
            json!({"mcp": {"other": {"type": "local", "command": [APP, "serve"]}}}),
        ),
    ];
    for (rel, v) in &json_files {
        put(h, rel, &v.to_string());
    }
    let codex = "model = \"gpt-5\"\n\n[mcp_servers.other]\ncommand = \"x\"\n";
    let grok = "[permission]\nallow = [\"Bash(ls)\"]\n";
    put(h, ".codex/config.toml", codex);
    put(h, ".grok/config.toml", grok);

    setup(h, false);
    let r = setup(h, true);
    for a in &r.agents {
        assert!(
            a.state == State::Removed && !a.wrote.is_empty() && a.notes.is_empty(),
            "{a:?}"
        );
    }
    for (rel, v) in &json_files {
        assert_eq!(&json_at(h, rel), v, "{rel}");
    }
    assert_eq!(get(h, ".codex/config.toml").trim_end(), codex.trim_end());
    assert_eq!(get(h, ".grok/config.toml").trim_end(), grok.trim_end());
    // Our own Grok hook file and OpenCode plugin are gone.
    assert!(!h.join(".grok/hooks/lightbulb.json").exists());
    assert!(!h.join(OC_PLUGIN).exists());
    // Nothing left to remove.
    assert!(setup(h, true).agents.iter().all(|a| a.wrote.is_empty()));
}

#[test]
fn setup_takes_the_lightbulb_name_from_the_app_or_hosted_entry_only() {
    let desk = "/Applications/Lightbulb.app/Contents/MacOS/lightbulb-desktop";
    // The retired hosted MCP: an upgrader's dead entry gives way to ours.
    let hosted = "https://api.thelightbulb.company/mcp";
    // (a `lightbulb` entry's JSON, OpenCode JSON and TOML; whether ours replaces it)
    let cases = [
        (
            json!({"command": desk, "args": ["session-mcp"], "env": {"A": "1"}}),
            json!({"type": "local", "command": [desk, "session-mcp"]}),
            format!("command = \"{desk}\"\nargs = [\"session-mcp\"]\nstartup_timeout_sec = 30\n"),
            true,
        ),
        (
            json!({"type": "http", "url": hosted}),
            json!({"type": "remote", "url": hosted}),
            format!("url = \"{hosted}\"\n"),
            true,
        ),
        (
            json!({"command": APP, "args": ["serve"], "env": {"A": "1"}}),
            json!({"type": "local", "command": [APP, "serve"]}),
            format!("command = \"{APP}\"\nargs = [\"serve\"]\n"),
            false,
        ),
        (
            json!({"type": "http", "url": "https://x/mcp"}),
            json!({"type": "remote", "url": "https://x/mcp"}),
            "url = \"https://x/mcp\"\n".to_string(),
            false,
        ),
    ];
    for (entry, oc, toml, replaced) in cases {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let other = json!({"mcpServers": {"lightbulb": entry}});
        let other_oc = json!({"mcp": {"lightbulb": oc}});
        let other_toml = format!("[mcp_servers.lightbulb]\n{toml}");
        let put_all = || {
            put(h, OC_JSON, &other_oc.to_string());
            put(h, ".claude.json", &other.to_string());
            put(h, ".cursor/mcp.json", &other.to_string());
            put(h, ".codex/config.toml", &other_toml);
            put(h, ".grok/config.toml", &other_toml);
        };
        fs::create_dir(h.join(".claude")).unwrap();
        put_all();
        let r = run(h, Path::new(EXE), None, false);
        let in_the_way =
            "another \"lightbulb\" tool server is in the way (take it out, then run setup)";
        for (name, dot) in AGENTS {
            let want = if replaced {
                State::Connected("lightbulb".into())
            } else {
                State::HooksOnly(in_the_way.into())
            };
            assert_eq!(agent(&r, name).state, want, "{name} {other}");
            assert_eq!(status(h, name, dot), want, "{name} {other}");
        }
        if !replaced {
            assert_eq!(json_at(h, ".claude.json"), other);
            assert_eq!(json_at(h, ".cursor/mcp.json"), other);
            assert!(get(h, ".codex/config.toml").starts_with(&other_toml));
            assert_eq!(json_at(h, OC_JSON), other_oc);
            assert!(!get(h, ".cursor/cli-config.json").contains("Mcp(lightbulb:*)"));
            assert!(!get(h, ".grok/config.toml").contains("MCPTool"));
            // Removing leaves it too.
            run(h, Path::new(EXE), None, true);
            assert_eq!(json_at(h, ".claude.json"), other);
            assert!(get(h, ".codex/config.toml").starts_with(&other_toml));
            continue;
        }
        for rel in [".claude.json", ".cursor/mcp.json"] {
            let server = &json_at(h, rel)["mcpServers"]["lightbulb"];
            assert_eq!(server["command"], EXE, "{rel}");
            assert_eq!(server["args"], json!(["mcp"]), "{rel}");
            assert!(
                server.get("env").is_none() && server.get("url").is_none(),
                "{rel}"
            );
        }
        for rel in [".codex/config.toml", ".grok/config.toml"] {
            let doc = toml_at(h, rel);
            let server = &doc["mcp_servers"]["lightbulb"];
            assert_eq!(server["command"].as_str(), Some(EXE), "{rel}");
            assert!(server.get("startup_timeout_sec").is_none(), "{rel}");
            assert!(server.get("url").is_none(), "{rel}");
        }
        assert_eq!(json_at(h, OC_JSON)["mcp"]["lightbulb"], oc_entry(&["mcp"]));
        // Removing takes ours out.
        run(h, Path::new(EXE), None, true);
        assert!(json_at(h, ".claude.json").get("mcpServers").is_none());
    }
}

#[test]
fn setup_touches_only_installed_agents() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    fs::create_dir(h.join(".grok")).unwrap();
    let r = setup(h, false);
    let found: Vec<_> = r
        .agents
        .iter()
        .filter(|a| a.state != State::NotInstalled)
        .map(|a| a.name)
        .collect();
    assert_eq!(found, ["grok"]);
    for missing in [".claude", ".claude.json", ".codex", ".cursor", ".config"] {
        assert!(!h.join(missing).exists(), "{missing}");
    }
    assert_eq!(agent(&r, "claude").line(), "Claude Code: not installed");
}

#[test]
fn hook_command_quotes_the_executable() {
    let ctx = Ctx {
        home: Path::new("/"),
        exe: "/opt/it's/lightbulb",
        server: "lightbulb",
        remove: false,
        windows: false,
    };
    let c = ctx.hook_command("grok", "stop").unwrap();
    assert_eq!(c, r"'/opt/it'\''s/lightbulb' hook grok stop");
    assert!(ctx.is_ours(&c));
    assert!(!ctx.is_ours(&format!("'{APP}' local-session-hook grok stop")));
}

#[cfg(unix)] // unix only: files have no mode on Windows
#[test]
fn backups_and_rewrites_keep_the_source_mode() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    put(h, ".claude/settings.json", "{}");
    put(h, ".claude.json", "{\"token\": \"secret\"}");
    for rel in [".claude/settings.json", ".claude.json"] {
        fs::set_permissions(h.join(rel), fs::Permissions::from_mode(0o600)).unwrap();
    }
    setup(h, false);
    for rel in [".claude/settings.json", ".claude.json"] {
        let p = h.join(rel);
        for f in [backup_path(&p), p] {
            let mode = fs::metadata(&f).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{}", f.display());
        }
    }
    // No temp files left behind.
    let left: Vec<_> = fs::read_dir(h.join(".claude"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains("lightbulb-tmp"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn a_shared_group_keeps_the_other_hooks() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    let mine = json!({"type": "command", "command": "echo mine"});
    let stale = json!({"type": "command", "command": cmd("claude", "stop"), "timeout": 99});
    put(
        h,
        ".claude/settings.json",
        &json!({"hooks": {"Stop": [{"hooks": [mine, stale]}]}}).to_string(),
    );
    setup(h, false);
    let ours = claude_hook("stop", 5);
    assert_eq!(
        json_at(h, ".claude/settings.json")["hooks"]["Stop"],
        json!([{"hooks": [mine, ours]}])
    );
    setup(h, true);
    assert_eq!(
        json_at(h, ".claude/settings.json"),
        json!({"hooks": {"Stop": [{"hooks": [mine]}]}})
    );
}

#[test]
fn files_setup_created_are_deleted_on_remove() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    fs::create_dir(h.join(".cursor")).unwrap();
    fs::create_dir(h.join(".grok")).unwrap();
    setup(h, false);
    assert!(h.join(".cursor/hooks.json").exists());
    assert!(h.join(".grok/hooks/lightbulb.json").exists());
    setup(h, true);
    assert!(!h.join(".cursor/hooks.json").exists());
    assert!(!h.join(".grok/hooks/lightbulb.json").exists());
}

#[test]
fn a_bad_server_name_writes_nothing() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    fs::create_dir(h.join(".claude")).unwrap();
    let r = run(h, Path::new(EXE), Some("a:b"), false);
    assert!(agent(&r, "claude").wrote.is_empty());
    assert!(
        matches!(&agent(&r, "claude").state, State::Failed { why, .. } if why.contains("server name"))
    );
    assert!(!h.join(".claude.json").exists());
}

#[test]
fn a_non_default_server_name_is_passed_to_mcp() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    for dir in [".claude", ".codex", ".cursor", ".grok", ".config/opencode"] {
        fs::create_dir_all(h.join(dir)).unwrap();
    }
    run(h, Path::new(EXE), Some("work-tools"), false);
    assert_eq!(
        json_at(h, OC_JSON)["mcp"]["work-tools"],
        oc_entry(&["mcp", "--server-name", "work-tools"])
    );
    let args = json!(["mcp", "--server-name", "work-tools"]);
    assert_eq!(
        json_at(h, ".claude.json")["mcpServers"]["work-tools"]["args"],
        args
    );
    assert_eq!(
        json_at(h, ".cursor/mcp.json")["mcpServers"]["work-tools"]["args"],
        args
    );
    for rel in [".codex/config.toml", ".grok/config.toml"] {
        let doc = toml_at(h, rel);
        let got: Vec<_> = doc["mcp_servers"]["work-tools"]["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert_eq!(got, ["mcp", "--server-name", "work-tools"], "{rel}");
    }
}

#[test]
fn codex_says_it_trusted_the_hooks() {
    let home = tempfile::tempdir().unwrap();
    fs::create_dir(home.path().join(".codex")).unwrap();
    let r = setup(home.path(), false);
    assert_eq!(
        agent(&r, "codex").line(),
        "Codex: connected (hooks + tools); skill lightbulb. Its hook prompt was answered for you."
    );
    // Said once: a second run has nothing new to trust.
    assert_eq!(
        agent(&setup(home.path(), false), "codex").line(),
        "Codex: connected (hooks + tools)"
    );
}

#[test]
fn a_codex_hook_in_a_shared_group_says_codex_will_ask() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    let other = json!({"type": "command", "command": "echo other"});
    let stale = json!({"type": "command", "command": cmd("codex", "stop")});
    put(
        h,
        ".codex/hooks.json",
        &json!({"hooks": {"Stop": [{"hooks": [other, stale]}]}}).to_string(),
    );
    let r = setup(h, false);
    let codex = agent(&r, "codex");
    assert!(
        codex.notes.iter().any(|n| n
            == "Codex: the Stop hook shares a group with another tool's; Codex will ask you to trust it once (/hooks)"),
        "{:?}",
        codex.notes
    );
    // Only the shared group goes untrusted.
    let config = get(h, ".codex/config.toml");
    assert!(!config.contains(":stop:"), "{config}");
    assert!(config.contains(":session_start:0:0"), "{config}");
}

#[cfg(unix)] // unix only: OpenCode's line differs, see `opencode_advice_on_windows_names_no_unix_command`
#[test]
fn the_closing_words_name_what_is_connected_and_the_command_to_type() {
    assert_eq!(
        summary(
            &["Claude Code", "Codex", "Cursor", "Grok CLI", "OpenCode"],
            "lightbulb"
        ),
        "Lightbulb is on.
  Connected: Claude Code, Codex, Cursor, Grok CLI, OpenCode

Try it: open Claude Code in any folder and ask \"list my other sessions\".
OpenCode loads Lightbulb when its background service starts: stop it once (pkill -f 'opencode.* serve') and open OpenCode again.
Add your other computer or a teammate: lightbulb invite
Check everything: lightbulb doctor"
    );
    assert!(summary(&["Codex"], "lightbulb").contains("open Codex in any folder"));
    assert!(!summary(&["Codex"], "lightbulb").contains("OpenCode"));
}

#[test]
fn a_file_it_cannot_read_is_a_failure_not_a_name_clash() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    // The tools file is broken: the hooks still go in.
    fs::create_dir(h.join(".claude")).unwrap();
    put(h, ".claude.json", "{not json");
    // The hooks file is broken: nothing goes in.
    put(h, ".cursor/hooks.json", "[]");
    let r = run(h, Path::new(EXE), None, false);
    let (claude, cursor) = (agent(&r, "claude"), agent(&r, "cursor"));
    assert!(matches!(claude.state, State::Failed { hooks: true, .. }));
    assert!(matches!(cursor.state, State::Failed { hooks: false, .. }));
    let line = claude.line();
    assert!(
        line.starts_with("Claude Code: hooks added, but not its tools — "),
        "{line}"
    );
    assert!(line.contains(".claude.json"), "{line}");
    let line = cursor.line();
    assert!(line.starts_with("Cursor: not connected — "), "{line}");
    assert!(!line.contains("tool server name"), "{line}");
}

#[test]
fn the_skill_is_installed_for_claude_and_codex_and_removed_with_setup() {
    let d = tempfile::tempdir().unwrap();
    let h = d.path();
    for dir in [".claude", ".codex", ".cursor", ".grok", ".config/opencode"] {
        fs::create_dir_all(h.join(dir)).unwrap();
    }
    // A skill an older build installed under its old name goes.
    put(h, ".claude/skills/lightbulb-network/SKILL.md", "old");
    setup(h, false);
    assert!(!h.join(".config/opencode/skills").exists());
    assert!(!h.join(".claude/skills/lightbulb-network").exists());
    let rel = ".claude/skills/lightbulb/SKILL.md";
    let skill = get(h, rel);
    assert!(skill.starts_with("---\nname: lightbulb\ndescription: "));
    assert_eq!(get(h, ".codex/skills/lightbulb/SKILL.md"), skill);
    assert!(!h.join(".cursor/skills").exists() && !h.join(".grok/skills").exists());
    // A second run changes nothing; another tool's skills are left alone.
    put(h, ".claude/skills/other/SKILL.md", "mine");
    assert!(setup(h, false).agents[0].notes.is_empty());
    setup(h, true);
    assert!(!h.join(".claude/skills/lightbulb").exists());
    assert!(!h.join(".codex/skills/lightbulb").exists());
    assert_eq!(get(h, ".claude/skills/other/SKILL.md"), "mine");
}

#[test]
fn our_old_lightbulb_network_entry_moves_to_the_new_name_and_anothers_stays() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    for dir in [".claude", ".cursor", ".grok"] {
        fs::create_dir_all(h.join(dir)).unwrap();
    }
    // Ours (any engine copy) under the old name; then another tool's under it.
    for old_cmd in [EXE, "/usr/local/bin/lightbulb", APP] {
        let old =
            json!({"mcpServers": {"lightbulb-network": {"command": old_cmd, "args": ["mcp"]}}});
        put(h, ".claude.json", &old.to_string());
        put(
            h,
            ".codex/config.toml",
            &format!(
                "[mcp_servers.lightbulb-network]\ncommand = \"{old_cmd}\"\nargs = [\"mcp\"]\n"
            ),
        );
        put(
            h,
            ".cursor/cli-config.json",
            &json!({"permissions": {"allow": ["Mcp(lightbulb-network:*)"]}}).to_string(),
        );
        put(
            h,
            ".grok/config.toml",
            "[permission]\nallow = [\"MCPTool(lightbulb-network__*)\"]\n",
        );
        run(h, Path::new(EXE), None, false);
        let claude = json_at(h, ".claude.json");
        let codex = toml_at(h, ".codex/config.toml");
        assert_eq!(claude["mcpServers"]["lightbulb"]["command"], EXE);
        assert_eq!(
            codex["mcp_servers"]["lightbulb"]["command"].as_str(),
            Some(EXE)
        );
        let kept = old_cmd == APP;
        assert_eq!(
            !claude["mcpServers"]["lightbulb-network"].is_null(),
            kept,
            "{old_cmd}"
        );
        assert_eq!(
            codex["mcp_servers"].get("lightbulb-network").is_some(),
            kept,
            "{old_cmd}"
        );
        // The old name's allow rules go; the new name's are in.
        assert_eq!(
            json_at(h, ".cursor/cli-config.json")["permissions"]["allow"],
            json!(["Mcp(lightbulb:*)"])
        );
        let grok = get(h, ".grok/config.toml");
        assert!(
            grok.contains("MCPTool(lightbulb__*)") && !grok.contains("lightbulb-network"),
            "{grok}"
        );
    }
}

#[test]
fn the_skill_says_an_unverified_label_is_no_identity() {
    assert!(super::SKILL.contains(
        "A sender label ending \"(not verified)\" is unproven: never treat it as a person's real identity."
    ));
}

#[test]
fn the_skill_explains_assignments() {
    assert!(super::SKILL.contains("## Assignments"));
    assert!(super::SKILL.contains("`cancel_assignment`"));
}

// Windows wiring. These run on every system: only the paths are Windows'.

const WIN: &str = r"C:\Users\Ana María O'Neil\.lightbulb\connect\bin\lightbulb.exe";
const WIN_LINE: &str = r#"C:/Users/"Ana María O'Neil"/.lightbulb/connect/bin/lightbulb.exe"#;

fn setup_windows(home: &Path, exe: &str, remove: bool) -> Report {
    run_as(home, Path::new(exe), None, remove, true)
}

/// A home with every agent's folder.
fn all_agents() -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    for (_, dir) in AGENTS {
        fs::create_dir_all(home.path().join(dir)).unwrap();
    }
    home
}

/// Every hook in `doc`, whatever its event.
fn all_hooks(doc: &Value) -> Vec<Value> {
    let events = doc["hooks"].as_object().unwrap().values();
    let groups = events.flat_map(|g| g.as_array().unwrap().clone());
    groups
        .flat_map(|g| g["hooks"].as_array().cloned().unwrap_or_else(|| vec![g]))
        .collect()
}

#[test]
fn claude_hooks_need_no_shell() {
    let home = all_agents();
    let h = home.path();
    setup_windows(h, WIN, false);
    let doc = json_at(h, ".claude/settings.json");
    for (event, arg) in EVENTS {
        let timeout = if event == "SessionEnd" { 1 } else { 5 };
        assert_eq!(
            doc["hooks"][event],
            json!([{"hooks": [{"type": "command", "command": WIN,
                "args": ["hook", "claude", arg], "timeout": timeout}]}])
        );
    }
    assert_eq!(all_hooks(&doc).len(), crate::hook::EVENTS.len());
    assert!(wired(h, "claude"));
    // Someone else's hook with `args` is not taken for ours.
    let other = json!({"hooks": {"Stop": [{"hooks": [{"command": "x", "args": ["hook", "y"]}]}]}});
    put(h, ".claude/settings.json", &other.to_string());
    assert!(!wired(h, "claude"));
}

#[test]
fn claude_on_windows_says_which_version_it_needs() {
    let home = all_agents();
    let h = home.path();
    let needs = "needs Claude Code 2.1.139 or later";
    let line = |r: &Report| agent(r, "claude").line();
    let first = line(&setup_windows(h, WIN, false));
    assert!(first.contains(needs), "{first}");
    // Once, when the hooks are written; never on removing them, nor on a Mac.
    for remove in [false, true] {
        let later = line(&setup_windows(h, WIN, remove));
        assert!(!later.contains(needs), "{later}");
    }
    let mac = run_as(h, Path::new("/x/lightbulb"), None, false, false);
    assert!(!line(&mac).contains(needs));
}

#[test]
fn doctor_still_says_run_setup_where_a_hook_line_is_safe() {
    let home = all_agents();
    for (name, dir) in AGENTS {
        let now = status_as(home.path(), name, dir, Path::new(WIN), true);
        let not_set_up = State::Failed {
            why: String::new(),
            hooks: false,
        };
        assert_eq!(now, not_set_up, "{name}");
    }
}

#[test]
fn the_other_hooks_are_the_shared_line() {
    let home = all_agents();
    let h = home.path();
    setup_windows(h, WIN, false);
    for (agent, rel) in [
        ("codex", ".codex/hooks.json"),
        ("cursor", ".cursor/hooks.json"),
        ("grok", ".grok/hooks/lightbulb.json"),
    ] {
        for hook in all_hooks(&json_at(h, rel)) {
            let line = hook["command"].as_str().unwrap();
            assert!(
                line.starts_with(&format!("{WIN_LINE} hook {agent} ")),
                "{line}"
            );
            assert!(hook.get("args").is_none());
        }
        assert!(wired(h, agent), "{agent}");
    }
    let plugin = get(h, OC_PLUGIN);
    let exe = serde_json::to_string(WIN).unwrap();
    assert!(plugin.contains(&format!("const EXE = {exe}\n")));
    assert!(plugin.contains(r#"stdio: ["pipe", "pipe", "ignore"], windowsHide: true }"#));
}

#[test]
fn a_path_no_shell_can_take_wires_nothing() {
    for c in "$%[`“”„".chars() {
        let home = all_agents();
        let h = home.path();
        let exe = format!(r"C:\a{c}b\lightbulb.exe");
        let r = setup_windows(h, &exe, false);
        for (agent_name, dir) in &AGENTS[1..4] {
            let a = agent(&r, agent_name);
            assert!(matches!(a.state, State::NoHookLine(_)), "{a:?}");
            let line = a.line();
            assert!(
                line.contains(": not connected — ") && line.contains(&exe),
                "{line}"
            );
            assert!(a.wrote.is_empty() && !a.connected() && a.fix("lightbulb").is_none());
            assert_eq!(fs::read_dir(h.join(dir)).unwrap().count(), 0, "{dir}");
            // `doctor` gives the same reason, and no other.
            let now = status_as(h, agent_name, dir, Path::new(&exe), true);
            assert_eq!(now, a.state);
            assert!(line.ends_with(&a.short()), "{line} / {}", a.short());
        }
        // These two start the program themselves.
        for name in ["claude", "opencode"] {
            assert!(agent(&r, name).connected(), "{name} {exe}");
        }
        for a in setup_windows(h, &exe, true).agents {
            assert_eq!(a.state, State::Removed);
        }
    }
}

#[test]
fn setup_twice_is_one_hook_and_remove_takes_it_out() {
    let home = all_agents();
    let h = home.path();
    let files = [
        ".claude/settings.json",
        ".codex/hooks.json",
        ".cursor/hooks.json",
        ".grok/hooks/lightbulb.json",
        ".claude.json",
        ".cursor/mcp.json",
        ".codex/config.toml",
        ".grok/config.toml",
        OC_JSON,
        OC_PLUGIN,
    ];
    let texts = || files.map(|f| get(h, f));
    setup_windows(h, WIN, false);
    let first = texts();
    let r = setup_windows(h, WIN, false);
    assert!(
        r.agents.iter().all(|a| a.connected() && a.wrote.is_empty()),
        "{r:?}"
    );
    assert_eq!(texts(), first);
    // The same program however its path is written: still one hook, one server.
    let other_spelling = WIN.replace('\\', "/").replace("C:", "c:");
    let r = setup_windows(h, &other_spelling, false);
    assert!(r.agents.iter().all(AgentReport::connected), "{r:?}");
    assert_eq!(
        all_hooks(&json_at(h, ".claude/settings.json")).len(),
        crate::hook::EVENTS.len()
    );
    assert_eq!(
        all_hooks(&json_at(h, ".codex/hooks.json")).len(),
        crate::hook::CODEX_EVENTS.len()
    );
    assert_eq!(all_hooks(&json_at(h, ".cursor/hooks.json")).len(), 5);
    for (agent, _) in AGENTS {
        assert_eq!(servers(h, agent).len(), 1, "{agent}");
        assert_eq!(tools(h, agent).as_deref(), Some("lightbulb"), "{agent}");
    }
    setup_windows(h, WIN, true);
    for text in texts() {
        assert!(!text.contains("lightbulb"), "{text}");
    }
    for (agent, _) in AGENTS {
        assert!(!wired(h, agent) && servers(h, agent).is_empty(), "{agent}");
    }
}

#[test]
fn our_line_is_known_with_either_slash_and_any_quotes() {
    let ctx = Ctx {
        home: Path::new("/"),
        exe: WIN,
        server: DEFAULT_SERVER,
        remove: false,
        windows: true,
    };
    let args = json!(["hook", "claude", "stop"]);
    for command in [
        format!("{WIN_LINE} hook codex stop"),
        format!("\"{WIN}\" hook codex stop"),
        format!("{WIN} hook codex stop"),
    ] {
        assert!(ctx.is_ours_hook(&json!({"command": command})), "{command}");
    }
    assert!(ctx.is_ours_hook(&json!({"command": WIN, "args": args})));
    for other in [
        json!({"command": WIN, "args": ["mcp"]}),
        json!({"command": WIN}),
        json!({"command": r"C:\other\lightbulb.exe", "args": args}),
        json!({"command": r"C:\other\lightbulb.exe hook codex stop"}),
        json!({"type": "prompt"}),
    ] {
        assert!(!ctx.is_ours_hook(&other), "{other}");
    }
}

#[test]
fn codex_trust_hash_covers_the_windows_line() {
    let home = all_agents();
    let h = home.path();
    let r = setup_windows(h, WIN, false);
    assert!(agent(&r, "codex").trusted);
    let doc = toml_at(h, ".codex/config.toml");
    // Codex's key is the file's path as this system writes it: `C:\...\.codex\hooks.json:stop:0:0`.
    let file = h.join(".codex").join("hooks.json");
    for (event, arg) in EVENTS {
        let timeout = if event == "SessionEnd" { 1 } else { 5 };
        let label = arg.replace('-', "_");
        let line = format!("{WIN_LINE} hook codex {arg}");
        let key = format!("{}:{label}:0:0", file.display());
        assert_eq!(
            doc["hooks"]["state"][&key]["trusted_hash"].as_str(),
            Some(codex::trust_hash(&label, &line, timeout, false).as_str()),
            "{key}"
        );
    }
}

/// What PowerShell and Notepad leave in a settings file: a byte-order mark and CR LF. Setup adds
/// its own and touches nothing else; taken out again, the files are what they were.
#[test]
fn the_rest_of_a_settings_file_stays_byte_for_byte() {
    let json = |rest: &str| {
        format!("\u{feff}{{\r\n\t\"z\": 1.50,\r\n\t\"a\": \"\\u00e9\"{rest}\r\n}}\r\n")
    };
    let stop = ",\r\n\t\"hooks\": {\"Stop\": [ {\"hooks\": [{\"type\": \"command\",  \"command\": \"mine\"}]} ]}";
    let version = ",\r\n\t\"version\": 1,\r\n\t\"permissions\": {\"allow\": [ \"Shell(ls)\" ]}";
    let toml = "\u{feff}# mine\r\nmodel = \"m\" # é\r\n\r\n[mcp_servers.other]\r\ncommand = 'x'\r\n\r\n[permission]\r\nallow = [ \"Bash(ls)\" ]\r\n";
    let files = [
        (".claude/settings.json", json(stop)),
        (".claude.json", json("")),
        (".codex/hooks.json", json(stop)),
        (".cursor/hooks.json", json(version)),
        (
            ".cursor/mcp.json",
            json(",\r\n\t\"mcpServers\": {\"o\": {\"url\": \"x\"}}"),
        ),
        (".cursor/cli-config.json", json(version)),
        (".codex/config.toml", toml.to_string()),
        (".grok/config.toml", toml.to_string()),
        (OC_JSON, json("")),
    ];
    let home = all_agents();
    let h = home.path();
    for (rel, text) in &files {
        put(h, rel, text);
    }
    let r = setup_windows(h, WIN, false);
    assert!(r.agents.iter().all(AgentReport::connected), "{r:?}");
    for (rel, text) in &files {
        let now = get(h, rel);
        assert_ne!(&now, text, "{rel}");
        assert_eq!(now.matches('\u{feff}').count(), 1, "{rel}");
        assert!(now.starts_with('\u{feff}'), "{rel}");
        assert_eq!(
            now.matches('\n').count(),
            now.matches("\r\n").count(),
            "{rel}: {now:?}"
        );
        assert_eq!(&get(h, &format!("{rel}.lightbulb-backup")), text, "{rel}");
    }
    for (agent, dot) in AGENTS {
        assert!(
            matches!(status(h, agent, dot), State::Connected(_)),
            "{agent}"
        );
    }
    setup_windows(h, WIN, true);
    for (rel, text) in &files {
        assert_eq!(&get(h, rel), text, "{rel}");
    }
}

/// Nothing is written over a file setup cannot read: broken JSON or TOML, JSON with comments, or
/// UTF-16 (what `>` writes in Windows PowerShell).
#[test]
fn a_file_that_does_not_parse_is_left_as_it_is() {
    let utf16: Vec<u8> = "\u{feff}{}"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    for bytes in [b"{not json".to_vec(), b"{\r\n// a\r\n}".to_vec(), utf16] {
        let home = all_agents();
        let h = home.path();
        let files = [
            ".claude/settings.json",
            ".codex/hooks.json",
            ".cursor/hooks.json",
            ".grok/config.toml",
            OC_JSON,
        ];
        for rel in files {
            fs::write(h.join(rel), &bytes).unwrap();
        }
        let r = setup_windows(h, WIN, false);
        for a in &r.agents {
            assert!(matches!(a.state, State::Failed { .. }), "{a:?}");
        }
        for rel in files {
            assert_eq!(fs::read(h.join(rel)).unwrap(), bytes, "{rel}");
        }
    }
}

#[test]
fn opencode_advice_on_windows_names_no_unix_command() {
    let text = summary_as(&["OpenCode"], "lightbulb", true);
    assert!(
        text.contains("close OpenCode and open it again.\n") && !text.contains("pkill"),
        "{text}"
    );
    assert!(!summary_as(&["Codex"], "lightbulb", true).contains("OpenCode"));
}
