//! Files that hold a secret, such as a token.

use std::{
    ffi::OsString,
    fs,
    io::{self, Write as _},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

/// Writes a file that only its owner can read, replacing what was there in one step.
///
/// The content goes to a new file beside `path`, made owner-only from the start, which then
/// takes the name. So the file is never readable by others, and never empty or half written:
/// whoever reads it finds the old content or the new, even when the disk fills up midway.
///
/// # Errors
/// When the file cannot be written. What was at `path` is then still there.
pub fn write(path: &Path, contents: &[u8]) -> io::Result<()> {
    let mut random = [0u8; 8];
    getrandom::fill(&mut random).map_err(io::Error::other)?;
    let mut name = OsString::from(".");
    name.push(path.file_name().unwrap_or_default());
    name.push(".");
    name.push(
        random
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>(),
    );
    let temporary = path.with_file_name(name);
    let written = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)
        .and_then(|mut file| {
            file.write_all(contents)?;
            file.sync_all()
        })
        .and_then(|()| fs::rename(&temporary, path));
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn the_file_is_owner_only_whatever_was_there_and_nothing_else_is_left() {
        let dir = std::env::temp_dir().join(format!("archipel-private-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("token");
        fs::write(&path, "old").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

        write(&path, b"new").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "no temporary file");

        // A write that fails leaves what was there.
        assert!(write(&dir.join("missing/token"), b"x").is_err());
        fs::create_dir(dir.join("taken")).unwrap();
        fs::write(dir.join("taken/inside"), "").unwrap();
        assert!(write(&dir.join("taken"), b"x").is_err());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2, "no temporary file");
        fs::remove_dir_all(&dir).unwrap();
    }
}
