//! What the daemon says of its work, as `tracing` events: the ones somebody who runs a daemon
//! looks for are emitted, with the ids they are about, and none carries what a message holds.
//!
//! The tests of this file share one subscriber for the whole process, since the daemon's
//! task may run on any thread. Each test names its agent and its session differently, and
//! only looks at the events that carry those names.

mod common;

use archipel_core::{
    log::{LogEntry, Record},
    store::{MemoryStore, SessionRecord, Store, StoreError},
};
use archipel_schema::ext;
use archipel_server::{
    Addon, Server,
    addon::{Cx, Info, Kind, MethodCall, Outcome, Verdict},
};
use archipel_transport::Link;
use common::{agent, answer, ask, gone, next, response, started, update, within};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fmt::Debug,
    sync::{
        Arc, Mutex, Once,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::mpsc;
use tracing::{
    Event, Level, Metadata, Subscriber,
    field::{Field, Visit},
    span,
};

/// One event, as it was emitted.
#[derive(Debug, Clone)]
struct Said {
    level: Level,
    /// The part of the daemon that said it, such as `archipel_server::daemon`.
    target: String,
    message: String,
    fields: BTreeMap<String, String>,
}

impl Said {
    fn field(&self, name: &str) -> Option<&str> {
        self.fields.get(name).map(String::as_str)
    }

    fn has(&self, name: &str, value: &str) -> bool {
        self.field(name) == Some(value)
    }
}

impl Visit for Said {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.fields
            .insert(field.name().to_owned(), value.to_owned());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        let value = format!("{value:?}");
        if field.name() == "message" {
            self.message = value;
        } else {
            self.fields.insert(field.name().to_owned(), value);
        }
    }
}

/// Every event of the process so far, of every level.
static SAID: Mutex<Vec<Said>> = Mutex::new(Vec::new());

/// Keeps every event, down to `trace`.
struct Capture;

impl Subscriber for Capture {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }

    fn event(&self, event: &Event<'_>) {
        let mut said = Said {
            level: *event.metadata().level(),
            target: event.metadata().target().to_owned(),
            message: String::new(),
            fields: BTreeMap::new(),
        };
        event.record(&mut said);
        SAID.lock().unwrap().push(said);
    }

    // The daemon opens no spans.
    fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }
    fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
    fn enter(&self, _: &span::Id) {}
    fn exit(&self, _: &span::Id) {}
}

fn listen() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        tracing::subscriber::set_global_default(Capture).expect("the first subscriber");
    });
}

/// A name no other test of this file uses, nor the same test on the other runtime.
fn unique(what: &str) -> String {
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    format!("{what}-{}", NEXT.fetch_add(1, Ordering::Relaxed))
}

fn all(wanted: impl Fn(&Said) -> bool) -> Vec<Said> {
    let said = SAID.lock().unwrap();
    said.iter().filter(|said| wanted(said)).cloned().collect()
}

