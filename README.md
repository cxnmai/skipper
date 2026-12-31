# Skipper

<p align="center"><img src="docs/media/skipper.png" width="880" alt="The Skipper bar at the top of a Pond desktop, with “Draw a sailboat by the moon” typed into it"></p>

Skipper is an unofficial [OpenAI Skydive](https://openai.com/index/meet-skydive/) client for **Pond OS on niri**. A native Quickshell panel opens at the top center of your focused display. It follows Pond’s theme and fonts. Skipper’s sailboat rocks while working, raises a pennant when it needs your attention, and lowers its sails when paused.

## See it work

**Draw on your screen.** Type a request, then switch to voice for the follow-up.

![Skipper draws a sailboat and a moon on an empty Pond desktop, then adds shooting stars after a spoken request](docs/media/draw-and-voice.gif)

**Use your apps.** Skipper opens Helium to look up how far away the Moon is, drafts the answer in Discord without sending it, then asks a coding agent in Tern how long the trip would take by sailboat.

![Skipper opens Helium, Discord and Tern through Vicinae and works in each one](docs/media/computer-use.gif)

## Install on Pond

```sh
curl -fsSL https://raw.githubusercontent.com/cxnmai/skipper/main/install.sh | sh
```

[The script](install.sh) adds Skipper’s package repository to pacman and installs the `skipper` package from it, asking for your password on the way. The repository lives in this project’s [GitHub releases](https://github.com/cxnmai/skipper/releases). Packages are not signed, so you are trusting GitHub and this project.

**Updates** arrive with the rest of your system, through Pond’s updater, `paru` or `sudo pacman -Syu`. Restart Skipper afterwards.

**To uninstall,** run `sudo pacman -R skipper`, then remove `/etc/pacman.d/skipper.conf` and the line that includes it at the end of `/etc/pacman.conf`.

Open Vicinae with **Mod+Space**, search for **Skipper**, and press Enter. Or run `skipper`. To give Skipper its own shortcut, add a free binding to `~/.config/niri/cfg/keybinds.kdl`, for example:

```kdl
binds {
    Mod+Shift+D repeat=false { spawn "skipper"; }
}
```

Skydive can’t see or use Skipper’s own bar. Add this rule to your niri config, for example in `~/.config/niri/cfg/rules.kdl`, and it sees and clicks what is behind the bar instead. It hides the bar from your own screenshots and recordings too.

```kdl
layer-rule {
    match namespace="^skipper-panel$"
    block-out-from "screen-capture"
}
```

Without the rule, Skydive sees a gray box there, and its clicks on the box are refused.

Launching again toggles the composer. Placement is built into the layer-shell surface; no window rule is needed. Pond supplies Onest, Pond Gramercy and IBM Plex Mono. Fonts are not bundled.

### Build from source

You need Rust (edition 2024), Cargo, [just](https://just.systems), a C/C++ toolchain, pkg-config, Opus and libxkbcommon. NASM is optional and makes video encoding faster. To run, Skipper also needs Quickshell (`qs`), niri, Vicinae, `grim`, `wtype`, and PipeWire’s PulseAudio tools (`pacat`, `pactl`).

```sh
git clone https://github.com/cxnmai/skipper
cd skipper
just build
target/release/skipper
```

The binary runs from the checkout; nothing is installed. For development, `just run` builds and starts a debug copy; arguments pass through, as in `just run --demo`. `just package` builds the archive that releases ship.

## Use

1. Sign in with ChatGPT or reuse a supported local Codex login. Your account needs Skydive access. This project is independent of OpenAI and cannot grant access.
2. Type a request and press **Enter**, or click the microphone to start with voice. **Ctrl+D** toggles voice while the composer has focus. Type-only requests start with the microphone off.
3. Click the compact status text for a follow-up. Use Pause to suspend agent actions, the square to disconnect, or the sailboat to check usage, control ink, or quit. Review approval requests before choosing Allow.

**A live session shares your screen and can control your keyboard and pointer.** Stay present. Pause is not a disconnect: use Stop to end sharing. Voice and optional system audio send audio to the service. Optional wake-word mode listens locally even between sessions. Skydive usage and optional Codex planning can consume account allowances. Session traces and task history can contain sensitive information.

Skydive has its own cursor: a leaf that drifts to wherever it points, leaves ripples behind it, and opens a lily pad on each click. It rests where it last pointed until the session ends, then fades. Your cursor stays where you left it. It is borrowed for a moment when Skydive drags or hovers, then put back. Skydive’s clicks still move keyboard focus, so avoid typing while it works.

Skipper opens apps through `vicinae open` rather than toggling a shortcut. It checks that Vicinae is on the captured niri output before typing. Keep the Pond Vicinae service running.

- `skipper --demo` draws a click-through ink demo without an account or network connection.
- `skipper --login` signs in; `skipper --doctor` checks the installation and account.
- `skipper --bar --idle-timeout 120` disconnects after two minutes of inactivity.
- `skipper --help` lists session, microphone, planner, and account options.

Settings live in `~/.config/skipper/config.toml`; local login state lives in `~/.local/state/skipper/auth.json`. XDG directory overrides are respected. The panel reads Pond’s `pond-interface/theme.json` directly.

### Use an ordinary model instead of Skydive

`skipper --bar --driver llm` replaces Skydive with GPT-6 Luna, through the same ChatGPT sign-in. It looks at a screenshot, carries out a few steps, and looks again. That suits forms, lookups and other desktop chores. It is too slow for games or anything that moves. To keep it that way, save it in the settings:

```toml
# ~/.config/skipper/config.toml
driver = "llm"
model = "gpt-6-luna" # any model your account offers that can see images
```

- It takes typed requests only, and can’t be combined with the planner, voice or wake word.
- **The LLM driver executes actions without Skipper approval prompts**, including sending, buying, deleting and system changes. Stay present; use Pause or Stop to interrupt it. The model's own behaviour still applies.
- Replies that would overlap the bar are drawn below it. Skipper checks the next fresh screenshot after acting and skips a click if the target has changed since the model looked.
- With Luna, screenshots of the whole display go to OpenAI, and requests count toward your Codex usage.

To use DeepSeek V4.1 Flash on OMP Pass instead, set `STENCIL_API_KEY` in your shell or secret manager, then run:

```sh
skipper --bar --driver llm --model stencil/deepseek/deepseek-v4.1-flash
```

Screenshots go to Stencil Cloud in this mode. DeepSeek runs with thinking off and uses OMP Pass instead of your ChatGPT sign-in.

## MCP server

Skipper can also be the hands of another agent. `skipper mcp` is a stdio MCP server with one tool, `use_computer`: your agent describes a task, such as filling in a form or looking something up in an app, and Skydive does it on your desktop. Skydive sees the screen and acts on it directly, so your agent doesn’t have to work through screenshots one click at a time.

The agent gets back what Skydive says, a short outline of what it did in each window, and a screenshot of the display once it finishes. For example:

```text
Done: Registration number SK-4471.

What it did:
- Helium, "Boat registration": 2 clicks, typed "Ada Lovelace", "Sea Otter", "7.5", pressed Tab ×3, Space
- Ended on Helium, "Thanks"

Took 4 seconds.
```

The outline stays short however long the task runs. It quotes typed text only if the agent’s request contained it or Skydive typed it into the launcher. Anything else is counted, not shown.

**An agent with this tool can act on your real desktop and signed-in accounts, and it sees a screenshot of the whole display when a task ends.**

- Tasks run in the Skipper bar under the agent’s name. Pause or stop them there at any time. If you stop one, the agent gets no screenshot.
- Only you can answer Skydive’s approval requests.
- The microphone starts off, and system audio is never shared.
- Tasks run one at a time, and the session ends with the task. The limit is 5 minutes unless the agent asks for another, up to 30.

## Credits and licensing

Skipper is **heavily based on [Freefall](https://github.com/colonelpanic8/freefall/tree/7b194142f26cf52db99bdcad94b4a567e17843cf)** by Ivan Malison. It reuses the Rust session, authentication, WebRTC, audio, niri capture and input, planning, and ink code. Skipper’s application code is distributed under the [MIT license](LICENSE), retaining Freefall’s notice.

The shared QML, shader, and Pond control icons are from [pond-interface](https://github.com/bflycomputer/pond-interface/tree/9f011d83e7284680148f7c50186db70240bc2e9f), under its [BSD 3-Clause license](qml/pond/LICENSE). Redistribute both notices. Also see the included notices for [Ripcord](ripcord-LICENSE.txt), [Skydive Android](skydive-android-LICENSE.txt), and [KaTeX fonts](src/ink/KaTeX-fonts-LICENSE.txt).
