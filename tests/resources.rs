use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static SEQUENCE: AtomicU64 = AtomicU64::new(0);
struct Home(PathBuf);
impl Home {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "switcher-resources-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(path.join(".codex")).unwrap();
        Self(path)
    }
    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_codex-switcher"))
            .args(args)
            .env("HOME", &self.0)
            .env_remove("CODEX_HOME")
            .env_remove("CODEX_SWITCHER_HOME")
            .output()
            .unwrap()
    }
    fn ok(&self, args: &[&str]) -> Output {
        let output = self.run(args);
        assert!(
            output.status.success(),
            "{args:?}\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }
    fn file(&self, name: &str, text: &str) -> PathBuf {
        let path = self.0.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        path
    }
    fn text(&self, path: &str) -> String {
        fs::read_to_string(self.0.join(path)).unwrap()
    }
}
impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn skill(body: &str) -> String {
    format!("---\nname: review\ndescription: Review code when requested.\n---\n\n{body}\n")
}

#[test]
fn skill_lifecycle_and_profile_independence() {
    let home = Home::new();
    let source = home.file("review.md", &skill("Version one"));
    home.file(
        ".codex/config.toml",
        "# Keep this comment\nmodel = 'example'\n",
    );
    home.ok(&["skills", "add", source.to_str().unwrap()]);
    assert_eq!(
        home.text(".agents/skills/review/SKILL.md"),
        skill("Version one")
    );
    let registry = home.text(".codex-switcher/resources.json");
    let config = home.text(".codex/config.toml");
    home.ok(&["sync"]);
    assert_eq!(registry, home.text(".codex-switcher/resources.json"));
    assert_eq!(config, home.text(".codex/config.toml"));
    fs::write(&source, skill("Version two")).unwrap();
    let preview = home.ok(&["skills", "update", "review", "--dry-run"]);
    assert!(String::from_utf8_lossy(&preview.stdout).contains("Version two"));
    assert_eq!(registry, home.text(".codex-switcher/resources.json"));
    home.ok(&["skills", "update", "review"]);
    assert!(
        home.text(".agents/skills/review/SKILL.md")
            .contains("Version two")
    );
    home.ok(&["skills", "rollback", "review"]);
    assert!(
        home.text(".agents/skills/review/SKILL.md")
            .contains("Version one")
    );
    home.ok(&["skills", "disable", "review"]);
    assert!(!home.0.join(".agents/skills/review").exists());
    home.ok(&["skills", "enable", "review"]);
    home.file(".codex/auth.json", "personal");
    home.ok(&["init"]);
    home.ok(&["add", "personal"]);
    home.file(".codex/auth.json", "work");
    home.ok(&["add", "work"]);
    let registry = home.text(".codex-switcher/resources.json");
    home.ok(&["use", "personal"]);
    assert_eq!(registry, home.text(".codex-switcher/resources.json"));
    assert!(
        home.text(".agents/skills/review/SKILL.md")
            .contains("Version one")
    );
    home.ok(&["skills", "remove", "review"]);
    assert!(!home.0.join(".agents/skills/review").exists());
}

#[test]
fn dry_runs_have_no_writes_and_plain_text_is_wrapped() {
    let home = Home::new();
    let source = home.file("instructions.txt", "Check error handling.");
    let args = [
        "skills",
        "add",
        source.to_str().unwrap(),
        "--name",
        "review",
        "--description",
        "Review changes.",
    ];
    let mut preview = args.to_vec();
    preview.push("--dry-run");
    home.ok(&preview);
    assert!(!home.0.join(".codex-switcher").exists());
    assert!(!home.0.join(".agents").exists());
    assert!(!home.0.join(".codex/config.toml").exists());
    home.ok(&args);
    assert!(
        home.text(".agents/skills/review/SKILL.md")
            .contains("name: \"review\"")
    );
    fs::write(&source, "Check errors and security.").unwrap();
    home.ok(&["skills", "update", "review"]);
    assert!(
        home.text(".agents/skills/review/SKILL.md")
            .contains("errors and security")
    );
}

#[test]
fn import_rejects_invalid_inputs_and_preserves_unmanaged_content() {
    let home = Home::new();
    let source = home.file(
        "invalid.md",
        "---\nname: ../../escape\ndescription: x\n---\nbody",
    );
    assert!(
        !home
            .run(&["skills", "add", source.to_str().unwrap()])
            .status
            .success()
    );
    fs::write(&source, skill("managed")).unwrap();
    home.file(".agents/skills/review/SKILL.md", "unmanaged");
    assert!(
        !home
            .run(&["skills", "add", source.to_str().unwrap()])
            .status
            .success()
    );
    assert_eq!(home.text(".agents/skills/review/SKILL.md"), "unmanaged");
    assert!(!home.0.join(".codex-switcher/resources.json").exists());
    assert!(
        !home
            .run(&["skills", "add", "http://example.org/file.md"])
            .status
            .success()
    );
    assert!(
        !home
            .run(&["skills", "add", "https://example.org/file.md?token=secret"])
            .status
            .success()
    );
}

#[test]
fn directory_import_keeps_binary_resources_and_rejects_links() {
    let home = Home::new();
    home.file("bundle/SKILL.md", &skill("Use assets/sample.bin"));
    home.file("bundle/assets/sample.bin", "");
    fs::write(home.0.join("bundle/assets/sample.bin"), [0, 255, 128, 1]).unwrap();
    home.ok(&["skills", "add", home.0.join("bundle").to_str().unwrap()]);
    assert_eq!(
        fs::read(home.0.join(".agents/skills/review/assets/sample.bin")).unwrap(),
        [0, 255, 128, 1]
    );
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("/etc/passwd", home.0.join("bundle/link")).unwrap();
        assert!(!home.run(&["skills", "update", "review"]).status.success());
    }
}

