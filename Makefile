# Set IDENTITY to sign with a stable certificate, which keeps the
# Accessibility grant across rebuilds. Ad-hoc signatures change every build
# and macOS drops the grant. Unsigned builds run from a terminal use the
# terminal's grant instead.
IDENTITY ?=

.PHONY: build run test

build:
	cargo build --release
ifneq ($(IDENTITY),)
	codesign --force --options runtime --sign "$(IDENTITY)" target/release/nook
endif

run: build
	RUST_LOG=nook=debug ./target/release/nook

test:
	cargo test
