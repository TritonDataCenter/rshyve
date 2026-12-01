// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! `@<path>`: more argv words from a file.
//!
//! The zone brand builds firehyve's argv from one zonecfg attribute,
//! and zonecfg caps that attribute near 250 bytes. A sandbox desktop
//! needs more words than fit, so the node writes them to a file in the
//! zone root before the first boot and the attribute names only
//! `@/that/file`.
//!
//! The zone root is shared with a VMM that may later be compromised
//! (it runs as an unprivileged uid after the privilege drop). The file
//! must be one that only root could have written: a regular file, not
//! a link, owned by root and not writable by group or other, in a
//! directory with the same properties. It is read before the drop.

use std::ffi::OsString;
use std::fs::{File, Metadata};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path};

/// Largest argument file. A desktop line is about 150 bytes.
pub(crate) const MAX_BYTES: u64 = 4096;

/// Most words one file may add.
const MAX_WORDS: usize = 64;

/// Longest path quoted back in an error.
const MAX_QUOTED: usize = 64;

/// Replace the one `@<path>` word in `args` with the words of that
/// file. `owner` is the uid the file and its directory must have; it
/// is root outside of tests.
pub(crate) fn expand(
    args: Vec<OsString>,
    owner: u32,
) -> Result<Vec<OsString>, String> {
    let mut out = Vec::with_capacity(args.len());
    let mut expanded = false;
    // argv[0] is the program, never an argument file.
    for (i, arg) in args.into_iter().enumerate() {
        let Some(path) = arg_file(&arg).filter(|_| i > 0) else {
            out.push(arg);
            continue;
        };
        if expanded {
            return Err("at most one @file argument is accepted".to_string());
        }
        expanded = true;
        out.extend(read_words(Path::new(path), owner)?);
    }
    Ok(out)
}

/// The path of an `@<path>` word.
fn arg_file(arg: &OsString) -> Option<&str> {
    arg.to_str().and_then(|s| s.strip_prefix('@'))
}

fn quoted(path: &Path) -> String {
    let s = path.to_string_lossy();
    let s: String = s
        .chars()
        .take(MAX_QUOTED)
        .map(|c| if c.is_control() { '?' } else { c })
        .collect();
    format!("'{s}'")
}

fn read_words(path: &Path, owner: u32) -> Result<Vec<OsString>, String> {
    let at = quoted(path);
    if !path.is_absolute()
        || path
            .components()
            .any(|c| !matches!(c, Component::RootDir | Component::Normal(_)))
    {
        return Err(format!("@file {at} is not a plain absolute path"));
    }
    let dir = path
        .parent()
        .ok_or_else(|| format!("@file {at} names no file"))?;
    let dir_meta = std::fs::symlink_metadata(dir)
        .map_err(|e| format!("@file {at}: directory: {}", e.kind()))?;
    if !dir_meta.is_dir() {
        return Err(format!("@file {at}: its directory is not a directory"));
    }
    trusted(&dir_meta, owner)
        .map_err(|why| format!("@file {at}: its directory {why}"))?;

    let mut file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| format!("@file {at}: {}", e.kind()))?;
    // Checked on the open file, so a swap after the open changes nothing.
    let meta = file
        .metadata()
        .map_err(|e| format!("@file {at}: {}", e.kind()))?;
    if !meta.file_type().is_file() {
        return Err(format!("@file {at} is not a regular file"));
    }
    trusted(&meta, owner).map_err(|why| format!("@file {at} {why}"))?;
    if meta.len() > MAX_BYTES {
        return Err(format!("@file {at} is above {MAX_BYTES} bytes"));
    }

    let mut bytes = Vec::new();
    // One byte past the cap, so a file that grew after the stat is seen.
    file.by_ref()
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("@file {at}: {}", e.kind()))?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(format!("@file {at} is above {MAX_BYTES} bytes"));
    }
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| format!("@file {at} is not UTF-8"))?;
    let words: Vec<&str> = text.split_ascii_whitespace().collect();
    if words.len() > MAX_WORDS {
        return Err(format!("@file {at} holds more than {MAX_WORDS} words"));
    }
    if words.iter().any(|w| w.starts_with('@')) {
        return Err(format!("@file {at} names another @file"));
    }
    if words.iter().any(|w| w.chars().any(char::is_control)) {
        return Err(format!("@file {at} holds a control character"));
    }
    Ok(words.into_iter().map(OsString::from).collect())
}