#[test]
fn mcp_connections_are_independent_and_preserve_other_config() {
    let home = Home::new();
    home.file(".codex/config.toml", "# user comment\nmodel = 'unchanged'\n\n[mcp_servers.external]\ncommand = 'external-command'\n");
    home.ok(&[
        "mcp",
        "add",
        "jira-a",
        "--url",
        "https://example.org/mcp",
        "--bearer-token-env-var",
        "JIRA_A_TOKEN",
    ]);
    home.ok(&[
        "mcp",
        "add",
        "jira-b",
        "--url",
        "https://example.org/mcp",
        "--bearer-token-env-var",
        "JIRA_B_TOKEN",
    ]);
    let text = home.text(".codex/config.toml");
    assert!(text.contains("# user comment"));
    assert!(text.contains("external-command"));
    assert!(text.contains("JIRA_A_TOKEN"));
    assert!(text.contains("JIRA_B_TOKEN"));
    let registry = home.text(".codex-switcher/resources.json");
    home.ok(&["sync"]);
    assert_eq!(registry, home.text(".codex-switcher/resources.json"));
    home.ok(&["mcp", "disable", "jira-a"]);
    let doc: toml_edit::DocumentMut = home.text(".codex/config.toml").parse().unwrap();
    assert_eq!(
        doc["mcp_servers"]["jira-a"]["enabled"].as_bool(),
        Some(false)
    );
    assert_eq!(
        doc["mcp_servers"]["jira-b"]["enabled"].as_bool(),
        Some(true)
    );
    home.ok(&["mcp", "remove", "jira-a"]);
    assert!(!home.text(".codex/config.toml").contains("JIRA_A_TOKEN"));
    assert!(home.text(".codex/config.toml").contains("JIRA_B_TOKEN"));
    let export = home.ok(&["mcp", "export"]);
    assert!(String::from_utf8_lossy(&export.stderr).contains("omitted"));
}

#[test]
fn mcp_conflicts_and_bad_toml_never_overwrite_user_data() {
    let home = Home::new();
    home.file(
        ".codex/config.toml",
        "[mcp_servers.jira]\nurl = 'https://example.org/mcp'\n",
    );
    assert!(String::from_utf8_lossy(&home.ok(&["mcp", "list"]).stdout).contains("unmanaged"));
    assert!(
        !home
            .run(&["mcp", "add", "jira", "--url", "https://example.org/other"])
            .status
            .success()
    );
    home.ok(&["mcp", "import", "jira"]);
    let changed = home
        .text(".codex/config.toml")
        .replace("example.org/mcp", "example.org/manual");
    home.file(".codex/config.toml", &changed);
    assert!(!home.run(&["mcp", "disable", "jira"]).status.success());
    assert_eq!(changed, home.text(".codex/config.toml"));
    home.file(".codex/config.toml", "invalid [ TOML");
    assert!(!home.run(&["sync"]).status.success());
    assert_eq!(home.text(".codex/config.toml"), "invalid [ TOML");
}

