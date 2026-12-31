#[cfg(test)]
use crate::cursor::Cursor;
use std::{
    collections::BTreeMap,
    env,
    sync::{Arc, Mutex, RwLock},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use image::{ImageFormat, RgbImage, codecs::jpeg::JpegEncoder, imageops::FilterType};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::watch;

use crate::{
    frame::{FrameEncoding, VideoFrame},
    ink::LabelChip,
    options::executable,
    process::{command, output, run},
    protocol::Screen,
    renderer::Renderer,
    shield::{Area, Shield},
};

pub type Dimensions = Arc<RwLock<(u32, u32)>>;
const GRIM_TIMEOUT: Duration = Duration::from_secs(3);
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Compositor {
    Niri,
    None,
}
fn env_non_empty(key: &str) -> bool {
    env::var_os(key).is_some_and(|v| !v.is_empty())
}

fn matching_sockets(display: &std::path::Path, ipc: &std::path::Path) -> Result<bool> {
    use rustix::net::{
        AddressFamily, SocketAddrUnix, SocketFlags, SocketType, UCred, connect, socket_with,
        sockopt::socket_peercred,
    };
    use std::{
        fs,
        os::unix::fs::{FileTypeExt, MetadataExt},
        path::Path,
    };

    fn peer(path: &Path) -> Result<UCred> {
        // Setting O_NONBLOCK after connect would hang on a full listen queue.
        let fd = socket_with(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
            None,
        )?;
        connect(&fd, &SocketAddrUnix::new(path)?)?;
        Ok(socket_peercred(&fd)?)
    }

    let a = fs::metadata(display)?;
    let b = fs::metadata(ipc)?;
    if !a.file_type().is_socket()
        || !b.file_type().is_socket()
        || (a.dev(), a.ino()) == (b.dev(), b.ino())
    {
        return Ok(false);
    }

    let a = peer(display)?;
    let b = peer(ipc)?;
    Ok(a.pid.as_raw_nonzero().get() > 0 && a.pid == b.pid && a.uid == b.uid)
}

fn niri_socket_present() -> Option<bool> {
    let path = env::var_os("NIRI_SOCKET").filter(|path| !path.is_empty())?;
    use std::path::PathBuf;
    let Some(display) = env::var_os("WAYLAND_DISPLAY").filter(|d| !d.is_empty()) else {
        return Some(false);
    };
    if env::var_os("WAYLAND_SOCKET").is_some() {
        return Some(false);
    }
    let mut display = PathBuf::from(display);
    if !display.is_absolute() {
        let Some(dir) = env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()) else {
            return Some(false);
        };
        display = PathBuf::from(dir).join(display);
    }
    Some(matching_sockets(&display, path.as_ref()).unwrap_or(false))
}
pub(crate) struct DisplayInfo {
    pub compositor: Compositor,
    pub niri_socket: Option<bool>,
}
pub(crate) fn current_compositor() -> Compositor {
    display_info().compositor
}
pub(crate) fn display_info() -> DisplayInfo {
    let niri_socket = niri_socket_present();
    let compositor = if niri_socket == Some(true) && executable("niri").is_some() {
        Compositor::Niri
    } else {
        Compositor::None
    };
    DisplayInfo {
        compositor,
        niri_socket,
    }
}
pub(crate) fn scale_screen(width: u32, height: u32) -> Result<Screen> {
    ensure!(
        (1..=65536).contains(&width) && (1..=65536).contains(&height),
        "Invalid monitor size"
    );
    let scaled_width = (f64::from(width) * 720.0 / f64::from(height)).round() as u32;
    ensure!(
        (2..=8192).contains(&scaled_width),
        "Unsupported display aspect ratio"
    );
    Ok(Screen {
        width: scaled_width.next_multiple_of(2),
        height: 720,
        ink: false,
    })
}

