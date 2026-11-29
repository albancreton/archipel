//! Addons for Pi (`pi-acp` behind the Pi profile).
//!
//! The profile starts `pi-acp` and translates its ACP v1. What `pi-acp` says in a way of its
//! own is put right here, one addon per thing.

pub mod check_setting_values;
pub mod own_notices;
pub mod queue_data;
pub mod tool_names;

#[cfg(test)]
pub(crate) mod tests {
    use super::{own_notices::OwnNotices, queue_data::QueueData, tool_names::ToolNames};
    use crate::testing::{NoLog, agent, frames, scenarios, update_of};
    use archipel_addon_api::{Addon, Agent, Cx, Keep, Origin, Outcome, Request, Response, Update};
    use serde_json::Value;
    use std::collections::HashMap;

    pub fn pi() -> Agent<'static> {
        agent("pi", Some("pi"), None)
    }

    /// A second agent of the same harness.
    pub fn other_pi() -> Agent<'static> {
        agent("pi-2", Some("pi"), None)
    }

    /// An update of the session `s` from Pi's adapter.
    pub fn update(id: u64, body: &mut Value) -> Update<'_> {
        update_of(pi(), id, "s", body)
    }

    /// A recorded Pi session as the three addons leave it: the frames an app's side of the
    /// daemon goes on with.
    fn cleaned(scenario: &str) -> Vec<Value> {
        let mut addons: Vec<Box<dyn Addon>> = vec![
            Box::new(OwnNotices::default()),
            Box::new(ToolNames::default()),
            Box::new(QueueData),
        ];
        let pi = pi();
        let mut asked: HashMap<String, (String, Value)> = HashMap::new();
        let mut out = Vec::new();
        for (number, mut frame) in frames("pi-v2", scenario).into_iter().enumerate() {
            let id = number as u64;
            let mut cx = Cx::new(&NoLog, 1);
            let message = &mut frame["m"];
            let method = message["method"].as_str().map(str::to_owned);
            let mut kept = true;
            if frame_is(&method, "session/update") {
                let session = message["params"]["sessionId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                for addon in addons.iter_mut().rev() {
                    let mut update = Update {
                        id,
                        agent: pi,
                        from: Origin::Adapter,
                        session_id: &session,
                        update: &mut message["params"]["update"],
                    };
                    if addon.update(&mut cx, &mut update) != Keep::Yes {
                        kept = false;
                        break;
                    }
                }
            } else if let Some(method) = &method {
                // A request of the app's side, on its way to the adapter.
                let key = message["id"].to_string();
                asked.insert(key, (method.clone(), message["params"].clone()));
                for addon in &mut addons {
                    let mut request = Request {
                        id,
                        agent: pi,
                        from: Origin::Daemon,
                        method,
                        params: &mut message["params"],
                    };
                    addon.request(&mut cx, &mut request);
                }
            } else if let Some((method, params)) = asked.remove(&message["id"].to_string()) {
                let mut outcome = Outcome::of(message);
                for addon in addons.iter_mut().rev() {
                    let mut response = Response {
                        id,
                        agent: pi,
                        from: Origin::Daemon,
                        method: &method,
                        params: &params,
                        outcome: &mut outcome,
                    };
                    addon.response(&mut cx, &mut response);
                }
            }
            assert!(cx.effects().is_empty(), "{scenario}: {:?}", cx.effects());
            if kept {
                out.push(frame);
            }
        }
        out
    }

    fn frame_is(method: &Option<String>, wanted: &str) -> bool {
        method.as_deref() == Some(wanted)
    }

    #[test]
    fn the_recorded_pi_sessions_come_out_without_what_is_pis_own() {
        let (mut banners, mut notices, mut queue_data, mut named) = (0, 0, 0, 0);
        for scenario in scenarios("pi-v2") {
            // What the profile passes on has all of it; the count shows the addons had work.
            for frame in frames("pi-v2", &scenario) {
                let update = &frame["m"]["params"]["update"];
                let text = update["content"]["text"].as_str().unwrap_or_default();
                banners += usize::from(text.starts_with("pi v"));
                notices += usize::from(
                    text.starts_with("Queued message") || text.starts_with("Starting queued"),
                );
                queue_data += usize::from(update.pointer("/_meta/piAcp").is_some());
            }
            let mut first_seen = std::collections::HashSet::new();
            for frame in cleaned(&scenario) {
                let update = &frame["m"]["params"]["update"];
                let text = update["content"]["text"].as_str().unwrap_or_default();
                assert!(
                    !text.starts_with("pi v"),
                    "{scenario}: the startup banner got through"
                );
                assert!(
                    !text.starts_with("Queued message"),
                    "{scenario}: a queue notice got through"
                );
                assert!(
                    !text.starts_with("Starting queued"),
                    "{scenario}: a queue notice got through"
                );
                assert!(update.pointer("/_meta/piAcp").is_none(), "{scenario}");
                if update["sessionUpdate"] == "session_info_update" {
                    assert!(update["title"].is_string(), "{scenario}: {update}");
                }
                if update["sessionUpdate"] == "tool_call_update"
                    && first_seen.insert(update["toolCallId"].to_string())
                {
                    assert!(
                        update["name"].is_string(),
                        "{scenario}: a tool call without a name: {update}"
                    );
                    named += 1;
                }
            }
        }
        assert!(
            banners > 0 && notices > 0 && queue_data > 0 && named > 0,
            "{banners} {notices} {queue_data} {named}"
        );
    }
}
