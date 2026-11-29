//! What lets a WebSocket connection in, as files in the daemon's home:
//!
//! - `ws-token`: the owner's token, which may do everything;
//! - `tokens.json`: further tokens with a scope each, as hashes;
//! - `pairings.json`: one-time codes that an app exchanges for a token, as hashes.
//!
//! The daemon and the `archipeld token` and `archipeld pair` commands are separate processes
//! that change the same files. So every change is made under a lock (`credentials.lock`), reads
//! the list again, and replaces the file in one step. A file that cannot be read is an error
//! and never an empty list: writing that back would revoke every token without a word.

use archipel_server::Scope;
use archipel_transport::{private, ws};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io,
    os::unix::fs::OpenOptionsExt,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

/// Errors here cross threads: the daemon does this work off its own.
pub(crate) type Failure = Box<dyn std::error::Error + Send + Sync>;

const OWNER: &str = "ws-token";
const TOKENS: &str = "tokens.json";
const PAIRINGS: &str = "pairings.json";
const LOCK: &str = "credentials.lock";

/// One entry of `tokens.json`. The token itself is not kept, only its SHA-256.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Token {
    pub name: String,
    pub scope: Scope,
    hash: String,
}

/// One entry of `pairings.json`: a one-time code that can be exchanged for a token.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Pairing {
    code_hash: String,
    pub scope: Scope,
    pub name: String,
    /// Milliseconds since the Unix epoch.
    pub expires_at: u64,
}

/// What a presented WebSocket credential allows.
#[derive(Debug)]
pub(crate) enum Grant {
    /// A token: the connection is served with this scope.
    Scope(Scope),
    /// A pairing code: the connection may only exchange it for a token.
    Pair(Pairing),
}

/// Why a code was not exchanged for a token.
#[derive(Debug)]
pub(crate) enum Refused {
    /// The code was used already, or its time is over.
    Spent,
    /// The files could not be changed. The code still works.
    Failed(Failure),
}

fn digest(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

/// A pairing code as typed: upper case, without the dash or spaces.
fn normalised(code: &str) -> String {
    code.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

/// Whether text can be a token: long enough that it cannot be guessed, and plain enough to
/// travel in a header. The daemon's own are 64 hex digits.
fn well_formed(token: &str) -> bool {
    token.len() >= 32 && token.bytes().all(|byte| byte.is_ascii_graphic())
}

/// A name for a token: something a person can read back in `archipeld token list`.
pub(crate) fn valid_name(name: &str) -> bool {
    !name.trim().is_empty() && name.chars().count() <= 64 && !name.chars().any(char::is_control)
}

fn named(name: &str) -> Result<(), Failure> {
    if valid_name(name) {
        return Ok(());
    }
    Err(
        "a token's name is 1 to 64 characters, without line breaks or other control characters"
            .into(),
    )
}

/// Waits for the lock that every change to the lists is made under. Dropping the file ends it.
fn lock(home: &Path) -> Result<File, Failure> {
    let file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(home.join(LOCK))?;
    file.lock()?;
    Ok(file)
}

/// A list as stored. A file that is not there is an empty list; one that cannot be read or
/// understood is an error that names it.
fn read_list<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Vec<T>, Failure> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("{}: {error}", path.display()).into()),
    };
    serde_json::from_str(&text).map_err(|error| {
        format!(
            "{} cannot be understood ({error}). It is left as it is: repair it, or move it \
             away to start with an empty list",
            path.display()
        )
        .into()
    })
}

fn write_list<T: Serialize>(path: &Path, list: &[T]) -> Result<(), Failure> {
    private::write(path, serde_json::to_string_pretty(list)?.as_bytes())
        .map_err(|error| format!("{}: {error}", path.display()).into())
}