/// The size for a model that studies still pictures: the display's own, up to
/// 1920 pixels. Small targets get lost in Skydive's 720 lines.
pub(crate) fn still_screen(width: u32, height: u32) -> Screen {
    let scale = (1920.0 / f64::from(width.max(height))).min(1.0);
    let side = |n: u32| ((f64::from(n) * scale).round() as u32).next_multiple_of(2);
    Screen {
        width: side(width),
        height: side(height),
        ink: false,
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum OutputTransform {
    Normal,
    #[serde(rename = "90")]
    Rotate90,
    #[serde(rename = "180")]
    Rotate180,
    #[serde(rename = "270")]
    Rotate270,
    Flipped,
    Flipped90,
    Flipped180,
    Flipped270,
}

pub(super) struct GrimOutput<'a> {
    compositor: Compositor,
    name: &'a str,
    offset: (i32, i32),
    dimensions: (u32, u32),
    screen: Screen,
    transform: OutputTransform,
}

#[derive(Clone)]
pub struct Monitor {
    pub transform: OutputTransform,
    pub compositor: Compositor,
    pub output: Option<String>,
    pub logical_rect: Option<(i32, i32, u32, u32)>,
    #[cfg(test)]
    pub offset: (i32, i32),
    pub dimensions: Dimensions,
    pub screen: Screen,
}

impl Monitor {
    #[cfg(test)]
    pub(crate) fn default_for(compositor: Compositor) -> Self {
        Self {
            compositor,
            output: None,
            transform: OutputTransform::Normal,
            logical_rect: None,
            offset: (0, 0),
            dimensions: Arc::new(RwLock::new((1280, 720))),
            screen: Screen {
                width: 1280,
                height: 720,
                ink: false,
            },
        }
    }

    pub async fn detect(compositor: Compositor) -> Result<Self> {
        ensure!(
            compositor == Compositor::Niri,
            "Skipper requires a running Pond niri session and the niri CLI"
        );
        let target = Self::focused_output().await?;
        if !target.is_null()
            && let Some(output) = Self::niri(&target, None)?
        {
            return Ok(Self::grim_output(output));
        }
        let data = run("niri", &["msg", "-j", "outputs"]).await?;
        Self::niri_outputs(&data)
    }
    pub(super) async fn focused_output() -> Result<Value> {
        let data = run("niri", &["msg", "-j", "focused-output"]).await?;
        serde_json::from_str(&data).context("Invalid Niri focused output")
    }

    pub(super) fn niri_change(&self, target: &Value) -> Result<Option<Self>> {
        let output = Self::niri(target, None)?.context("Focused Niri output is disabled")?;
        Ok(self.niri_replacement(output))
    }

    pub(super) fn pinned_output<'a>(
        &self,
        outputs: &'a BTreeMap<String, Value>,
    ) -> Result<Option<GrimOutput<'a>>> {
        let name = self.output.as_deref().context("Missing Niri output name")?;
        match outputs.get(name) {
            Some(target) => Self::niri(target, Some(name)),
            None => Ok(None),
        }
    }

    pub(super) fn niri_replacement(&self, mut output: GrimOutput<'_>) -> Option<Self> {
        let (x, y) = output.offset;
        let (w, h) = output.dimensions;
        if self.output.as_deref() == Some(output.name)
            && self.logical_rect == Some((x, y, w, h))
            && self.transform == output.transform
        {
            return None;
        }
        output.screen = self.screen;
        Some(Self::grim_output(output))
    }

    fn niri_outputs(data: &str) -> Result<Self> {
        let outputs = serde_json::from_str(data)?;
        let first = Self::enabled_outputs(&outputs)?
            .into_iter()
            .next()
            .context("No enabled Niri output")?;
        Ok(Self::grim_output(first))
    }

    fn enabled_outputs(outputs: &BTreeMap<String, Value>) -> Result<Vec<GrimOutput<'_>>> {
        outputs
            .iter()
            .filter_map(|(name, output)| Self::niri(output, Some(name)).transpose())
            .collect()
    }

    pub(crate) fn niri_names(data: &str) -> Result<Vec<String>> {
        let outputs = serde_json::from_str(data)?;
        Ok(Self::enabled_outputs(&outputs)?
            .into_iter()
            .map(|output| output.name.to_owned())
            .collect())
    }

    fn niri<'a>(target: &'a Value, key: Option<&str>) -> Result<Option<GrimOutput<'a>>> {
        #[derive(Deserialize)]
        struct Logical {
            x: i32,
            y: i32,
            width: u32,
            height: u32,
            transform: OutputTransform,
        }
        let name = target["name"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("Missing Niri output name")?;
        ensure!(
            key.is_none_or(|key| key == name),
            "Mismatched Niri output name"
        );
        let logical = target
            .get("logical")
            .context("Missing Niri logical geometry")?;
        if logical.is_null() {
            return Ok(None);
        }
        ensure!(logical.is_object(), "Invalid Niri logical geometry");
        let logical = Logical::deserialize(logical).context("Invalid Niri logical geometry")?;
        Ok(Some(GrimOutput {
            compositor: Compositor::Niri,
            name,
            offset: (logical.x, logical.y),
            dimensions: (logical.width, logical.height),
            screen: scale_screen(logical.width, logical.height)?,
            transform: logical.transform,
        }))
    }

    fn grim_output(output: GrimOutput<'_>) -> Self {
        let GrimOutput {
            compositor,
            name,
            offset,
            dimensions: (w, h),
            screen,
            transform,
        } = output;
        println!(
            "[LINUX] {compositor:?} monitor {name}: {w}x{h} at {offset:?} -> {}x{}",
            screen.width, screen.height
        );
        Self {
            compositor,
            transform,
            output: Some(name.to_owned()),
            logical_rect: Some((offset.0, offset.1, w, h)),
            #[cfg(test)]
            offset,
            dimensions: Arc::new(RwLock::new((w, h))),
            screen,
        }
    }

    #[cfg(test)]
    pub fn position(&self, cursor: Cursor) -> (i32, i32) {
        let (x, y) = cursor.scale(self.screen, *self.dimensions.read().unwrap());
        let offset = self.offset;
        (x.saturating_add(offset.0), y.saturating_add(offset.1))
    }
}

#[derive(Clone)]
pub struct DisplayTarget {
    pub(crate) epoch: u64,
    pub(crate) monitor: Arc<Monitor>,
}

