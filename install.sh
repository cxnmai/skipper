#!/bin/sh
# Adds Skipper's package repository to pacman, then installs Skipper from it.
# Later versions arrive with normal system updates. To undo:
#   sudo pacman -R skipper
#   sudo sed -i '\|/etc/pacman.d/skipper.conf|d' /etc/pacman.conf
#   sudo rm /etc/pacman.d/skipper.conf
set -eu

# The braces make the shell read the whole file before it runs any of it.
{
  repo=/etc/pacman.d/skipper.conf

  if ! command -v pacman >/dev/null || [ "$(uname -m)" != x86_64 ]; then
    echo "Skipper needs Pond OS, or another Arch-based system, on x86_64." >&2
    exit 1
  fi
  if [ "$(id -u)" = 0 ]; then sudo=; else sudo=sudo; fi

  echo "Adding Skipper's repository to pacman"
  $sudo tee "$repo" >/dev/null <<'REPO'
[skipper]
SigLevel = Optional TrustAll
Server = https://github.com/cxnmai/skipper/releases/latest/download
REPO
  # Last in the file, so it can never replace a package from another repository.
  if ! grep -qxF "Include = $repo" /etc/pacman.conf; then
    printf '\nInclude = %s\n' "$repo" | $sudo tee -a /etc/pacman.conf >/dev/null
  fi

  # Refresh this repository alone: refreshing the others without upgrading
  # could leave the system half updated.
  $sudo pacman --config "$repo" -Sy

  # `curl | sh` occupies stdin, so let pacman ask its questions on the terminal.
  if [ ! -t 0 ] && (: </dev/tty) 2>/dev/null; then exec </dev/tty; fi
  $sudo pacman -S --needed "$@" skipper

  if ! grep -rqs skipper-panel "$HOME/.config/niri"; then
    cat <<'RULE'

To let Skydive use what is behind Skipper's bar, add this to your niri config:
  layer-rule {
      match namespace="^skipper-panel$"
      block-out-from "screen-capture"
  }
RULE
  fi
  if [ -e "$HOME/.local/bin/skipper" ]; then
    echo
    echo "An older copy in ~/.local hides this one. Remove it with:"
    echo "  rm -r ~/.local/bin/skipper ~/.local/bin/skipper-rtc ~/.local/bin/skipper-wayland ~/.local/share/skipper ~/.local/share/licenses/skipper ~/.local/share/applications/skipper.desktop ~/.local/share/icons/hicolor/scalable/apps/skipper.svg"
  fi
  exit
}