/// Refuse what a non-root writer could have made.
fn trusted(meta: &Metadata, owner: u32) -> Result<(), &'static str> {
    if meta.uid() != owner {
        return Err("is not owned by root");
    }
    if meta.mode() & 0o022 != 0 {
        return Err("is writable by group or other");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn me() -> u32 {
        // SAFETY: geteuid takes no argument and cannot fail.
        unsafe { libc::geteuid() }
    }

    fn dir() -> tempfile::TempDir {
        let d = tempfile::tempdir().expect("tempdir");
        std::fs::set_permissions(
            d.path(),
            std::fs::Permissions::from_mode(0o700),
        )
        .expect("chmod");
        d
    }

    fn write(dir: &Path, name: &str, body: &str, mode: u32) -> String {
        let p = dir.join(name);
        std::fs::write(&p, body).expect("write");
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode))
            .expect("chmod");
        p.to_str().expect("utf8").to_string()
    }

    fn args(words: &[&str]) -> Vec<OsString> {
        words.iter().map(OsString::from).collect()
    }

    const LINE: &str = "--display 1280x800,rdp=unix:/rdp/rdp.sock,\
rdp-cert=/rdp/cert.pem,rdp-key=/rdp/key.pem,rdp-user=sandbox,\
rdp-password-file=/rdp/password\n";

    #[test]
    fn the_file_words_replace_the_word_in_place() {
        let d = dir();
        let p = write(d.path(), "args", LINE, 0o600);
        let at = format!("@{p}");
        let got = expand(args(&["firehyve", "-S", &at, "vm"]), me())
            .expect("expands");
        assert_eq!(got.len(), 5);
        assert_eq!(got[2], "--display");
        assert!(got[3].to_str().unwrap().starts_with("1280x800,rdp=unix:"));
        assert_eq!(got[4], "vm");
    }

    #[test]
    fn argv_without_an_at_word_is_unchanged() {
        let a = args(&["@firehyve", "-c", "2", "vm"]);
        assert_eq!(expand(a.clone(), me()).expect("same"), a);
    }

    #[test]
    fn a_wrong_owner_is_refused() {
        let d = dir();
        let p = write(d.path(), "args", LINE, 0o600);
        let err = expand(args(&["f", &format!("@{p}")]), me() + 1)
            .expect_err("owner");
        assert!(err.contains("not owned by root"), "{err}");
    }

    #[test]
    fn a_group_writable_file_or_dir_is_refused() {
        let d = dir();
        let p = write(d.path(), "args", LINE, 0o620);
        assert!(expand(args(&["f", &format!("@{p}")]), me()).is_err());
        let p = write(d.path(), "args2", LINE, 0o600);
        std::fs::set_permissions(
            d.path(),
            std::fs::Permissions::from_mode(0o777),
        )
        .unwrap();
        let err = expand(args(&["f", &format!("@{p}")]), me()).unwrap_err();
        assert!(err.contains("directory"), "{err}");
    }

    #[test]
    fn a_symlink_is_refused() {
        let d = dir();
        let p = write(d.path(), "args", LINE, 0o600);
        let link = d.path().join("link");
        std::os::unix::fs::symlink(&p, &link).unwrap();
        let at = format!("@{}", link.display());
        assert!(expand(args(&["f", &at]), me()).is_err());
    }

    #[test]
    fn a_non_regular_file_is_refused() {
        let d = dir();
        let sub = d.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o700))
            .unwrap();
        let at = format!("@{}", sub.display());
        assert!(expand(args(&["f", &at]), me()).is_err());
    }

    #[test]
    fn size_utf8_nesting_and_count_are_bounded() {
        let d = dir();
        let big = "a ".repeat(MAX_BYTES as usize);
        let p = write(d.path(), "big", &big, 0o600);
        assert!(expand(args(&["f", &format!("@{p}")]), me()).is_err());
        let p = write(d.path(), "nest", "--x @/etc/passwd", 0o600);
        let err = expand(args(&["f", &format!("@{p}")]), me()).unwrap_err();
        assert!(!err.contains("passwd"), "{err}");
        let many = "a ".repeat(MAX_WORDS + 1);
        let p = write(d.path(), "many", &many, 0o600);
        assert!(expand(args(&["f", &format!("@{p}")]), me()).is_err());
        let bin = d.path().join("bin");
        std::fs::write(&bin, [0xff_u8, 0xfe]).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o600))
            .unwrap();
        let at = format!("@{}", bin.display());
        assert!(expand(args(&["f", &at]), me()).is_err());
    }

    #[test]
    fn two_at_words_and_relative_paths_are_refused() {
        let d = dir();
        let p = write(d.path(), "args", "-S", 0o600);
        let at = format!("@{p}");
        assert!(expand(args(&["f", &at, &at]), me()).is_err());
        assert!(expand(args(&["f", "@rdp/args"]), me()).is_err());
        let dotted = format!("@{}/../args", d.path().display());
        assert!(expand(args(&["f", &dotted]), me()).is_err());
    }

    #[test]
    fn an_error_does_not_echo_the_file() {
        let d = dir();
        let p = write(d.path(), "args", "secret\u{1}word", 0o600);
        let err = expand(args(&["f", &format!("@{p}")]), me()).unwrap_err();
        assert!(!err.contains("secret"), "{err}");
    }
}
