# Contributing

This is a hypervisor. A guest is hostile by assumption, the release
profile is `panic = "abort"`, and any panic reachable from guest input is
a denial of service. Read [SECURITY.md](SECURITY.md) before the first
patch, and [docs/architecture.md](docs/architecture.md) to find your way
around.

## Build and test

Clone with the libtpms submodule:

```bash
git clone --recurse-submodules https://github.com/TritonDataCenter/rshyve
# already cloned:  git submodule update --init third_party/libtpms
```

```bash
cargo build --workspace --locked --release   # on an illumos host
cargo test --workspace --locked --no-fail-fast
```

Pass `--no-fail-fast`. Without it the run stops at the first crate that
fails and the partial output still reads like a completed pass.

Prerequisites: a Rust toolchain at or above the `rust-version` in the
root `Cargo.toml`, autoconf, automake, libtool, pkg-config, gmake, gcc
and OpenSSL development files. A macOS or Linux host needs the same set
with `make` in place of `gmake`. DTrace is not needed to build.

### The version stamp

`rshyve` and `firehyve` take their release number from
`[workspace.package] version` in the root `Cargo.toml`. A release is the
commit tagged `v<version>`.

`--version` also reports the source of the build, and
`--version --json` prints the same fields for the node agent:

```
rshyve 0.9.0 (20261121T143916Z-gfc4461de)
  commit     fc4461de77c81e42e70aa5a1a44ab237d44f7825
  committed  20261121T143916Z
  migration  vmm-migrate-ron/14, vmm-migrate-ron/13, ...
  kernel     built for VMM interface 18, viona interface 6
```

The stamp in parentheses is the commit time in UTC and the commit, with
`-dirty` for a changed tree. The time is the commit's and not the
build's, so one commit gives one stamp. It stays the last word of the
first line: the sandbox bundle tools read it from there.

The `kernel` line names illumos interfaces. A FreeBSD build of
`firehyve` prints no such line, and the two `kernel` fields of the
JSON are null.

The build driver supplies two variables. No build script runs git: the
illumos build host holds no clone, and a binary that named a commit
resolving in no clone is the defect this replaces.

| Variable | Value |
|---|---|
| `TRITON_BUILD_REV` | The commit name in lower case, full or abbreviated to 7 digits or more, with `-dirty` for a changed tree. |
| `TRITON_BUILD_TIME` | The commit time as `YYYYMMDDTHHMMSSZ`. |

`tools/build-stamp.sh` prints both for the tree it is in, with the full
commit name, and unsets one it has no value for.
`tools/remote-build.sh` sends the same values to the build host. For a
build by hand, run it before each build, because the values are those
of the tree at that moment:

```bash
eval "$(tools/build-stamp.sh)"
cargo build --locked --release -p firehyve
```

A build with neither variable reports `unstamped`. A variable set to
anything but its form fails the build. CI proves that a stamped build
names its commit, that a build stamped by `tools/build-stamp.sh` does,
that a build from a changed tree keeps the `-dirty` marker, that an
unstamped build says so and that an invalid value stops the build. CI cannot refuse an unstamped build, so every path that
builds a binary for a platform image has to set the variables.

## What runs where

The binaries run a VM only on illumos: `bhyve-api` binds the illumos
ioctls and `viona-api` needs libdladm. The workspace compiles and its
unit tests run on Linux and macOS too, so most work can be done there.

`vmm-tpm-sys` runs a real autotools build of the vendored libtpms on
every host. Do not replace it with a stub build script. A stub hides the
OpenSSL link path, and that path once gave a binary that no platform
image could load ([docs/platform.md](docs/platform.md#openssl-and-the-vtpm)).

CI runs on Linux and cannot boot a guest. It checks formatting, clippy
on every workspace member, the tests in debug and release (the binaries
and the vTPM crates included), an illumos-target type-check of every
crate that can cross-compile, and the repository gates below. It does
not prove that the VMM boots anything.

Two things only a real host proves. Both found guest-visible bugs that a
green test run missed:

- The illumos build host runs `cargo clippy --workspace --all-targets --
  -D warnings` and the full test suite. `rshyve`'s
  `cfg(target_os = "illumos")` bodies are linted there and nowhere else,
  because its C dependencies cannot cross-compile on the CI runner.
- A live guest. [docs/testing.md](docs/testing.md) tells how to boot a
  test VM with each binary and how to run the virtio-fs, hotplug and
  boot-profiling harnesses.

Do not run a harness script on a node that you do not control. The
scripts run as root in the global zone.

## Repository gates

Each one runs in CI and each has a self-test that watches it fail, because
a gate nobody has seen fail is not known to work.

| Gate | What it holds |
|---|---|
| `tools/public-surface.sh` | No private infrastructure detail, workstation path, personal identifier or oversized binary in the tree, and none in the commit messages of the pushed range. Site-specific literals belong in an untracked `.public-surface.local`, never in a tracked file. |
| `tools/check-safety-comments.py` | Every new `unsafe` block carries a `// SAFETY:` comment above it. `tools/safety-budget.txt` records the per-crate count of blocks that do not yet, and it may only go down. Lower it with `--write`. |
| `tools/check-ci-crates.sh` | Every workspace member is named by a clippy job, and every portable crate by the test, MSRV and cross-check jobs. A new crate fails this until a job names it. |
| `tools/check-boundary-bans.sh` | `firehyve` has no dependency path to the parity-only crates. |
| `tools/check-test-parity.py` | illumos and CI compile the same set of tests, apart from the gated ones recorded with a reason. |
| `cargo deny` | Advisories, licenses, sources and duplicate versions, against `deny.toml` and `deny-firehyve.toml`. |

## Code

- Comments explain WHY. A comment that restates the code, argues with
  itself, or narrates a past review is worse than no comment.
- Every value a guest controls is arithmetic on untrusted input: use
  `checked_add`/`checked_mul`, and no indexing that a guest can push out
  of range.
- All guest memory access goes through `PhysMap::lookup()` and
  `SubMapping`, which are volatile and alignment-checked.
- `slog` for logging. No `eprintln!` in a production path.
- No `let _ =` on a path that changes state.
- New `unsafe` needs a `// SAFETY:` comment saying what makes it sound.
- Files stay under about 1000 lines. Split rather than grow.
- `cargo fmt` before committing; `rustfmt.toml` sets 80 columns.

## Tests

A behavioural change gets a test that fails before it and passes after.
Drive a guest-facing path through `PhysMap::new_anon` and the real
register or queue entry points, the way the existing device tests do. Do
not assert on source text.

A packaging build runs the tests too, with `--release` and a `TMPDIR` of
its own. A test that binds a Unix socket makes its directory with
`tempfile::tempdir_in(vmm_devices_testsupport::socket_root())`, because a
socket path holds about 100 bytes. A test that looks for a `debug!` record
allows for a release build, where slog leaves those out.

## Commits and pull requests

One commit per logical change. Imperative subject, 60 characters or less,
no trailing period. A body of one to three lines saying WHY, not WHAT.
Reference a finding id (`OSF-n`) when a commit closes or narrows one.

A pull request should say what a reviewer cannot see from the diff: the
trigger a fix removes, what was measured, and what is still unproven.
