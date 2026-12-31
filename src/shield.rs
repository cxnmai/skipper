//! Keeps Skydive out of Skipper's own panel. It can't see it, point at it, type
//! into it or open it, so it can't stop or steer the session it runs in.
//!
//! With `block-out-from "screen-capture"` set for the panel, niri leaves it out
//! of captures, and clicks go to what is behind it. Without that rule the panel
//! is painted over, and clicks on it are refused.
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Result, bail, ensure};
use image::{Rgb, RgbImage};
use serde::Deserialize;
use tokio::{
    sync::watch,
    time::{sleep, timeout},
};

const COVER: Rgb<u8> = Rgb([128, 128, 128]);
/// How long an app chosen in the launcher may take to start.
const LAUNCH: Duration = Duration::from_secs(2);
/// How long typing waits for the user to finish with the panel.
const PATIENCE: Duration = Duration::from_secs(20);
/// How long a newly opened panel may take to be on screen.
const SETTLE: Duration = Duration::from_millis(400);

/// Skydive tried to use the panel. It is told that the command failed.
#[derive(Debug)]
pub(crate) enum Refused {
    Pointer,
    Keyboard,
    /// A later command in the same batch.
    Skipped,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Pointer => "Skydive can't point at Skipper's panel",
            Self::Keyboard => "Skydive can't type while Skipper has the keyboard",
            Self::Skipped => "Skipped after a command aimed at Skipper's panel",
        })
    }
}

impl std::error::Error for Refused {}

/// Edges as fractions of the display. Empty while the panel is hidden.
#[derive(Clone, Copy, Debug, Default, PartialEq, Deserialize)]
pub(crate) struct Area {
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
}

impl Area {
    fn is_empty(self) -> bool {
        self.left >= self.right || self.top >= self.bottom
    }
    fn contains(self, x: f64, y: f64) -> bool {
        (self.left..=self.right).contains(&x) && (self.top..=self.bottom).contains(&y)
    }
    pub(crate) fn union(self, other: Self) -> Self {
        Self {
            left: self.left.min(other.left),
            top: self.top.min(other.top),
            right: self.right.max(other.right),
            bottom: self.bottom.max(other.bottom),
        }
    }
    /// Panel bounds rounded outwards in the overlay's video coordinates.
    pub(crate) fn rect(self, width: i32, height: i32) -> Option<tiny_skia::Rect> {
        let start = |edge: f64, size: i32| (edge * f64::from(size)).floor() as f32;
        let end = |edge: f64, size: i32| (edge * f64::from(size)).ceil() as f32;
        tiny_skia::Rect::from_ltrb(
            start(self.left, width),
            start(self.top, height),
            end(self.right, width),
            end(self.bottom, height),
        )
    }

    pub(crate) fn paint(self, image: &mut RgbImage) {
        let (width, height) = image.dimensions();
        let first = |edge: f64, size: u32| (edge * f64::from(size)).floor() as u32;
        let last = |edge: f64, size: u32| ((edge * f64::from(size)).ceil() as u32).min(size);
        let columns = first(self.left, width)..last(self.right, width);
        for y in first(self.top, height)..last(self.bottom, height) {
            for x in columns.clone() {
                image.put_pixel(x, y, COVER);
            }
        }
    }
}

/// Where the panel is, as it reports itself.
#[derive(Clone, Debug, Default, Deserialize)]
pub(crate) struct Panel {
    output: String,
    #[serde(flatten)]
    area: Area,
    /// The dot that niri paints black if it leaves the panel out of captures.
    anchor: [i32; 2],
    keyboard: bool,
    /// The passage it has opened, or 0.
    passing: u32,
}

#[derive(Default)]
struct State {
    launched: Option<Instant>,
    shown: Option<Instant>,
    invisible: Option<bool>,
}

#[derive(Clone, Default)]
pub(crate) struct Shield {
    panel: watch::Sender<Panel>,
    /// Numbered, so that a late answer can't pass for the current one.
    passage: watch::Sender<u32>,
    passages: Arc<AtomicU32>,
    state: Arc<Mutex<State>>,
}

impl Shield {
    pub(crate) fn update(&self, panel: Panel) {
        let mut state = self.state.lock().unwrap();
        if panel.area.is_empty() {
            state.shown = None;
        } else {
            state.shown.get_or_insert_with(Instant::now);
        }
        drop(state);
        self.panel.send_replace(panel);
    }
    /// Look again whether captures leave out the panel.
    pub(crate) fn reset(&self) {
        self.state.lock().unwrap().invisible = None;
    }
    /// Whether captures leave out the panel, once known.
    pub(crate) fn invisible(&self) -> Option<bool> {
        self.state.lock().unwrap().invisible
    }
    pub(crate) fn set_invisible(&self, invisible: bool) {
        self.state.lock().unwrap().invisible = Some(invisible);
    }
    /// Where to look for the black dot, once the panel is on screen.
    pub(crate) fn anchor(&self, output: Option<&str>) -> Option<[i32; 2]> {
        self.area(output)?;
        let shown = self.state.lock().unwrap().shown?;
        (shown.elapsed() > SETTLE).then(|| self.panel.borrow().anchor)
    }
    /// Asks the panel to let clicks through, or with 0 to stop.
    pub(crate) fn passage(&self) -> watch::Receiver<u32> {
        self.passage.subscribe()
    }
    pub(crate) fn close(&self) {
        self.passage
            .send_if_modified(|passage| std::mem::take(passage) != 0);
    }
    /// The part of this display that the panel covers.
    pub(crate) fn area(&self, output: Option<&str>) -> Option<Area> {
        let panel = self.panel.borrow();
        (output == Some(&panel.output) && !panel.area.is_empty()).then_some(panel.area)
    }
    pub(crate) fn covers(&self, output: Option<&str>, x: f64, y: f64) -> bool {
        self.area(output).is_some_and(|area| area.contains(x, y))
    }
    /// Let the next click through to what is behind the panel.
    pub(crate) async fn open(&self) -> Result<()> {
        ensure!(self.invisible() == Some(true), Refused::Pointer);
        if *self.passage.borrow() != 0 {
            return Ok(());
        }
        let passage = self.passages.fetch_add(1, Ordering::Relaxed) + 1;
        let mut panel = self.panel.subscribe();
        self.passage.send_replace(passage);
        let opened = panel.wait_for(|panel| panel.passing == passage);
        if timeout(Duration::from_secs(1), opened).await.is_err() {
            self.close();
            bail!(Refused::Pointer);
        }
        Ok(())
    }
    pub(crate) fn check_keyboard(&self) -> Result<()> {
        ensure!(!self.panel.borrow().keyboard, Refused::Keyboard);
        Ok(())
    }
    /// Give the user a while to finish with the panel.
    pub(crate) async fn keyboard_free(&self) {
        let mut panel = self.panel.subscribe();
        if panel.borrow().keyboard {
            let _ = timeout(PATIENCE, panel.wait_for(|panel| !panel.keyboard)).await;
            // niri then returns the keyboard to the window that had it.
            sleep(Duration::from_millis(100)).await;
        }
    }
    /// Skydive chose something in the launcher. It may have been Skipper.
    pub(crate) fn launch(&self) {
        self.state.lock().unwrap().launched = Some(Instant::now());
    }
    pub(crate) fn just_launched(&self) -> bool {
        let state = self.state.lock().unwrap();
        state.launched.is_some_and(|at| at.elapsed() < LAUNCH)
    }
}
