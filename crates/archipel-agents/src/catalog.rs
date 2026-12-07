//! The harnesses this library knows how to drive, and where their programs are looked for.
//!
//! Each [`Harness`] is one that has a launcher here, addons of its own and recorded sessions
//! that the tests replay. A daemon whose config names no agents offers every one of them:
//! those whose program is found are used, the others are listed as not installed, with how to
//! install them (docs/research/46).
//!
//! Finding a program only looks at the disk. Nothing is run until an app needs the agent.

use crate::{AgentSpec, Process, claude, pi::Pi, v1::Acp};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

/// How a harness is started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The Claude profile: [`claude`].
    Claude,
    /// The Pi profile: [`Pi`], one `pi-acp` process per session.
    Pi,
    /// An ACP adapter, v1 or v2: [`Acp`].
    Acp,
}

/// A harness this library drives, and what to tell someone who does not have it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Harness {
    /// The agent id it gets, and the harness name addons know it by.
    pub id: &'static str,
    pub name: &'static str,
    /// The program that speaks ACP, and its arguments: the adapter's when there is one.
    pub command: &'static str,
    pub args: &'static [&'static str],
    pub kind: Kind,
    /// The user's own program of the harness, whose presence says the harness is on the
    /// machine. The same as `command` when the harness speaks ACP itself.
    pub program: &'static str,
    /// How the harness itself is installed, when its adapter does not bring it with it.
    pub setup: Option<Setup>,
    /// The adapter that stands between the daemon and the harness, when it needs one.
    pub adapter: Option<Adapter>,
    /// How to sign in, for a person to read.
    pub login: &'static str,
}

/// How a harness itself is installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Setup {
    /// An npm package.
    Npm(&'static str),
    /// Something a person does, such as running an installer.
    Text(&'static str),
}

/// A harness's ACP adapter: an npm package whose program is the harness's `command`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Adapter {
    pub package: &'static str,
    /// The oldest major version of Node it runs on, from its `engines`.
    pub node: Option<u32>,
    /// Installed even when the harness's program is not found: it brings the harness with
    /// it, and the program is only needed to sign in.
    pub always: bool,
}

/// Every harness this library drives, in the order a daemon offers them. The first one that
/// is installed is the default agent.
pub const HARNESSES: &[Harness] = &[
    Harness {
        id: "claude",
        name: "Claude Code",
        command: "claude-agent-acp",
        args: &[],
        kind: Kind::Claude,
        program: "claude",
        setup: None,
        adapter: Some(Adapter {
            package: "@agentclientprotocol/claude-agent-acp",
            node: Some(22),
            always: true,
        }),
        login: "run `claude` and sign in with /login",
    },
    Harness {
        id: "codex",
        name: "Codex",
        command: "codex-acp",
        args: &[],
        kind: Kind::Acp,
        program: "codex",
        setup: None,
        adapter: Some(Adapter {
            package: "@agentclientprotocol/codex-acp",
            node: None,
            always: false,
        }),
        login: "codex login",
    },
    Harness {
        id: "opencode",
        name: "OpenCode",
        command: "opencode",
        args: &["acp"],
        kind: Kind::Acp,
        program: "opencode",
        setup: Some(Setup::Text("curl -fsSL https://opencode.ai/install | bash")),
        adapter: None,
        login: "opencode auth login",
    },
    Harness {
        id: "antigravity",
        name: "Antigravity",
        command: "agy",
        // `--sandbox` puts shell commands in Antigravity's OS terminal sandbox (as the CLI does;
        // falls back cleanly since agy 1.4.4 where unsupported).
        args: &["acp", "--sandbox"],
        kind: Kind::Acp,
        program: "agy",
        setup: Some(Setup::Text("install Google's Antigravity CLI, `agy`")),
        adapter: None,
        login: "run `agy` and sign in",
    },
    Harness {
        id: "pi",
        name: "Pi",
        command: "pi-acp",
        args: &[],
        kind: Kind::Pi,
        program: "pi",
        setup: Some(Setup::Npm("@earendil-works/pi-coding-agent")),
        adapter: Some(Adapter {
            package: "pi-acp",
            node: Some(20),
            always: false,
        }),
        login: "run `pi` and set up a model provider",
    },
];

