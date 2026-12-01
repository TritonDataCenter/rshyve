// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

// The source revision that a VMM binary reports as its version.
//
// The revision comes from the environment, never from git: the illumos
// build host holds no clone, and a git there answers for the repository
// the build directory sits under, or fails.
//
// `bin/firehyve/build.rs` and `bin/rshyve/build.rs` `include!` this
// file, so plain `//` comments only: an inner doc comment is an error
// at the point of an `include!`. lib.rs compiles it again under
// `cfg(test)` so the rules below are tested.

const BUILD_REV_ENV: &str = "TRITON_BUILD_REV";

/// When the commit was made, as `YYYYMMDDTHHMMSSZ`.
const BUILD_TIME_ENV: &str = "TRITON_BUILD_TIME";

const DIRTY_SUFFIX: &str = "-dirty";

/// git abbreviates to 7 digits and lengthens the name when 7 is
/// ambiguous. 40 is a full SHA-1 name.
const MIN_REV_LEN: usize = 7;
const MAX_REV_LEN: usize = 40;

/// Is `value` an object name, without the dirty marker?
///
/// The value is printed into a `cargo:rustc-env` directive, and cargo
/// reads those one line at a time, so a value holding a newline could
/// add directives of its own to every build that trusts the variable.
/// Lower case only, as git prints it and as `tools/build-rev.sh` rules.
fn is_object_name(value: &str) -> bool {
    (MIN_REV_LEN..=MAX_REV_LEN).contains(&value.len())
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Is `value` a UTC time in the form platform image stamps use?
fn is_timestamp(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 16
        && bytes.iter().enumerate().all(|(i, b)| match i {
            8 => *b == b'T',
            15 => *b == b'Z',
            _ => b.is_ascii_digit(),
        })
}

/// The variables the binary is compiled with, from what `get` holds.
///
/// A variable that is absent or empty leaves its field unknown, and a
/// build with no revision is unstamped. One that is set to anything
/// else than its form is an error: dropping it would ship an unstamped
/// binary from a build that was told its commit.
fn build_env(
    get: impl Fn(&str) -> Result<Option<String>, String>,
) -> Result<[(&'static str, String); 3], String> {
    let rev = get(BUILD_REV_ENV)?.unwrap_or_default();
    let time = get(BUILD_TIME_ENV)?.unwrap_or_default();
    let (commit, dirty) = match rev.strip_suffix(DIRTY_SUFFIX) {
        Some(commit) => (commit, true),
        None => (rev.as_str(), false),
    };
    if !rev.is_empty() && !is_object_name(commit) {
        return Err(format!(
            "{BUILD_REV_ENV} is not a commit name, with or without \
             {DIRTY_SUFFIX}"
        ));
    }
    if !time.is_empty() && !is_timestamp(&time) {
        return Err(format!("{BUILD_TIME_ENV} is not YYYYMMDDTHHMMSSZ"));
    }
    if rev.is_empty() && !time.is_empty() {
        return Err(format!("{BUILD_TIME_ENV} is set without {BUILD_REV_ENV}"));
    }
    let dirty = if dirty { "1" } else { "" };
    Ok([
        ("VMM_GIT_COMMIT", commit.to_owned()),
        ("VMM_BUILD_DIRTY", dirty.to_owned()),
        ("VMM_BUILD_TIME", time),
    ])
}

/// A variable of the build's environment. `std::env::var(..).ok()`
/// would read one that is not UTF-8 as unset and build unstamped.
#[cfg_attr(test, allow(dead_code))]
fn read_env(name: &str) -> Result<Option<String>, String> {
    match std::env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            Err(format!("{name} is not UTF-8"))
        }
    }
}

