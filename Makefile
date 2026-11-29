CARGO ?= cargo
BUILD := build
CARGO_TARGET := $(BUILD)/cargo

.PHONY: all disc receiver toolchain client push check

all: disc client

disc: receiver
	+@bash ./disc.sh "$(MAKE)"

receiver: toolchain
	+@bash ./build.sh "$(MAKE)" all

toolchain:
	+@bash ./build.sh "$(MAKE)" toolchain

client:
	"$(CARGO)" build --manifest-path client/Cargo.toml --target-dir "$(CARGO_TARGET)" --locked --offline --release
	cp "$(CARGO_TARGET)/release/vmu-bridge" "$(BUILD)/vmu-bridge"

export HOST SLOT VMS NAME PORT REPLACE

push: client
	@set --; \
	case "$$REPLACE" in \
		1) set -- "$$@" --replace ;; \
		''|0) ;; \
		*) echo 'Set REPLACE=1 to replace the installed game.' >&2; exit 2 ;; \
	esac; \
	if [ -n "$$PORT" ]; then set -- "$$@" --port "$$PORT"; fi; \
	if [ -n "$$HOST" ]; then set -- "$$@" --host "$$HOST"; fi; \
	if [ -z "$$VMS" ]; then \
		echo 'Usage: make push VMS=game.vms [SLOT=A1] [HOST=192.168.1.42]' >&2; \
		exit 2; \
	fi; \
	if [ -n "$$NAME" ]; then set -- "$$@" --name "$$NAME"; fi; \
	set -- "$$@" --; \
	if [ -n "$$SLOT" ]; then set -- "$$@" "$$SLOT"; fi; \
	exec "$(BUILD)/vmu-bridge" "$$@" "$$VMS"

check:
	"$(CARGO)" test --manifest-path client/Cargo.toml --target-dir "$(CARGO_TARGET)" --locked --offline
