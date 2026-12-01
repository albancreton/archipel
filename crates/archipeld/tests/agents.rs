//! Which agents the daemon offers, as `archipeld agents` prints them: every harness it knows
//! when its config names none, only those named otherwise, both with `discover`. Programs are
//! found on the `PATH` and where installers put them (docs/research/46).

use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf, process::Command};

const ARCHIPELD: &str = env!("CARGO_BIN_EXE_archipeld");

struct Machine {
    root: PathBuf,
}

impl Machine {
    /// A user home with OpenCode where its installer puts it, and a folder on the `PATH` with
    /// the Codex adapter.
    fn new(name: &str) -> Self {
        let root =
            std::env::temp_dir().join(format!("archipeld-agents-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for (folder, program) in [("user/.opencode/bin", "opencode"), ("path", "codex-acp")] {
            let folder = root.join(folder);
            fs::create_dir_all(&folder).unwrap();
            let program = folder.join(program);
            fs::write(&program, "#!/bin/sh\n").unwrap();
            fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::create_dir_all(root.join("daemon")).unwrap();
        Self { root }
    }

    fn config(&self, config: &str) {
        fs::write(self.root.join("daemon/config.json"), config).unwrap();
    }

    /// Each agent's first line, and what follows it.
    fn agents(&self) -> Vec<(String, String)> {
        let output = Command::new(ARCHIPELD)
            .args([
                "--home",
                self.root.join("daemon").to_str().unwrap(),
                "agents",
            ])
            .env("HOME", self.root.join("user"))
            .env("PATH", self.root.join("path"))
            .output()
            .unwrap();
        let printed = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(
            output.status.success(),
            "{printed}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut agents: Vec<(String, String)> = Vec::new();
        for line in printed.lines() {
            match agents.last_mut() {
                Some((_, more)) if line.starts_with("  ") => {
                    more.push_str(line.trim());
                    more.push('\n');
                }
                _ => agents.push((line.to_owned(), String::new())),
            }
        }
        agents
    }

    fn path(&self, inside: &str) -> String {
        self.root.join(inside).display().to_string()
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn heads(agents: &[(String, String)]) -> Vec<&str> {
    agents.iter().map(|(head, _)| head.as_str()).collect()
}

#[test]
fn without_agents_in_the_config_every_known_harness_is_offered_and_found_where_installed() {
    let machine = Machine::new("none");
    let agents = machine.agents();
    assert_eq!(
        heads(&agents),
        [
            "claude  Claude Code  (discovered)",
            "codex  Codex  (discovered)",
            "opencode  OpenCode  (discovered)",
            "antigravity  Antigravity  (discovered)",
            "pi  Pi  (discovered)",
        ]
    );
    let codex = &agents[1].1;
    assert!(
        codex.starts_with(&format!("program: {}\n", machine.path("path/codex-acp"))),
        "on the PATH: {codex}"
    );
    let opencode = &agents[2].1;
    assert!(
        opencode.starts_with(&format!(
            "program: {}\n",
            machine.path("user/.opencode/bin/opencode")
        )),
        "where its installer puts it, not on the PATH: {opencode}"
    );
    assert!(opencode.contains("sign in: opencode auth login"));
    // Another key leaves the agents as they are.
    machine.config(r#"{"retentionDays": 30}"#);
    assert_eq!(machine.agents().len(), 5);
}

#[test]
fn agents_in_the_config_are_the_only_ones_unless_it_asks_to_discover_the_others() {
    let machine = Machine::new("listed");
    machine.config(r#"{"agents": [{"id": "mine", "command": "codex-acp"}]}"#);
    let agents = machine.agents();
    assert_eq!(heads(&agents), ["mine  mine  (configured)"]);
    assert_eq!(
        agents[0].1,
        format!("program: {}\n", machine.path("path/codex-acp"))
    );

    // A listed agent takes the place of the known harness of its id.
    machine.config(
        r#"{"discover": true, "agents": [{"id": "opencode", "command": "opencode", "args": ["acp"], "env": {"A": "1"}}]}"#,
    );
    let agents = machine.agents();
    assert_eq!(
        heads(&agents),
        [
            "opencode  opencode  (configured)",
            "claude  Claude Code  (discovered)",
            "codex  Codex  (discovered)",
            "antigravity  Antigravity  (discovered)",
            "pi  Pi  (discovered)",
        ]
    );
    assert!(
        agents[0]
            .1
            .contains(&machine.path("user/.opencode/bin/opencode")),
        "a configured command is looked for in the same places: {}",
        agents[0].1
    );

    machine.config(r#"{"discover": false}"#);
    assert_eq!(machine.agents(), [], "nothing asked for, nothing found");
}

#[test]
fn a_missing_program_says_how_to_install_it() {
    let machine = Machine::new("missing");
    machine.config(r#"{"agents": [{"id": "pi", "profile": "pi", "command": "no-such-pi-acp"}]}"#);
    let agents = machine.agents();
    assert_eq!(
        agents[0].1,
        "program: `no-such-pi-acp` not found\n\
         install: npm install -g @earendil-works/pi-coding-agent pi-acp\n\
         sign in: run `pi` and set up a model provider\n"
    );
}
