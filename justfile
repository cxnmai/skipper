prefix := env('HOME') / '.local'
destdir := ''
profile := 'release'

target := env('CARGO_TARGET_DIR', 'target') / profile
bin := destdir + prefix / 'bin'
share := destdir + prefix / 'share'

# List the recipes
default:
    @just --list

# Build Skipper and its helpers
build:
    cargo build --locked --bins {{ if profile == 'release' { '--release' } else { '' } }}

# Run a debug build from this checkout
run *args:
    cargo build --locked --bins
    "{{ env('CARGO_TARGET_DIR', 'target') }}/debug/skipper" {{ args }}

# Install to ~/.local, or elsewhere with `just prefix=/usr destdir=… install`
install: build
    install -Dm755 -t "{{ bin }}" "{{ target }}/skipper" "{{ target }}/skipper-rtc" "{{ target }}/skipper-wayland"
    install -Dm644 packaging/skipper.desktop "{{ share }}/applications/skipper.desktop"
    install -Dm644 packaging/skipper.svg "{{ share }}/icons/hicolor/scalable/apps/skipper.svg"
    install -Dm644 -t "{{ share }}/licenses/skipper" LICENSE ripcord-LICENSE.txt skydive-android-LICENSE.txt src/ink/KaTeX-fonts-LICENSE.txt
    install -Dm644 qml/pond/LICENSE "{{ share }}/licenses/skipper/pond-interface-LICENSE"
    # Replace the old QML so files removed from the source don't linger.
    rm -rf "{{ share }}/skipper/qml"
    install -d "{{ share }}/skipper"
    cp -R qml "{{ share }}/skipper/"
