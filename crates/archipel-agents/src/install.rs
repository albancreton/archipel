//! Installing the harnesses' adapters with npm, into a folder of the daemon's own
//! (docs/research/47).
//!
//! Only this runs npm, and only when asked: by `archipeld adapters install` or an app's
//! `_archipel/agents/install`. Discovery stays a look at the disk. Nothing is installed with
//! `-g`: the folder is `<daemon home>/adapters`, whose `node_modules/.bin` discovery already
//! looks in ([`crate::catalog::places`]), so nothing global changes and no `PATH` either.
//! Node itself is not installed here: the program that hosts the daemon decides that.

use crate::catalog::{HARNESSES, Harness, harness};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::Stdio,
};

/// What `adapters install` does for one harness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Its adapter is to be installed.
    Install,
    /// Its adapter is there already, at this path.
    There(PathBuf),
    /// The harness is not on this machine, so its adapter would be of no use.
    Absent,
    /// It speaks ACP itself.
    NoAdapter,
}

/// One harness and what to do for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub harness: &'static Harness,
    pub decision: Decision,
}

/// What to do for each harness. With no `ids`: install the adapter of every harness that is on
/// the machine (or whose adapter brings it) and lacks one. With `ids`: those harnesses only,
/// their adapter installed even when the harness's own program is not found. `find` says
/// where a program is.
///
/// # Errors
/// When an id is not a harness this library knows.
pub fn plan(ids: &[String], find: impl Fn(&str) -> Option<PathBuf>) -> Result<Vec<Step>, String> {
    let chosen: Vec<&'static Harness> = if ids.is_empty() {
        HARNESSES.iter().collect()
    } else {
        ids.iter()
            .map(|id| {
                harness(id).ok_or_else(|| {
                    let known: Vec<&str> = HARNESSES.iter().map(|harness| harness.id).collect();
                    format!("no harness `{id}`; the known ones are {}", known.join(", "))
                })
            })
            .collect::<Result<_, _>>()?
    };
    Ok(chosen
        .into_iter()
        .map(|harness| {
            let decision = match harness.adapter {
                None => Decision::NoAdapter,
                Some(_) => match find(harness.command) {
                    Some(found) => Decision::There(found),
                    None if !ids.is_empty() => Decision::Install,
                    None if harness.adapter.is_some_and(|adapter| adapter.always) => {
                        Decision::Install
                    }
                    None if find(harness.program).is_some() => Decision::Install,
                    None => Decision::Absent,
                },
            };
            Step { harness, decision }
        })
        .collect())
}

/// Installs the adapters of `harnesses` into `dir` with one `npm install --prefix`, finding
/// `npm` and `node` on `path` or in `places`. Says what npm said when it fails.
///
/// # Errors
/// When npm or Node is missing, when Node is older than an adapter needs, when npm fails, or
/// when an adapter's program is not in `dir` afterwards.
pub async fn install(
    dir: &Path,
    harnesses: &[&'static Harness],
    path: OsString,
    places: &[PathBuf],
) -> Result<(), String> {
    let adapters: Vec<_> = harnesses
        .iter()
        .filter_map(|harness| harness.adapter.map(|adapter| (harness, adapter)))
        .collect();
    if adapters.is_empty() {
        return Ok(());
    }
    let find = |command: &str| crate::find(command, &path, places).map(|(found, _)| found);
    let npm = find("npm").ok_or(
        "npm was not found on the PATH or where it is usually installed: install Node, which \
         brings npm, then try again",
    )?;
    let node = find("node").ok_or("node was not found, though npm was: install Node again")?;
    if let Some((needed, by)) = adapters
        .iter()
        .filter_map(|(harness, adapter)| adapter.node.map(|node| (node, harness.name)))
        .max()
    {
        let version = node_major(&node).await?;
        if version < needed {
            return Err(format!(
                "{by}'s adapter needs Node {needed} or later, and {} is Node {version}",
                node.display()
            ));
        }
    }
    std::fs::create_dir_all(dir).map_err(|error| format!("{}: {error}", dir.display()))?;
    // npm is a Node script, and so are the install scripts of what it installs: the `node`
    // found goes first on their PATH, then npm's own folder.
    let folders = [node.parent(), npm.parent()].into_iter().flatten();
    let search = std::env::join_paths(
        folders
            .map(Path::to_owned)
            .chain(std::env::split_paths(&path)),
    )
    .map_err(|error| error.to_string())?;
    let packages: Vec<&str> = adapters
        .iter()
        .map(|(_, adapter)| adapter.package)
        .collect();
    tracing::info!(packages = %packages.join(" "), dir = %dir.display(), "adapters are being installed");
    let output = tokio::process::Command::new(&npm)
        .arg("install")
        .arg("--prefix")
        .arg(dir)
        .args(["--no-fund", "--no-audit", "--loglevel", "error"])
        .args(&packages)
        .env("PATH", search)
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|error| format!("{}: {error}", npm.display()))?;
    if !output.status.success() {
        let said = if output.stderr.is_empty() {
            &output.stdout
        } else {
            &output.stderr
        };
        let said = String::from_utf8_lossy(said);
        let tail = last_chars(said.trim(), 2000);
        return Err(format!(
            "npm install {} failed ({}): {tail}",
            packages.join(" "),
            output.status
        ));
    }
    let bin = dir.join("node_modules/.bin");
    for (harness, _) in &adapters {
        if !bin.join(harness.command).exists() {
            return Err(format!(
                "npm finished, but `{}` is not in {}",
                harness.command,
                bin.display()
            ));
        }
    }
    Ok(())
}