pub(crate) enum CaptureTarget {
    Linux(DisplayTarget),
    Fixed,
}

impl CaptureTarget {
    pub(crate) fn epoch(&self) -> u64 {
        match self {
            Self::Linux(target) => target.epoch,
            Self::Fixed => 0,
        }
    }
}

type Display = tokio::sync::watch::Receiver<Option<DisplayTarget>>;

#[derive(Clone)]
pub(crate) enum Source {
    #[cfg(test)]
    Unavailable(Arc<std::sync::atomic::AtomicUsize>),
    Sandbox(Renderer),
    Linux(Display),
}

pub(crate) const MAX_BANNER_CHARS: usize = 576;

fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

pub(crate) fn sanitize_banner_text(raw: &str) -> String {
    let mut out = String::new();
    for word in raw
        .split(|c: char| c.is_whitespace() || c.is_control() || is_bidi_control(c))
        .filter(|s| !s.is_empty())
    {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

fn bound_banner_text(raw: &str) -> Option<String> {
    let clean = sanitize_banner_text(raw);
    if clean.is_empty() {
        return None;
    }
    let mut chars = clean.chars();
    let bounded: String = chars.by_ref().take(MAX_BANNER_CHARS).collect();
    if chars.next().is_some() {
        Some(format!("{bounded}…"))
    } else {
        Some(bounded)
    }
}

struct CachedChip {
    canvas: (u32, u32),
    chip: Option<LabelChip>,
}

struct ActionBannerInner {
    text: String,
    color: &'static str,
    cached: Mutex<Option<CachedChip>>,
    #[cfg(test)]
    renders: std::sync::atomic::AtomicUsize,
}

#[derive(Clone)]
pub(crate) struct ActionBanner(Arc<ActionBannerInner>);

impl ActionBanner {
    pub(crate) fn new(text: &str, color: &'static str) -> Option<Self> {
        let text = bound_banner_text(text)?;
        Some(Self(Arc::new(ActionBannerInner {
            text,
            color,
            cached: Mutex::new(None),
            #[cfg(test)]
            renders: std::sync::atomic::AtomicUsize::new(0),
        })))
    }

    #[cfg(test)]
    pub(crate) fn text(&self) -> &str {
        &self.0.text
    }

    #[cfg(test)]
    fn render_count(&self) -> usize {
        self.0.renders.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) fn blend_rgb(&self, target: &mut RgbImage) {
        let canvas = target.dimensions();
        if canvas.0 == 0 || canvas.1 == 0 {
            return;
        }
        let mut guard = self.0.cached.lock().unwrap();
        let need_render = guard.as_ref().is_none_or(|c| c.canvas != canvas);
        if need_render {
            #[cfg(test)]
            self.0
                .renders
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let chip = match crate::ink::render_label_chip(
                canvas.0,
                canvas.1,
                (36.0, 94.0),
                &self.0.text,
                28.0,
                self.0.color,
            ) {
                Ok(chip) => Some(chip),
                Err(e) => {
                    eprintln!("[ACTION] Could not render action banner: {e:#}");
                    None
                }
            };
            *guard = Some(CachedChip { canvas, chip });
        }
        if let Some(chip) = guard.as_ref().and_then(|c| c.chip.as_ref()) {
            chip.blend_rgb(target);
        }
    }

    fn composite_jpeg(&self, jpeg: Vec<u8>) -> Result<Vec<u8>> {
        let mut rgb = image::load_from_memory_with_format(&jpeg, ImageFormat::Jpeg)?.into_rgb8();
        self.blend_rgb(&mut rgb);
        let mut encoded = Vec::new();
        JpegEncoder::new_with_quality(&mut encoded, 80).encode_image(&rgb)?;
        Ok(encoded)
    }
}

type BannerState = (u64, Option<ActionBanner>);

#[derive(Clone, Copy)]
struct StaleCheck<'a> {
    banner: &'a watch::Sender<BannerState>,
    expected: u64,
}

impl StaleCheck<'_> {
    fn is_stale(self) -> bool {
        self.banner.borrow().0 != self.expected
    }
}

pub(crate) struct BannerWatch(watch::Receiver<BannerState>);

impl BannerWatch {
    pub(crate) fn revision(&mut self) -> u64 {
        self.0.borrow_and_update().0
    }

    pub(crate) async fn changed(&mut self) -> Result<()> {
        self.0.changed().await.context("Banner unavailable")
    }
}

#[derive(Clone)]
pub struct Capture {
    source: Source,
    banner: watch::Sender<BannerState>,
    pub(super) shield: Option<Shield>,
}

impl Capture {
    pub(crate) fn new(source: Source) -> Self {
        Self {
            source,
            banner: watch::Sender::new((0, None)),
            shield: None,
        }
    }

    pub(crate) fn clear_banner(&self) -> u64 {
        let mut next = 0;
        self.banner.send_modify(|(revision, current)| {
            *revision += 1;
            *current = None;
            next = *revision;
        });
        next
    }

    pub(crate) fn has_banner(&self) -> bool {
        self.banner.borrow().1.is_some()
    }

