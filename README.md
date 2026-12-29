# Skipper

<p align="center"><img src="docs/media/skipper.png" width="880" alt="The Skipper bar at the top of a Pond desktop, with “Draw a sailboat by the moon” typed into it"></p>

Skipper is an unofficial [OpenAI Skydive](https://openai.com/index/meet-skydive/) client for **Pond OS on niri**. A native Quickshell panel opens at the top center of your focused display. It follows Pond’s theme and fonts. Skipper’s sailboat rocks while working, raises a pennant when it needs your attention, and lowers its sails when paused.

## See it work

**Draw on your screen.** Type a request, then switch to voice for the follow-up.

![Skipper draws a sailboat and a moon on an empty Pond desktop, then adds shooting stars after a spoken request](docs/media/draw-and-voice.gif)

**Use your apps.** Skipper opens Helium to look up how far away the Moon is, drafts the answer in Discord without sending it, then asks omp in Tern how long the trip would take by sailboat.

![Skipper opens Helium, Discord and Tern through Vicinae and works in each one](docs/media/computer-use.gif)

## Install on Pond

Build with Rust (edition 2024), Cargo, [just](https://just.systems), a C/C++ toolchain, pkg-config, Opus and libxkbcommon. Run inside Pond with Quickshell (`qs`), niri, Vicinae, `grim`, `wtype`, and PipeWire’s PulseAudio tools (`pacat`, `pactl`). Pond supplies Onest, Pond Gramercy and IBM Plex Mono. Fonts are not bundled.

```sh
just install
```

Keep `~/.local/bin` on the desktop session’s PATH. Open Vicinae with **Mod+Space**, search for **Skipper**, and press Enter. Or run `skipper`. To give Skipper its own shortcut, add a free binding to `~/.config/niri/cfg/keybinds.kdl`, for example:

```kdl
binds {
    Mod+Shift+D repeat=false { spawn "skipper"; }
}
```

Launching again toggles the composer. Placement is built into the layer-shell surface; no window rule is needed. For development, `just run` builds and starts a debug copy; arguments pass through, as in `just run --demo`. The two helper executables must stay beside `skipper`. Packagers can stage the application with `just prefix=/usr destdir="$pkgdir" install`.

## Use

1. Sign in with ChatGPT or reuse a supported local Codex login. Your account needs Skydive access. This project is independent of OpenAI and cannot grant access.
2. Type a request and press **Enter**, or click the microphone to start with voice. **Ctrl+D** toggles voice while the composer has focus. Type-only requests start with the microphone off.
3. Click the compact status text for a follow-up. Use Pause to suspend agent actions, the square to disconnect, or the sailboat to check usage, control ink, or quit. Review approval requests before choosing Allow.

**A live session shares your screen and can control your keyboard and pointer.** Stay present. Pause is not a disconnect: use Stop to end sharing. Voice and optional system audio send audio to the service. Optional wake-word mode listens locally even between sessions. Skydive usage and optional Codex planning can consume account allowances. Session traces and task history can contain sensitive information.

Skipper opens apps through `vicinae open` rather than toggling a shortcut. It checks that Vicinae is on the captured niri output before typing. Keep the Pond Vicinae service running.

- `skipper --demo` draws a click-through ink demo without an account or network connection.
- `skipper --login` signs in; `skipper --doctor` checks the installation and account.
- `skipper --bar --idle-timeout 120` disconnects after two minutes of inactivity.
- `skipper --help` lists session, microphone, planner, and account options.

Settings live in `~/.config/skipper/config.toml`; local login state lives in `~/.local/state/skipper/auth.json`. XDG directory overrides are respected. The panel reads Pond’s `pond-interface/theme.json` directly.

## Let other agents use it

`skipper mcp` is an MCP server that gives coding agents one tool, `use_computer`. The agent describes a task, such as filling in a form, and Skydive does it on your desktop.

For [omp](https://github.com/can1357/oh-my-pi), add this to `~/.omp/agent/mcp.json`, then run `/mcp reload`:

```json
{
	"mcpServers": {
		"skipper": { "command": "skipper", "args": ["mcp"], "cwd": "${HOME}" }
	}
}
```

Any other MCP client that starts stdio servers works the same way: run `skipper` with the argument `mcp` inside your Pond session. Sign in to Skipper first.

The agent gets back what Skydive says, a short outline of what it did in each window, and a screenshot of the display once it finishes. For example:

```text
Done: Registration number SK-4471.

What it did:
- Helium, "Boat registration": 2 clicks, typed "Ada Lovelace", "Sea Otter", "7.5", pressed Tab ×3, Space
- Ended on Helium, "Thanks"

Took 4 seconds.
```

Text is quoted only if it was part of the agent's request. Anything else Skydive types is counted, not shown.

**An agent with this tool can act on your real desktop and signed-in accounts, and it sees the final screenshot.** Tasks appear in the Skipper bar under the agent's name. You can pause or stop them there, and only you can answer approval requests. Agent sessions never use your microphone or system audio, run one at a time, and end with the task. A task stops after 5 minutes unless the agent asks for a different limit, up to 30.

## Credits and licensing

Skipper is **heavily based on [Freefall](https://github.com/colonelpanic8/freefall/tree/7b194142f26cf52db99bdcad94b4a567e17843cf)** by Ivan Malison. It reuses the Rust session, authentication, WebRTC, audio, niri capture and input, planning, and ink code. Skipper’s application code is distributed under the [MIT license](LICENSE), retaining Freefall’s notice.

The shared QML, shader, and Pond control icons are from [pond-interface](https://github.com/bflycomputer/pond-interface/tree/9f011d83e7284680148f7c50186db70240bc2e9f), under its [BSD 3-Clause license](qml/pond/LICENSE). Redistribute both notices. Also see the included notices for [Ripcord](ripcord-LICENSE.txt), [Skydive Android](skydive-android-LICENSE.txt), and [KaTeX fonts](src/ink/KaTeX-fonts-LICENSE.txt).
