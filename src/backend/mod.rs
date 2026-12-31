//! Capture runs independently of the serial input queue, including during long drags.
pub(crate) mod capture;
mod keys;
mod linux;
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::time::Duration;
use tokio::{sync::mpsc, time::sleep};

use crate::{
    actions::Actions,
    ink::{Tone, is_drawing, is_reply},
    options::{Mode, Options},
    overlay::OutputTarget,
    protocol::Screen,
    renderer::{Renderer, StatusKind},
    sandbox,
    session::SessionEvent,
    shield::Shield,
};
pub use capture::{Capture, OutputTransform};
use capture::{Monitor, Source, current_compositor, still_screen};
use linux::Linux;
enum Input {
    Sandbox(Vec<String>),
    Linux(Box<Linux>),
}
pub struct Backend {
    pub screen: Screen,
    pub capture: Capture,
    pub renderer: Option<Renderer>,
    input: Input,
    actions: Actions,
    #[cfg(test)]
    desktop_actions: bool,
    pub step: u8,
}
impl Backend {
    pub async fn open(opts: &Options) -> Result<Self> {
        let (mut screen, capture, renderer, input) = match opts.mode {
            Mode::Sandbox => {
                let renderer = Renderer::sandbox(opts.demo() || !opts.steer_on_step2.is_empty())?;
                (
                    sandbox::SCREEN,
                    Capture::new(Source::Sandbox(renderer.clone())),
                    Some(renderer),
                    Input::Sandbox(Vec::new()),
                )
            }
            Mode::Linux => {
                let compositor = current_compositor();
                let mut monitor = Monitor::detect(compositor).await?;
                if opts.llm()
                    && let Some((_, _, width, height)) = monitor.logical_rect
                {
                    monitor.screen = still_screen(width, height);
                }
                let typewriter = opts.typewriter_enabled();
                let renderer = if opts.overlay() {
                    let target = monitor.output.clone().map(OutputTarget::Name);
                    Some(
                        Renderer::wayland(monitor.screen, target, typewriter)
                            .await
                            .context("Opening niri ink overlay")?,
                    )
                } else {
                    None
                };
                let screen = monitor.screen;
                let (linux, capture) = Linux::new(monitor, typewriter);
                let input = Input::Linux(Box::new(linux));
                (screen, capture, renderer, input)
            }
        };
        screen.ink = renderer.is_some();
        Ok(Self {
            screen,
            capture,
            renderer,
            input,
            actions: opts.actions.clone(),
            #[cfg(test)]
            desktop_actions: false,
            step: 1,
        })
    }

    pub(crate) fn check_input(&self) -> Result<()> {
        if let Input::Linux(linux) = &self.input {
            linux.check_input()?;
        }
        Ok(())
    }

    /// Report where Skydive points and presses.
    pub(crate) fn watch_pointer(&mut self, observer: mpsc::UnboundedSender<SessionEvent>) {
        if let Input::Linux(linux) = &mut self.input {
            linux.observer = Some(observer);
        }
    }

    /// Hide Skipper's panel from Skydive and refuse input aimed at it.
    pub(crate) fn shield(&mut self, shield: Shield) {
        if let Input::Linux(linux) = &mut self.input {
            linux.shield = Some(shield.clone());
        }
        self.capture.shield = Some(shield);
    }

    /// Before a command that types, let the user finish with Skipper's panel.
    pub(crate) async fn keyboard_free(&self, cmd: &Value) {
        if let Input::Linux(linux) = &self.input
            && let Some(shield) = &linux.shield
            && linux::uses_keyboard(cmd["type"].as_str().unwrap_or_default(), cmd)
        {
            shield.keyboard_free().await;
        }
    }

    pub(crate) async fn restore_display(&mut self) -> Result<()> {
        self.check_input()?;
        if let Input::Linux(linux) = &mut self.input {
            linux.restore_display(&mut self.renderer).await?;
        }
        Ok(())
    }

    pub fn modifiers(&self) -> &[String] {
        match &self.input {
            Input::Linux(linux) => &linux.modifiers,
            Input::Sandbox(held) => held,
        }
    }

    pub(crate) fn has_holds(&self) -> bool {
        match &self.input {
            Input::Sandbox(held) => !held.is_empty(),
            Input::Linux(input) => input.has_holds(),
        }
    }

    pub async fn status(&self, text: &str, tone: Tone) {
        self.display_status(text, StatusKind::Message(tone)).await;
    }

    pub(crate) async fn display_status(&self, text: &str, kind: StatusKind) {
        // Skipper's panel shows it instead, and would cover it here.
        if self.capture.shield.is_none()
            && let Some(renderer) = &self.renderer
            && let Err(e) = renderer.display_status(text, kind).await
        {
            eprintln!("[OVERLAY] Status failed: {e:#}");
        }
    }

