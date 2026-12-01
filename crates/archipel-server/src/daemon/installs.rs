//! `_archipel/agents/install`: an app has the daemon install a harness's adapter, so that it
//! can offer a button on an agent listed as not installed (docs/research/47).
//!
//! npm runs on a task of its own, and the answer comes back as [`Event::Installed`]: the
//! daemon goes on serving meanwhile. The agent list needs no news of it: it looks for each
//! program again whenever it is asked.

use super::{Daemon, Event, text};
use crate::wire;
use archipel_agents::{catalog, install};
use archipel_schema::ext::Scope;
use serde_json::{Value, json};
use std::path::PathBuf;

/// Where apps may have adapters installed.
pub(crate) struct Installer {
    pub(crate) dir: PathBuf,
    pub(crate) places: Vec<PathBuf>,
}

impl Daemon {
    pub(super) fn install_agent(&mut self, client: u64, id: Value, params: &Value) {
        // It runs a program on the daemon's machine and puts code there.
        if !self.allowed(client, &id, Scope::Admin) {
            return;
        }
        let Some(installer) = &self.installer else {
            return self.refuse(
                client,
                &id,
                wire::METHOD_NOT_FOUND,
                "this daemon does not install adapters",
            );
        };
        let agent_id = text(params, "/agentId").unwrap_or_default();
        let Some(agent) = self.agents.get(agent_id) else {
            return self.refuse(client, &id, wire::INVALID_PARAMS, "no such agent");
        };
        let harness = agent.spec.harness.as_deref().and_then(catalog::harness);
        let Some((harness, adapter)) =
            harness.and_then(|harness| Some((harness, harness.adapter?)))
        else {
            let why = format!("agent `{agent_id}` has no adapter the daemon can install");
            return self.refuse(client, &id, wire::INVALID_PARAMS, &why);
        };
        if self.installing {
            return self.refuse(
                client,
                &id,
                wire::INTERNAL_ERROR,
                "another install is running; try again when it is done",
            );
        }
        self.installing = true;
        tracing::info!(app = client, agent = %agent_id, "an app asked for an adapter to be installed");
        let (dir, places) = (installer.dir.clone(), installer.places.clone());
        let events = self.events.clone();
        tokio::spawn(async move {
            let path = std::env::var_os("PATH").unwrap_or_default();
            let result = install::install(&dir, &[harness], path, &places)
                .await
                .map(|()| vec![adapter.package.to_owned()]);
            let _ = events.send(Event::Installed { client, id, result }).await;
        });
    }

    pub(super) fn installed(
        &mut self,
        client: u64,
        id: &Value,
        result: Result<Vec<String>, String>,
    ) {
        self.installing = false;
        match result {
            Ok(installed) => {
                tracing::info!(app = client, packages = %installed.join(" "), "adapters were installed");
                self.reply(client, id, json!({ "installed": installed }));
            }
            Err(why) => {
                tracing::warn!(app = client, error = %why, "an install failed");
                self.refuse(client, id, wire::INTERNAL_ERROR, &why);
            }
        }
    }
}
