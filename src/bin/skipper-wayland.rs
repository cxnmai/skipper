//! Persistent devices scoped to the selected Wayland connection.
#[cfg(not(target_os = "linux"))]
fn main() -> anyhow::Result<()> {
    anyhow::bail!("skipper-wayland is only supported on Linux Wayland");
}

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<std::process::ExitCode> {
    wayland::run()
}

#[cfg(target_os = "linux")]
mod wayland {
    use std::{
        collections::BTreeSet,
        io::{self, BufRead, Seek, Write},
        os::fd::AsFd,
        process::ExitCode,
        sync::mpsc::{self, RecvTimeoutError},
        thread,
        time::{Duration, Instant},
    };

    use anyhow::{Context, Result, ensure};
    use clap::Parser;
    use serde::Deserialize;
    use skipper::{WaylandOutputs, backend::OutputTransform};
    use wayland_client::{
        Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_dispatch, delegate_noop,
        globals::{GlobalList, GlobalListContents, registry_queue_init},
        protocol::{
            wl_buffer::WlBuffer,
            wl_compositor::WlCompositor,
            wl_output::WlOutput,
            wl_pointer::{self, Axis, AxisSource, ButtonState, WlPointer},
            wl_region::WlRegion,
            wl_registry,
            wl_seat::WlSeat,
            wl_shm::{self, WlShm},
            wl_shm_pool::WlShmPool,
            wl_surface::WlSurface,
        },
    };
    use wayland_protocols::{
        wp::viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter},
        xdg::xdg_output::zv1::client::{
            zxdg_output_manager_v1::ZxdgOutputManagerV1, zxdg_output_v1::ZxdgOutputV1,
        },
    };
    use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
        zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
        zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
    };
    use wayland_protocols_wlr::{
        layer_shell::v1::client::{
            zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
            zwlr_layer_surface_v1::{self, Anchor, ZwlrLayerSurfaceV1},
        },
        virtual_pointer::v1::client::{
            zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
            zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
        },
    };

    // Keep Ctrl+Alt+Fn as function keys instead of requesting a console switch.
    const KEYMAP: &std::ffi::CStr = cr#"xkb_keymap {
    xkb_keycodes { include "evdev+aliases(qwerty)" };
    xkb_types { include "complete" };
    xkb_compatibility { include "complete" };
    xkb_symbols { include "pc+us+inet(evdev)+srvr_ctrl(no_srvr_keys)" };
};"#;

    #[derive(Default)]
    struct State {
        outputs: WaylandOutputs,
        target: PointerTarget,
        /// The probe the user's cursor is over, and where on it.
        entered: Option<(WlSurface, f64, f64)>,
    }
    impl AsMut<WaylandOutputs> for State {
        fn as_mut(&mut self) -> &mut WaylandOutputs {
            &mut self.outputs
        }
    }
    delegate_dispatch!(State: [WlOutput: usize] => WaylandOutputs);
    delegate_dispatch!(State: [ZxdgOutputV1: usize] => WaylandOutputs);
    delegate_noop!(State: ignore ZxdgOutputManagerV1);
    impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
        fn event(
            state: &mut State,
            _: &wl_registry::WlRegistry,
            event: wl_registry::Event,
            _: &GlobalListContents,
            _: &Connection,
            _: &QueueHandle<State>,
        ) {
            state.target.registry_event(event);
        }
    }
    delegate_noop!(State: ignore WlSeat);
    delegate_noop!(State: ignore ZwpVirtualKeyboardManagerV1);
    delegate_noop!(State: ignore ZwpVirtualKeyboardV1);
    delegate_noop!(State: ignore ZwlrVirtualPointerManagerV1);
    delegate_noop!(State: ignore ZwlrVirtualPointerV1);
    delegate_noop!(State: ignore WlCompositor);
    delegate_noop!(State: ignore WlRegion);
    delegate_noop!(State: ignore WlSurface);
    delegate_noop!(State: ignore WlBuffer);
    delegate_noop!(State: ignore WlShm);
    delegate_noop!(State: ignore WlShmPool);
    delegate_noop!(State: ignore WpViewporter);
    delegate_noop!(State: ignore WpViewport);
    delegate_noop!(State: ignore ZwlrLayerShellV1);
    impl Dispatch<ZwlrLayerSurfaceV1, ()> for State {
        fn event(
            _: &mut State,
            layer: &ZwlrLayerSurfaceV1,
            event: zwlr_layer_surface_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<State>,
        ) {
            if let zwlr_layer_surface_v1::Event::Configure { serial, .. } = event {
                layer.ack_configure(serial);
            }
        }
    }
    impl Dispatch<WlPointer, ()> for State {
        fn event(
            state: &mut State,
            _: &WlPointer,
            event: wl_pointer::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<State>,
        ) {
            if let wl_pointer::Event::Enter {
                surface,
                surface_x,
                surface_y,
                ..
            } = event
            {
                state.entered = Some((surface, surface_x, surface_y));
            }
        }
    }

    /// Skydive moves just before it clicks. Only a move that nothing follows for
    /// this long is a hover, which needs the real cursor.
    const HOVER_DELAY: Duration = Duration::from_millis(150);

    type Point = (f64, f64);

    /// Puts the user's cursor back after Skydive has used it.
    ///
    /// The compositor has one cursor and applies input as it arrives, so a move
    /// there, a click and a move back sent together finish before the next frame
    /// is drawn. Nothing reports where the cursor is, but an invisible surface that
    /// accepts input for a moment is told where it was entered.
    struct Home {
        compositor: WlCompositor,
        probes: Vec<(WlSurface, Point)>,
        /// Position and size of the output Skydive controls.
        target: (Point, Point),
        /// Where the user last left the cursor.
        position: Option<Point>,
        /// Where Skydive left it, while it needs to stay there.
        parked: Option<Point>,
    }

    impl Home {
        fn open(
            globals: &GlobalList,
            queue: &mut EventQueue<State>,
            state: &mut State,
            seat: &WlSeat,
            output: &WlOutput,
        ) -> Result<Self> {
            let q = queue.handle();
            let compositor: WlCompositor = globals.bind(&q, 4..=6, ())?;
            let shell: ZwlrLayerShellV1 = globals.bind(&q, 1..=4, ())?;
            let shm: WlShm = globals.bind(&q, 1..=1, ())?;
            let viewporter: WpViewporter = globals.bind(&q, 1..=1, ())?;
            let nothing = compositor.create_region(&q, ());
            let mut target = None;
            let mut probes = Vec::new();
            for (out, (x, y), (w, h)) in state.outputs.layout() {
                let origin = (f64::from(x), f64::from(y));
                if out == output {
                    target = Some((origin, (f64::from(w), f64::from(h))));
                }
                let surface = compositor.create_surface(&q, ());
                let namespace = "skipper-probe".to_owned();
                let layer =
                    shell.get_layer_surface(&surface, Some(out), Layer::Overlay, namespace, &q, ());
                layer.set_anchor(Anchor::all());
                layer.set_exclusive_zone(-1);
                surface.set_input_region(Some(&nothing));
                surface.commit();
                viewporter
                    .get_viewport(&surface, &q, ())
                    .set_destination(w as i32, h as i32);
                probes.push((surface, origin));
            }
            seat.get_pointer(&q, ());
            queue.roundtrip(state)?;
            // One transparent pixel, stretched over each output.
            let pixel = tempfile::tempfile()?;
            pixel.set_len(4)?;
            let pool = shm.create_pool(pixel.as_fd(), 4, &q, ());
            let blank = pool.create_buffer(0, 1, 1, 4, wl_shm::Format::Argb8888, &q, ());
            pool.destroy();
            for (surface, _) in &probes {
                surface.attach(Some(&blank), 0, 0);
                surface.commit();
            }
            nothing.destroy();
            queue.roundtrip(state)?;
            Ok(Self {
                compositor,
                probes,
                target: target.context("Missing output layout")?,
                position: None,
                parked: None,
            })
        }

        /// Note where the user has the cursor. An open menu, an animation or a
        /// hidden cursor can keep the probe from being entered. The last known
        /// place is the best guess then.
        fn locate(&mut self, queue: &mut EventQueue<State>, state: &mut State) -> Result<()> {
            let q = queue.handle();
            state.entered = None;
            let everything = self.compositor.create_region(&q, ());
            everything.add(0, 0, i32::MAX, i32::MAX);
            for (surface, _) in &self.probes {
                surface.set_input_region(Some(&everything));
                surface.commit();
            }
            everything.destroy();
            for _ in 0..3 {
                queue.roundtrip(state)?;
                if state.entered.is_some() {
                    break;
                }
            }
            // Sent with the input that follows, so that lands on the app below.
            let nothing = self.compositor.create_region(&q, ());
            for (surface, _) in &self.probes {
                surface.set_input_region(Some(&nothing));
                surface.commit();
            }
            nothing.destroy();
            if let Some((entered, x, y)) = &state.entered
                && let Some((_, origin)) = self.probes.iter().find(|(s, _)| s == entered)
            {
                let here = (origin.0 + x, origin.1 + y);
                // Unless the user moved it, it is still where Skydive put it.
                if self
                    .parked
                    .is_none_or(|p| (p.0 - here.0).abs() + (p.1 - here.1).abs() > 1.0)
                {
                    self.position = Some(here);
                }
            }
            Ok(())
        }

        fn park(&mut self, x: u32, y: u32, width: u32, height: u32) {
            let ((left, top), (w, h)) = self.target;
            self.parked = Some((
                left + f64::from(x) * w / f64::from(width),
                top + f64::from(y) * h / f64::from(height),
            ));
        }

        fn restore(&mut self, pointer: &ZwlrVirtualPointerV1, time: u32) {
            if let (Some(from), Some(to)) = (self.parked.take(), self.position) {
                pointer.motion(time, to.0 - from.0, to.1 - from.1);
                pointer.frame();
            }
        }
    }

    /// A place in the captured image.
    #[derive(Deserialize)]
    struct Spot {
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        transform: OutputTransform,
    }

    #[derive(Deserialize)]
    #[serde(tag = "op", rename_all = "snake_case")]
    enum Input {
        /// Point somewhere and stay, for hovering and dragging.
        Move(Spot),
        Click {
            #[serde(flatten)]
            at: Spot,
            code: u32,
            count: u32,
        },
        Button {
            code: u32,
            down: bool,
        },
        Scroll {
            #[serde(flatten)]
            at: Spot,
            dx: i32,
            dy: i32,
        },
        Press {
            code: u32,
            mods: u32,
        },
        Key {
            code: u32,
            down: bool,
        },
        Modifiers {
            mods: u32,
        },
    }

    #[derive(Debug, Default, PartialEq, Eq)]
    enum PointerTarget {
        #[default]
        Desktop,
        Single(u32),
        Bound(u32),
        Invalid,
    }

    impl PointerTarget {
        fn named(version: u32, global: u32, output_count: usize) -> Result<Self> {
            if version >= 2 {
                return Ok(Self::Bound(global));
            }
            ensure!(
                output_count == 1,
                "Multiple outputs require virtual pointer protocol v2"
            );
            Ok(Self::Single(global))
        }

        fn registry_event(&mut self, event: wl_registry::Event) {
            match (&*self, event) {
                (Self::Single(id) | Self::Bound(id), wl_registry::Event::GlobalRemove { name })
                    if *id == name =>
                {
                    *self = Self::Invalid
                }
                (Self::Single(_), wl_registry::Event::Global { interface, .. })
                    if interface == "wl_output" =>
                {
                    *self = Self::Invalid
                }
                _ => {}
            }
        }

        fn check(&self) -> Result<()> {
            ensure!(
                *self != Self::Invalid,
                "Virtual pointer output removed or layout changed"
            );
            Ok(())
        }
    }

    // Invert Smithay's Transform::transform_point_in. Absolute coordinates include
    // the extent itself, so a reflected origin maps to width or height.
    fn inverse_transform(
        transform: OutputTransform,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> (u32, u32, u32, u32) {
        use OutputTransform::*;
        match transform {
            Normal => (x, y, w, h),
            Rotate90 => (y, w - x, h, w),
            Rotate180 => (w - x, h - y, w, h),
            Rotate270 => (h - y, x, h, w),
            Flipped => (w - x, y, w, h),
            Flipped90 => (y, x, h, w),
            Flipped180 => (x, h - y, w, h),
            Flipped270 => (h - y, w - x, h, w),
        }
    }

    #[derive(Parser)]
    struct Options {
        #[arg(long)]
        output: Option<String>,
    }

    pub(super) fn run() -> Result<ExitCode> {
        let options = Options::parse();
        let conn = Connection::connect_to_env()?;
        let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
        let mut state = State::default();
        let q = queue.handle();
        let seat: WlSeat = globals.bind(&q, 1..=7, ())?;
        let pointer_manager: ZwlrVirtualPointerManagerV1 = globals.bind(&q, 1..=2, ())?;
        let key_manager: ZwpVirtualKeyboardManagerV1 = globals.bind(&q, 1..=1, ())?;
        let output = if let Some(name) = options.output {
            WaylandOutputs::discover(&globals, &mut queue, &mut state)?;
            let (output, global) = state.outputs.named(&name)?;
            // A removal can arrive during discovery, before we know the target ID.
            state.target = globals.contents().with_list(|list| {
                let outputs = list.iter().filter(|g| g.interface == "wl_output");
                ensure!(
                    outputs.clone().any(|g| g.name == global),
                    "Output {name} disappeared during discovery"
                );
                PointerTarget::named(pointer_manager.version(), global, outputs.count())
            })?;
            matches!(state.target, PointerTarget::Bound(_)).then_some(output)
        } else {
            None
        };
        let mut map = tempfile::tempfile()?;
        let source = KEYMAP.to_bytes_with_nul();
        map.write_all(source)?;
        map.rewind()?;
        let pointer = if let Some(output) = output {
            pointer_manager.create_virtual_pointer_with_output(Some(&seat), Some(output), &q, ())
        } else {
            pointer_manager.create_virtual_pointer(Some(&seat), &q, ())
        };
        // Without it Skydive still works, but the cursor stays where it clicks.
        let home = match output.cloned() {
            Some(output) => Home::open(&globals, &mut queue, &mut state, &seat, &output)
                .inspect_err(|e| eprintln!("[INPUT] Cannot return the cursor: {e:#}"))
                .ok(),
            None => None,
        };
        let keyboard = key_manager.create_virtual_keyboard(&seat, &q, ());
        keyboard.keymap(1, map.as_fd(), source.len() as u32);
        Devices {
            pointer,
            keyboard,
            queue,
            state,
            home,
            hover: None,
            epoch: Instant::now(),
            held_buttons: BTreeSet::new(),
            held_keys: BTreeSet::new(),
            held_modifiers: 0,
        }
        .serve(io::BufReader::new(io::stdin()), io::stdout().lock())
    }

    struct Devices {
        pointer: ZwlrVirtualPointerV1,
        keyboard: ZwpVirtualKeyboardV1,
        queue: EventQueue<State>,
        state: State,
        home: Option<Home>,
        /// A move the cursor has yet to make, and when it is due.
        hover: Option<(Spot, Instant)>,
        epoch: Instant,
        held_buttons: BTreeSet<u32>,
        held_keys: BTreeSet<u32>,
        held_modifiers: u32,
    }

    impl Devices {
        fn serve(
            mut self,
            input: impl BufRead + Send + 'static,
            output: impl Write,
        ) -> Result<ExitCode> {
            let result = self.commands(input, output);
            let cleanup = self.release_all();
            self.keyboard.destroy();
            self.pointer.destroy();
            let flushed = self.queue.flush();
            cleanup?;
            flushed?;
            if let Err(error) = result {
                eprintln!("[INPUT] {error:#}");
                return Ok(ExitCode::from(2));
            }
            Ok(ExitCode::SUCCESS)
        }

        fn release_all(&mut self) -> Result<()> {
            let time = self.epoch.elapsed().as_millis() as u32;
            if !self.held_buttons.is_empty() {
                for &code in &self.held_buttons {
                    self.pointer.button(time, code, ButtonState::Released);
                }
                self.pointer.frame();
            }
            if let Some(home) = &mut self.home {
                home.restore(&self.pointer, time);
            }
            for &code in &self.held_keys {
                self.keyboard.key(time, code, 0);
            }
            self.keyboard.modifiers(0, 0, 0, 0);
            if let Err(e) = self.queue.roundtrip(&mut self.state) {
                self.queue.flush()?;
                return Err(e.into());
            }
            Ok(())
        }

        fn commands(
            &mut self,
            input: impl BufRead + Send + 'static,
            mut output: impl Write,
        ) -> Result<()> {
            self.queue.roundtrip(&mut self.state)?;
            self.state.target.check()?;
            writeln!(output, "ready")?;
            output.flush()?;
            let (send, lines) = mpsc::channel();
            thread::spawn(move || {
                for line in input.lines() {
                    if send.send(line).is_err() {
                        break;
                    }
                }
            });
            loop {
                let line = match &self.hover {
                    Some((_, due)) => {
                        lines.recv_timeout(due.saturating_duration_since(Instant::now()))
                    }
                    None => lines.recv().map_err(|_| RecvTimeoutError::Disconnected),
                };
                let line = match line {
                    Ok(line) => line?,
                    Err(RecvTimeoutError::Disconnected) => return Ok(()),
                    Err(RecvTimeoutError::Timeout) => {
                        self.queue.roundtrip(&mut self.state)?;
                        self.state.target.check()?;
                        self.hover_now()?;
                        self.queue.roundtrip(&mut self.state)?;
                        continue;
                    }
                };
                let input = serde_json::from_str(&line)?;
                let targeted = self.state.target != PointerTarget::Desktop
                    && matches!(
                        input,
                        Input::Move(_)
                            | Input::Click { .. }
                            | Input::Button { down: true, .. }
                            | Input::Scroll { .. }
                    );
                if targeted {
                    // Pick up removals that arrived while blocked on stdin.
                    self.queue.roundtrip(&mut self.state)?;
                    self.state.target.check()?;
                }
                self.apply(input)?;
                self.queue.roundtrip(&mut self.state)?;
                if targeted {
                    self.state.target.check()?;
                }
                writeln!(output, "ok")?;
                output.flush()?;
            }
        }

        fn hover_now(&mut self) -> Result<()> {
            match self.hover.take() {
                Some((at, _)) => self.move_to(at, self.epoch.elapsed().as_millis() as u32),
                None => Ok(()),
            }
        }

        /// Move Skydive's cursor, first noting where the user has it.
        fn move_to(&mut self, at: Spot, time: u32) -> Result<()> {
            let Spot {
                x,
                y,
                width,
                height,
                transform,
            } = at;
            ensure!(x < width && y < height, "position outside output");
            if let Some(home) = &mut self.home {
                // A pressed button keeps the cursor on one surface.
                if self.held_buttons.is_empty() {
                    home.locate(&mut self.queue, &mut self.state)?;
                }
                home.park(x, y, width, height);
            }
            let (x, y, width, height) = if matches!(self.state.target, PointerTarget::Bound(_)) {
                inverse_transform(transform, x, y, width, height)
            } else {
                (x, y, width, height)
            };
            self.pointer.motion_absolute(time, x, y, width, height);
            self.pointer.frame();
            Ok(())
        }

        /// Give the cursor back unless a pressed button still needs it.
        fn go_home(&mut self, time: u32) {
            if self.held_buttons.is_empty()
                && let Some(home) = &mut self.home
            {
                home.restore(&self.pointer, time);
            }
        }

        fn button(&mut self, code: u32, down: bool, time: u32) -> Result<()> {
            ensure!((272..=274).contains(&code), "unsupported pointer button");
            if self.held_buttons.contains(&code) == down {
                return Ok(());
            }
            let state = if down {
                ButtonState::Pressed
            } else {
                ButtonState::Released
            };
            self.pointer.button(time, code, state);
            self.pointer.frame();
            if down {
                self.held_buttons.insert(code);
            } else {
                self.held_buttons.remove(&code);
            }
            Ok(())
        }

        fn apply(&mut self, input: Input) -> Result<()> {
            let time = self.epoch.elapsed().as_millis() as u32;
            match input {
                Input::Move(at) if self.home.is_some() && self.held_buttons.is_empty() => {
                    self.hover = Some((at, Instant::now() + HOVER_DELAY));
                }
                Input::Move(at) => self.move_to(at, time)?,
                Input::Click { at, code, count } => {
                    self.hover = None;
                    self.move_to(at, time)?;
                    for _ in 0..count {
                        self.button(code, true, time)?;
                        self.button(code, false, time)?;
                    }
                    self.go_home(time);
                }
                Input::Button { code, down } => {
                    self.hover_now()?;
                    self.button(code, down, time)?;
                    if !down {
                        self.go_home(time);
                    }
                }
                Input::Scroll { at, dx, dy } => {
                    if dx == 0 && dy == 0 {
                        return Ok(());
                    }
                    self.hover = None;
                    self.move_to(at, time)?;
                    for (axis, steps) in [(Axis::VerticalScroll, dy), (Axis::HorizontalScroll, dx)]
                    {
                        if steps != 0 {
                            let distance = f64::from(steps) * 15.0;
                            self.pointer.axis_discrete(time, axis, distance, steps);
                        }
                    }
                    // Niri only attaches the source to an already started axis frame.
                    self.pointer.axis_source(AxisSource::Wheel);
                    self.pointer.frame();
                    self.go_home(time);
                }
                Input::Key { code, down } => {
                    if self.held_keys.contains(&code) == down {
                        return Ok(());
                    }
                    self.keyboard.key(time, code, u32::from(down));
                    if down {
                        self.held_keys.insert(code);
                    } else {
                        self.held_keys.remove(&code);
                    }
                }
                Input::Press { code, mods } => {
                    // Re-pressing a held key must leave it down.
                    let held = self.held_keys.contains(&code);
                    let keyboard = &self.keyboard;
                    keyboard.modifiers(self.held_modifiers | mods, 0, 0, 0);
                    keyboard.key(time, code, u32::from(!held));
                    keyboard.key(time, code, u32::from(held));
                    keyboard.modifiers(self.held_modifiers, 0, 0, 0);
                }
                Input::Modifiers { mods } => {
                    self.held_modifiers = mods;
                    self.keyboard.modifiers(mods, 0, 0, 0);
                }
            }
            Ok(())
        }
    }

    #[cfg(test)]
    mod wire {
        use super::*;
        use std::{io::Read, os::unix::net::UnixStream, thread};

        const DOWN: &str = r#"{"op":"button","code":272,"down":true}"#;
        const UP: &str = r#"{"op":"button","code":272,"down":false}"#;
        const CTRL: &str = r#"{"op":"modifiers","mods":4}"#;
        const W_DOWN: &str = r#"{"op":"key","code":17,"down":true}"#;
        const W_UP: &str = r#"{"op":"key","code":17,"down":false}"#;

        #[derive(Clone, Copy, PartialEq)]
        enum Fault {
            None,
            RemoveOn(&'static str),
            BrokenPipe,
        }

        // A private Wayland peer only needs registry binds and sync replies to
        // exercise real proxy requests, including their order relative to destroy.
        fn exercise(lines: &[&str], fault: Fault) -> Result<(ExitCode, Vec<String>)> {
            let (client, mut server) = UnixStream::pair()?;
            let (output, reader) = UnixStream::pair()?;
            let peer = thread::spawn(move || -> Result<Vec<String>> {
                let mut requests = Vec::new();
                let mut registry = 0;
                let mut bindings = Vec::new();
                let mut reader = Some(reader);
                let mut incoming = server.try_clone()?;
                let mut word = || -> io::Result<u32> {
                    let mut buf = [0; 4];
                    incoming.read_exact(&mut buf)?;
                    Ok(u32::from_ne_bytes(buf))
                };
                loop {
                    let id = word()?;
                    let header = word()?;
                    let opcode = (header & 0xffff) as usize;
                    let size = (header >> 16) / 4;
                    let args = (2..size).map(|_| word()).collect::<io::Result<Vec<_>>>()?;
                    if id == 1 {
                        if opcode == 1 {
                            registry = args[0];
                        } else {
                            // wl_callback.done
                            server.write_all(
                                &[args[0], 12 << 16, 0].map(u32::to_ne_bytes).concat(),
                            )?;
                        }
                    } else if id == registry {
                        bindings.push(*args.last().unwrap());
                    } else {
                        let interface = if id == bindings[0] {
                            ZwlrVirtualPointerV1::interface()
                        } else {
                            assert_eq!(id, bindings[1]);
                            ZwpVirtualKeyboardV1::interface()
                        };
                        let name = interface.requests[opcode].name;
                        if fault == Fault::RemoveOn(name) {
                            // wl_registry.global_remove
                            server.write_all(
                                &[registry, (12 << 16) | 1, 7].map(u32::to_ne_bytes).concat(),
                            )?;
                        }
                        if fault == Fault::BrokenPipe && name == "button" {
                            drop(reader.take());
                        }
                        requests.push(match name {
                            "button" | "key" => format!("{name} {} {}", args[1], args[2]),
                            "modifiers" => format!("mods {}", args[0]),
                            "axis_source" => format!("source {}", args[0]),
                            "axis_discrete" => format!("axis {} {}", args[1], args[3] as i32),
                            _ => name.to_owned(),
                        });
                        if name == "destroy" && id == bindings[0] {
                            return Ok(requests);
                        }
                    }
                }
            });
            let conn = Connection::from_socket(client)?;
            let (globals, queue) = registry_queue_init::<State>(&conn)?;
            let q = queue.handle();
            let devices = Devices {
                pointer: globals.registry().bind(1, 2, &q, ()),
                keyboard: globals.registry().bind(2, 1, &q, ()),
                queue,
                state: State {
                    target: PointerTarget::Bound(7),
                    ..State::default()
                },
                home: None,
                hover: None,
                epoch: Instant::now(),
                held_buttons: BTreeSet::new(),
                held_keys: BTreeSet::new(),
                held_modifiers: 0,
            };
            let result = devices.serve(io::Cursor::new(lines.join("\n")), output);
            drop(conn);
            Ok((result?, peer.join().unwrap()?))
        }

        #[test]
        fn every_exit_releases_the_press_before_destroy() -> Result<()> {
            for (last, fault) in [
                ("", Fault::None),
                ("{", Fault::None),
                (r#"{"op":"button","code":0,"down":true}"#, Fault::None),
                ("", Fault::RemoveOn("button")),
                ("", Fault::BrokenPipe),
            ] {
                let (result, requests) = exercise(&[CTRL, W_DOWN, DOWN, last], fault)?;
                let expected = if last.is_empty() && fault == Fault::None {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::from(2)
                };
                assert_eq!(result, expected);
                assert_eq!(
                    requests,
                    [
                        "mods 4",
                        "key 17 1",
                        "button 272 1",
                        "frame",
                        "button 272 0",
                        "frame",
                        "key 17 0",
                        "mods 0",
                        "destroy",
                        "destroy"
                    ]
                );
            }
            Ok(())
        }

        #[test]
        fn a_click_is_complete_and_leaves_nothing_held() -> Result<()> {
            let (result, requests) = exercise(
                &[
                    r#"{"op":"click","x":1,"y":2,"width":10,"height":10,"transform":"Normal","code":272,"count":2}"#,
                ],
                Fault::None,
            )?;
            assert_eq!(result, ExitCode::SUCCESS);
            assert_eq!(
                requests,
                [
                    "motion_absolute",
                    "frame",
                    "button 272 1",
                    "frame",
                    "button 272 0",
                    "frame",
                    "button 272 1",
                    "frame",
                    "button 272 0",
                    "frame",
                    "mods 0",
                    "destroy",
                    "destroy"
                ]
            );
            Ok(())
        }

        #[test]
        fn repeated_key_edges_are_idempotent() -> Result<()> {
            let (result, requests) = exercise(&[W_DOWN, W_DOWN, W_UP, W_UP, CTRL], Fault::None)?;
            assert_eq!(result, ExitCode::SUCCESS);
            assert_eq!(
                requests,
                [
                    "key 17 1", "key 17 0", "mods 4", "mods 0", "destroy", "destroy"
                ]
            );
            Ok(())
        }

        #[test]
        fn pressing_a_held_key_keeps_it_down_until_release() -> Result<()> {
            let (result, requests) = exercise(
                &[W_DOWN, r#"{"op":"press","code":17,"mods":1}"#, W_UP, CTRL],
                Fault::None,
            )?;
            assert_eq!(result, ExitCode::SUCCESS);
            assert_eq!(
                requests,
                [
                    "key 17 1", "mods 1", "key 17 0", "key 17 1", "mods 0", "key 17 0", "mods 4",
                    "mods 0", "destroy", "destroy"
                ]
            );
            Ok(())
        }

        #[test]
        fn releases_and_keyboard_survive_output_removal() -> Result<()> {
            let (result, requests) = exercise(
                &[
                    DOWN,
                    DOWN,
                    CTRL,
                    UP,
                    UP,
                    r#"{"op":"press","code":38,"mods":0}"#,
                    CTRL,
                ],
                Fault::RemoveOn("modifiers"),
            )?;
            assert_eq!(result, ExitCode::SUCCESS);
            assert_eq!(
                requests,
                [
                    "button 272 1",
                    "frame",
                    "mods 4",
                    "button 272 0",
                    "frame",
                    "mods 4",
                    "key 38 1",
                    "key 38 0",
                    "mods 4",
                    "mods 4",
                    "mods 0",
                    "destroy",
                    "destroy"
                ]
            );
            Ok(())
        }

        #[test]
        fn wheel_source_follows_nonempty_axes_only() -> Result<()> {
            let (result, requests) = exercise(
                &[
                    r#"{"op":"scroll","x":1,"y":2,"width":10,"height":10,"transform":"Normal","dx":0,"dy":0}"#,
                    r#"{"op":"scroll","x":1,"y":2,"width":10,"height":10,"transform":"Normal","dx":-1,"dy":2}"#,
                ],
                Fault::None,
            )?;
            assert_eq!(result, ExitCode::SUCCESS);
            assert_eq!(
                requests,
                [
                    "motion_absolute",
                    "frame",
                    "axis 0 2",
                    "axis 1 -1",
                    "source 0",
                    "frame",
                    "mods 0",
                    "destroy",
                    "destroy"
                ]
            );
            Ok(())
        }
    }

    #[test]
    fn named_pointer_requires_v2_for_multiple_outputs() -> Result<()> {
        assert_eq!(PointerTarget::named(1, 7, 1)?, PointerTarget::Single(7));
        assert!(PointerTarget::named(1, 7, 2).is_err());
        assert_eq!(PointerTarget::named(2, 7, 2)?, PointerTarget::Bound(7));
        Ok(())
    }

    #[test]
    fn output_removal_invalidates_only_its_pointer() -> Result<()> {
        for mut target in [PointerTarget::Single(7), PointerTarget::Bound(7)] {
            target.registry_event(wl_registry::Event::GlobalRemove { name: 8 });
            target.check()?;
            target.registry_event(wl_registry::Event::GlobalRemove { name: 7 });
            assert!(target.check().is_err());
        }
        let mut single = PointerTarget::Single(7);
        single.registry_event(wl_registry::Event::Global {
            name: 8,
            interface: "wl_output".into(),
            version: 4,
        });
        assert!(single.check().is_err());
        Ok(())
    }

    #[test]
    fn niri_pointer_inverts_logical_coordinates_and_extents() -> Result<()> {
        for (name, top_left, bottom_right) in [
            ("Normal", (3, 5, 120, 80), (113, 69, 120, 80)),
            ("90", (5, 117, 80, 120), (69, 7, 80, 120)),
            ("180", (117, 75, 120, 80), (7, 11, 120, 80)),
            ("270", (75, 3, 80, 120), (11, 113, 80, 120)),
            ("Flipped", (117, 5, 120, 80), (7, 69, 120, 80)),
            ("Flipped90", (5, 3, 80, 120), (69, 113, 80, 120)),
            ("Flipped180", (3, 75, 120, 80), (113, 11, 120, 80)),
            ("Flipped270", (75, 117, 80, 120), (11, 7, 80, 120)),
        ] {
            let transform = serde_json::from_value(serde_json::json!(name))?;
            assert_eq!(
                inverse_transform(transform, 3, 5, 120, 80),
                top_left,
                "{name}"
            );
            assert_eq!(
                inverse_transform(transform, 113, 69, 120, 80),
                bottom_right,
                "{name}"
            );
        }
        assert_eq!(
            inverse_transform(OutputTransform::Rotate180, 0, 0, 120, 80),
            (120, 80, 120, 80)
        );
        Ok(())
    }

    #[test]
    fn ctrl_alt_super_preserves_function_keys() {
        use xkbcommon::xkb;

        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let map = xkb::Keymap::new_from_string(
            &context,
            KEYMAP.to_str().unwrap().to_owned(),
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .unwrap();
        let mut state = xkb::State::new(&map);
        state.update_mask(4 | 8 | 64, 0, 0, 0, 0, 0);
        for (n, code) in (59..=68u32).chain([87, 88]).enumerate() {
            let sym = state.key_get_one_sym(xkb::Keycode::new(code + 8));
            assert_eq!(xkb::keysym_get_name(sym), format!("F{}", n + 1));
        }
    }
}
