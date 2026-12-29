PREFIX ?= /usr/local
PROFILE ?= release
BIN = $(DESTDIR)$(PREFIX)/bin
SHARE = $(DESTDIR)$(PREFIX)/share
CARGO_TARGET_DIR ?= target

.PHONY: build install
build:
	cargo build --locked --bins $(if $(filter release,$(PROFILE)),--release,)

install: build
	install -Dm755 -t $(BIN) $(addprefix $(CARGO_TARGET_DIR)/$(PROFILE)/,skipper skipper-rtc skipper-wayland)
	install -Dm644 packaging/skipper.desktop $(SHARE)/applications/skipper.desktop
	install -Dm644 packaging/skipper.svg $(SHARE)/icons/hicolor/scalable/apps/skipper.svg
	install -Dm644 -t $(SHARE)/licenses/skipper LICENSE ripcord-LICENSE.txt skydive-android-LICENSE.txt src/ink/KaTeX-fonts-LICENSE.txt
	install -Dm644 qml/pond/LICENSE $(SHARE)/licenses/skipper/pond-interface-LICENSE
	install -d $(SHARE)/skipper
	cp -R qml $(SHARE)/skipper/