/// Print the cargo directives that compile the build stamp in, or fail
/// the build.
// Only the build scripts call this; the library compiles this file for
// its tests alone.
#[cfg_attr(test, allow(dead_code))]
fn emit_build_info() {
    // Cargo re-runs a build script only for the inputs it is told
    // about. Without these lines a stamped build after an unstamped one
    // keeps the stale value.
    for name in [BUILD_REV_ENV, BUILD_TIME_ENV] {
        println!("cargo:rerun-if-env-changed={name}");
    }
    match build_env(read_env) {
        Ok(env) => {
            for (name, value) in env {
                println!("cargo:rustc-env={name}={value}");
            }
        }
        Err(e) => {
            eprintln!("build stamp: {e}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{build_env, is_object_name, is_timestamp};

    const COMMIT: &str = "fc4461de0123456789abcdef0123456789abcdef";

    fn env_of(
        pairs: &'static [(&'static str, &'static str)],
    ) -> impl Fn(&str) -> Result<Option<String>, String> {
        move |name| {
            Ok(pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_owned()))
        }
    }

    fn values(
        pairs: &'static [(&'static str, &'static str)],
    ) -> Result<[String; 3], String> {
        build_env(env_of(pairs)).map(|env| env.map(|(_, value)| value))
    }

    #[test]
    fn a_stamped_build_carries_its_commit_and_time() {
        let got = values(&[
            ("TRITON_BUILD_REV", COMMIT),
            ("TRITON_BUILD_TIME", "20261121T143916Z"),
        ]);
        assert_eq!(
            got,
            Ok([
                COMMIT.to_owned(),
                String::new(),
                "20261121T143916Z".to_owned()
            ])
        );
    }

    #[test]
    fn the_dirty_marker_becomes_a_flag() {
        let got = values(&[("TRITON_BUILD_REV", "3a40bd9-dirty")]);
        assert_eq!(
            got,
            Ok(["3a40bd9".to_owned(), "1".to_owned(), String::new()])
        );
    }

    #[test]
    fn nothing_set_is_an_unstamped_build() {
        assert_eq!(
            values(&[]),
            Ok([String::new(), String::new(), String::new()])
        );
        let empty =
            values(&[("TRITON_BUILD_REV", ""), ("TRITON_BUILD_TIME", "")]);
        assert_eq!(empty, values(&[]));
    }

    #[test]
    fn a_variable_that_cannot_be_read_fails_the_build() {
        let got = build_env(|name| Err(format!("{name} is not UTF-8")));
        assert_eq!(got, Err("TRITON_BUILD_REV is not UTF-8".to_owned()));
    }

    #[test]
    fn a_value_that_does_not_name_a_commit_fails_the_build() {
        for bad in [
            "main",
            "HEAD",
            "3a40bd",              // one digit short
            "3a40bd9g",            // not hex
            "3a40bd9-dirty-dirty", // one suffix only
            "3a40bd9 x",
            " ",
            "3a40bd9 ",
            "3A40BD9", // git prints lower case
            "3a40bd9-clean",
            "-dirty",
            "ccccccccccccccccccccccccccccccccccccccccc", // 41 digits
        ] {
            let got = build_env(move |name| {
                Ok((name == "TRITON_BUILD_REV").then(|| bad.to_owned()))
            });
            assert!(got.is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn a_value_that_could_add_a_cargo_directive_fails_the_build() {
        for bad in [
            "3a40bd9\ncargo:rustc-link-arg=-zexecstack",
            "3a40bd9\rcargo:rustc-env=PATH=/tmp",
            "3a40bd9\u{0}",
        ] {
            let got = build_env(move |name| {
                Ok((name == "TRITON_BUILD_REV").then(|| bad.to_owned()))
            });
            assert!(got.is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn a_time_that_is_not_a_stamp_fails_the_build() {
        assert!(is_timestamp("20261121T143916Z"));
        for bad in [
            "2026-11-21T14:39:16Z",
            "20261121T143916",
            "20261121t143916Z",
            "20261121T14391xZ",
            "20261121T143916Z ",
            "20261121T143916Z\ncargo:rustc-env=PATH=/tmp",
        ] {
            assert!(!is_timestamp(bad), "accepted {bad:?}");
            let got = build_env(move |name| {
                Ok(Some(match name {
                    "TRITON_BUILD_REV" => COMMIT.to_owned(),
                    _ => bad.to_owned(),
                }))
            });
            assert!(got.is_err(), "built with the time {bad:?}");
        }
    }

    #[test]
    fn a_time_without_a_commit_fails_the_build() {
        assert!(values(&[("TRITON_BUILD_TIME", "20261121T143916Z")]).is_err());
    }

    #[test]
    fn accepts_an_abbreviated_or_full_object_name() {
        assert!(is_object_name("3a40bd9"));
        assert!(is_object_name("3a40bd9f"));
        assert!(is_object_name(COMMIT));
    }
}