    pub(crate) fn action_request<'a>(&self, cmd: &'a Value) -> Option<&'a str> {
        let desktop = matches!(self.input, Input::Linux(_));
        #[cfg(test)]
        let desktop = desktop || self.desktop_actions;
        (desktop && cmd["type"].as_str() == Some("computer.text"))
            .then(|| cmd["text"].as_str().and_then(|t| self.actions.request(t)))
            .flatten()
    }

    #[cfg(test)]
    pub(crate) fn use_desktop_input_for_tests(&mut self) {
        self.desktop_actions = true;
    }

    pub async fn execute(&mut self, cmd: &Value) -> Result<()> {
        self.execute_command(cmd, Duration::ZERO).await.map(|_| ())
    }

    pub(crate) async fn execute_command(
        &mut self,
        cmd: &Value,
        already_waited: Duration,
    ) -> Result<bool> {
        self.check_input()?;
        let kind = cmd["type"].as_str().context("Missing command type")?;
        if let Some(name) = self.action_request(cmd) {
            let renderer = self
                .renderer
                .as_ref()
                .context("Local actions require an overlay")?;
            let revision = self.capture.clear_banner();
            let result = if let Some(action) = self.actions.run(name) {
                if let Input::Linux(linux) = &mut self.input {
                    linux.prepare_action().await?;
                }
                let result = action.await;
                if let Input::Linux(linux) = &mut self.input {
                    linux.sync_niri_monitor(renderer).await?;
                }
                result
            } else {
                Err(anyhow::anyhow!("Unknown Skipper action"))
            };
            Actions::show_result(name, result, &self.capture, revision)?;
            return Ok(false);
        }
        if !matches!(kind, "computer.wait" | "computer.sleep") && self.capture.has_banner() {
            self.capture.clear_banner();
        }
        if is_drawing(kind) {
            let panel = if is_reply(cmd) {
                self.capture.panel_area()
            } else {
                None
            };
            let applied = self
                .renderer
                .as_ref()
                .context("Overlay unavailable")?
                .apply_avoiding(cmd, panel)
                .await?;
            return Ok(applied.cleared);
        }
        match kind {
            "computer.stop" | "computer.hangup" => return Ok(false),
            "computer.wait" | "computer.sleep" => {
                let seconds = cmd["duration"]
                    .as_f64()
                    .or_else(|| cmd["seconds"].as_f64())
                    .unwrap_or_else(|| {
                        cmd["ms"].as_f64().unwrap_or(if kind == "computer.sleep" {
                            100.0
                        } else {
                            250.0
                        }) / 1000.0
                    });
                let wait = Duration::from_secs_f64(seconds.clamp(0.0, 2.0));
                if wait > already_waited {
                    sleep(wait - already_waited).await;
                }
                return Ok(false);
            }
            "computer.confirm" => {
                let title = crate::session::confirm_title(cmd);
                self.status(&format!("Confirm: {title}"), Tone::Warning)
                    .await;
                bail!("Human confirmation required");
            }
            "computer.confirm.cancel" => {
                self.status("", Tone::Info).await;
                return Ok(false);
            }
            _ => {}
        }
        match &mut self.input {
            Input::Sandbox(held) => {
                if kind == "computer.hold" || kind == "computer.release" {
                    let key = cmd["key"]
                        .as_str()
                        .or_else(|| cmd["character"].as_str())
                        .or_else(|| cmd["button"].as_str());
                    if let Some(key) = key {
                        held.retain(|k| k != key);
                        if kind == "computer.hold" {
                            held.push(key.to_owned());
                        }
                    } else {
                        held.clear();
                    }
                    return Ok(false);
                }
                self.step = self
                    .renderer
                    .as_ref()
                    .context("Sandbox missing")?
                    .apply(cmd)
                    .await?
                    .step
            }
            Input::Linux(linux) => linux.execute(kind, cmd).await?,
        }
        Ok(false)
    }

    pub(crate) async fn release_inputs(&mut self) -> Result<()> {
        match &mut self.input {
            Input::Sandbox(held) => held.clear(),
            Input::Linux(linux) if linux.has_holds() => {
                linux.execute("computer.release", &Value::Null).await?
            }
            _ => {}
        }
        Ok(())
    }

    pub async fn reset(&mut self) -> Result<()> {
        self.capture.clear_banner();
        let input = match &mut self.input {
            Input::Linux(linux) => linux.reset().await,
            Input::Sandbox(held) => {
                held.clear();
                Ok(())
            }
        };
        self.step = 1;
        if let Some(renderer) = &self.renderer
            && let Err(e) = renderer.reset().await
        {
            eprintln!("[OVERLAY] Reset failed: {e:#}");
        }
        input
    }
}