/// Waits for the first event that is `wanted`. The daemon says things on its own task, a
/// moment after what a test sees of them.
async fn said(what: &str, wanted: impl Fn(&Said) -> bool) -> Said {
    within(what, async {
        loop {
            if let Some(found) = all(&wanted).into_iter().next() {
                return found;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
}

async fn an_adapter_starting_and_stopping_is_said_with_its_agent_and_the_reason() {
    listen();
    let name = unique("agent");
    let (launched, mut adapters) = mpsc::unbounded_channel();
    let server = Server::builder()
        .agent(agent(&name, None, launched))
        .start();
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);
    ask(&app, 1, "initialize", json!({"protocolVersion": 2})).await;
    let adapter = started(&mut adapters).await;
    response(&mut app, 1).await;

    let of_agent = |said: &Said, about: &str| said.has("agent", &name) && said.message == about;
    let launched = said("the start", |said| {
        of_agent(said, "an agent's adapter was started")
    })
    .await;
    assert_eq!(launched.level, Level::INFO);
    // The part of the daemon that said it: the module, which `--log` can be told by name.
    assert!(
        launched.target.starts_with("archipel_server::daemon"),
        "{launched:?}"
    );
    let ready = said("the adapter's answer", |said| {
        of_agent(
            said,
            "an agent's adapter answered `initialize` and is ready",
        )
    })
    .await;
    assert_eq!(ready.level, Level::INFO);
    assert_eq!(ready.field("adapter"), Some("demo-acp"), "{ready:?}");
    assert_eq!(ready.field("version"), Some("1.2.3"), "{ready:?}");
    assert_eq!(ready.field("generation"), launched.field("generation"));

    gone(adapter).await;
    let stopped = said("the stop", |said| {
        of_agent(said, "an agent's adapter stopped")
    })
    .await;
    assert_eq!(stopped.level, Level::WARN);
    assert_eq!(
        stopped.field("reason"),
        Some("the agent process stopped"),
        "{stopped:?}"
    );
    assert_eq!(stopped.field("ready"), Some("true"), "{stopped:?}");
    server.shutdown().await;
}

/// A store that fails every write while `broken` is set.
struct Unreliable {
    inner: MemoryStore,
    broken: Arc<AtomicBool>,
}

impl Unreliable {
    fn check(&self) -> Result<(), StoreError> {
        if self.broken.load(Ordering::SeqCst) {
            return Err(StoreError("the disk is full".into()));
        }
        Ok(())
    }
}

impl Store for Unreliable {
    fn put_session(&mut self, record: &SessionRecord) -> Result<(), StoreError> {
        self.check()?;
        self.inner.put_session(record)
    }
    fn sessions(&self) -> Result<Vec<SessionRecord>, StoreError> {
        self.inner.sessions()
    }
    fn session(&self, session_id: &str) -> Result<Option<SessionRecord>, StoreError> {
        self.inner.session(session_id)
    }
    fn delete_session(&mut self, session_id: &str) -> Result<(), StoreError> {
        self.check()?;
        self.inner.delete_session(session_id)
    }
    fn append(
        &mut self,
        root: &str,
        session_id: &str,
        record: &Record,
        at: u64,
    ) -> Result<u64, StoreError> {
        self.check()?;
        self.inner.append(root, session_id, record, at)
    }
    fn after(&self, root: &str, seq: u64) -> Result<Vec<LogEntry>, StoreError> {
        self.inner.after(root, seq)
    }
}

/// The next message for the app that is `wanted`, past the others.
async fn until(app: &mut Link, wanted: impl Fn(&Value) -> bool) -> Value {
    loop {
        let message = next(app).await;
        if wanted(&message) {
            return message;
        }
    }
}

/// A session with this id on a started adapter of the agent.
async fn session(app: &mut Link, adapters: &mut mpsc::UnboundedReceiver<Link>, id: &str) -> Link {
    ask(app, 1, "session/new", json!({"cwd": "/work"})).await;
    let mut adapter = started(adapters).await;
    let new = next(&mut adapter).await;
    answer(&adapter, &new, json!({"sessionId": id})).await;
    response(app, 1).await;
    adapter
}

async fn a_log_that_cannot_be_written_is_an_error_once_and_said_when_it_works_again() {
    listen();
    let (name, id) = (unique("agent"), unique("session"));
    let (launched, mut adapters) = mpsc::unbounded_channel();
    let broken = Arc::new(AtomicBool::new(false));
    let store = Unreliable {
        inner: MemoryStore::default(),
        broken: broken.clone(),
    };
    let server = Server::builder()
        .agent(agent(&name, None, launched))
        .store(store)
        .start();
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);
    let adapter = session(&mut app, &mut adapters, &id).await;
    let chunk = |text: &str| json!({"sessionUpdate": "agent_message_chunk", "messageId": "m1", "content": {"type": "text", "text": text}});

    broken.store(true, Ordering::SeqCst);
    update(&adapter, &id, chunk("lost")).await;
    update(&adapter, &id, chunk("lost too")).await;
    until(&mut app, |told| {
        told["method"] == ext::NOTIFICATION_SESSION_ERROR
    })
    .await;

    let of_session = |said: &Said| said.has("session", &id);
    let dropped = said("the dropped event", |said| {
        of_session(said) && said.level == Level::ERROR
    })
    .await;
    assert!(
        dropped.message.contains("its log cannot be written"),
        "{dropped:?}"
    );
    assert_eq!(dropped.field("error"), Some("store: the disk is full"));
    assert_eq!(dropped.field("kind"), Some("agent_message_chunk"));
    // The second one only repeats the first: with a full disk every update would be an error.
    let again = said("the second dropped event", |said| {
        of_session(said) && said.message == "another event of the session was dropped"
    })
    .await;
    assert_eq!(again.level, Level::DEBUG);
    let errors = all(|said| of_session(said) && said.level == Level::ERROR);
    assert_eq!(errors.len(), 1, "{errors:?}");

    broken.store(false, Ordering::SeqCst);
    update(&adapter, &id, chunk("kept")).await;
    until(&mut app, |kept| {
        kept["params"]["update"]["content"]["text"] == "kept"
    })
    .await;
    let works = said("the log working again", |said| {
        of_session(said) && said.message == "a session's log is written again"
    })
    .await;
    assert_eq!(works.level, Level::INFO);
    server.shutdown().await;
}

async fn a_session_made_and_deleted_is_said_and_no_event_holds_what_a_message_says() {
    listen();
    let (name, id) = (unique("agent"), unique("session"));
    // What the user and the agent say, which is nobody's to read in a log.
    let secret = unique("the-launch-codes");
    let (launched, mut adapters) = mpsc::unbounded_channel();
    let server = Server::builder()
        .agent(agent(&name, None, launched))
        .start();
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);
    let mut adapter = session(&mut app, &mut adapters, &id).await;

    let of_session = |said: &Said, about: &str| said.has("session", &id) && said.message == about;
    let made = said("the new session", |said| {
        of_session(said, "a session was created")
    })
    .await;
    assert_eq!(made.level, Level::INFO);
    assert_eq!(made.field("agent"), Some(name.as_str()));

    let prompt =
        json!({"sessionId": id, "prompt": [{"type": "text", "text": format!("say {secret}")}]});
    ask(&app, 2, "session/prompt", prompt).await;
    let asked = next(&mut adapter).await;
    assert_eq!(asked["method"], "session/prompt");
    answer(&adapter, &asked, json!({"messageId": "u1"})).await;
    response(&mut app, 2).await;
    let reply = json!({"sessionUpdate": "agent_message_chunk", "messageId": "m1",
        "content": {"type": "text", "text": format!("the answer is {secret}")}});
    update(&adapter, &id, reply).await;
    until(&mut app, |shown| {
        shown["params"]["update"]["messageId"] == "m1"
    })
    .await;
    let approval = json!({"jsonrpc": "2.0", "id": 7, "method": "session/request_permission",
        "params": {"sessionId": id, "title": format!("rm {secret}"), "options": []}});
    adapter.tx.send(approval).await.unwrap();
    let asks = |request: &Value| request["method"] == "session/request_permission";
    let request = until(&mut app, asks).await;
    let outcome = json!({"jsonrpc": "2.0", "id": request["id"],
        "result": {"outcome": {"outcome": "selected", "optionId": secret}}});
    app.tx.send(outcome).await.unwrap();
    let answered = next(&mut adapter).await;
    assert_eq!(answered["id"], 7);

    // Each message is an event at `trace`, with what kind it is.
    let logged = said("an entry being logged", |said| {
        of_session(said, "an entry was logged") && said.has("kind", "agent_message_chunk")
    })
    .await;
    assert_eq!(logged.level, Level::TRACE);

    ask(&app, 3, "session/delete", json!({"sessionId": id})).await;
    let asked = next(&mut adapter).await;
    assert_eq!(asked["method"], "session/delete");
    answer(&adapter, &asked, json!({})).await;
    response(&mut app, 3).await;
    let removed = said("the removal", |said| {
        of_session(said, "a session was removed from the daemon's log")
    })
    .await;
    assert_eq!(removed.level, Level::INFO);
    assert_eq!(removed.field("why"), Some("Deleted"), "{removed:?}");
    assert_eq!(removed.field("agent"), Some(name.as_str()));
    server.shutdown().await;

    let told = all(|said| {
        said.message.contains(&secret) || said.fields.values().any(|value| value.contains(&secret))
    });
    assert!(told.is_empty(), "{told:?}");
}

/// Calls a method of its own again whenever it gets an answer, which it gives itself at
/// once: without a limit that would never end.
struct Runaway(&'static str);

impl Addon for Runaway {
    fn info(&self) -> Info {
        Info {
            id: self.0,
            kind: Kind::Feature,
            summary: "",
            because: "",
            until: "",
            scenario: None,
        }
    }

    fn method(&mut self, cx: &mut Cx<'_>, call: &MethodCall<'_>) -> Verdict {
        if call.method == "_x/runaway/go" {
            cx.app_call("_x/runaway/again", json!({}));
        }
        Verdict::Answer(json!({}))
    }

    fn reply(&mut self, cx: &mut Cx<'_>, _id: u64, _outcome: &Outcome) {
        cx.app_call("_x/runaway/again", json!({}));
    }
}

async fn what_an_addon_asked_for_too_deep_is_said_with_what_became_of_it() {
    listen();
    let id: &'static str = unique("test.runaway").leak();
    let (launched, _adapters) = mpsc::unbounded_channel();
    let server = Server::builder()
        .agent(agent(&unique("agent"), None, launched))
        .addon(Runaway(id))
        .start();
    let (mut app, theirs) = Link::pair();
    server.connect(theirs);
    ask(&app, 1, "_x/runaway/go", json!({})).await;
    response(&mut app, 1).await;

    let too_deep = "what an addon asked for was not carried out when it asked: addons set each other off too deep";
    let refused = said("the request that was refused", |said| {
        said.has("addon", id) && said.message == too_deep && said.has("effect", "app_call")
    })
    .await;
    assert_eq!(refused.level, Level::WARN);
    assert_eq!(refused.field("levels"), Some("16"), "{refused:?}");
    assert_eq!(
        refused.field("instead"),
        Some("answered with an error"),
        "{refused:?}"
    );
    // What it asked for on being told so is dropped, and that is said too.
    let dropped = all(|said| said.has("addon", id) && said.has("instead", "dropped"));
    assert_eq!(dropped.len(), 1, "{dropped:?}");
    server.shutdown().await;
}

common::on_both_runtimes!(
    an_adapter_starting_and_stopping_is_said_with_its_agent_and_the_reason,
    a_log_that_cannot_be_written_is_an_error_once_and_said_when_it_works_again,
    a_session_made_and_deleted_is_said_and_no_event_holds_what_a_message_says,
    what_an_addon_asked_for_too_deep_is_said_with_what_became_of_it,
);
