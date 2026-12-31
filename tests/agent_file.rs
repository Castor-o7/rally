//! Claude Code is started with the same words and files as before it was described by a data file (RAL-346). What's in
//! `fixtures/agents/claude.json` was written by the code that had it built in.

use std::path::Path;

use rally::agent::{Files, Marshal, Start};
use rally::home::Home;
use rally::settings::Settings;
use serde_json::{Value, json};

/// One test alone in this file: it sets variables, which every thread of a program shares.
#[test]
fn claude_code_gets_what_it_always_did() {
    let scratch = tempfile::tempdir().unwrap();
    let at = |path: &str| scratch.path().join(path);
    let home = Home::at(at("it's a/r"));
    let theirs = at("claude");
    // SAFETY: nothing else runs in this program yet.
    unsafe { std::env::set_var("CLAUDE_CONFIG_DIR", &theirs) };
    std::fs::create_dir_all(theirs.join("projects/-p-app")).unwrap();
    std::fs::write(theirs.join("projects/-p-app/an-id.jsonl"), "{}").unwrap();
    std::fs::create_dir_all(home.root().join("keys")).unwrap();

    let agent = Settings::default().agent().unwrap();
    let marshal = Marshal {
        shim: "/opt/rally's/lib/marshal-shim",
        hooks: "https://127.0.0.1:9",
    };
    let mut got = serde_json::Map::new();
    for (case, who, allowed, key, plugins) in [
        ("plain", "team-1", false, false, false),
        ("allowed", "team-1", true, false, false),
        ("everything", "watchman", true, true, true),
        ("lamplighter", "lamplighter", true, true, false),
    ] {
        let kept = home.root().join("keys/claude");
        let _ = std::fs::remove_file(&kept);
        if key {
            std::fs::write(&kept, "sk-made-up").unwrap();
        }
        let settings = if plugins {
            json!({"enabledPlugins": {"marshal-shim@one": true, "marshal-shim@two": false, "other@one": true}})
        } else {
            json!({"enabledPlugins": {"other@one": true}})
        };
        std::fs::write(theirs.join("settings.json"), settings.to_string()).unwrap();
        let dir = at("it's a/r/parts/agents").join(case);
        std::fs::create_dir_all(&dir).unwrap();
        let rally = Path::new("/opt/rally's/bin/rally");
        let files = agent
            .write_files(&home, rally, &dir, who, &marshal, allowed)
            .unwrap();
        let mut written = serde_json::Map::new();
        for file in std::fs::read_dir(&dir).unwrap() {
            let file = file.unwrap();
            let text = std::fs::read_to_string(file.path()).unwrap();
            // As its text, so that a change of order or spacing shows too.
            let lines: Vec<&str> = text.lines().collect();
            written.insert(file.file_name().into_string().unwrap(), json!(lines));
        }
        // The shell that runs it finds the program and its words again, whatever is in the paths.
        let settings = &std::fs::read_to_string(dir.join(format!("{who}.settings.json"))).unwrap();
        let settings: Value = serde_json::from_str(settings).unwrap();
        if let Some(line) = settings["apiKeyHelper"].as_str() {
            let line = line.replace("'/opt/rally'\\''s/bin/rally'", "echo \"$RALLY_HOME\"; echo");
            let line = line.replacen(" echo", "; echo", 1);
            let out = std::process::Command::new("sh")
                .args(["-c", &line])
                .output()
                .unwrap();
            let wanted = format!("{}\nread-key claude\n", home.root().display());
            assert_eq!(String::from_utf8_lossy(&out.stdout), wanted);
        }
        let words = |files: &Files, resume: bool, other: Option<&Path>| {
            let start = Start {
                who,
                files,
                role: Path::new("/s/the role.md"),
                other_folder: other,
                network: true,
                git_folders: &[Path::new("/g").to_owned()],
                conversation: "an-id",
                resume,
                line: "Start {who}.",
            };
            let words = agent.arguments(&start).into_iter();
            words
                .map(|word| word.into_string().unwrap())
                .collect::<Vec<_>>()
        };
        let other = Some(Path::new("/w/check out"));
        got.insert(
            case.to_owned(),
            json!({"files": written, "new": words(&files, false, None), "resumed": words(&files, true, other),
                   "without_files": words(&Files::default(), false, other)}),
        );
    }
    got.insert(
        "facts".to_owned(),
        json!({
            "name": agent.name(), "program": agent.program(), "install_from": agent.install_from(),
            "sign_in_check": agent.sign_in_check(), "can": agent.can(), "asks_to_trust": agent.asks_to_trust(),
            "to_paste": agent.to_paste(Path::new("/r")), "key_variable": agent.key_variable(),
            "key_name": agent.key_name(), "plan": agent.plan(),
            "signed_in": ([r#"{"loggedIn": true}"#, r#"{"loggedIn": false}"#, "{}", "no"].map(|p| agent.signed_in(true, p))),
            "has_conversation": (["an-id", "another"].map(|id| agent.has_conversation(id))),
            "spoke_since": ([0, i64::MAX].map(|at| agent.spoke_since("an-id", at))),
            "a_session_s": (["CLAUDECODE", "CLAUDE_PID", "CLAUDE_EFFORT", "CLAUDE_CODE_ENTRYPOINT", "CLAUDE_CODE_EXECPATH",
                "CLAUDE_CODE_SSE_PORT", "CLAUDE_CODE_STARTER_READS_FOLDER_SETTINGS", "AI_AGENT", "CLAUDE_CODE_SESSION_ID",
                "CLAUDE_CODE_CHILD_SESSION", "CLAUDE_CODE_MESSAGING_SOCKET", "CLAUDE_CONFIG_DIR", "ANTHROPIC_API_KEY",
                "CLAUDE_CODE_OAUTH_TOKEN", "CLAUDECODE_X", "PATH"]
                .map(|name| json!([name, rally::agent::is_a_session_s(name)]))),
        }),
    );
    let got = serde_json::to_string_pretty(&got)
        .unwrap()
        .replace(scratch.path().to_str().unwrap(), "/scratch");
    let kept = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/agents/claude.json");
    if std::env::var_os("RALLY_WRITE_FIXTURES").is_some() {
        std::fs::write(&kept, got + "\n").unwrap();
        return;
    }
    let got: Value = serde_json::from_str(&got).unwrap();
    let kept: Value = serde_json::from_str(&std::fs::read_to_string(kept).unwrap()).unwrap();
    for (case, wanted) in kept.as_object().unwrap() {
        assert_eq!(&got[case], wanted, "{case}");
    }
}