/// Makes sure the owner's token exists before the WebSocket listens: writes a new one when
/// there is none.
///
/// # Errors
/// When the file is there and does not hold a token. An empty file would otherwise let in a
/// connection that presents nothing. It is not replaced by a new token either: whoever emptied
/// it meant that nobody gets in with it, and whoever wrote something else there would find
/// their clients refused without knowing why. Removing the file asks for a new token.
pub(crate) fn owner_token(home: &Path) -> Result<(), Failure> {
    let path = home.join(OWNER);
    let _lock = lock(home)?;
    match fs::read_to_string(&path) {
        Ok(found) if well_formed(found.trim()) => Ok(()),
        Ok(_) => Err(format!(
            "{} does not hold a token (at least 32 characters, no spaces). \
             Remove the file and a new token is written at the next start",
            path.display()
        )
        .into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Ok(private::write(&path, ws::new_token()?.as_bytes())?)
        }
        Err(error) => Err(format!("{}: {error}", path.display()).into()),
    }
}

/// What a presented credential allows. Reads the files each time, so changes apply at once.
/// Nothing presented is allowed nothing, whatever the files hold.
pub(crate) fn grant(home: &Path, presented: &str) -> Option<Grant> {
    if presented.is_empty() {
        return None;
    }
    if let Ok(owner) = fs::read_to_string(home.join(OWNER))
        && well_formed(owner.trim())
        && ws::same(presented, owner.trim())
    {
        tracing::info!(
            token = "the owner's",
            "a WebSocket connection presented a token"
        );
        return Some(Grant::Scope(Scope::Admin));
    }
    if let Some(code) = presented.strip_prefix("pair:") {
        let hash = digest(&normalised(code));
        let found = listed(read_list::<Pairing>(&home.join(PAIRINGS)))
            .into_iter()
            .find(|pairing| pairing.expires_at > now() && ws::same(&pairing.code_hash, &hash));
        match &found {
            Some(pairing) => tracing::info!(
                name = %pairing.name,
                scope = ?pairing.scope,
                "a WebSocket connection presented a pairing code"
            ),
            None => tracing::warn!(
                "a WebSocket connection presented a pairing code that is unknown, used, or past its time"
            ),
        }
        return found.map(Grant::Pair);
    }
    let hash = digest(presented);
    let found = listed(read_list::<Token>(&home.join(TOKENS)))
        .into_iter()
        .find(|token| ws::same(&token.hash, &hash))?;
    tracing::info!(
        token = %found.name,
        scope = ?found.scope,
        "a WebSocket connection presented a token"
    );
    Some(Grant::Scope(found.scope))
}

/// A list that cannot be read lets nobody in, and says so where the daemon's owner looks.
fn listed<T>(list: Result<Vec<T>, Failure>) -> Vec<T> {
    list.unwrap_or_else(|error| {
        tracing::error!(
            error = %error,
            "a list of tokens or pairing codes could not be read, so it lets nobody in"
        );
        Vec::new()
    })
}

/// The tokens made so far, for `archipeld token list`.
pub(crate) fn tokens(home: &Path) -> Result<Vec<Token>, Failure> {
    read_list(&home.join(TOKENS))
}

/// Adds a token to the list and returns it with the name used: `wanted`, or when that is
/// taken and `exactly` is not asked, `wanted-2` and so on. The caller holds the lock.
fn insert(
    home: &Path,
    wanted: &str,
    scope: Scope,
    exactly: bool,
) -> Result<(String, String), Failure> {
    let path = home.join(TOKENS);
    let mut tokens: Vec<Token> = read_list(&path)?;
    let mut name = wanted.to_owned();
    let mut n = 1;
    while tokens.iter().any(|token| token.name == name) {
        if exactly {
            return Err(format!("a token named `{name}` exists").into());
        }
        n += 1;
        name = format!("{wanted}-{n}");
    }
    let token = ws::new_token()?;
    tokens.push(Token {
        name: name.clone(),
        scope,
        hash: digest(&token),
    });
    write_list(&path, &tokens)?;
    Ok((token, name))
}

/// `archipeld token add`: a new token under a name that is not taken. Returns the token.
pub(crate) fn add_token(home: &Path, name: &str, scope: Scope) -> Result<String, Failure> {
    named(name)?;
    let _lock = lock(home)?;
    Ok(insert(home, name, scope, true)?.0)
}

