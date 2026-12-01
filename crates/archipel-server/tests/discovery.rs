//! Agents the daemon offers by itself (docs/research/46): a harness whose program is missing
//! is listed as not installed before anything is tried, with how to install it, is never
//! started, and is not the default; once installed it is offered like any other.

mod common;

use archipel_agents::{AgentSpec, Launcher, Program, Running, catalog};
use archipel_schema::ext;
use archipel_server::Server;
use archipel_transport::Link;
use common::{Scripted, agent, answer, ask, next, response, started};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
use tokio::sync::mpsc;

/// A program that is there or not as the test says, and counts how often it was started.
struct Installable {
    installed: Arc<AtomicBool>,
    launched: Arc<AtomicUsize>,
    adapter: Scripted,
}

impl Launcher for Installable {
    fn launch(&self) -> std::io::Result<Running> {
        self.launched.fetch_add(1, Ordering::SeqCst);
        self.adapter.launch()
    }

    fn program(&self) -> Option<Program> {
        Some(if self.installed.load(Ordering::SeqCst) {
            Program::Found(PathBuf::from("/opt/bin/codex-acp"))
        } else {
            Program::Missing("codex-acp".into())
        })
    }
}

fn listed<'a>(agents: &'a Value, id: &str) -> &'a Value {
    agents["result"]["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|agent| agent["agentId"] == id)
        .unwrap_or_else(|| panic!("{id} is listed: {agents}"))
}

async fn a_harness_that_is_not_installed_is_offered_as_such_and_never_started() {
    let (installed, launched) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicUsize::new(0)),
    );
    let (codex_tx, mut codex_adapters) = mpsc::unbounded_channel();
    let codex = AgentSpec {
        id: "codex".into(),
        name: "Codex".into(),
        harness: Some("codex".into()),
        launcher: Arc::new(Installable {
            installed: installed.clone(),
            launched: launched.clone(),
            adapter: Scripted(codex_tx),
        }),
    };
    let (works_tx, mut works_adapters) = mpsc::unbounded_channel();
    // Offered first, as Claude would be: the default is still the one that is there.
    let server = Server::builder()
        .discovered_agent(codex)
        .agent(agent("works", None, works_tx))
        .start();
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);

    ask(&app, 1, ext::METHOD_AGENTS_LIST, json!({})).await;
    let (agents, _) = response(&mut app, 1).await;
    let codex = listed(&agents, "codex");
    assert_eq!(
        codex["readiness"], "not_installed",
        "known before any start"
    );
    assert_eq!(codex["source"], "discovered");
    assert!(codex["detail"].as_str().unwrap().contains("`codex-acp`"));
    let known = catalog::harness("codex").unwrap();
    assert_eq!(codex["install"], known.install);
    assert_eq!(codex["login"], known.login);
    assert_eq!(codex.get("program"), None);
    let works = listed(&agents, "works");
    assert_eq!(works["readiness"], "not_started");
    assert_eq!(works["source"], "configured");
    assert_eq!(works.get("install"), None, "not a harness the daemon knows");

    // A session for no agent in particular goes to the one that is installed.
    ask(&app, 2, "session/new", json!({"cwd": "/work"})).await;
    let mut adapter = started(&mut works_adapters).await;
    let new = next(&mut adapter).await;
    answer(&adapter, &new, json!({"sessionId": "s1"})).await;
    let (created, _) = response(&mut app, 2).await;
    assert_eq!(created["result"]["sessionId"], "s1");

    // Listing sessions asks every agent, but does not try one whose program is missing.
    ask(&app, 3, ext::METHOD_SESSIONS_LIST, json!({})).await;
    let listing = next(&mut adapter).await;
    assert_eq!(listing["method"], "session/list");
    answer(&adapter, &listing, json!({"sessions": []})).await;
    response(&mut app, 3).await;
    assert_eq!(launched.load(Ordering::SeqCst), 0);
    ask(&app, 4, ext::METHOD_AGENTS_LIST, json!({})).await;
    let (agents, _) = response(&mut app, 4).await;
    assert_eq!(listed(&agents, "codex")["readiness"], "not_installed");

    // Installed meanwhile: seen at the next list, without a restart, and started on demand.
    installed.store(true, Ordering::SeqCst);
    ask(&app, 5, ext::METHOD_AGENTS_LIST, json!({})).await;
    let (agents, _) = response(&mut app, 5).await;
    let codex = listed(&agents, "codex");
    assert_eq!(codex["readiness"], "not_started");
    assert_eq!(codex["program"], "/opt/bin/codex-acp");
    assert_eq!(codex.get("detail"), None);
    let only = json!({"agentId": "codex", "loggedOnly": false});
    ask(&app, 6, ext::METHOD_SESSIONS_LIST, only).await;
    let mut codex_adapter = started(&mut codex_adapters).await;
    let listing = next(&mut codex_adapter).await;
    answer(&codex_adapter, &listing, json!({"sessions": []})).await;
    response(&mut app, 6).await;
    assert_eq!(launched.load(Ordering::SeqCst), 1);
}

common::on_both_runtimes!(a_harness_that_is_not_installed_is_offered_as_such_and_never_started);
