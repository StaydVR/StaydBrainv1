.PHONY: test static benchmark native verify demo

PYTHON ?= $(shell command -v python3.11 2>/dev/null || command -v python3.12 2>/dev/null || command -v python3)
CARGO ?= $(shell command -v cargo 2>/dev/null || printf '%s/.cargo/bin/cargo' "$$HOME")
export PYTHONPATH := src
export PYTHONPYCACHEPREFIX := /tmp/agent-brain-pycache
export CARGO_TARGET_DIR ?= $(CURDIR)/build/rust
NATIVE := $(CARGO_TARGET_DIR)/debug/staydbrain

test:
	$(PYTHON) -m unittest discover -s tests -v

static:
	$(PYTHON) -m compileall -q src tests
	$(PYTHON) scripts/static_check.py
	$(PYTHON) scripts/validate_skills.py

benchmark:
	$(PYTHON) scripts/retrieval_benchmark.py

native:
	$(CARGO) fmt --all --check
	$(CARGO) clippy --locked --workspace --all-targets -- -D warnings
	$(CARGO) test --locked --workspace
	STAYDBRAIN_TEST_PYTHON="$(abspath $(shell command -v "$(PYTHON)"))" $(CARGO) test --locked -p staydbrain-core --test engine -- --ignored
	$(CARGO) build --locked --workspace --examples
	$(CARGO) build --locked --workspace
	$(PYTHON) scripts/rust_differential.py "$(NATIVE)"
	PYTHONPATH=src:tests STAYDBRAIN_TEST_BINARY="$(NATIVE)" $(PYTHON) -m unittest discover -s tests/native -v

verify: static test benchmark native

demo:
	$(PYTHON) scripts/demo.py
