# iame — convenience wrapper around cargo.
#
#   make                      build (release, with call support)
#   make FEATURES=            build without voice/video calls (no GStreamer needed)
#   make check                run the tests
#   sudo make install         install to /usr/local
#   make install PREFIX=$HOME/.local
#   make dist                 create a source tarball with vendored crates

PREFIX   ?= /usr/local
BINDIR   ?= $(PREFIX)/bin
MANDIR   ?= $(PREFIX)/share/man
DOCDIR   ?= $(PREFIX)/share/doc/iame
DESTDIR  ?=
CARGO    ?= cargo
FEATURES ?= calls

VERSION  := $(shell sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)

ifeq ($(strip $(FEATURES)),)
FEATURE_FLAGS := --no-default-features
else
FEATURE_FLAGS := --no-default-features --features "$(FEATURES)"
endif

.PHONY: all build check install uninstall clean dist man

all: build

build:
	$(CARGO) build --release --locked $(FEATURE_FLAGS)

check:
	$(CARGO) test --release --locked $(FEATURE_FLAGS)

install:
	install -Dm755 target/release/iame        "$(DESTDIR)$(BINDIR)/iame"
	install -Dm644 doc/iame.1                 "$(DESTDIR)$(MANDIR)/man1/iame.1"
	install -Dm644 README.md                  "$(DESTDIR)$(DOCDIR)/README.md"
	install -Dm644 doc/config.toml            "$(DESTDIR)$(DOCDIR)/config.toml.example"

uninstall:
	rm -f "$(DESTDIR)$(BINDIR)/iame" "$(DESTDIR)$(MANDIR)/man1/iame.1"
	rm -rf "$(DESTDIR)$(DOCDIR)"

# regenerate the example config from the built-in defaults
doc/config.toml: src/config.rs
	$(CARGO) run --release --locked $(FEATURE_FLAGS) -- --print-config > $@

man:
	man -l doc/iame.1

clean:
	$(CARGO) clean

# Source tarball including all crates, for offline/distribution builds.
dist:
	rm -rf vendor iame-$(VERSION)
	$(CARGO) vendor --locked vendor > /dev/null
	git archive --format=tar --prefix=iame-$(VERSION)/ HEAD | tar -x
	mv vendor iame-$(VERSION)/vendor
	mkdir -p iame-$(VERSION)/.cargo
	printf '[source.crates-io]\nreplace-with = "vendored-sources"\n\n[source.vendored-sources]\ndirectory = "vendor"\n' \
		> iame-$(VERSION)/.cargo/config.toml
	tar -cJf iame-$(VERSION)-vendored.tar.xz iame-$(VERSION)
	rm -rf iame-$(VERSION)
	@echo "created iame-$(VERSION)-vendored.tar.xz"
