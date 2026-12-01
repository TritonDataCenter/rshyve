// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The RDP keys a display spec carries: `rdp=`, `rdp-cert=`,
//! `rdp-key=`, `rdp-user=` and `rdp-password-file=`. rshyve's
//! virtio-gpu spec and firehyve's `--display` read the same keys.

use std::path::{Path, PathBuf};

use vmm_core::listen::Listen;

/// How a display serves RDP. Every field is required: the server is not
/// run without TLS or without a password.
pub struct RdpSpec {
    pub addr: Listen,
    pub cert: PathBuf,
    pub key: PathBuf,
    pub username: String,
    pub password: String,
}

impl std::fmt::Debug for RdpSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RdpSpec")
            .field("addr", &self.addr)
            .field("cert", &self.cert)
            .field("key", &self.key)
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .finish()
    }
}

/// The RDP keys seen so far in one spec.
#[derive(Default)]
pub struct RdpKeys {
    addr: Option<Listen>,
    cert: Option<PathBuf>,
    key: Option<PathBuf>,
    user: Option<String>,
    password: Option<String>,
}

impl RdpKeys {
    /// Take `opt` if it is an RDP key, and say whether it was. `driver`
    /// names the spec in an error. The password is read from its file
    /// now, so the secret never travels in argv.
    pub fn take(&mut self, driver: &str, opt: &str) -> anyhow::Result<bool> {
        if let Some(a) = opt.strip_prefix("rdp=") {
            self.addr =
                Some(a.parse::<Listen>().map_err(|why| {
                    anyhow::anyhow!("{driver}: rdp={a}: {why}")
                })?);
        } else if let Some(p) = opt.strip_prefix("rdp-cert=") {
            self.cert = Some(PathBuf::from(p));
        } else if let Some(p) = opt.strip_prefix("rdp-key=") {
            self.key = Some(PathBuf::from(p));
        } else if let Some(u) = opt.strip_prefix("rdp-user=") {
            self.user = Some(u.to_string());
        } else if let Some(p) = opt.strip_prefix("rdp-password-file=") {
            self.password =
                Some(crate::secret::read_private_file(Path::new(p))?);
        } else {
            return Ok(false);
        }
        Ok(true)
    }

    /// Whether any RDP key was given.
    pub fn asked(&self) -> bool {
        self.addr.is_some()
            || self.cert.is_some()
            || self.key.is_some()
            || self.user.is_some()
            || self.password.is_some()
    }

    /// The spec the keys make, `None` when none was given. A partial
    /// set, or an empty user or password, is refused.
    pub fn finish(self, driver: &str) -> anyhow::Result<Option<RdpSpec>> {
        if !self.asked() {
            return Ok(None);
        }
        match (self.addr, self.cert, self.key, self.user, self.password) {
            (
                Some(addr),
                Some(cert),
                Some(key),
                Some(username),
                Some(password),
            ) => {
                // Either empty lets anyone in.
                if username.is_empty() || password.is_empty() {
                    anyhow::bail!(
                        "{driver}: RDP needs a user and a password, and \
                         rdp-user or rdp-password-file is empty"
                    );
                }
                Ok(Some(RdpSpec {
                    addr,
                    cert,
                    key,
                    username,
                    password,
                }))
            }
            (addr, cert, key, user, password) => {
                let missing: Vec<&str> = [
                    ("rdp", addr.is_none()),
                    ("rdp-cert", cert.is_none()),
                    ("rdp-key", key.is_none()),
                    ("rdp-user", user.is_none()),
                    ("rdp-password-file", password.is_none()),
                ]
                .iter()
                .filter(|(_, missing)| *missing)
                .map(|(name, _)| *name)
                .collect();
                anyhow::bail!(
                    "{driver}: RDP needs TLS and a password; missing {}",
                    missing.join(", ")
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A secret file as the brand writes one: mode 0600.
    fn write_private(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, body).expect("write password");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .expect("chmod 0600");
    }

    fn keys(opts: &[&str]) -> anyhow::Result<Option<RdpSpec>> {
        let mut keys = RdpKeys::default();
        for opt in opts {
            assert!(keys.take("d", opt)?, "{opt} not taken");
        }
        keys.finish("d")
    }

    #[test]
    fn no_keys_ask_for_no_server() {
        assert!(keys(&[]).expect("nothing asked").is_none());
        let mut k = RdpKeys::default();
        assert!(!k.take("d", "w=800").expect("not a key"));
        assert!(!k.asked());
    }

    #[test]
    fn a_full_set_is_a_spec() {
        let dir = tempfile::tempdir().expect("temp dir");
        let pw = dir.path().join("rdp.pw");
        write_private(&pw, "s3cret\n");
        let spec = keys(&[
            "rdp=unix:/tmp/vm.rdp",
            "rdp-cert=/c.pem",
            "rdp-key=/k.pem",
            "rdp-user=console",
            &format!("rdp-password-file={}", pw.display()),
        ])
        .expect("complete")
        .expect("asked");
        assert_eq!(spec.addr, Listen::Unix("/tmp/vm.rdp".into()));
        assert_eq!(spec.password, "s3cret");
        assert!(!format!("{spec:?}").contains("s3cret"));
    }

    #[test]
    fn a_partial_set_names_what_is_missing() {
        let error = keys(&["rdp=127.0.0.1:3389", "rdp-cert=/c.pem"])
            .expect_err("partial");
        let message = format!("{error:#}");
        for missing in ["rdp-key", "rdp-user", "rdp-password-file"] {
            assert!(message.contains(missing), "{message}");
        }
    }

    #[test]
    fn an_empty_user_or_password_is_refused() {
        let dir = tempfile::tempdir().expect("temp dir");
        let empty = dir.path().join("empty.pw");
        write_private(&empty, "\n");
        let error = keys(&[
            "rdp=unix:/r",
            "rdp-cert=/c",
            "rdp-key=/k",
            "rdp-user=u",
            &format!("rdp-password-file={}", empty.display()),
        ])
        .expect_err("empty password");
        assert!(format!("{error:#}").contains("empty"));
    }
}