/// The major version of the Node at `node`, as `node --version` says it (`v22.18.0`).
async fn node_major(node: &Path) -> Result<u32, String> {
    let output = tokio::process::Command::new(node)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|error| format!("{}: {error}", node.display()))?;
    let said = String::from_utf8_lossy(&output.stdout);
    said.trim()
        .trim_start_matches('v')
        .split('.')
        .next()
        .and_then(|major| major.parse().ok())
        .ok_or_else(|| format!("{} --version said `{}`", node.display(), said.trim()))
}

fn last_chars(text: &str, count: usize) -> &str {
    let start = text
        .char_indices()
        .rev()
        .nth(count)
        .map_or(0, |(index, _)| index);
    &text[start..]
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    fn folder(name: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("archipel-install-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn program(dir: &Path, name: &str, script: &str) {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// An `npm` that puts each package's program, named after the package, in the prefix's
    /// `node_modules/.bin`, and notes how it was called.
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
echo "$packages" > "$prefix/called"
command -v node > "$prefix/node-found""#;

    fn ids(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|&id| id.to_owned()).collect()
    }

    #[test]
    fn the_plan_installs_for_what_is_on_the_machine_and_leaves_the_rest() {
        let there = |names: &'static [&'static str]| {
            move |command: &str| {
                names
                    .contains(&command)
                    .then(|| PathBuf::from("/x").join(command))
            }
        };
        let decisions = |steps: Vec<Step>| -> Vec<(&str, Decision)> {
            steps
                .into_iter()
                .map(|step| (step.harness.id, step.decision))
                .collect()
        };
        // Codex and Pi are there without their adapters; OpenCode speaks ACP itself.
        let steps = plan(&[], there(&["codex", "pi", "opencode"])).unwrap();
        assert_eq!(
            decisions(steps),
            [
                ("claude", Decision::Install),
                ("codex", Decision::Install),
                ("opencode", Decision::NoAdapter),
                ("antigravity", Decision::NoAdapter),
                ("pi", Decision::Install),
            ],
            "Claude's adapter brings Claude Code with it"
        );
        let steps = plan(&[], there(&["claude-agent-acp"])).unwrap();
        assert_eq!(
            decisions(steps)[..2],
            [
                (
                    "claude",
                    Decision::There(PathBuf::from("/x/claude-agent-acp"))
                ),
                ("codex", Decision::Absent),
            ]
        );
        // Asked for by id: installed whether Codex is there or not.
        let steps = plan(&ids(&["codex"]), there(&[])).unwrap();
        assert_eq!(decisions(steps), [("codex", Decision::Install)]);
        let wrong = plan(&ids(&["cursor"]), there(&[])).unwrap_err();
        assert!(wrong.contains("no harness `cursor`"), "{wrong}");
    }

    #[tokio::test]
    async fn adapters_go_into_the_folder_in_one_npm_call_with_node_first_on_its_path() {
        let root = folder("npm");
        let tools = root.join("tools");
        program(&tools, "npm", NPM);
        program(&tools, "node", "echo v22.18.0");
        let dir = root.join("adapters");
        let chosen = [
            harness("claude").unwrap(),
            harness("codex").unwrap(),
            harness("opencode").unwrap(),
        ];
        install(
            &dir,
            &chosen,
            OsString::from("/usr/bin:/bin"),
            std::slice::from_ref(&tools),
        )
        .await
        .unwrap();
        let called = std::fs::read_to_string(dir.join("called")).unwrap();
        assert_eq!(called.trim(), "claude-agent-acp codex-acp");
        let node = std::fs::read_to_string(dir.join("node-found")).unwrap();
        assert_eq!(node.trim(), tools.join("node").display().to_string());
        assert!(dir.join("node_modules/.bin/codex-acp").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn npm_missing_an_old_node_or_a_failing_npm_is_said() {
        let root = folder("faults");
        let tools = root.join("tools");
        let dir = root.join("adapters");
        let claude = [harness("claude").unwrap()];
        let run = || {
            install(
                &dir,
                &claude,
                OsString::from("/nonexistent"),
                std::slice::from_ref(&tools),
            )
        };

        let missing = run().await.unwrap_err();
        assert!(missing.starts_with("npm was not found"), "{missing}");

        program(&tools, "npm", NPM);
        program(&tools, "node", "echo v20.11.1");
        let old = run().await.unwrap_err();
        assert!(
            old.starts_with("Claude Code's adapter needs Node 22 or later")
                && old.ends_with("is Node 20"),
            "{old}"
        );
        assert!(!dir.exists(), "nothing was tried");

        program(&tools, "node", "echo v24.0.0");
        program(&tools, "npm", "echo 'npm error 404 Not Found' >&2; exit 1");
        let failed = run().await.unwrap_err();
        assert!(failed.contains("npm error 404 Not Found"), "{failed}");

        program(&tools, "npm", "exit 0");
        let nothing = run().await.unwrap_err();
        assert!(
            nothing.contains("`claude-agent-acp` is not in"),
            "{nothing}"
        );

        // Nothing to install needs no npm at all.
        let opencode = [harness("opencode").unwrap()];
        install(&dir, &opencode, OsString::new(), &[])
            .await
            .unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }
}
