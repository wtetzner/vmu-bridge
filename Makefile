CARGO ?= cargo
BUILD := build
CARGO_TARGET := $(BUILD)/cargo

ifeq ($(OS),Windows_NT)
CLIENT := vmu-bridge.exe
else
CLIENT := vmu-bridge
endif

.PHONY: all disc receiver toolchain client push check

all: disc client

disc: receiver
	+@bash ./disc.sh "$(MAKE)"

receiver: toolchain
	+@bash ./build.sh "$(MAKE)" all

toolchain:
	+@bash ./build.sh "$(MAKE)" toolchain

client:
	"$(CARGO)" build --manifest-path client/Cargo.toml --target-dir "$(CARGO_TARGET)" --locked --release
	cp "$(CARGO_TARGET)/release/$(CLIENT)" "$(CLIENT)"

export HOST SLOT VMS NAME PORT REPLACE DATA

push: client
	@set -- push; \
	case "$$REPLACE" in \
		0) set -- "$$@" --no-replace ;; \
		''|1) ;; \
		*) echo 'Set REPLACE to 0 or 1.' >&2; exit 2 ;; \
	esac; \
	case "$$DATA" in \
		1) set -- "$$@" --data ;; \
		''|0) ;; \
		*) echo 'Set DATA=1 to upload a VMU data file.' >&2; exit 2 ;; \
	esac; \
	if [ -n "$$PORT" ]; then set -- "$$@" --port "$$PORT"; fi; \
	if [ -n "$$HOST" ]; then set -- "$$@" --host "$$HOST"; fi; \
	if [ -z "$$VMS" ]; then \
		echo 'Usage: make push VMS=file.vms [SLOT=A1] [HOST=192.168.1.42] [DATA=1] [REPLACE=0]' >&2; \
		exit 2; \
	fi; \
	if [ -n "$$NAME" ]; then set -- "$$@" --name "$$NAME"; fi; \
	exec "./$(CLIENT)" "$$@" -- "$$VMS$${SLOT:+:$$SLOT}"

check:
	"$(CARGO)" test --manifest-path client/Cargo.toml --target-dir "$(CARGO_TARGET)" --locked
