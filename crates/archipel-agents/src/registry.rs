//! Claude Code's record of its running processes, and which of them are not this daemon's.
//!
//! The daemon asks about one session at a time, and often: for every session of a list, and
//! at every request. Reading the directory and the process table each time would hold up
//! everything else it does. So one look answers for every session, and is kept for a moment.

use crate::Elsewhere;
use serde_json::Value;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

/// How long one look is good for. A process that started or ended since is seen at once all
/// the same, because that changes the directory; what can be this old is a process's status,
/// and whether a process that left its entry behind still runs.
const FRESH: Duration = Duration::from_secs(1);

/// The sessions open in processes this one did not start, by session id.
pub(crate) type Open = HashMap<String, Elsewhere>;

struct Look {
    at: Instant,
    /// When the directory last changed, as of this look.
    changed: Option<SystemTime>,
    open: Arc<Open>,
}

static LOOKS: Mutex<Option<HashMap<PathBuf, Look>>> = Mutex::new(None);

/// What `registry` says now, or said a moment ago. A missing registry says nobody.
pub(crate) fn look(registry: &Path) -> Arc<Open> {
    let Ok(changed) = std::fs::metadata(registry).map(|directory| directory.modified().ok()) else {
        return Arc::default();
    };
    let Ok(mut looks) = LOOKS.lock() else {
        return Arc::new(read(registry));
    };
    let looks = looks.get_or_insert_with(HashMap::new);
    if let Some(last) = looks.get(registry)
        && last.at.elapsed() < FRESH
        && last.changed == changed
    {
        return last.open.clone();
    }
    let open = Arc::new(read(registry));
    looks.insert(
        registry.to_owned(),
        Look {
            at: Instant::now(),
            changed,
            open: open.clone(),
        },
    );
    open
}

/// One running process, as `ps` tells it.
struct Running {
    parent: u32,
    started: String,
}

/// Reads every entry of the registry, and the process table once if there is any entry.
fn read(registry: &Path) -> Open {
    let entries: Vec<Value> = std::fs::read_dir(registry)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|file| file.path().extension().is_some_and(|ext| ext == "json"))
        .filter_map(|file| serde_json::from_str(&std::fs::read_to_string(file.path()).ok()?).ok())
        .collect();
    if entries.is_empty() {
        return Open::new();
    }
    let running = processes();
    let me = std::process::id();
    let mut open = Open::new();
    for entry in entries {
        let Some(session) = entry.get("sessionId").and_then(Value::as_str) else {
            continue;
        };
        let pid = entry.get("pid").and_then(Value::as_u64);
        let Some(pid) = pid.and_then(|pid| u32::try_from(pid).ok()) else {
            continue;
        };
        // An entry whose process is gone was left behind.
        let Some(process) = running.get(&pid) else {
            continue;
        };
        // So was one whose pid now belongs to another process.
        let said = entry.get("procStart").and_then(Value::as_str);
        if said.is_some_and(|said| another_start(said, &process.started)) {
            continue;
        }
        // The adapter's own Claude processes are in the registry too. Those are ours.
        if started_by(me, pid, &running) {
            continue;
        }
        let word = |key: &str| entry.get(key).and_then(Value::as_str).map(str::to_owned);
        open.entry(session.to_owned()).or_insert_with(|| Elsewhere {
            pid,
            status: word("status"),
            client: word("entrypoint"),
        });
    }
    open
}

/// Every running process with its parent and when it started. Empty when `ps` cannot be run,
/// which then reads as "nobody else", like a missing registry.
fn processes() -> HashMap<u32, Running> {
    let ps = |columns: &str| {
        std::process::Command::new("ps")
            .args(["-A", "-o", columns])
            .env("LC_ALL", "C")
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
    };
    // Not every `ps` knows `lstart`. Without it a reused pid is not noticed, no more.
    let listed = ps("pid=,ppid=,lstart=").or_else(|| ps("pid=,ppid="));
    listed
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let pid = words.next()?.parse().ok()?;
            let parent = words.next()?.parse().ok()?;
            let started = words.collect::<Vec<_>>().join(" ");
            Some((pid, Running { parent, started }))
        })
        .collect()
}

/// Whether `pid` is `me` or a process `me` started, directly or not.
fn started_by(me: u32, pid: u32, running: &HashMap<u32, Running>) -> bool {
    let mut current = pid;
    for _ in 0..32 {
        if current == me {
            return true;
        }
        match running.get(&current) {
            Some(process) if process.parent > 1 => current = process.parent,
            _ => return false,
        }
    }
    false
}