    #[cfg(test)]
    pub(crate) fn banner_text(&self) -> Option<String> {
        self.banner.borrow().1.as_ref().map(|b| b.text().to_owned())
    }

    pub(crate) fn set_banner_if_unchanged(&self, expected: u64, banner: ActionBanner) -> bool {
        self.banner.send_if_modified(|(revision, current)| {
            if *revision != expected {
                return false;
            }
            *revision += 1;
            *current = Some(banner);
            true
        })
    }

    pub(crate) fn watch_banner(&self) -> BannerWatch {
        BannerWatch(self.banner.subscribe())
    }

    pub(crate) fn banner_revision(&self) -> u64 {
        self.banner.borrow().0
    }

    pub(crate) async fn display_changed(&mut self) -> Result<()> {
        if let Source::Linux(target) = &mut self.source {
            target.changed().await.context("Display unavailable")
        } else {
            std::future::pending().await
        }
    }

    pub(crate) fn current_epoch(&self) -> Option<u64> {
        match &self.source {
            Source::Linux(display) if display.is_closed() => None,
            Source::Linux(display) => display.borrow().as_ref().map(|target| target.epoch),
            _ => Some(0),
        }
    }

    pub(crate) async fn wait_target(&mut self) -> Result<CaptureTarget> {
        let Source::Linux(display) = &mut self.source else {
            return Ok(CaptureTarget::Fixed);
        };
        let target = display
            .wait_for(Option::is_some)
            .await
            .context("Display unavailable")?
            .clone()
            .unwrap();
        ensure!(!display.is_closed(), "Display unavailable");
        Ok(CaptureTarget::Linux(target))
    }

    /// The panel can cover the overlay even when it is hidden from capture.
    pub(super) fn panel_area(&self) -> Option<Area> {
        let Source::Linux(target) = &self.source else {
            return None;
        };
        let current = target.borrow();
        let output = current.as_ref()?.monitor.output.as_deref();
        self.shield.as_ref()?.area(output)
    }

    pub(crate) fn niri_output(&self) -> Result<Option<String>> {
        let Source::Linux(target) = &self.source else {
            return Ok(None);
        };
        ensure!(!target.is_closed(), "Display unavailable");
        let current = target.borrow();
        let monitor = &current.as_ref().context("Display unavailable")?.monitor;
        Ok(monitor
            .output
            .clone()
            .filter(|_| monitor.compositor == Compositor::Niri))
    }

    pub async fn jpeg(&self) -> Result<Vec<u8>> {
        Ok(self
            .frame(FrameEncoding::Jpeg)
            .await?
            .into_jpeg_bytes()?
            .to_vec())
    }

    pub(crate) async fn frame(&self, encoding: FrameEncoding) -> Result<VideoFrame> {
        let target = match &self.source {
            Source::Linux(display) => {
                ensure!(!display.is_closed(), "Display unavailable");
                CaptureTarget::Linux(display.borrow().clone().context("Display unavailable")?)
            }
            _ => CaptureTarget::Fixed,
        };
        let banner = self.banner.borrow().1.clone();
        self.source
            .frame(&target, banner, None, self.shield.as_ref(), encoding)
            .await?
            .context("Empty frame")
    }

    pub(crate) async fn frame_target(
        &self,
        target: &CaptureTarget,
        expected: u64,
        encoding: FrameEncoding,
    ) -> Result<Option<VideoFrame>> {
        let banner = self.banner.borrow().1.clone();
        self.source
            .frame(
                target,
                banner,
                Some(StaleCheck {
                    banner: &self.banner,
                    expected,
                }),
                self.shield.as_ref(),
                encoding,
            )
            .await
    }
}

impl Source {
    async fn frame(
        &self,
        target: &CaptureTarget,
        banner: Option<ActionBanner>,
        stale: Option<StaleCheck<'_>>,
        shield: Option<&Shield>,
        encoding: FrameEncoding,
    ) -> Result<Option<VideoFrame>> {
        let is_stale = || stale.is_some_and(StaleCheck::is_stale);
        match self {
            #[cfg(test)]
            Self::Unavailable(attempts) => {
                attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                anyhow::bail!("No display")
            }
            Self::Sandbox(renderer) => match encoding {
                FrameEncoding::NativeRaw => {
                    let mut rgb = renderer.raw_frame().await?;
                    if is_stale() {
                        return Ok(None);
                    }
                    if let Some(banner) = banner {
                        rgb = tokio::task::spawn_blocking(move || {
                            banner.blend_rgb(&mut rgb);
                            rgb
                        })
                        .await?;
                        if is_stale() {
                            return Ok(None);
                        }
                    }
                    return Ok(Some(VideoFrame::from_rgb_image(rgb)?));
                }
                FrameEncoding::Jpeg => {
                    let jpeg = renderer.frame().await?;
                    if is_stale() {
                        return Ok(None);
                    }
                    let Some(banner) = banner else {
                        return Ok(Some(VideoFrame::jpeg(jpeg)));
                    };
                    let composited =
                        tokio::task::spawn_blocking(move || banner.composite_jpeg(jpeg)).await??;
                    return Ok((!is_stale()).then(|| VideoFrame::jpeg(composited)));
                }
            },
            Self::Linux(_) => {
                let CaptureTarget::Linux(target) = target else {
                    bail!("Missing Linux display target");
                };
                let monitor = &target.monitor;
                capture_grim(monitor, banner, stale, shield, encoding).await
            }
        }
    }
}
/// A JPEG of the focused output, at the size Skydive sees.
pub(crate) async fn screenshot() -> Result<bytes::Bytes> {
    let monitor = Monitor::detect(current_compositor()).await?;
    capture_grim(&monitor, None, None, None, FrameEncoding::Jpeg)
        .await?
        .context("Empty frame")?
        .into_jpeg_bytes()
}

