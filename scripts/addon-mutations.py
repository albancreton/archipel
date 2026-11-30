#!/usr/bin/env python3
"""Do the addon tests notice when a rule of the addon system is broken?

Line coverage (scripts/addon-coverage.sh) says a line ran, not that a test would fail if
it were wrong. This breaks one rule at a time in the daemon, runs the addon tests, and
expects them to fail. It restores the file afterwards.

A mutation whose text is no longer in the daemon, or is there more than once, is reported
as STALE: rewrite it here. The daemon is several files; a text is looked for in all of them.
Exits 1 if a broken rule goes unnoticed or a mutation is stale.
"""
import pathlib
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
SOURCE = ROOT / "crates/archipel-server/src"
DAEMON = [SOURCE / "daemon.rs", *sorted((SOURCE / "daemon").glob("*.rs"))]
# `removed` has the tests of what an addon is told when a session goes.
TESTS = "cargo test -q -p archipel-server --test addons --test app_side --test removed 2>&1 | tail -40"

# (the rule that is broken, the text in the daemon, what it becomes)
MUTATIONS = [
 ("layer order towards the adapter reversed", "            What::Notification(_) => (next..layers).collect(),", "            What::Notification(_) => (next..layers).rev().collect(),"),
 ("an addon is shown its own request", "                self.dispatch(agent_id, index + 1, sent);", "                self.dispatch(agent_id, index, sent);"),
 ("release by another addon allowed", "        if held.addon != index {\n            self.held.insert(id, held);\n            return;\n        }", ""),
 ("held response released skips nothing but loses new outcome", "            Self::Pass(Some(result)) => addon::Outcome::Result(result),", "            Self::Pass(Some(_)) => was,"),
 ("answer to an addon's question passes the asker's own layer", "            Asker::Addon { addon, .. } => addon,\n        };\n        for index in from..end", "            Asker::Addon { .. } => self.addons.len(),\n        };\n        for index in from..end"),
 ("app-side response hooks run in request order", "            (0..next.min(layers)).rev().collect()\n        };\n        for index in order {\n            let about", "            (0..next.min(layers)).collect()\n        };\n        for index in order {\n            let about"),
 ("app request answered by addon also reaches the daemon", "            if matches!(edge.kind, EdgeKind::Request) {\n                self.edge_answer(index, edge, &outcome);\n            }\n            return;", "            if matches!(edge.kind, EdgeKind::Request) {\n                self.edge_answer(index, edge, &outcome);\n                return;\n            }"),
 ("addon mark missing on its updates", "                self.mark(index, &mut update);", ""),
 ("held approval logged while held", "                Some(addon::Verdict::Hold) => {\n                    return self.hold(index, agent_id, ask.request, HeldWhat::Ask(ask.into()));", "                Some(addon::Verdict::Hold) => {\n                    self.log_ask(&ask);\n                    return self.hold(index, agent_id, ask.request, HeldWhat::Ask(ask.into()));"),
 ("stopped hook not called", "                addon.stopped(cx, &agent, why);", ""),
 ("announce with a session goes to every app", "                    .map(|session| session.subscribers.iter().copied().collect());", "                    .map(|_| self.clients.keys().copied().collect());"),
 ("an addon takes back another addon's question", "            Asker::Addon { addon, id: asked } => addon == index && asked == id,", "            Asker::Addon { id: asked, .. } => asked == id,"),
 ("a taken-back question is not recorded as cancelled", "            self.resolve(&root, &pending.entry, outcome, Some(by));", "            let _ = (outcome, by, &pending.entry);"),
 ("a subagent an addon announces is not a session", "                    if let Some(child) = subagent_session(&update) {\n                        self.roots.insert(child.to_owned(), root.clone());\n                    }\n                    self.log(&root, &session_id, Record::Update { update });", "                    self.log(&root, &session_id, Record::Update { update });"),
 ("an addon that knows its agent by the adapter's name is not told that the adapter stopped", "        agent.stopping.clone_from(&adapter.initialized);\n", ""),
 ("session_removed hook not called", "                addon.session_removed(cx, &removed);", ""),
 ("app_call passes the app-side hooks", "                self.handle(client, wire::request(id, &method, params));", "                self.client_message(client, wire::request(id, &method, params));"),
 ("a request made too deep is not answered", "                    addon.reply(cx, id, &refused);", "                    let _ = (addon, cx, id, &refused);"),
 ("a hold ended too deep stays held", "                if let Err(mpsc::error::TrySendError::Full(later)) = self.events.try_send(later) {", "                if let Err(mpsc::error::TrySendError::Full(later)) = Err::<(), _>(mpsc::error::TrySendError::Closed(later)) {"),
 ("a request whose answer is held is replayed as cancelled", "                && !self.answer_is_held(request_id)\n", ""),
]


def main() -> int:
    originals = {file: file.read_text() for file in DAEMON}
    unnoticed = 0
    try:
        for rule, old, new in MUTATIONS:
            found = [file for file, text in originals.items() if old in text]
            if len(found) != 1 or originals[found[0]].count(old) != 1:
                print(f"STALE      {rule}")
                unnoticed += 1
                continue
            file = found[0]
            file.write_text(originals[file].replace(old, new))
            out = subprocess.run(TESTS, shell=True, capture_output=True, text=True, cwd=ROOT).stdout
            file.write_text(originals[file])
            if "could not compile" in out:
                print(f"NO BUILD   {rule}")
                unnoticed += 1
            elif "FAILED" in out:
                print(f"noticed    {rule}")
            else:
                print(f"UNNOTICED  {rule}")
                unnoticed += 1
    finally:
        for file, text in originals.items():
            file.write_text(text)
    print(f"\n{len(MUTATIONS) - unnoticed} of {len(MUTATIONS)} broken rules noticed by the tests")
    return 1 if unnoticed else 0


if __name__ == "__main__":
    sys.exit(main())