/// The harness of this id.
#[must_use]
pub fn harness(id: &str) -> Option<&'static Harness> {
    HARNESSES.iter().find(|harness| harness.id == id)
}

impl Harness {
    /// How to install it, for a person to read: a command when there is one. With `present`
    /// (the harness's own program is there), only what is missing: its adapter.
    #[must_use]
    pub fn install(&self, present: bool) -> String {
        let mut packages = Vec::new();
        if !present && let Some(Setup::Npm(package)) = self.setup {
            packages.push(package);
        }
        if let Some(adapter) = self.adapter {
            packages.push(adapter.package);
        }
        match (packages.is_empty(), self.setup) {
            (true, Some(Setup::Text(text))) => text.to_owned(),
            (true, _) => format!("install `{}`", self.program),
            (false, _) => {
                let node = self.adapter.and_then(|adapter| adapter.node);
                let needs = node.map(|node| format!(" (needs Node {node} or later)"));
                format!(
                    "npm install -g {}{}",
                    packages.join(" "),
                    needs.unwrap_or_default()
                )
            }
        }
    }

    /// Where the harness's own program is, looked for on the daemon's `PATH` and in `places`.
    #[must_use]
    pub fn present(&self, places: &[PathBuf]) -> Option<PathBuf> {
        let path = std::env::var_os("PATH").unwrap_or_default();
        crate::find(self.program, &path, places).map(|(found, _)| found)
    }

    /// The agent that runs this harness with `process`, whose command and arguments are this
    /// harness's own unless they were set.
    #[must_use]
    pub fn spec(&self, mut process: Process) -> AgentSpec {
        if process.command.is_empty() {
            process.command = self.command.to_owned();
            process.args = self.args.iter().map(|&arg| arg.to_owned()).collect();
        }
        let mut spec = match self.kind {
            Kind::Claude => claude(process),
            Kind::Pi => Pi::new(Arc::new(process)).spec(),
            Kind::Acp => AgentSpec {
                id: String::new(),
                name: String::new(),
                harness: None,
                launcher: Arc::new(Acp::new(Arc::new(process))),
            },
        };
        self.id.clone_into(&mut spec.id);
        self.name.clone_into(&mut spec.name);
        spec.harness = Some(self.id.to_owned());
        spec
    }
}

/// [`places`] without a daemon home, worked out once: where to look for a harness's own
/// program, which is never in the daemon's folder.
pub fn usual_places() -> &'static [PathBuf] {
    static PLACES: std::sync::OnceLock<Vec<PathBuf>> = std::sync::OnceLock::new();
    PLACES.get_or_init(|| {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        places(home.as_deref(), None)
    })
}

/// Where programs are looked for when they are not on the `PATH`: where npm, Node version
/// managers and the harnesses' own installers put them. `home` is the user's home folder, and
/// `daemon_home` the daemon's, whose `adapters` folder may hold adapters installed with
/// `npm install --prefix <daemon home>/adapters`.
///
/// Only folders that exist are returned. The newest Node of nvm comes before the older ones.
#[must_use]
pub fn places(home: Option<&Path>, daemon_home: Option<&Path>) -> Vec<PathBuf> {
    let mut places = Vec::new();
    if let Some(daemon_home) = daemon_home {
        places.push(daemon_home.join("adapters/node_modules/.bin"));
    }
    if let Some(home) = home {
        if let Some(prefix) = npm_prefix(&home.join(".npmrc"), home) {
            places.push(prefix.join("bin"));
        }
        for folder in [
            ".local/bin",
            ".npm-global/bin",
            ".opencode/bin",
            ".bun/bin",
            ".volta/bin",
        ] {
            places.push(home.join(folder));
        }
        places.extend(nvm(&home.join(".nvm/versions/node")));
    }
    places.push(PathBuf::from("/opt/homebrew/bin"));
    places.push(PathBuf::from("/usr/local/bin"));
    let mut seen = std::collections::HashSet::new();
    places.retain(|place| place.is_dir() && seen.insert(place.clone()));
    places
}