fn grim_command(format: ImageFormat) -> tokio::process::Command {
    let mut cmd = command("grim");
    match format {
        ImageFormat::Pnm => cmd.args(["-c", "-t", "ppm"]),
        _ => cmd.args(["-c", "-t", "jpeg", "-q", "75"]),
    };
    cmd
}

/// Whether niri leaves Skipper's panel out of captures. It then paints the dot
/// that the panel hangs from black.
async fn panel_invisible(monitor: &Monitor, shield: &Shield) -> bool {
    if let Some(invisible) = shield.invisible() {
        return invisible;
    }
    let (Some([x, y]), Some((left, top, ..))) = (
        shield.anchor(monitor.output.as_deref()),
        monitor.logical_rect,
    ) else {
        return false;
    };
    let region = format!("{},{} 2x2", left + x, top + y);
    let mut grim = command("grim");
    grim.args(["-t", "ppm", "-g", &region, "-"]);
    let Ok(dot) = output(&mut grim, GRIM_TIMEOUT).await else {
        return false;
    };
    let Ok(dot) = image::load_from_memory_with_format(&dot, ImageFormat::Pnm) else {
        return false;
    };
    let invisible = dot.into_rgb8().pixels().any(|pixel| pixel.0 == [0; 3]);
    println!("[SHIELD] Panel left out of captures: {invisible}");
    shield.set_invisible(invisible);
    invisible
}

async fn capture_grim(
    monitor: &Monitor,
    banner: Option<ActionBanner>,
    stale: Option<StaleCheck<'_>>,
    shield: Option<&Shield>,
    encoding: FrameEncoding,
) -> Result<Option<VideoFrame>> {
    ensure!(
        env_non_empty("WAYLAND_DISPLAY"),
        "Wayland display required for Linux capture"
    );
    let shield = match shield {
        Some(shield) if !panel_invisible(monitor, shield).await => Some(shield),
        _ => None,
    };
    let covered = || shield.and_then(|shield| shield.area(monitor.output.as_deref()));
    let before = covered();
    // Painting over the panel needs pixels, so don't compress them first.
    let format = if before.is_some() {
        ImageFormat::Pnm
    } else {
        ImageFormat::Jpeg
    };
    let mut cmd = grim_command(format);
    let scale = || monitor.screen.height as f64 / monitor.dimensions.read().unwrap().1 as f64;
    if let Some(output) = &monitor.output {
        cmd.arg("-o").arg(output).arg("-s").arg(scale().to_string());
    }
    let bytes = output(cmd.arg("-"), GRIM_TIMEOUT).await?;
    if stale.is_some_and(StaleCheck::is_stale) {
        return Ok(None);
    }
    // The panel may have moved while the picture was taken.
    let cover = match (before, covered()) {
        (Some(before), Some(after)) => Some(before.union(after)),
        (before, after) => before.or(after),
    };
    let screen = monitor.screen;
    let dimensions = None;
    let frame = tokio::task::spawn_blocking(move || {
        convert_frame(
            bytes,
            format,
            screen,
            dimensions,
            cover,
            banner.as_ref(),
            encoding,
        )
    })
    .await??;
    Ok(Some(frame))
}

fn encode_rgb_jpeg(rgb: &RgbImage, quality: u8) -> Result<Vec<u8>> {
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, quality).encode_image(rgb)?;
    Ok(jpeg)
}

pub(super) fn finish_rgb_frame(
    mut rgb: RgbImage,
    cover: Option<Area>,
    banner: Option<&ActionBanner>,
    encoding: FrameEncoding,
) -> Result<VideoFrame> {
    if let Some(cover) = cover {
        cover.paint(&mut rgb);
    }
    if let Some(banner) = banner {
        banner.blend_rgb(&mut rgb);
    }
    match encoding {
        FrameEncoding::NativeRaw => VideoFrame::from_rgb_image(rgb),
        FrameEncoding::Jpeg => Ok(VideoFrame::jpeg(encode_rgb_jpeg(&rgb, 80)?)),
    }
}

fn capture_dimensions(data: &[u8], format: ImageFormat) -> Result<(u32, u32)> {
    let source =
        image::ImageReader::with_format(std::io::Cursor::new(data), format).into_dimensions()?;
    ensure!(
        source.0 > 0
            && source.1 > 0
            && u64::from(source.0) * u64::from(source.1) <= 64 * 1024 * 1024,
        "Invalid capture dimensions"
    );
    Ok(source)
}