#[test]
fn literal_credentials_are_not_imported_or_exported() {
    let home = Home::new();
    home.file(".codex/config.toml", "[mcp_servers.jira]\nurl = 'https://example.org/mcp'\nhttp_headers = { Authorization = 'secret-value' }\n");
    let output = home.run(&["mcp", "import", "jira"]);
    assert!(!output.status.success());
    assert!(!String::from_utf8_lossy(&output.stderr).contains("secret-value"));
    home.ok(&["mcp", "add", "local", "--", "server", "secret-argument"]);
    let output = home.ok(&["mcp", "export"]);
    assert!(!String::from_utf8_lossy(&output.stdout).contains("secret-argument"));
    assert!(String::from_utf8_lossy(&output.stdout).contains("run"));
}

#[cfg(unix)]
fn executable(path: &Path, content: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, content).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
#[cfg(unix)]
fn stdio_launcher_isolates_per_connection_credentials() {
    let home = Home::new();
    let script = home.0.join("server");
    executable(
        &script,
        "#!/bin/sh\nprintf '%s:%s:%s' \"$TOKEN_A\" \"$TOKEN_B\" \"$UNRELATED_SECRET\"\n",
    );
    for (name, variable) in [("jira-a", "TOKEN_A"), ("jira-b", "TOKEN_B")] {
        home.ok(&[
            "mcp",
            "add",
            name,
            "--env-var",
            variable,
            "--",
            script.to_str().unwrap(),
        ]);
    }
    for (name, expected) in [("jira-a", "a::"), ("jira-b", ":b:")] {
        let output = Command::new(env!("CARGO_BIN_EXE_codex-switcher"))
            .args(["mcp", "run", name])
            .env("HOME", &home.0)
            .env_remove("CODEX_HOME")
            .env_remove("CODEX_SWITCHER_HOME")
            .env("TOKEN_A", "a")
            .env("TOKEN_B", "b")
            .env("UNRELATED_SECRET", "not-forwarded")
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
    }
}