/// Whether two start times, as `ps` prints them (`Fri Nov 27 05:41:03 2026`), are surely of
/// two processes. Only the minutes and seconds are compared: the rest depends on the language
/// and the time zone of whoever ran `ps`, and a wrong "another process" would let the daemon
/// act on a session that is open elsewhere.
fn another_start(said: &str, seen: &str) -> bool {
    let clock = |text: &str| {
        text.split_whitespace().find_map(|word| {
            let mut parts = word.split(':');
            let (_hours, minutes, seconds) = (parts.next()?, parts.next()?, parts.next()?);
            let numbers = minutes.parse::<u8>().is_ok() && seconds.parse::<u8>().is_ok();
            (numbers && parts.next().is_none()).then(|| (minutes.to_owned(), seconds.to_owned()))
        })
    };
    match (clock(said), clock(seen)) {
        (Some(said), Some(seen)) => said != seen,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Claude, Launcher, Process};
    use serde_json::json;

    fn registry(name: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("archipel-registry-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn claude(registry: &Path) -> Claude {
        Claude {
            process: Process::default(),
            registry: registry.to_owned(),
        }
    }

    #[test]
    fn a_session_open_in_a_process_we_did_not_start_is_seen_and_our_own_is_not() {
        let registry = registry("seen");
        let write = |pid: u32, session: &str| {
            let entry =
                json!({"pid": pid, "sessionId": session, "status": "busy", "entrypoint": "cli"});
            std::fs::write(registry.join(format!("{pid}.json")), entry.to_string()).unwrap();
        };
        // A child of this test process, kept alive for the check, stands in for the adapter's own.
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        write(std::process::id(), "mine");
        write(child.id(), "my-child");
        write(1, "someone-else"); // pid 1 always runs and is nobody's child
        write(4_000_000, "left-behind"); // no such process
        std::fs::write(registry.join("notes.txt"), "not a registry entry").unwrap();
        let claude = claude(&registry);

        assert_eq!(
            claude.elsewhere("someone-else"),
            Some(Elsewhere {
                pid: 1,
                status: Some("busy".into()),
                client: Some("cli".into())
            })
        );
        assert_eq!(claude.elsewhere("mine"), None);
        assert_eq!(claude.elsewhere("my-child"), None);
        assert_eq!(claude.elsewhere("left-behind"), None, "its process is gone");
        assert_eq!(claude.elsewhere("unknown"), None);
        let missing = self::claude(&registry.join("nope"));
        assert_eq!(
            missing.elsewhere("someone-else"),
            None,
            "no registry means nobody else"
        );

        child.kill().unwrap();
        child.wait().unwrap();
        std::fs::remove_dir_all(&registry).unwrap();
    }

    #[test]
    fn asking_about_many_sessions_takes_one_look_and_a_new_entry_takes_another() {
        let registry = registry("looks");
        let write = |name: &str, session: &str| {
            let entry = json!({"pid": 1, "sessionId": session});
            std::fs::write(registry.join(name), entry.to_string()).unwrap();
        };
        write("a.json", "first");
        let first = look(&registry);
        assert!(first.contains_key("first"));
        for _ in 0..100 {
            assert!(
                Arc::ptr_eq(&first, &look(&registry)),
                "the same look answers again"
            );
        }
        // A process that starts writes its entry, which changes the directory: no waiting,
        // unless the filesystem cannot tell the two moments apart.
        let changed = || std::fs::metadata(&registry).unwrap().modified().unwrap();
        let before = changed();
        write("b.json", "second");
        if changed() == before {
            std::thread::sleep(FRESH);
        }
        assert!(claude(&registry).elsewhere("second").is_some());
        std::fs::remove_dir_all(&registry).unwrap();
    }

    #[test]
    fn an_entry_whose_pid_now_belongs_to_another_process_was_left_behind() {
        let registry = registry("reused");
        let started = processes().remove(&1).expect("pid 1 runs").started;
        let clock = started
            .split_whitespace()
            .find(|word| word.contains(':'))
            .unwrap();
        let seconds: u8 = clock[clock.len() - 2..].parse().unwrap();
        let other = format!("{}{:02}", &clock[..clock.len() - 2], (seconds + 1) % 60);
        let write = |name: &str, session: &str, start: &str| {
            let entry = json!({"pid": 1, "sessionId": session, "procStart": start});
            std::fs::write(registry.join(name), entry.to_string()).unwrap();
        };
        write("same.json", "same", &started);
        write("other.json", "other", &started.replace(clock, &other));
        // Written elsewhere, in another language and time zone: not enough to tell.
        write("unsure.json", "unsure", "ven. 27 nov. 2026 à midi");
        let claude = claude(&registry);
        assert!(claude.elsewhere("same").is_some());
        assert_eq!(claude.elsewhere("other"), None, "started at another time");
        assert!(claude.elsewhere("unsure").is_some());
        std::fs::remove_dir_all(&registry).unwrap();

        assert!(!another_start(
            "Fri Nov 27 05:41:03 2026",
            "Fri Nov 27 06:41:03 2026"
        ));
        assert!(another_start(
            "Fri Nov 27 05:41:03 2026",
            "Fri Nov 27 05:41:04 2026"
        ));
    }
}
