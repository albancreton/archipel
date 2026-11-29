//! Command-line arguments as the programs here take them: `--name VALUE` options and `--name`
//! switches, removed from the list as they are read. `archipeld` reads its own the same way.

use std::{fmt, io, path::PathBuf};

/// An option was the last argument, with no value after it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingValue(pub String);

impl fmt::Display for MissingValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "`{}` needs a value after it", self.0)
    }
}

impl std::error::Error for MissingValue {}

impl From<MissingValue> for io::Error {
    fn from(missing: MissingValue) -> Self {
        Self::new(io::ErrorKind::InvalidInput, missing.to_string())
    }
}

/// Removes `--name VALUE` from the arguments and returns the value.
///
/// # Errors
/// When the option is there without a value. Taking it as absent would run the command with
/// something else than what was asked for.
pub fn value(args: &mut Vec<String>, name: &str) -> Result<Option<String>, MissingValue> {
    let Some(at) = args.iter().position(|arg| arg == name) else {
        return Ok(None);
    };
    if at + 1 >= args.len() {
        return Err(MissingValue(name.to_owned()));
    }
    args.remove(at);
    Ok(Some(args.remove(at)))
}

/// Removes `--name VALUE` from the arguments and returns the value. An option given last,
/// without a value, is removed and read as absent: use [`value`] to refuse that instead.
pub fn option(args: &mut Vec<String>, name: &str) -> Option<String> {
    let at = args.iter().position(|arg| arg == name)?;
    args.remove(at);
    (at < args.len()).then(|| args.remove(at))
}

/// Removes `--name` from the arguments and says whether it was there.
pub fn switch(args: &mut Vec<String>, name: &str) -> bool {
    let before = args.len();
    args.retain(|arg| arg != name);
    args.len() != before
}

/// The daemon's folder: what `--home` said, or else `$ARCHIPEL_HOME`, or else `~/.archipel`.
///
/// # Errors
/// When none of them says where. A folder named `.archipel` in whatever directory the program
/// was started from is nobody's home.
pub fn home(explicit: Option<String>) -> io::Result<PathBuf> {
    let set = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    if let Some(dir) = explicit {
        return Ok(PathBuf::from(dir));
    }
    if let Some(dir) = set("ARCHIPEL_HOME") {
        return Ok(PathBuf::from(dir));
    }
    match set("HOME") {
        Some(home) => Ok(PathBuf::from(home).join(".archipel")),
        None => Err(io::Error::new(
            io::ErrorKind::NotFound,
            "HOME is not set, so there is no ~/.archipel: \
             say where the daemon's folder is with --home DIR or ARCHIPEL_HOME",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(line: &str) -> Vec<String> {
        line.split(' ').map(str::to_owned).collect()
    }

    #[test]
    fn an_option_is_removed_with_its_value_and_one_without_a_value_is_an_error() {
        let mut args = words("--home /h sessions --logged");
        assert_eq!(value(&mut args, "--home"), Ok(Some("/h".to_owned())));
        assert_eq!(value(&mut args, "--ws"), Ok(None));
        assert!(switch(&mut args, "--logged"));
        assert!(!switch(&mut args, "--logged"));
        assert_eq!(args, words("sessions"));

        let mut args = words("sessions --ws");
        assert_eq!(
            value(&mut args, "--ws"),
            Err(MissingValue("--ws".to_owned()))
        );
        assert_eq!(args, words("sessions --ws"), "left as it was");
        assert_eq!(option(&mut args, "--ws"), None, "the lenient reading");
    }
}
