CARGO ?= cargo
BUILD := ../build/vmu-transfer
CARGO_TARGET := $(BUILD)/cargo

.PHONY: all disc receiver toolchain client push push-batch check

all: disc client

disc: receiver
	+@bash ./disc.sh "$(MAKE)"

receiver: toolchain
	+@bash ./build.sh "$(MAKE)" all

toolchain:
	+@bash ./build.sh "$(MAKE)" toolchain

client:
	"$(CARGO)" build --manifest-path client/Cargo.toml --target-dir "$(CARGO_TARGET)" --locked --offline --release
	cp "$(CARGO_TARGET)/release/vmu-push" "$(BUILD)/vmu-push"

push-batch: export REPLACE ?= 1
export HOST SLOT VMS NAME PORT REPLACE VMU_BATCH_INPUTS

push push-batch: client
	@set --; \
	case "$$REPLACE" in \
		1) set -- "$$@" --replace ;; \
		''|0) ;; \
		*) echo 'Set REPLACE=1 to replace the installed game.' >&2; exit 2 ;; \
	esac; \
	if [ -n "$$PORT" ]; then set -- "$$@" --port "$$PORT"; fi; \
	if [ -n "$$HOST" ]; then set -- "$$@" --host "$$HOST"; fi; \
	if [ "$@" = push-batch ]; then \
		newline=$$(printf '\n_'); IFS=$${newline%_}; set -f; \
		exec "$(BUILD)/vmu-push" "$$@" --batch -- $$VMU_BATCH_INPUTS; \
	fi; \
	if [ -z "$$VMS" ]; then \
		echo 'Usage: make push VMS=game.vms [SLOT=A1] [HOST=192.168.1.42]' >&2; \
		exit 2; \
	fi; \
	if [ -n "$$NAME" ]; then set -- "$$@" --name "$$NAME"; fi; \
	case "$$VMS" in \
		/*) image="$$VMS" ;; \
		*) image="$${VMU_PUSH_FROM:-.}/$$VMS" ;; \
	esac; \
	set -- "$$@" --; \
	if [ -n "$$SLOT" ]; then set -- "$$@" "$$SLOT"; fi; \
	exec "$(BUILD)/vmu-push" "$$@" "$$image"

check:
	"$(CARGO)" test --manifest-path client/Cargo.toml --target-dir "$(CARGO_TARGET)" --locked --offline
