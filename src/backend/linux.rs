use std::{collections::BTreeSet, sync::Arc, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use tokio::{
    sync::{mpsc, watch},
    time::{sleep, timeout},
};

use super::{
    capture::{Capture, Compositor, DisplayTarget, Monitor, Source},
    keys,
};
use crate::{
    cursor::Cursor,
    process::{Worker, run},
    renderer::Renderer,
    session::SessionEvent,
    shield::{Refused, Shield},
};

const UNCONFIRMED: &str = "Wayland input release was not confirmed";

enum WaylandDevices {
    Idle,
    Running {
        worker: Box<Worker>,
        dirty: bool,
        may_hold_input: bool,
    },
    Unconfirmed,
}

async fn stop_confirmed(worker: &mut Worker) -> Result<()> {
    drop(worker.writer.take());
    let status = match timeout(Duration::from_secs(1), worker.child.wait()).await {
        Ok(status) => status.context("Waiting for Wayland worker")?,
        Err(_) => {
            worker
                .child
                .kill()
                .await
                .context("Stopping stalled Wayland worker")?;
            bail!("Wayland worker timed out during shutdown");
        }
    };
    ensure!(
        matches!(status.code(), Some(0 | 2)),
        "Wayland worker exited with {status}"
    );
    Ok(())
}

pub(super) fn uses_keyboard(kind: &str, cmd: &Value) -> bool {
    matches!(kind, "computer.text" | "computer.press")
        || (kind == "computer.hold" && cmd["button"].as_str().is_none())
        || (kind == "computer.hotkey" && cmd["name"].as_str().is_none())
}

pub struct Linux {
    monitor: Arc<Monitor>,
    capture: watch::Sender<Option<DisplayTarget>>,
    epoch: u64,
    focus_uncertain: bool,
    launcher_pending: bool,
    cursor: Cursor,
    devices: WaylandDevices,
    typewriter: bool,
    buttons: BTreeSet<String>,
    held_keys: BTreeSet<u32>,
    pub(super) modifiers: Vec<String>,
    pub(super) observer: Option<mpsc::UnboundedSender<SessionEvent>>,
    pub(super) shield: Option<Shield>,
}

impl Linux {
    pub fn new(monitor: Monitor, typewriter: bool) -> (Self, Capture) {
        let monitor = Arc::new(monitor);
        let (capture, receive) = watch::channel(Some(DisplayTarget {
            epoch: 1,
            monitor: monitor.clone(),
        }));
        let linux = Self {
            cursor: Cursor::center(monitor.screen),
            monitor,
            capture,
            epoch: 1,
            focus_uncertain: false,
            launcher_pending: false,
            devices: WaylandDevices::Idle,
            typewriter,
            buttons: BTreeSet::new(),
            held_keys: BTreeSet::new(),
            modifiers: Vec::new(),
            observer: None,
            shield: None,
        };
        (linux, Capture::new(Source::Linux(receive)))
    }

    pub(super) fn check_input(&self) -> Result<()> {
        ensure!(
            !matches!(self.devices, WaylandDevices::Unconfirmed),
            UNCONFIRMED
        );
        Ok(())
    }
    pub(super) fn has_holds(&self) -> bool {
        !self.buttons.is_empty() || !self.held_keys.is_empty() || !self.modifiers.is_empty()
    }
    fn dirty(&self) -> bool {
        matches!(self.devices, WaylandDevices::Running { dirty: true, .. })
    }
    fn pin(&mut self, next: Monitor) {
        self.monitor = Arc::new(next);
        self.focus_uncertain = false;
    }
    fn publish(&mut self) -> Result<()> {
        self.epoch = self
            .epoch
            .checked_add(1)
            .context("Display epoch exhausted")?;
        self.capture.send_replace(Some(DisplayTarget {
            epoch: self.epoch,
            monitor: self.monitor.clone(),
        }));
        Ok(())
    }
    pub(super) async fn prepare_action(&mut self) -> Result<()> {
        self.check_input()?;
        ensure!(self.capture.borrow().is_some(), "Niri display unavailable");
        if self.has_holds() || self.dirty() {
            self.stop_devices().await?;
        }
        self.focus_uncertain = true;
        Ok(())
    }
    pub(super) async fn restore_display(&mut self, renderer: &mut Option<Renderer>) -> Result<()> {
        self.stop_devices().await?;
        if !self.focus_uncertain {
            let data = run("niri", &["msg", "-j", "outputs"]).await?;
            let outputs = serde_json::from_str(&data)?;
            if let Some(output) = self.monitor.pinned_output(&outputs)? {
                if let Some(next) = self.monitor.niri_replacement(output) {
                    self.pin(next);
                } else if self.capture.borrow().is_some()
                    && !renderer.as_ref().is_some_and(Renderer::is_closed)
                {
                    return Ok(());
                }
            } else {
                self.focus_uncertain = true;
            }
        }
        self.capture.send_replace(None);
        if self.focus_uncertain {
            let mut next = Monitor::detect(Compositor::Niri).await?;
            next.screen = self.monitor.screen;
            self.pin(next);
        }
        if let Some(overlay) = renderer {
            if overlay.is_closed() {
                *overlay = Renderer::wayland(
                    self.monitor.screen,
                    self.monitor
                        .output
                        .clone()
                        .map(crate::overlay::OutputTarget::Name),
                    self.typewriter,
                )
                .await?;
            } else {
                overlay
                    .retarget(
                        self.monitor
                            .output
                            .as_deref()
                            .context("Missing Niri output name")?,
                    )
                    .await?;
            }
        }
        self.publish()
    }
    pub(super) async fn sync_niri_monitor(&mut self, renderer: &Renderer) -> Result<()> {
        self.check_input()?;
        ensure!(self.capture.borrow().is_some(), "Niri display unavailable");
        let next = Monitor::focused_output()
            .await
            .and_then(|target| self.monitor.niri_change(&target));
        let Some(next) = next.transpose() else {
            self.focus_uncertain = false;
            return Ok(());
        };
        self.capture.send_replace(None);
        let pinned = next.map(|monitor| self.pin(monitor));
        self.stop_devices().await?;
        pinned?;
        renderer
            .retarget(
                self.monitor
                    .output
                    .as_deref()
                    .context("Missing Niri output name")?,
            )
            .await?;
        self.publish()
    }
    async fn stop_devices(&mut self) -> Result<()> {
        self.check_input()?;
        let held = self.has_holds();
        let WaylandDevices::Running {
            worker,
            dirty,
            may_hold_input,
        } = &mut self.devices
        else {
            return Ok(());
        };
        *dirty = true;
        let result = stop_confirmed(worker).await;
        if result.is_err() && (*may_hold_input || held) {
            self.devices = WaylandDevices::Unconfirmed;
            self.capture.send_replace(None);
            return result.context(UNCONFIRMED);
        }
        self.devices = WaylandDevices::Idle;
        self.buttons.clear();
        self.held_keys.clear();
        self.modifiers.clear();
        result
    }
    async fn start_devices(&mut self) -> Result<()> {
        self.check_input()?;
        if matches!(self.devices, WaylandDevices::Idle) {
            let output = self
                .monitor
                .output
                .as_deref()
                .context("Missing Niri output name")?;
            let worker = Worker::start_graceful("skipper-wayland", ["--output", output])?;
            self.devices = WaylandDevices::Running {
                worker: Box::new(worker),
                dirty: true,
                may_hold_input: false,
            };
            let WaylandDevices::Running { worker, dirty, .. } = &mut self.devices else {
                unreachable!()
            };
            if let Err(error) = worker.expect("ready").await {
                self.stop_devices().await?;
                return Err(error);
            }
            *dirty = false;
        }
        Ok(())
    }
    async fn send(&mut self, payload: Value) -> Result<()> {
        self.start_devices().await?;
        let WaylandDevices::Running {
            worker,
            dirty,
            may_hold_input,
        } = &mut self.devices
        else {
            unreachable!()
        };
        *dirty = true;
        *may_hold_input = match payload["op"].as_str() {
            Some("move" | "scroll") => false,
            Some("button" | "key") => payload["down"] == true,
            Some("modifiers") => payload["mods"] != 0,
            _ => true,
        };
        if let Err(error) = worker.input(payload).await {
            self.stop_devices().await?;
            return Err(error);
        }
        *dirty = false;
        *may_hold_input = false;
        Ok(())
    }
    fn show_pointer(&self, down: bool) {
        if let Some(observer) = &self.observer {
            let screen = self.monitor.screen;
            let _ = observer.send(SessionEvent::Pointer {
                output: self.monitor.output.clone(),
                x: f64::from(self.cursor.x) / f64::from(screen.width),
                y: f64::from(self.cursor.y) / f64::from(screen.height),
                down,
            });
        }
    }
    fn pointer_target(&self, cmd: &Value) -> Result<Cursor> {
        self.cursor.resolve(cmd, self.monitor.screen, false)
    }
    /// The shield, if the pointer would be on Skipper's own panel.
    fn shielded(&self, cursor: Cursor) -> Option<&Shield> {
        let screen = self.monitor.screen;
        self.shield.as_ref().filter(|shield| {
            shield.covers(
                self.monitor.output.as_deref(),
                f64::from(cursor.x) / f64::from(screen.width),
                f64::from(cursor.y) / f64::from(screen.height),
            )
        })
    }
    /// Make sure that input here can't reach Skipper's own panel.
    async fn reach(&self, cursor: Cursor) -> Result<()> {
        match self.shielded(cursor) {
            Some(shield) => shield.open().await,
            None => Ok(()),
        }
    }
    fn check_keyboard(&self) -> Result<()> {
        self.shield.as_ref().map_or(Ok(()), Shield::check_keyboard)
    }
    /// The launcher is about to close, having perhaps started something.
    fn leave_launcher(&mut self) {
        if std::mem::take(&mut self.launcher_pending)
            && let Some(shield) = &self.shield
        {
            shield.launch();
        }
    }
    /// Fields that tell the input helper where in the captured image to point.
    fn spot(&self, cursor: Cursor) -> Value {
        let screen = self.monitor.screen;
        json!({"x":cursor.x, "y":cursor.y, "width":screen.width, "height":screen.height, "transform":self.monitor.transform})
    }
    async fn move_to(&mut self, cursor: Cursor) -> Result<()> {
        let mut input = self.spot(cursor);
        input["op"] = "move".into();
        self.send(input).await?;
        self.cursor = cursor;
        self.show_pointer(!self.buttons.is_empty());
        Ok(())
    }
    async fn button(&mut self, button: &str, down: bool) -> Result<()> {
        let code = keys::button(button)?;
        self.send(json!({"op":"button","code":code,"down":down}))
            .await?;
        if down {
            self.buttons.insert(button.to_owned());
        } else {
            self.buttons.remove(button);
        }
        self.show_pointer(!self.buttons.is_empty());
        Ok(())
    }
    async fn press(&mut self, key: &str, mods: &[String]) -> Result<()> {
        let (code, shifted) = keys::key(key).with_context(|| format!("Unsupported key: {key}"))?;
        self.send(json!({"op":"press","code":code,"mods":keys::mask(mods)? | u32::from(shifted)}))
            .await
    }
    async fn text(&mut self, text: &str) -> Result<()> {
        ensure!(!text.contains('\0'), "Invalid text");
        ensure!(
            self.modifiers.is_empty() && self.held_keys.is_empty(),
            "Release held keys before typing text"
        );
        // Validate the entire command before submitting any prefix. Physical evdev
        // keycodes work for both Wayland and XWayland, unlike temporary wtype maps.
        enum TextInput {
            Key(u32, bool),
            Unicode(String),
        }
        let mut inputs = Vec::new();
        let mut chars = text.chars().peekable();
        while let Some(ch) = chars.next() {
            if !ch.is_ascii() {
                if let Some(TextInput::Unicode(part)) = inputs.last_mut() {
                    part.push(ch);
                } else {
                    inputs.push(TextInput::Unicode(ch.to_string()));
                }
                continue;
            }
            let key = match ch {
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    "enter".to_owned()
                }
                '\n' => "enter".to_owned(),
                '\t' => "tab".to_owned(),
                _ => ch.to_string(),
            };
            let (code, shifted) =
                keys::key(&key).with_context(|| format!("Unsupported text character: {ch:?}"))?;
            inputs.push(TextInput::Key(code, shifted));
        }
        for input in inputs {
            // The user can open Skipper while this is being typed.
            self.check_keyboard()?;
            if self.launcher_pending {
                ensure!(
                    self.launcher_mapped().await?,
                    "Vicinae is not mapped on the selected Niri output"
                );
            }
            match input {
                TextInput::Key(code, shifted) => {
                    self.send(json!({"op":"press","code":code,"mods":u32::from(shifted)}))
                        .await?
                }
                TextInput::Unicode(part) => {
                    run("wtype", &["-s", "45", "--", &part]).await?;
                }
            }
        }
        if text.contains(['\r', '\n']) {
            self.leave_launcher();
        }
        Ok(())
    }
    async fn hold(&mut self, key: &str, down: bool) -> Result<()> {
        if !down && key.is_empty() {
            self.release_held().await?;
            self.send(json!({"op":"modifiers","mods":0})).await?;
            self.modifiers.clear();
            return Ok(());
        }
        if let Ok((_, code, _)) = keys::modifier(key) {
            let mut next = self.modifiers.clone();
            next.retain(|m| !keys::modifier(m).is_ok_and(|(_, held, _)| held == code));
            if down {
                next.push(key.to_owned());
            }
            self.send(json!({"op":"modifiers","mods":keys::mask(&next)?}))
                .await?;
            self.modifiers = next;
        } else {
            let (code, _) =
                keys::key(key).with_context(|| format!("Unsupported held key: {key}"))?;
            if self.held_keys.contains(&code) != down {
                self.send(json!({"op":"key","code":code,"down":down}))
                    .await?;
                if down {
                    self.held_keys.insert(code);
                } else {
                    self.held_keys.remove(&code);
                }
            }
        }
        Ok(())
    }
    async fn release_held(&mut self) -> Result<()> {
        if self.dirty() {
            return self.stop_devices().await;
        }
        self.check_input()?;
        for code in self.held_keys.clone() {
            self.send(json!({"op":"key","code":code,"down":false}))
                .await?;
            self.held_keys.remove(&code);
        }
        for button in self.buttons.clone() {
            self.button(&button, false).await?;
        }
        Ok(())
    }
    async fn launcher_mapped(&self) -> Result<bool> {
        let output = self
            .monitor
            .output
            .as_deref()
            .context("Missing Niri output name")?;
        let data = run("niri", &["msg", "-j", "layers"]).await?;
        let layers: Vec<Value> = serde_json::from_str(&data).context("Invalid Niri layer list")?;
        Ok(layers.iter().any(|layer| {
            layer["namespace"].as_str() == Some("vicinae")
                && layer["output"].as_str() == Some(output)
                && layer["keyboard_interactivity"] == "Exclusive"
        }))
    }

    async fn wait_for_launcher(&self) -> Result<()> {
        timeout(Duration::from_millis(1500), async {
            loop {
                if self.launcher_mapped().await? {
                    return Ok(());
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .context("Vicinae did not appear on the selected Niri output")?
    }

    async fn hotkey(&mut self, cmd: &Value) -> Result<()> {
        if let Some(name) = cmd["name"].as_str() {
            return match name.to_ascii_lowercase().as_str() {
                "spotlight" | "spotlight_window" => {
                    // Keep subsequent keyboard input blocked if opening fails.
                    self.launcher_pending = true;
                    // Vicinae returns an error for `open` on an already visible window.
                    if !self.launcher_mapped().await? {
                        run("vicinae", &["open"]).await?;
                        self.wait_for_launcher().await?;
                        // The layer maps before Vicinae has reset the search field.
                        // Let that transition finish before delivering the first key.
                        sleep(Duration::from_millis(200)).await;
                    }
                    Ok(())
                }
                key @ ("space_left" | "space_right") => {
                    let action = if key == "space_left" {
                        "focus-workspace-up"
                    } else {
                        "focus-workspace-down"
                    };
                    run("niri", &["msg", "action", action]).await?;
                    Ok(())
                }
                _ => bail!("Unsupported hotkey: {name}"),
            };
        }
        let keys: Vec<String> = serde_json::from_value(cmd["keys"].clone())?;
        let (key, mods) = keys.split_last().context("Empty hotkey")?;
        self.press(key, mods).await
    }
    async fn action(&mut self, kind: &str, cmd: &Value) -> Result<()> {
        let keyboard = uses_keyboard(kind, cmd);
        if keyboard {
            self.check_keyboard()?;
        }
        if self.launcher_pending && keyboard {
            ensure!(
                self.launcher_mapped().await?,
                "Vicinae is not mapped on the selected Niri output"
            );
        }
        let button = cmd["button"].as_str().unwrap_or("left");
        match kind {
            "computer.move" => {
                let cursor = self.pointer_target(cmd)?;
                // A drag that is already under way may cross the panel, and
                // resting on one that Skydive can't see does nothing.
                if self.buttons.is_empty()
                    && let Some(shield) = self.shielded(cursor)
                {
                    ensure!(shield.invisible() == Some(true), Refused::Pointer);
                }
                self.move_to(cursor).await?;
            }
            "computer.click" => {
                let count = cmd
                    .get("count")
                    .or_else(|| cmd.get("clicks"))
                    .map_or(Some(1), Value::as_u64)
                    .context("Invalid click count")?;
                ensure!((1..=3).contains(&count), "Invalid click count");
                keys::button(button)?;
                let cursor = if cmd.get("x").is_some() || cmd.get("y").is_some() {
                    self.pointer_target(cmd)?
                } else {
                    self.cursor
                };
                self.reach(cursor).await?;
                if self.buttons.is_empty() {
                    // Sent as one step, so the user's cursor is back before it is drawn.
                    let mut input = self.spot(cursor);
                    input["op"] = "click".into();
                    input["code"] = keys::button(button)?.into();
                    input["count"] = count.into();
                    self.send(input).await?;
                    self.cursor = cursor;
                    self.show_pointer(true);
                    self.show_pointer(false);
                } else {
                    self.move_to(cursor).await?;
                    for _ in 0..count {
                        self.button(button, true).await?;
                        self.button(button, false).await?;
                    }
                }
                self.leave_launcher();
            }
            "computer.drag" => {
                keys::button(button)?;
                let start = self.pointer_target(cmd.get("from").unwrap_or(&Value::Null))?;
                let target = cmd.get("to").unwrap_or(cmd);
                let held = target.get("x").is_none() && target.get("y").is_none();
                let end = start.resolve(target, self.monitor.screen, false)?;
                self.reach(start).await?;
                self.reach(end).await?;
                self.move_to(start).await?;
                self.button(button, true).await?;
                if !held {
                    for i in 1..=8 {
                        sleep(Duration::from_millis(15)).await;
                        let interpolate = |x: u32, y: u32| (x * (8 - i) + y * i + 4) / 8;
                        self.move_to(Cursor {
                            x: interpolate(start.x, end.x),
                            y: interpolate(start.y, end.y),
                        })
                        .await?;
                    }
                    self.button(button, false).await?;
                }
            }
            "computer.scroll" => {
                self.reach(self.cursor).await?;
                let (dx, dy) = keys::scroll(cmd);
                let mut input = self.spot(self.cursor);
                input["op"] = "scroll".into();
                input["dx"] = (-dx).into();
                input["dy"] = (-dy).into();
                self.send(input).await?;
                self.show_pointer(!self.buttons.is_empty());
            }
            "computer.hold" | "computer.release" => {
                let down = kind == "computer.hold";
                let field = |name: &str| cmd[name].as_str().filter(|s| !s.is_empty());
                if let Some(button) = field("button") {
                    if down {
                        self.reach(self.cursor).await?;
                        self.move_to(self.cursor).await?;
                    }
                    self.button(&button.to_ascii_lowercase(), down).await?;
                } else {
                    self.hold(
                        &field("key")
                            .or_else(|| field("character"))
                            .unwrap_or("")
                            .to_ascii_lowercase(),
                        down,
                    )
                    .await?;
                }
            }
            "computer.press" => {
                let key = cmd["character"]
                    .as_str()
                    .or_else(|| cmd["key"].as_str())
                    .context("Missing key")?;
                self.press(key, &self.modifiers.clone()).await?;
                if matches!(key.to_ascii_lowercase().as_str(), "escape" | "esc") {
                    self.launcher_pending = false;
                } else if matches!(key.to_ascii_lowercase().as_str(), "enter" | "return") {
                    self.leave_launcher();
                }
            }
            "computer.hotkey" => self.hotkey(cmd).await?,
            "computer.text" => {
                self.text(cmd["text"].as_str().context("Missing text")?)
                    .await?
            }
            "computer.inspect" => {
                let (w, h) = *self.monitor.dimensions.read().unwrap();
                let screen = self.monitor.screen;
                let mut description =
                    format!("display={w}x{h}; stream={}x{}", screen.width, screen.height);
                if let Ok(data) = run("niri", &["msg", "-j", "focused-window"]).await
                    && let Ok(win) = serde_json::from_str::<Value>(&data)
                    && win.is_object()
                {
                    description.push_str(&format!(
                        "; active_class={}; active_title={}",
                        win["app_id"], win["title"]
                    ));
                }
                println!("[COMMAND OUTPUT] {description}");
            }
            _ => bail!("Unsupported command: {kind}"),
        }
        Ok(())
    }
    pub async fn execute(&mut self, kind: &str, cmd: &Value) -> Result<()> {
        self.check_input()?;
        ensure!(self.capture.borrow().is_some(), "Niri display unavailable");
        if self.dirty() {
            self.stop_devices().await?;
        }
        let result = self.action(kind, cmd).await;
        let released = if result.is_err() {
            self.release_held().await
        } else {
            Ok(())
        };
        if self.buttons.is_empty()
            && let Some(shield) = &self.shield
        {
            shield.close();
        }
        released.and(result)
    }
    pub async fn reset(&mut self) -> Result<()> {
        self.launcher_pending = false;
        if self.focus_uncertain {
            self.capture.send_replace(None);
        }
        let held = self.release_held().await;
        let stopped = self.stop_devices().await;
        if let Some(shield) = &self.shield {
            shield.close();
        }
        stopped.and(held)
    }
}
#[cfg(all(test, target_os = "linux"))]
mod display_tests {
    use super::*;
    use crate::{backend::Backend, input_fixture::*, renderer::Request};
    use std::fs;

    const DP3: &str =
        r#"{"name":"DP-3","logical":{"x":0,"y":0,"width":1080,"height":1920,"transform":"90"}}"#;

    fn expect_switch(desktop: &mut Backend) -> tokio::task::JoinHandle<()> {
        let (renderer, mut requests) = Renderer::channel();
        desktop.renderer = Some(renderer);
        tokio::spawn(async move {
            let Some(Request::Retarget(output, reply)) = requests.recv().await else {
                panic!()
            };
            assert_eq!(output, "DP-3");
            reply.send(Ok(())).unwrap();
            let Some(Request::Reset(reply)) = requests.recv().await else {
                panic!()
            };
            reply.send(Ok(())).unwrap();
        })
    }

    #[test]
    fn niri_switch_moves_capture_clones_and_restarts_input_after_eof() -> Result<()> {
        isolated_on(
            "backend::linux::display_tests::niri_switch_moves_capture_clones_and_restarts_input_after_eof",
            "NIRI_SOCKET",
            async {
                wayland_worker()?;
                let opts = niri_action_options()?;
                let mut desktop = Backend::open(&opts).await?;
                let overlay = expect_switch(&mut desktop);
                let capture = desktop.capture.clone();
                let hold = json!({"type":"computer.hold","key":"ctrl"});
                desktop.execute(&hold).await?;
                fs::write("focus", DP3)?;
                image::RgbImage::from_pixel(1280, 720, image::Rgb([220, 20, 20]))
                    .save("screen.jpg")?;
                assert_eq!(capture.jpeg().await?, fs::read("screen.jpg")?);
                fs::write("require-eof", "")?;
                desktop
                    .execute(&json!({"type":"computer.text","text":"@ff next"}))
                    .await?;
                assert!(!capture.has_banner());
                assert!(desktop.modifiers().is_empty());
                assert_eq!(fs::read_to_string("stopped")?, "eof\n");
                assert_eq!(fs::read_to_string("output")?, "--output DP-2\n");
                image::RgbImage::from_pixel(405, 720, image::Rgb([20, 20, 220]))
                    .save("portrait.jpg")?;
                let frame = image::load_from_memory(&capture.jpeg().await?)?.into_rgb8();
                assert_eq!(frame.dimensions(), (1280, 720));
                assert!(frame.get_pixel(640, 360)[2] > 200);
                desktop.execute(&json!({"type":"computer.click"})).await?;
                desktop.reset().await?;
                overlay.await?;
                assert_eq!(
                    fs::read_to_string("output")?,
                    "--output DP-2\n--output DP-3\n"
                );
                assert_eq!(
                    wayland_packets()?,
                    [
                        json!({"op":"modifiers","mods":4}),
                        json!({"op":"click","x":640,"y":360,"width":1280,"height":720,"transform":"90","code":272,"count":1}),
                    ]
                );
                Ok(())
            },
        )
    }

    #[test]
    fn skydive_cannot_see_or_use_the_panel() -> Result<()> {
        isolated_on(
            "backend::linux::display_tests::skydive_cannot_see_or_use_the_panel",
            "NIRI_SOCKET",
            async {
                wayland_worker()?;
                let mut desktop = Backend::open(&niri_action_options()?).await?;
                let shield = Shield::default();
                desktop.shield(shield.clone());
                let panel = |output: &str, keyboard: bool| {
                    serde_json::from_value(json!({
                        "output":output, "left":0.25, "top":0.0, "right":0.75, "bottom":0.1,
                        "anchor":[1279, 34], "keyboard":keyboard, "passing":0
                    }))
                };
                image::RgbImage::from_pixel(1280, 720, image::Rgb([220, 20, 20]))
                    .save("screen.ppm")?;
                shield.update(panel("DP-2", false)?);
                let frame = image::load_from_memory(&desktop.capture.jpeg().await?)?.into_rgb8();
                let red = |x, y| {
                    let [r, g, _] = frame.get_pixel(x, y).0;
                    r > 200 && g < 60
                };
                assert!(!red(330, 5) && !red(640, 36) && !red(950, 65));
                assert!(red(300, 36) && red(980, 36) && red(640, 90));

                let refused = [
                    json!({"type":"computer.move","x":640,"y":36}),
                    json!({"type":"computer.click","x":640,"y":36}),
                    json!({"type":"computer.drag","from":{"x":640,"y":36},"to":{"x":640,"y":400}}),
                    json!({"type":"computer.drag","from":{"x":640,"y":400},"to":{"x":640,"y":36}}),
                ];
                for command in &refused {
                    let error = desktop.execute(command).await.unwrap_err();
                    assert!(error.is::<Refused>(), "{command}: {error:#}");
                }
                desktop
                    .execute(&json!({"type":"computer.click","x":640,"y":100}))
                    .await?;
                desktop
                    .execute(&json!({"type":"computer.press","key":"a"}))
                    .await?;

                // The user opens the panel to type a follow-up.
                shield.update(panel("DP-2", true)?);
                for command in [
                    json!({"type":"computer.text","text":"hello"}),
                    json!({"type":"computer.press","key":"enter"}),
                    json!({"type":"computer.hold","key":"ctrl"}),
                    json!({"type":"computer.hotkey","keys":["ctrl","d"]}),
                ] {
                    let error = desktop.execute(&command).await.unwrap_err();
                    assert!(error.is::<Refused>(), "{command}: {error:#}");
                }

                // A panel on another display covers nothing here.
                shield.update(panel("DP-3", false)?);
                desktop.execute(&refused[1]).await?;
                let click = |y: u32| json!({"op":"click","x":640,"y":y,"width":1280,"height":720,"transform":"Flipped180","code":272,"count":1});
                let packets = wayland_packets()?;
                assert_eq!(packets.len(), 3, "{packets:?}");
                assert_eq!((&packets[0], &packets[2]), (&click(100), &click(36)));
                assert_eq!(packets[1]["op"], "press");
                desktop.reset().await
            },
        )
    }

    #[test]
    fn niri_switch_stops_a_running_worker_without_holds() -> Result<()> {
        isolated_on(
            "backend::linux::display_tests::niri_switch_stops_a_running_worker_without_holds",
            "NIRI_SOCKET",
            async {
                wayland_worker()?;
                let opts = niri_action_options()?;
                let motion = json!({"type":"computer.move","x":41,"y":67});
                let action = json!({"type":"computer.text","text":"@ff next"});
                let mut desktop = Backend::open(&opts).await?;
                let overlay = expect_switch(&mut desktop);
                desktop.execute(&motion).await?;
                fs::write("focus", DP3)?;
                desktop.execute(&action).await?;
                assert_eq!(fs::read_to_string("stopped")?, "eof\n");
                assert_eq!(fs::read_to_string("output")?, "--output DP-2\n");
                desktop.execute(&json!({"type":"computer.click"})).await?;
                assert_eq!(
                    fs::read_to_string("output")?,
                    "--output DP-2\n--output DP-3\n"
                );
                assert_eq!(
                    wayland_packets()?,
                    [
                        json!({"op":"move","x":41,"y":67,"width":1280,"height":720,"transform":"Flipped180"}),
                        json!({"op":"click","x":41,"y":67,"width":1280,"height":720,"transform":"90","code":272,"count":1}),
                    ]
                );
                desktop.reset().await?;
                overlay.await?;

                fs::write("focus", "null")?;
                let mut desktop = Backend::open(&opts).await?;
                desktop.renderer = Some(Renderer::sandbox(false)?);
                desktop.execute(&motion).await?;
                fs::write("focus", DP3)?;
                fs::write("fail-stop", "")?;
                let error = desktop.execute(&action).await.unwrap_err();
                assert!(
                    error.to_string().contains("Wayland worker exited"),
                    "{error:#}"
                );
                assert_eq!(desktop.capture.current_epoch(), None);
                assert!(desktop.capture.jpeg().await.is_err());
                desktop.reset().await?;
                assert_eq!(desktop.capture.current_epoch(), None);
                Ok(())
            },
        )
    }

    #[test]
    fn reconnect_preserves_the_pin_and_recovers_removed_outputs() -> Result<()> {
        isolated_on(
            "backend::linux::display_tests::reconnect_preserves_the_pin_and_recovers_removed_outputs",
            "NIRI_SOCKET",
            async {
                let (mut linux, capture) =
                    Linux::new(Monitor::detect(Compositor::Niri).await?, false);
                let other = json!({"name":"DP-3","logical":{"x":0,"y":0,"width":1080,"height":1920,"transform":"90"}});
                fs::write("focus", other.to_string())?;
                linux.restore_display(&mut None).await?;
                assert_eq!(capture.niri_output()?.as_deref(), Some("DP-2"));
                assert_eq!(capture.current_epoch(), Some(1));

                let changed = json!({"name":"DP-2","logical":{"x":100,"y":0,"width":800,"height":600,"transform":"180"}});
                fs::write("outputs", json!({"DP-2":changed, "DP-3":other}).to_string())?;
                let (renderer, mut requests) = Renderer::channel();
                let mut renderer = Some(renderer);
                tokio::select! {
                    result = linux.restore_display(&mut renderer) => panic!("Unexpected restore: {result:?}"),
                    Some(Request::Retarget(name, _)) = requests.recv() => assert_eq!(name, "DP-2"),
                }
                assert_eq!(capture.current_epoch(), None);
                drop(requests);
                assert!(renderer.as_ref().unwrap().is_closed());
                // The fixture has no compositor. A dead overlay must prevent admission.
                fs::remove_file("fixture")?;
                assert!(linux.restore_display(&mut renderer).await.is_err());
                assert_eq!(capture.current_epoch(), None);
                let (replacement, mut requests) = Renderer::channel();
                let mut renderer = Some(replacement);
                let retry = async {
                    let Some(Request::Retarget(name, reply)) = requests.recv().await else {
                        panic!()
                    };
                    assert_eq!(name, "DP-2");
                    reply.send(Ok(())).unwrap();
                    Ok::<_, anyhow::Error>(())
                };
                tokio::try_join!(linux.restore_display(&mut renderer), retry)?;
                assert_eq!(capture.niri_output()?.as_deref(), Some("DP-2"));
                assert_eq!(linux.monitor.logical_rect, Some((100, 0, 800, 600)));
                assert_eq!(capture.current_epoch(), Some(2));

                fs::write("outputs", json!({"DP-3":other}).to_string())?;
                linux.restore_display(&mut None).await?;
                assert_eq!(capture.niri_output()?.as_deref(), Some("DP-3"));
                assert_eq!(capture.current_epoch(), Some(3));
                fs::write("focus", changed.to_string())?;
                fs::write("outputs", json!({"DP-2":changed}).to_string())?;
                linux.restore_display(&mut None).await?;
                assert_eq!(capture.niri_output()?.as_deref(), Some("DP-2"));
                assert_eq!(linux.monitor.screen.width, 1280);
                assert_eq!(capture.current_epoch(), Some(4));
                fs::write(
                    "outputs",
                    json!({"DP-2":{"name":"DP-2","logical":null}, "DP-3":other}).to_string(),
                )?;
                fs::write("focus", other.to_string())?;
                linux.restore_display(&mut None).await?;
                assert_eq!(capture.niri_output()?.as_deref(), Some("DP-3"));
                assert_eq!(capture.current_epoch(), Some(5));

                fs::write("outputs", json!({"DP-2":changed, "DP-3":other}).to_string())?;
                linux.prepare_action().await?;
                fs::write("focus", changed.to_string())?;
                linux.reset().await?;
                assert_eq!(capture.current_epoch(), None);
                linux.restore_display(&mut None).await?;
                assert_eq!(capture.niri_output()?.as_deref(), Some("DP-2"));
                Ok(())
            },
        )
    }
}
