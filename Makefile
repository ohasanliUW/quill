DATABASE_URL ?= postgres://quill:quill@localhost:5432/quill

.PHONY: up down run run-admin run-sim test test-ledger lint fmt tb-client
up:   ; docker compose up -d --wait postgres tigerbeetle
down: ; docker compose down
run:  tb-client ; cargo run -p quill-server
run-admin: tb-client ; cargo run -p quill-admin
run-sim: ; cargo run -p quill-sim
test: tb-client up ; DATABASE_URL=$(DATABASE_URL) cargo test --workspace
test-ledger: tb-client up ; DATABASE_URL=$(DATABASE_URL) cargo test -p quill-server --test tigerbeetle -- --ignored
lint: tb-client ; cargo fmt --check && cargo clippy --workspace --all-targets -- -D warnings
fmt:  ; cargo fmt
tb-client: ; ./scripts/vendor-tigerbeetle.sh