/// `archipeld token remove`: revokes the token of that name.
pub(crate) fn remove_token(home: &Path, name: &str) -> Result<(), Failure> {
    let _lock = lock(home)?;
    let path = home.join(TOKENS);
    let mut tokens: Vec<Token> = read_list(&path)?;
    let before = tokens.len();
    tokens.retain(|token| token.name != name);
    if tokens.len() == before {
        return Err(format!("no token named `{name}`").into());
    }
    write_list(&path, &tokens)
}

/// `archipeld pair`: a new one-time code, good for `minutes`, for a token of this scope and
/// name. Returns the code: ten characters.
pub(crate) fn add_pairing(
    home: &Path,
    scope: Scope,
    name: &str,
    minutes: u64,
) -> Result<String, Failure> {
    named(name)?;
    // Ten characters from an alphabet without look-alikes: 50 bits, used once, short-lived.
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut random = [0u8; 10];
    getrandom::fill(&mut random)?;
    let code: String = random
        .iter()
        .map(|byte| ALPHABET[usize::from(byte % 32)] as char)
        .collect();
    let _lock = lock(home)?;
    let path = home.join(PAIRINGS);
    let mut pairings: Vec<Pairing> = read_list(&path)?;
    pairings.retain(|pairing| pairing.expires_at > now());
    pairings.push(Pairing {
        code_hash: digest(&code),
        scope,
        name: name.to_owned(),
        expires_at: now().saturating_add(minutes.saturating_mul(60_000)),
    });
    write_list(&path, &pairings)?;
    Ok(code)
}

