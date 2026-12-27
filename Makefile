#
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#

#
# Copyright 2026 Edgecast Cloud LLC.
#

#
# This Makefile is only used when rshyve is pulled into a full build
# of smartos-live in its projects/local/rshyve directory. Ordinary
# development uses cargo directly and does not need it.
#
# The include paths below reach the top-level smartos-live deps/eng, so
# this file only works from projects/local/rshyve.
#

# `rust-fetch` installs this toolchain into $(RUST_TOOLCHAIN_DIR).
RUST_TOOLCHAIN=1.97.1
RUST_TOOLCHAIN_DIR=$(CURDIR)/rust
RUST_USE_BOOTSTRAP=false

TAR=tar
GIT=git
INSTALL=/usr/sbin/install
RMTREE=rm -rf

# Downloaded rustup does not find the platform CA bundle on its own.
export SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt

include ../../../deps/eng/tools/mk/Makefile.defs
include ../../../deps/eng/tools/mk/Makefile.rust.defs
include ../../../deps/eng/tools/mk/Makefile.rust.targ

# Without this the rustup proxies look in the builder's home directory.
export RUSTUP_HOME

# The includes above define targets of their own.
.DEFAULT_GOAL = all

.PHONY: all world test update install manifest

BRAND_SRC=bin/rshyve-brand/brand
BRAND_DIR=$(DESTDIR)/usr/lib/brand/rshyve

# Only the two VMM binaries and the zone brand are platform content. fhrun and
# vmm-migrate-agent are development and lab tooling, and fhrun-init is a
# Linux musl binary in an excluded workspace, so none of them build here.
# `--version` reports the commit, so every cargo run that can relink a
# binary has to carry it.
STAMP_ENV=eval "$$(tools/build-stamp.sh)"

all: rust-fetch
	$(GIT) submodule update --init third_party/libtpms
	($(STAMP_ENV) && \
	    $(CARGO) build --locked --release -p rshyve -p firehyve -p rshyve-brand)

world: all

test: all
	($(STAMP_ENV) && \
	    $(CARGO) test --locked --release -p rshyve -p firehyve -p rshyve-brand)

update:
	$(GIT) pull --rebase

manifest:
	cp manifest $(DESTDIR)/$(DESTNAME)

# The top-level build invokes `manifest` separately with DESTNAME set,
# so depending on it here would only drop a stray copy in the proto area.
install: world
	@for b in rshyve firehyve; do \
	    target/release/$$b --version | head -n 1 | \
	    grep -E ' \([0-9]{8}T[0-9]{6}Z-g[0-9a-f]+(-dirty)?\)$$' \
	    >/dev/null || { echo "$$b does not name its commit:" \
	    "$$(target/release/$$b --version | head -n 1)" >&2; \
	    exit 1; }; \
	done
	@mkdir -p $(DESTDIR)/usr/sbin
	@cp target/release/rshyve $(DESTDIR)/usr/sbin/.
	@cp target/release/firehyve $(DESTDIR)/usr/sbin/.
	@mkdir -p $(BRAND_DIR) $(DESTDIR)/etc/zones
	@cp target/release/rshyve-brand $(BRAND_DIR)/.
	@rm -f $(BRAND_DIR)/init
	@ln -s rshyve-brand $(BRAND_DIR)/init
	@cp $(BRAND_SRC)/config.xml $(BRAND_SRC)/platform.xml $(BRAND_DIR)/.
	@cp $(BRAND_SRC)/SYSrshyve.xml $(DESTDIR)/etc/zones/.

clean::
	$(RMTREE) target
