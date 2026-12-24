.PHONY: build
build:
	cargo build

.PHONY: run
run:
	cargo run -- server start-server

.PHONY: fmt-check
fmt-check:
	cargo fmt --check

.PHONY: test
test:
	cargo test --all-features

.PHONY: check
check:
	cargo fmt --check
	cargo clippy --all-targets --all-features -- -D warnings
	cargo test --all-features

.PHONY: fmt
fmt:
	nix fmt

.PHONY: clean
clean:
	cargo clean

.PHONY: proofs
proofs:
	cd proofs && lake build --wfail
	cd proofs && lake env lean --run Vectors.lean | diff vectors.json -

.PHONY: proof-vectors
proof-vectors:
	cd proofs && lake env lean --run Vectors.lean > vectors.json.tmp
	mv proofs/vectors.json.tmp proofs/vectors.json