/// Exchanges a pairing code for a new token, named `wanted` or the next free name after it.
/// Returns the token and its name.
///
/// The code is looked up again under the lock, so of two connections that present it one gets
/// a token, and a code whose time ran out since the connection opened gets none. The token is
/// listed before the code is struck off, and taken back if that fails: a code is never spent
/// without a token to show for it.
pub(crate) fn redeem(
    home: &Path,
    pairing: &Pairing,
    wanted: &str,
) -> Result<(String, String), Refused> {
    let failed = Refused::Failed;
    named(wanted).map_err(failed)?;
    let _lock = lock(home).map_err(failed)?;
    let path = home.join(PAIRINGS);
    let mut pairings: Vec<Pairing> = read_list(&path).map_err(failed)?;
    let now = now();
    let good = |other: &Pairing| other.code_hash == pairing.code_hash && other.expires_at > now;
    if !pairings.iter().any(good) {
        return Err(Refused::Spent);
    }
    pairings.retain(|other| other.code_hash != pairing.code_hash && other.expires_at > now);
    let (token, name) = insert(home, wanted, pairing.scope, false).map_err(failed)?;
    if let Err(error) = write_list(&path, &pairings) {
        let tokens = home.join(TOKENS);
        let taken_back = read_list::<Token>(&tokens).and_then(|mut listed| {
            listed.retain(|other| other.hash != digest(&token));
            write_list(&tokens, &listed)
        });
        if let Err(left) = taken_back {
            // Nobody was given the token, so it lets nobody in. It is listed all the same.
            tracing::warn!(
                token = %name,
                error = %left,
                "a token made for a pairing code that could not be struck off was not taken back; `archipeld token remove` removes it"
            );
        }
        return Err(Refused::Failed(error));
    }
    Ok((token, name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{os::unix::fs::PermissionsExt, path::PathBuf};

    fn home(name: &str) -> PathBuf {
        let home = std::env::temp_dir().join(format!(
            "archipeld-credentials-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(&home).unwrap();
        home
    }

    fn scope_of(grant: Option<Grant>) -> Option<Scope> {
        match grant {
            Some(Grant::Scope(scope)) => Some(scope),
            _ => None,
        }
    }

    #[test]
    fn nothing_presented_is_allowed_nothing_whatever_the_owner_file_holds() {
        let home = home("empty");
        for content in ["", "\n", "  \t\n"] {
            fs::write(home.join(OWNER), content).unwrap();
            assert!(grant(&home, "").is_none(), "{content:?}");
            assert!(grant(&home, content).is_none(), "{content:?}");
            assert!(grant(&home, content.trim()).is_none(), "{content:?}");
            // And the WebSocket does not start on such a file, nor replace it.
            let refused = owner_token(&home).unwrap_err().to_string();
            assert!(refused.contains("ws-token"), "{refused}");
            assert_eq!(fs::read_to_string(home.join(OWNER)).unwrap(), content);
        }
        // Too short to be a token: not accepted as one, even presented exactly.
        fs::write(home.join(OWNER), "letmein\n").unwrap();
        assert!(grant(&home, "letmein").is_none());
        assert!(owner_token(&home).is_err());
        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn the_owner_token_is_written_once_owner_only_and_gives_every_right() {
        let home = home("owner");
        owner_token(&home).unwrap();
        let token = fs::read_to_string(home.join(OWNER)).unwrap();
        assert_eq!(token.len(), 64);
        let mode = fs::metadata(home.join(OWNER)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(scope_of(grant(&home, &token)), Some(Scope::Admin));
        assert!(grant(&home, &token[..63]).is_none());

        owner_token(&home).unwrap();
        assert_eq!(fs::read_to_string(home.join(OWNER)).unwrap(), token, "kept");
        // One written by hand with a line end is read without it.
        fs::write(home.join(OWNER), format!("{token}\n")).unwrap();
        owner_token(&home).unwrap();
        assert_eq!(scope_of(grant(&home, &token)), Some(Scope::Admin));
        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_list_that_cannot_be_read_is_an_error_and_is_not_written_over() {
        let home = home("corrupt");
        let first = add_token(&home, "first", Scope::Observe).unwrap();
        assert_eq!(scope_of(grant(&home, &first)), Some(Scope::Observe));
        let stored = fs::read_to_string(home.join(TOKENS)).unwrap();
        assert!(!stored.contains(&first), "only the hash is kept");

        // Half of it, as a write cut short would have left it before.
        let half = &stored[..stored.len() / 2];
        fs::write(home.join(TOKENS), half).unwrap();
        let refused = add_token(&home, "second", Scope::Observe).unwrap_err();
        assert!(refused.to_string().contains("tokens.json"), "{refused}");
        assert!(remove_token(&home, "first").is_err());
        assert!(tokens(&home).is_err());
        assert!(grant(&home, &first).is_none(), "nobody gets in meanwhile");
        assert_eq!(fs::read_to_string(home.join(TOKENS)).unwrap(), half);

        // Repaired, everything is as before.
        fs::write(home.join(TOKENS), &stored).unwrap();
        add_token(&home, "second", Scope::Interact).unwrap();
        assert_eq!(scope_of(grant(&home, &first)), Some(Scope::Observe));
        let names: Vec<String> = tokens(&home).unwrap().into_iter().map(|t| t.name).collect();
        assert_eq!(names, ["first", "second"]);
        assert!(add_token(&home, "first", Scope::Observe).is_err(), "taken");
        remove_token(&home, "first").unwrap();
        assert!(grant(&home, &first).is_none());
        assert!(remove_token(&home, "first").is_err());
        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn tokens_added_at_the_same_time_are_all_kept() {
        let home = home("together");
        let adding: Vec<_> = (0..16)
            .map(|n| {
                let home = home.clone();
                std::thread::spawn(move || {
                    add_token(&home, &format!("app-{n}"), Scope::Observe).unwrap()
                })
            })
            .collect();
        let made: Vec<String> = adding.into_iter().map(|t| t.join().unwrap()).collect();
        assert_eq!(tokens(&home).unwrap().len(), 16);
        for token in &made {
            assert!(grant(&home, token).is_some());
        }
        fs::remove_dir_all(&home).unwrap();
    }

    fn pairing_for(home: &Path, code: &str) -> Pairing {
        match grant(home, &format!("pair:{code}")) {
            Some(Grant::Pair(pairing)) => pairing,
            other => panic!("the code is good: {other:?}"),
        }
    }

    #[test]
    fn a_code_gives_one_token_however_many_connections_present_it() {
        let home = home("once");
        let code = add_pairing(&home, Scope::Interact, "phone", 10).unwrap();
        assert_eq!(code.len(), 10);
        // Both connections were let in before either exchanged the code.
        let pairing = pairing_for(&home, &code.to_lowercase());
        let racing: Vec<_> = (0..8)
            .map(|_| {
                let (home, pairing) = (home.clone(), pairing.clone());
                std::thread::spawn(move || redeem(&home, &pairing, &pairing.name))
            })
            .collect();
        let results: Vec<_> = racing.into_iter().map(|t| t.join().unwrap()).collect();
        let won: Vec<_> = results.iter().filter_map(|r| r.as_ref().ok()).collect();
        assert_eq!(won.len(), 1, "{results:?}");
        assert!(
            results
                .iter()
                .all(|result| matches!(result, Ok(_) | Err(Refused::Spent)))
        );
        let (token, name) = won[0];
        assert_eq!(name, "phone");
        assert_eq!(scope_of(grant(&home, token)), Some(Scope::Interact));
        assert_eq!(tokens(&home).unwrap().len(), 1);
        assert!(grant(&home, &format!("pair:{code}")).is_none(), "spent");
        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_code_whose_time_ran_out_after_the_connection_opened_gets_no_token() {
        let home = home("late");
        let code = add_pairing(&home, Scope::Interact, "phone", 10).unwrap();
        let pairing = pairing_for(&home, &code);
        // Time passes: the stored code is now over.
        let mut stored: Vec<Pairing> = read_list(&home.join(PAIRINGS)).unwrap();
        stored[0].expires_at = now() - 1;
        write_list(&home.join(PAIRINGS), &stored).unwrap();
        assert!(matches!(
            redeem(&home, &pairing, "phone"),
            Err(Refused::Spent)
        ));
        assert!(tokens(&home).unwrap().is_empty());
        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_code_is_not_spent_when_its_token_could_not_be_kept() {
        let home = home("kept");
        let code = add_pairing(&home, Scope::Observe, "phone", 10).unwrap();
        let pairing = pairing_for(&home, &code);
        // The token list cannot be read, so no token can be added.
        fs::write(home.join(TOKENS), "[").unwrap();
        assert!(matches!(
            redeem(&home, &pairing, "phone"),
            Err(Refused::Failed(_))
        ));
        fs::remove_file(home.join(TOKENS)).unwrap();
        // The same code still works, and a name that is taken gets a number.
        add_token(&home, "tablet", Scope::Observe).unwrap();
        let (token, name) = redeem(&home, &pairing, "tablet").expect("the code is still good");
        assert_eq!(name, "tablet-2");
        assert_eq!(scope_of(grant(&home, &token)), Some(Scope::Observe));
        assert!(matches!(
            redeem(&home, &pairing, "tablet"),
            Err(Refused::Spent)
        ));
        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_name_is_short_and_readable() {
        let home = home("names");
        assert!(valid_name("phone") && valid_name("Anna's laptop"));
        for name in ["", "  ", "two\nlines", "bell\u{7}", &"x".repeat(65)] {
            assert!(!valid_name(name), "{name:?}");
            assert!(add_token(&home, name, Scope::Observe).is_err());
            assert!(add_pairing(&home, Scope::Observe, name, 1).is_err());
        }
        let code = add_pairing(&home, Scope::Observe, "phone", 10).unwrap();
        let pairing = pairing_for(&home, &code);
        assert!(matches!(
            redeem(&home, &pairing, &"x".repeat(5000)),
            Err(Refused::Failed(_))
        ));
        assert!(redeem(&home, &pairing, "phone").is_ok(), "still good");
        fs::remove_dir_all(&home).unwrap();
    }
}
