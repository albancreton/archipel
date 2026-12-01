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
         install: npm install -g @earendil-works/pi-coding-agent pi-acp (needs Node 20 or later)\n\
         sign in: run `pi` and set up a model provider\n"
    );
}

/// An `npm` that puts each package's program, named after the package, in the prefix's
/// `node_modules/.bin`, and notes what it was asked for.
const NPM: &str = r#"prefix=; packages=
while [ $# -gt 0 ]; do
  case "$1" in
    --prefix) prefix="$2"; shift ;;
    --loglevel) shift ;;
    -*|install) ;;
    *) packages="$packages ${1##*/}" ;;
  esac
  shift
done
mkdir -p "$prefix/node_modules/.bin"
for package in $packages; do
  printf '#!/bin/sh\n' > "$prefix/node_modules/.bin/$package"
  chmod +x "$prefix/node_modules/.bin/$package"
done
echo "$packages" >> "$prefix/asked""#;

/// Runs `archipeld` on the machine's daemon home, with `tools` and the system's folders on
/// its `PATH`.
fn archipeld(machine: &Machine, tools: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new(ARCHIPELD)
        .args(["--home", machine.root.join("daemon").to_str().unwrap()])
        .args(args)
        .env("HOME", machine.root.join("user"))
        .env(
            "PATH",
            std::env::join_paths([
                tools,
                std::path::Path::new("/usr/bin"),
                std::path::Path::new("/bin"),
            ])
            .unwrap(),
        )
        .output()
        .unwrap()
}

fn tool(dir: &std::path::Path, name: &str, script: &str) {
    fs::create_dir_all(dir).unwrap();
    let path = dir.join(name);
    fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn adapters_install_puts_the_missing_adapter_of_a_harness_that_is_there_in_the_daemon_folder() {
    let machine = Machine::new("install");
    let tools = machine.root.join("tools");
    // Codex as its own installer leaves it: without its adapter.
    tool(&tools, "codex", "exit 0");
    tool(&tools, "node", "echo v22.18.0");
    tool(&tools, "npm", NPM);
    let line = |printed: &str, id: &str| -> String {
        printed
            .lines()
            .find(|line| line.split_whitespace().next() == Some(id))
            .unwrap_or_else(|| panic!("a line for {id}: {printed}"))
            .split_once(' ')
            .unwrap()
            .1
            .trim()
            .to_owned()
    };

    let agents = archipeld(&machine, &tools, &["agents"]);
    let printed = String::from_utf8_lossy(&agents.stdout);
    let codex = &printed[printed.find("codex  Codex").unwrap()..];
    assert!(
        codex.contains(&format!(
            "harness: {} (its adapter is missing)",
            tools.join("codex").display()
        )),
        "{printed}"
    );

    let dry = archipeld(&machine, &tools, &["adapters", "install", "--dry-run"]);
    let printed = String::from_utf8_lossy(&dry.stdout).into_owned();
    assert!(dry.status.success());
    assert_eq!(
        line(&printed, "codex"),
        format!(
            "would install @agentclientprotocol/codex-acp (codex is at {})",
            tools.join("codex").display()
        )
    );
    assert_eq!(
        line(&printed, "opencode"),
        "no adapter needed: it speaks ACP itself"
    );
    let adapters = machine.root.join("daemon/adapters");
    assert!(!adapters.exists(), "a dry run installs nothing");

    let done = archipeld(&machine, &tools, &["adapters", "install"]);
    let printed = String::from_utf8_lossy(&done.stdout).into_owned();
    assert!(
        done.status.success(),
        "{printed}{}",
        String::from_utf8_lossy(&done.stderr)
    );
    let installed = adapters.join("node_modules/.bin/codex-acp");
    assert!(
        printed.contains(&format!(
            "codex        installed now: {}",
            installed.display()
        )),
        "{printed}"
    );
    let asked = fs::read_to_string(adapters.join("asked")).unwrap();
    assert!(
        asked.lines().count() == 1 && asked.contains("codex-acp"),
        "one call: {asked}"
    );

    // Found there by discovery, and not installed again.
    let again = archipeld(&machine, &tools, &["adapters", "install", "codex"]);
    let printed = String::from_utf8_lossy(&again.stdout).into_owned();
    assert_eq!(
        line(&printed, "codex"),
        format!("already there: {}", installed.display())
    );
    let agents = archipeld(&machine, &tools, &["agents"]);
    assert!(
        String::from_utf8_lossy(&agents.stdout)
            .contains(&format!("program: {}", installed.display()))
    );
}

#[test]
fn adapters_install_fails_only_when_an_install_it_tried_failed() {
    let machine = Machine::new("install-fails");
    let tools = machine.root.join("tools");
    // Pi asked for by id, though it is not on this machine.
    tool(&tools, "node", "echo v24.1.0");
    tool(&tools, "npm", "echo 'npm error code E404' >&2; exit 1");
    let failed = archipeld(&machine, &tools, &["adapters", "install", "pi"]);
    let said = String::from_utf8_lossy(&failed.stderr);
    assert!(!failed.status.success());
    assert!(
        said.contains("npm install pi-acp failed") && said.contains("npm error code E404"),
        "{said}"
    );

    let unknown = archipeld(&machine, &tools, &["adapters", "install", "cursor"]);
    assert!(!unknown.status.success());
    assert!(String::from_utf8_lossy(&unknown.stderr).contains("no harness `cursor`"));

    // Nothing to install: no npm needed, no failure.
    let nothing = archipeld(&machine, &tools, &["adapters", "install", "opencode"]);
    assert!(nothing.status.success());
}
