target := env('CARGO_TARGET_DIR', 'target')

# List the recipes
default:
    @just --list

# Build Skipper from source. Start it with target/release/skipper
build:
    cargo build --locked --release --bins

# Run a debug build from this checkout
run *args:
    cargo build --locked --bins
    "{{ target }}/debug/skipper" {{ args }}

# Build the archive that a release ships: target/package/skipper-VERSION-x86_64.tar.gz
package: build
    #!/usr/bin/env bash
    set -euo pipefail
    name="skipper-$(cargo pkgid | sed 's/.*[#@]//')"
    out="{{ target }}/package"
    share="$out/$name/share"
    rm -rf "$out"
    install -Dm755 -t "$out/$name/bin" "{{ target }}"/release/{skipper,skipper-rtc,skipper-wayland}
    install -Dm644 -t "$share/applications" packaging/skipper.desktop
    install -Dm644 -t "$share/icons/hicolor/scalable/apps" packaging/skipper.svg
    install -Dm644 -t "$share/licenses/skipper" LICENSE ripcord-LICENSE.txt skydive-android-LICENSE.txt src/ink/KaTeX-fonts-LICENSE.txt
    install -Dm644 qml/pond/LICENSE "$share/licenses/skipper/pond-interface-LICENSE"
    mkdir "$share/skipper"
    cp -R qml "$share/skipper/"
    tar -C "$out" --owner=0 --group=0 -czf "$out/$name-x86_64.tar.gz" "$name"