#[test]
#[cfg(unix)]
fn diagnostics_use_handshake_and_selected_server_only() {
    let home = Home::new();
    home.file("bin/codex", "");
    executable(
        &home.0.join("bin/codex"),
        "#!/bin/sh\nread init\nprintf '%s\\n' '{\"id\":0,\"result\":{}}'\nread ready\nread request\nprintf '%s\\n' '{\"id\":1,\"result\":{\"data\":[{\"name\":\"jira-a\",\"authStatus\":\"bearerToken\",\"runtimeStatus\":\"connected\",\"tools\":{\"list_issues\":{}}}],\"nextCursor\":null}}'\n",
    );
    home.ok(&["mcp", "add", "jira-a", "--url", "https://example.org/mcp"]);
    let output = Command::new(env!("CARGO_BIN_EXE_codex-switcher"))
        .args(["mcp", "test", "jira-a"])
        .env("HOME", &home.0)
        .env_remove("CODEX_HOME")
        .env_remove("CODEX_SWITCHER_HOME")
        .env("PATH", home.0.join("bin"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("list_issues"));
}

#[test]
fn sync_recovers_interrupted_transaction() {
    use base64::Engine;
    let home = Home::new();
    let source = home.file("review.md", &skill("stable"));
    home.ok(&["skills", "add", source.to_str().unwrap()]);
    let path = home.0.join(".codex/config.toml");
    home.file(".codex/config.toml", "model = 'before'\n");
    let before = fs::read(&path).unwrap();
    home.file(".codex/config.toml", "model = 'partial'\n");
    let after = fs::read(&path).unwrap();
    home.file(
        ".codex-switcher/resources-transaction.json",
        &serde_json::json!([
        {"path":path, "before":{"File":base64::engine::general_purpose::STANDARD.encode(before)}, "after":{"File":base64::engine::general_purpose::STANDARD.encode(after)}}
        ])
        .to_string(),
    );
    assert!(!home.run(&["skills", "list"]).status.success());
    home.ok(&["sync"]);
    assert_eq!(home.text(".codex/config.toml"), "model = 'before'\n");
    assert!(
        !home
            .0
            .join(".codex-switcher/resources-transaction.json")
            .exists()
    );
}

#[test]
fn keychain_references_are_published_without_credentials() {
    let home = Home::new();
    home.ok(&[
        "mcp",
        "add",
        "jira-a",
        "--keychain-env",
        "JIRA_TOKEN",
        "--",
        "/usr/bin/false",
    ]);
    let config = home.text(".codex/config.toml");
    assert!(config.contains("run"));
    assert!(!config.contains("JIRA_TOKEN"));
    let registry = home.text(".codex-switcher/resources.json");
    home.ok(&["sync"]);
    assert_eq!(registry, home.text(".codex-switcher/resources.json"));
}

#[test]
#[ignore = "requires installed Codex CLI and python3; starts only local fixture servers"]
fn real_codex_stdio_and_two_http_identities() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;
    struct Server(std::process::Child);
    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let home = Home::new();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mcp_server.py");
    home.ok(&[
        "mcp",
        "add",
        "local",
        "--",
        "python3",
        fixture.to_str().unwrap(),
    ]);
    let stdio = home.ok(&["mcp", "test", "local"]);
    assert!(String::from_utf8_lossy(&stdio.stdout).contains("identity_stdio"));

    let mut server = Server(
        Command::new("python3")
            .arg(&fixture)
            .arg("--http")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut port = String::new();
    BufReader::new(server.0.stdout.take().unwrap())
        .read_line(&mut port)
        .unwrap();
    let port: u16 = port.trim().parse().unwrap();
    let url = format!("http://127.0.0.1:{port}/mcp");
    for (name, variable) in [("jira-a", "FIXTURE_TOKEN_A"), ("jira-b", "FIXTURE_TOKEN_B")] {
        home.ok(&[
            "mcp",
            "add",
            name,
            "--url",
            &url,
            "--bearer-token-env-var",
            variable,
        ]);
    }
    for (name, expected, unexpected) in [
        ("jira-a", "identity_a", "identity_b"),
        ("jira-b", "identity_b", "identity_a"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_codex-switcher"))
            .args(["mcp", "test", name])
            .env("HOME", &home.0)
            .env_remove("CODEX_HOME")
            .env_remove("CODEX_SWITCHER_HOME")
            .env("FIXTURE_TOKEN_A", "test-a")
            .env("FIXTURE_TOKEN_B", "test-b")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(text.contains(expected), "{text}");
        assert!(!text.contains(unexpected), "{text}");
    }
}

#[test]
fn backup_restore_reverts_a_completed_operation() {
    let home = Home::new();
    let output = home.ok(&["mcp", "add", "local", "--", "server"]);
    let stdout = String::from_utf8(output.stdout).unwrap();
    let backup = stdout
        .lines()
        .find_map(|line| line.strip_prefix("Published resources. Backup: "))
        .unwrap();
    home.ok(&["sync", "--restore", backup, "--dry-run"]);
    assert!(home.0.join(".codex-switcher/resources.json").exists());
    home.ok(&["sync", "--restore", backup]);
    assert!(!home.0.join(".codex-switcher/resources.json").exists());
    assert!(!home.0.join(".codex/config.toml").exists());
}

#[test]
#[cfg(unix)]
fn executable_skill_resources_remain_executable() {
    use std::os::unix::fs::PermissionsExt;
    let home = Home::new();
    home.file("bundle/SKILL.md", &skill("Run scripts/check.sh"));
    let script = home.file("bundle/scripts/check.sh", "#!/bin/sh\nexit 0\n");
    fs::set_permissions(script, fs::Permissions::from_mode(0o755)).unwrap();
    home.ok(&["skills", "add", home.0.join("bundle").to_str().unwrap()]);
    let published = home.0.join(".agents/skills/review/scripts/check.sh");
    assert_eq!(
        fs::metadata(published).unwrap().permissions().mode() & 0o777,
        0o700
    );
    home.ok(&["sync"]);
}

#[test]
fn changed_published_skill_blocks_updates_and_corrupt_registry_does_not_panic() {
    let home = Home::new();
    let source = home.file("review.md", &skill("original"));
    home.ok(&["skills", "add", source.to_str().unwrap()]);
    home.file(".agents/skills/review/untracked.txt", "local work");
    fs::write(&source, skill("updated")).unwrap();
    assert!(!home.run(&["skills", "update", "review"]).status.success());
    assert_eq!(
        home.text(".agents/skills/review/untracked.txt"),
        "local work"
    );
    let mut registry: serde_json::Value =
        serde_json::from_str(&home.text(".codex-switcher/resources.json")).unwrap();
    registry["skills"]["review"]["revision"]["files"] = serde_json::json!({});
    home.file(".codex-switcher/resources.json", &registry.to_string());
    let output = home.run(&["skills", "show", "review"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("panicked"));
}