fn decode_rgb(data: &[u8], format: ImageFormat, screen: Screen) -> Result<RgbImage> {
    let image = image::load_from_memory_with_format(data, format)?;
    Ok(
        if (image.width(), image.height()) == (screen.width, screen.height) {
            image.into_rgb8()
        } else {
            image
                .resize_exact(screen.width, screen.height, FilterType::Triangle)
                .into_rgb8()
        },
    )
}

pub(crate) fn convert_frame(
    data: Vec<u8>,
    format: ImageFormat,
    screen: Screen,
    dimensions: Option<Dimensions>,
    cover: Option<Area>,
    banner: Option<&ActionBanner>,
    encoding: FrameEncoding,
) -> Result<VideoFrame> {
    let source = capture_dimensions(&data, format)?;
    let frame = if banner.is_none()
        && cover.is_none()
        && format == ImageFormat::Jpeg
        && source == (screen.width, screen.height)
        && data.ends_with(&[0xff, 0xd9])
    {
        VideoFrame::jpeg(data)
    } else {
        finish_rgb_frame(decode_rgb(&data, format, screen)?, cover, banner, encoding)?
    };
    if let Some(size) = dimensions {
        *size.write().unwrap() = source;
    }
    Ok(frame)
}

#[cfg(test)]
fn convert(
    data: Vec<u8>,
    format: ImageFormat,
    screen: Screen,
    dimensions: Option<Dimensions>,
    banner: Option<&ActionBanner>,
) -> Result<Vec<u8>> {
    Ok(convert_frame(
        data,
        format,
        screen,
        dimensions,
        None,
        banner,
        FrameEncoding::Jpeg,
    )?
    .into_jpeg_bytes()?
    .to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    async fn action_desktop() -> Result<crate::backend::Backend> {
        use crate::{backend::Backend, options::Options};
        use clap::Parser;
        let mut desktop = Backend::open(&Options::parse_from(["skipper", "--bar"])).await?;
        desktop.use_desktop_input_for_tests();
        Ok(desktop)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_clear_invalidates_an_in_flight_action() -> Result<()> {
        let mut desktop = action_desktop().await?;
        let dir = tempfile::tempdir()?;
        let release = dir.path().join("release");
        desktop.actions = serde_json::from_value(json!({
            "list": {"description":"List", "argv":["sh","-c",
                r#"while [ ! -f "$1" ]; do sleep 0.01; done; echo windows"#, "list", release]}
        }))?;
        let capture = desktop.capture.clone();
        let plain = capture.jpeg().await?;
        let list = json!({"type":"computer.text","text":"@ff list"});
        let mut action = std::pin::pin!(desktop.execute(&list));
        assert!(futures_util::poll!(&mut action).is_pending());
        capture.clear_banner();
        std::fs::write(release, "")?;
        action.await?;
        assert!(capture.jpeg().await? == plain);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn only_wait_and_sleep_preserve_action_output() -> Result<()> {
        let mut desktop = action_desktop().await?;
        desktop.actions = serde_json::from_value(json!({
            "list": {"description":"List", "argv":["sh","-c","echo windows"]}
        }))?;
        let capture = desktop.capture.clone();
        let plain = capture.jpeg().await?;
        let list = json!({"type":"computer.text","text":"@ff list"});
        desktop.execute(&list).await?;
        for kind in ["computer.wait", "computer.sleep"] {
            desktop.execute(&json!({"type":kind,"ms":0})).await?;
            assert!(capture.jpeg().await? != plain);
        }
        desktop.execute(&json!({"type":"computer.stop"})).await?;
        assert!(capture.jpeg().await? == plain);
        desktop.execute(&list).await?;
        desktop.reset().await?;
        assert!(capture.jpeg().await? == plain);
        Ok(())
    }

    #[test]
    fn banner_sanitizes_control_bidi_and_maliciously_long_text() -> Result<()> {
        for empty in ["", "   \n\t  ", "\0\x07\x1b", "\u{202E}\u{2066}\u{200F}"] {
            assert!(ActionBanner::new(empty, "cyan").is_none());
        }
        let malicious = format!("\0\u{202E}@ff evil\x07\n{}\0tail", "X".repeat(100 * 1024));
        let banner = ActionBanner::new(&malicious, "orange").context("expected banner")?;
        assert!(
            !banner
                .text()
                .chars()
                .any(|c| c.is_control() || is_bidi_control(c))
        );
        assert_eq!(banner.text().chars().count(), MAX_BANNER_CHARS + 1);
        assert!(banner.text().ends_with('…'));
        let image = RgbImage::from_pixel(1280, 720, image::Rgb([20, 24, 32]));
        let jpeg =
            finish_rgb_frame(image, None, Some(&banner), FrameEncoding::Jpeg)?.into_jpeg_bytes()?;
        assert!(jpeg.starts_with(&[0xff, 0xd8]));
        Ok(())
    }

    #[test]
    fn banner_chip_is_cached_and_blended_before_encoding() -> Result<()> {
        let banner = ActionBanner::new("@ff os • Linux x86_64", "cyan").context("banner")?;
        let screen = scale_screen(1280, 720)?;
        let plain_rgb = RgbImage::from_pixel(1280, 720, image::Rgb([16, 20, 28]));
        let plain_jpeg = encode_rgb_jpeg(&plain_rgb, 80)?;

        let mut last = Vec::new();
        for _ in 0..3 {
            last = finish_rgb_frame(plain_rgb.clone(), None, Some(&banner), FrameEncoding::Jpeg)?
                .into_jpeg_bytes()?
                .to_vec();
        }
        assert_eq!(banner.render_count(), 1);
        assert!(last != plain_jpeg);
        let decoded = image::load_from_memory(&last)?.into_rgb8();
        assert!(
            image::imageops::crop_imm(&decoded, 36, 94, 240, 65)
                .to_image()
                .pixels()
                .any(|p| p[1] > 145 && p[2] > 145 && p[0] < 100)
        );

        // Changing canvas dimensions invalidates the cached chip once.
        let small = Screen {
            width: 640,
            height: 360,
            ink: true,
        };
        let mut resized = RgbImage::new(small.width, small.height);
        banner.blend_rgb(&mut resized);
        assert_eq!(banner.render_count(), 2);

        // `convert` preserves exact JPEG bytes when no banner is active and blends when set.
        assert_eq!(
            convert(plain_jpeg.clone(), ImageFormat::Jpeg, screen, None, None)?,
            plain_jpeg
        );
        let with_banner = convert(
            plain_jpeg.clone(),
            ImageFormat::Jpeg,
            screen,
            None,
            Some(&banner),
        )?;
        assert!(with_banner != plain_jpeg);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn no_overlay_rejects_local_actions_without_setting_banner() -> Result<()> {
        let mut desktop = action_desktop().await?;
        desktop.renderer = None;
        desktop.screen.ink = false;
        let dir = tempfile::tempdir()?;
        let marker = dir.path().join("ran");
        desktop.actions = serde_json::from_value(json!({
            "touch": {"description":"Touch marker", "argv":["sh","-c",r#"touch "$1"; echo hi"#, "touch", marker]}
        }))?;
        let plain = desktop.capture.jpeg().await?;
        let err = desktop
            .execute(&json!({"type":"computer.text","text":"@ff touch"}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("overlay"));
        assert!(!marker.exists());
        assert!(!desktop.capture.has_banner());
        assert!(desktop.capture.jpeg().await? == plain);
        Ok(())
    }

    #[test]
    fn still_pictures_keep_the_display_size_up_to_a_limit() {
        for (display, expected) in [
            ((1920, 1200), (1920, 1200)),
            ((1366, 768), (1366, 768)),
            ((3840, 2160), (1920, 1080)),
            ((1440, 2560), (1080, 1920)),
            ((1707, 1067), (1708, 1068)),
        ] {
            let screen = still_screen(display.0, display.1);
            assert_eq!((screen.width, screen.height), expected);
        }
    }

    #[test]
    fn niri_uses_signed_logical_geometry_without_rescaling_or_rotating() -> Result<()> {
        let output = json!({"name":"DP-1", "logical":{
            "x":-1080, "y":-120, "width":1080, "height":1920, "scale":1.5, "transform":"90"
        }});
        let monitor = Monitor::grim_output(Monitor::niri(&output, None)?.unwrap());
        assert_eq!(monitor.transform, OutputTransform::Rotate90);
        assert_eq!(monitor.output.as_deref(), Some("DP-1"));
        assert_eq!(monitor.logical_rect, Some((-1080, -120, 1080, 1920)));
        assert_eq!(*monitor.dimensions.read().unwrap(), (1080, 1920));
        assert_eq!((monitor.screen.width, monitor.screen.height), (406, 720));
        assert_eq!(monitor.position(Cursor { x: 203, y: 360 }), (-540, 840));
        Ok(())
    }

    #[test]
    fn niri_switch_preserves_stream_and_checks_every_target_property() -> Result<()> {
        let mut target = json!({"name":"DP-1", "logical":{
            "x":0, "y":0, "width":1920, "height":1080, "transform":"Normal"
        }});
        let first = Monitor::grim_output(Monitor::niri(&target, None)?.unwrap());
        assert!(first.niri_change(&target)?.is_none());
        for invalid in [
            Value::Null,
            json!({"name":"DP-1","logical":null}),
            json!({}),
        ] {
            assert!(first.niri_change(&invalid).is_err());
        }
        target["name"] = json!("DP-2");
        let second = first.niri_change(&target)?.unwrap();
        target["logical"]["transform"] = json!("90");
        let rotated = second.niri_change(&target)?.unwrap();
        assert_eq!(rotated.transform, OutputTransform::Rotate90);
        target["logical"]["x"] = json!(-1080);
        let moved = rotated.niri_change(&target)?.unwrap();
        target["logical"]["width"] = json!(1080);
        target["logical"]["height"] = json!(1920);
        let portrait = moved.niri_change(&target)?.unwrap();
        assert_eq!((portrait.screen.width, portrait.screen.height), (1280, 720));
        assert_eq!(portrait.position(Cursor { x: 640, y: 360 }), (-540, 960));
        Ok(())
    }

    #[test]
    fn niri_fallback_skips_disabled_outputs_and_validates_geometry() -> Result<()> {
        let mut outputs = json!({
            "HDMI-A-1":{"name":"HDMI-A-1","logical":{"x":1920,"y":0,"width":1920,"height":1080,"transform":"Normal"}},
            "DP-2":{"name":"DP-2","logical":{"x":0,"y":0,"width":1920,"height":1080,"transform":"Normal"}},
            "DP-1":{"name":"DP-1","logical":null}
        });
        assert_eq!(
            Monitor::niri_outputs(&outputs.to_string())?
                .output
                .as_deref(),
            Some("DP-2")
        );
        for invalid in [
            json!({"logical":outputs["HDMI-A-1"]["logical"]}),
            json!({"name":"DP-2"}),
            json!({"name":"DP-2","logical":false}),
            json!({"logical":null}),
            json!({"name":"","logical":null}),
            json!({"name":"DP-2","logical":[0,0,1920,1080,"Normal"]}),
            json!({"name":"DP-1","logical":null}),
            json!({"name":"DP-1","logical":outputs["HDMI-A-1"]["logical"]}),
        ] {
            outputs["DP-2"] = invalid;
            assert!(Monitor::niri_outputs(&outputs.to_string()).is_err());
        }
        outputs["DP-2"] = json!({"name":"DP-2","logical":null});
        assert_eq!(
            Monitor::niri_outputs(&outputs.to_string())?.offset,
            (1920, 0)
        );
        outputs["DP-2"]["logical"] = outputs["HDMI-A-1"]["logical"].clone();
        outputs["HDMI-A-1"]["logical"]["transform"] = json!("unknown");
        assert!(Monitor::niri_outputs(&outputs.to_string()).is_err());
        outputs["HDMI-A-1"]["logical"]["transform"] = json!("Normal");
        outputs["HDMI-A-1"]["logical"]["width"] = json!(0);
        assert!(Monitor::niri_outputs(&outputs.to_string()).is_err());
        outputs["DP-2"]["logical"] = Value::Null;
        outputs["HDMI-A-1"]["logical"] = Value::Null;
        assert!(Monitor::niri_outputs(&outputs.to_string()).is_err());
        Ok(())
    }

    #[test]
    fn niri_requires_distinct_live_sockets_from_the_same_process() -> Result<()> {
        use std::{
            os::unix::{fs::symlink, net::UnixListener},
            process::Command,
        };

        if let Ok(desktop) = env::var("SKIPPER_SOCKET_TEST") {
            let _display = UnixListener::bind("display")?;
            let _ipc = matches!(desktop.as_str(), "niri" | "inherited")
                .then(|| UnixListener::bind("ipc"))
                .transpose()?;
            let expected = match desktop.as_str() {
                "GNOME" | "KDE" | "inherited" => Compositor::None,
                _ => Compositor::Niri,
            };
            assert_eq!(current_compositor(), expected);
            return Ok(());
        }

        for desktop in ["niri", "GNOME", "KDE", "inherited"] {
            let dir = tempfile::tempdir()?;
            let exe = env::current_exe()?;
            symlink(&exe, dir.path().join("niri"))?;
            let mut child = Command::new(exe);
            child
                .args(["--exact", std::thread::current().name().unwrap()])
                .current_dir(dir.path())
                .env_clear()
                .env("SKIPPER_SOCKET_TEST", desktop)
                .env("PATH", dir.path())
                .env("XDG_CURRENT_DESKTOP", desktop)
                .env("NIRI_SOCKET", "ipc")
                .env("WAYLAND_DISPLAY", dir.path().join("display"));
            if desktop == "inherited" {
                child.env("WAYLAND_SOCKET", "");
            }
            let _ipc = matches!(desktop, "GNOME" | "KDE")
                .then(|| UnixListener::bind(dir.path().join("ipc")))
                .transpose()?;
            assert!(child.status()?.success());
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn niri_rejects_dead_aliased_and_backlogged_sockets() -> Result<()> {
        use std::os::unix::net::{UnixListener, UnixStream};
        let dir = tempfile::tempdir()?;
        let display = dir.path().join("display");
        let ipc = dir.path().join("ipc");
        let _display = UnixListener::bind(&display)?;
        std::fs::hard_link(&display, &ipc)?;
        assert!(!matching_sockets(&display, &ipc)?);
        let dead = dir.path().join("dead");
        // A parallel fork can keep a dropped listener connectable until exec.
        tokio::net::UnixSocket::new_stream()?.bind(&dead)?;
        assert!(matching_sockets(&display, &dead).is_err());
        let full = dir.path().join("full");
        let socket = tokio::net::UnixSocket::new_stream()?;
        socket.bind(&full)?;
        let _listener = socket.listen(0)?;
        let _pending = UnixStream::connect(&full)?;
        assert!(matching_sockets(&display, &full).is_err());
        Ok(())
    }
}