/// The `prefix` an `.npmrc` sets for `npm install -g`, with `~` and `${HOME}` put right.
fn npm_prefix(npmrc: &Path, home: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(npmrc).ok()?;
    let value = text.lines().find_map(|line| {
        let (key, value) = line.split_once('=')?;
        (key.trim() == "prefix").then(|| value.trim().to_owned())
    })?;
    let home_text = home.to_string_lossy();
    let value = value
        .replace("${HOME}", &home_text)
        .replace("$HOME", &home_text);
    Some(match value.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None => PathBuf::from(value),
    })
}

/// The `bin` folder of each Node that nvm installed, newest first.
fn nvm(versions: &Path) -> Vec<PathBuf> {
    let mut found: Vec<(Vec<u64>, PathBuf)> = std::fs::read_dir(versions)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let numbers = name
                .trim_start_matches('v')
                .split('.')
                .map(|part| part.parse().ok())
                .collect::<Option<Vec<u64>>>()?;
            Some((numbers, entry.path().join("bin")))
        })
        .collect();
    found.sort_by(|a, b| b.0.cmp(&a.0));
    found.into_iter().map(|(_, bin)| bin).collect()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::{Launcher, Program};
    use std::{collections::BTreeMap, os::unix::fs::PermissionsExt as _};

    fn folder(name: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("archipel-catalog-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn program(dir: &Path, name: &str, script: &str) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn process(command: &str, path: &Path, places: Vec<PathBuf>) -> Process {
        Process {
            command: command.to_owned(),
            env: BTreeMap::from([("PATH".to_owned(), path.display().to_string())]),
            places,
            ..Process::default()
        }
    }

    #[test]
    fn a_program_is_found_on_the_path_first_then_in_the_places_and_otherwise_is_missing() {
        let root = folder("found");
        let (on_path, placed) = (root.join("path"), root.join("place"));
        let first = program(&on_path, "adapter", "true");
        let second = program(&placed, "adapter", "true");
        program(&placed, "elsewhere", "true");
        std::fs::create_dir_all(&on_path).unwrap();
        std::fs::write(placed.join("not-runnable"), "").unwrap();

        let both = process("adapter", &on_path, vec![placed.clone()]);
        assert_eq!(both.program(), Some(Program::Found(first)));
        let only_placed = process("elsewhere", &on_path, vec![placed.clone()]);
        assert_eq!(
            only_placed.program(),
            Some(Program::Found(placed.join("elsewhere")))
        );
        let without = process("elsewhere", &on_path, Vec::new());
        assert_eq!(
            without.program(),
            Some(Program::Missing("elsewhere".into()))
        );
        let not_runnable = process("not-runnable", &on_path, vec![placed.clone()]);
        assert_eq!(
            not_runnable.program(),
            Some(Program::Missing("not-runnable".into()))
        );
        let whole_path = process(&second.display().to_string(), &on_path, Vec::new());
        assert_eq!(whole_path.program(), Some(Program::Found(second)));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn a_program_found_in_a_place_runs_with_its_folder_first_on_its_path() {
        let root = folder("started");
        let placed = root.join("place");
        // It runs `neighbour`, found only next to it: as an npm adapter runs `node`.
        program(&placed, "neighbour", "echo '{\"from\":\"neighbour\"}'");
        program(&placed, "adapter", "exec neighbour");
        let mut running = process("adapter", Path::new("/usr/bin:/bin"), vec![placed])
            .launch()
            .expect("starts from its place");
        let said = tokio::time::timeout(std::time::Duration::from_secs(10), running.link.rx.recv())
            .await
            .expect("says something")
            .expect("a message");
        assert_eq!(said["from"], "neighbour");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn what_an_adapter_runs_is_found_in_the_other_places_too() {
        // As in `<daemon home>/adapters`: the adapter there, the `node` it needs in Homebrew's
        // folder or nvm's, and neither on a service's PATH.
        let root = folder("elsewhere");
        let (adapters, tools) = (root.join("adapters"), root.join("tools"));
        program(&tools, "fake-node", "echo '{\"from\":\"node\"}'");
        program(&adapters, "adapter", "exec fake-node");
        let places = vec![adapters, tools];
        let mut running = process("adapter", Path::new("/usr/bin:/bin"), places)
            .launch()
            .expect("starts from its place");
        let said = tokio::time::timeout(std::time::Duration::from_secs(10), running.link.rx.recv())
            .await
            .expect("says something")
            .expect("a message: what it runs was found");
        assert_eq!(said["from"], "node");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn places_are_the_folders_that_exist_newest_node_first() {
        let root = folder("places");
        let (home, daemon) = (root.join("home"), root.join("daemon"));
        for folder in [
            "home/.local/bin",
            "home/.opencode/bin",
            "home/.nvm/versions/node/v20.9.0/bin",
            "home/.nvm/versions/node/v22.18.0/bin",
            "home/.nvm/versions/node/v22.4.1/bin",
            "home/prefix/bin",
            "daemon/adapters/node_modules/.bin",
        ] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
        }
        std::fs::write(home.join(".npmrc"), "color=false\nprefix = ~/prefix\n").unwrap();
        let found = places(Some(&home), Some(&daemon));
        let mine: Vec<_> = found
            .iter()
            .filter_map(|place| place.strip_prefix(&root).ok())
            .map(|place| place.display().to_string())
            .collect();
        assert_eq!(
            mine,
            [
                "daemon/adapters/node_modules/.bin",
                "home/prefix/bin",
                "home/.local/bin",
                "home/.opencode/bin",
                "home/.nvm/versions/node/v22.18.0/bin",
                "home/.nvm/versions/node/v22.4.1/bin",
                "home/.nvm/versions/node/v20.9.0/bin",
            ]
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn each_harness_is_its_own_agent_with_its_own_command() {
        for harness in HARNESSES {
            let spec = harness.spec(Process::default());
            assert_eq!(spec.id, harness.id);
            assert_eq!(spec.harness.as_deref(), Some(harness.id));
            match spec.launcher.program() {
                Some(Program::Found(path)) => assert!(path.ends_with(harness.command)),
                Some(Program::Missing(command)) => assert_eq!(command, harness.command),
                None => panic!("{} says nothing of its program", harness.id),
            }
        }
        assert_eq!(harness("opencode").unwrap().args, ["acp"]);
        assert!(harness("nope").is_none());
    }

    #[test]
    fn a_harness_speaks_acp_itself_or_through_an_adapter_whose_program_is_its_command() {
        for harness in HARNESSES {
            match harness.adapter {
                // The adapter is started, and it starts the harness's own program.
                Some(adapter) => {
                    assert_ne!(harness.command, harness.program, "{}", harness.id);
                    assert!(!adapter.package.is_empty());
                    assert!(
                        harness.install(true).starts_with("npm install -g "),
                        "{}",
                        harness.id
                    );
                }
                None => {
                    assert_eq!(harness.command, harness.program, "{}", harness.id);
                    assert!(harness.setup.is_some(), "{} says how to get it", harness.id);
                }
            }
        }
    }

    #[test]
    fn the_install_line_comes_from_the_data_and_leaves_out_what_is_there() {
        let line = |id: &str, present: bool| harness(id).unwrap().install(present);
        assert_eq!(
            line("claude", false),
            "npm install -g @agentclientprotocol/claude-agent-acp (needs Node 22 or later)"
        );
        assert_eq!(
            line("codex", false),
            "npm install -g @agentclientprotocol/codex-acp"
        );
        assert_eq!(
            line("pi", false),
            "npm install -g @earendil-works/pi-coding-agent pi-acp (needs Node 20 or later)"
        );
        assert_eq!(
            line("pi", true),
            "npm install -g pi-acp (needs Node 20 or later)",
            "Pi is there: only its adapter"
        );
        assert_eq!(
            line("opencode", false),
            "curl -fsSL https://opencode.ai/install | bash"
        );
    }
}
