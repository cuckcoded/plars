PREFIX ?= $(HOME)/.local

build:
	cargo build --release

install:
	PREFIX=$(PREFIX) ./install.sh

uninstall:
	PREFIX=$(PREFIX) ./install.sh --uninstall

.PHONY: build install uninstall
