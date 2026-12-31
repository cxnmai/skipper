//! Keep rendering and platform overlay handles on one dedicated thread.
//! Each command is acknowledged after it has been applied to the sandbox or committed.
use std::{thread, time::Duration};

use anyhow::{Context, Result, bail};
use image::RgbImage;
use serde_json::Value;
use tokio::runtime::Handle;
use tokio::{
    sync::{mpsc, oneshot},
    time::timeout,
};

use crate::{ink::Tone, overlay::OutputTarget, protocol::Screen, sandbox::Sandbox, shield::Area};

#[derive(Debug, Default)]
pub struct Applied {
    pub step: u8,
    pub cleared: bool,
}

/// Keep safety events distinct from labels and confirmation prompts even when
/// they have the same tone or an empty message.
#[derive(Clone, Copy, Debug)]
pub(crate) enum StatusKind {
    Message(Tone),
    SafetyCheck,
    SafetyBlocked,
    SafetyFinished,
}

impl StatusKind {
    pub fn tone(self) -> Tone {
        match self {
            Self::Message(tone) => tone,
            Self::SafetyCheck => Tone::Warning,
            Self::SafetyBlocked => Tone::Error,
            Self::SafetyFinished => Tone::Info,
        }
    }
}
pub(crate) enum Request {
    Apply(Value, Option<Area>, oneshot::Sender<Result<Applied>>),
    Status(String, StatusKind, oneshot::Sender<Result<()>>),
    Visible(bool, oneshot::Sender<Result<()>>),
    Reset(oneshot::Sender<Result<()>>),
    #[cfg(target_os = "linux")]
    Retarget(String, oneshot::Sender<Result<()>>),
    #[cfg(target_os = "linux")]
    Typewriter(bool, oneshot::Sender<Result<()>>),
    Frame(oneshot::Sender<Result<Vec<u8>>>),
    RawFrame(oneshot::Sender<Result<RgbImage>>),
}

#[derive(Clone)]
pub struct Renderer {
    send: mpsc::Sender<Request>,
}

impl Renderer {
    pub(crate) fn is_closed(&self) -> bool {
        self.send.is_closed()
    }

    pub(crate) fn channel() -> (Self, mpsc::Receiver<Request>) {
        let (send, requests) = mpsc::channel(8);
        (Self { send }, requests)
    }

    pub fn sandbox(demo: bool) -> Result<Self> {
        let (renderer, mut requests) = Self::channel();
        thread::Builder::new()
            .name("sandbox".into())
            .spawn(move || {
                let mut sandbox = Sandbox::new(demo);
                while let Some(request) = requests.blocking_recv() {
                    match request {
                        Request::Apply(cmd, _, reply) => {
                            let _ = reply.send(sandbox.execute(&cmd));
                        }
                        Request::Frame(reply) => {
                            let _ = reply.send(sandbox.frame());
                        }
                        Request::RawFrame(reply) => {
                            let _ = reply.send(sandbox.render_rgb());
                        }
                        Request::Status(text, tone, reply) => {
                            sandbox.ink.set_status(text, tone.tone());
                            let _ = reply.send(Ok(()));
                        }
                        Request::Visible(_, reply) => {
                            let _ = reply.send(Err(anyhow::anyhow!(
                                "Overlay visibility toggle is not supported in sandbox mode"
                            )));
                        }
                        #[cfg(target_os = "linux")]
                        Request::Retarget(_, reply) | Request::Typewriter(_, reply) => {
                            let _ =
                                reply.send(Err(anyhow::anyhow!("Sandbox has no Wayland output")));
                        }
                        Request::Reset(reply) => {
                            sandbox = Sandbox::new(demo);
                            let _ = reply.send(Ok(()));
                        }
                    }
                }
            })?;
        Ok(renderer)
    }

    #[cfg(target_os = "linux")]
    pub async fn wayland(
        screen: Screen,
        target: Option<OutputTarget>,
        typewriter: bool,
    ) -> Result<Self> {
        let (renderer, requests) = Self::channel();
        let (started, ready) = oneshot::channel();
        let runtime = Handle::current();
        thread::Builder::new()
            .name("overlay".into())
            .spawn(move || {
                match crate::overlay::Overlay::open(screen, target.as_ref(), None, true, typewriter)
                {
                    Ok(overlay) => {
                        if started.send(Ok(())).is_ok()
                            && let Err(e) = runtime.block_on(overlay.run(screen, requests))
                        {
                            eprintln!("[OVERLAY] {e:#}");
                        }
                    }
                    Err(e) => {
                        let _ = started.send(Err(e));
                    }
                }
            })?;
        timeout(Duration::from_secs(4), ready)
            .await
            .context("Overlay startup timed out")???;
        Ok(renderer)
    }

    async fn request<T>(
        &self,
        message: impl FnOnce(oneshot::Sender<Result<T>>) -> Request,
    ) -> Result<T> {
        timeout(Duration::from_secs(3), async {
            let (reply, wait) = oneshot::channel();
            if self.send.send(message(reply)).await.is_err() {
                bail!("Renderer unavailable");
            }
            wait.await.context("Renderer closed")?
        })
        .await
        .context("Renderer timed out")?
    }

    pub async fn apply(&self, cmd: &Value) -> Result<Applied> {
        self.apply_avoiding(cmd, None).await
    }

    pub(crate) async fn apply_avoiding(&self, cmd: &Value, panel: Option<Area>) -> Result<Applied> {
        self.request(|reply| Request::Apply(cmd.clone(), panel, reply))
            .await
    }

    pub async fn status(&self, text: &str, tone: Tone) -> Result<()> {
        self.display_status(text, StatusKind::Message(tone)).await
    }
    pub(crate) async fn display_status(&self, text: &str, kind: StatusKind) -> Result<()> {
        self.request(|reply| Request::Status(text.to_owned(), kind, reply))
            .await
    }

    pub async fn set_visible(&self, visible: bool) -> Result<()> {
        self.request(|reply| Request::Visible(visible, reply)).await
    }

    #[cfg(target_os = "linux")]
    pub async fn set_typewriter(&self, enabled: bool) -> Result<()> {
        self.request(|reply| Request::Typewriter(enabled, reply))
            .await
    }

    pub async fn frame(&self) -> Result<Vec<u8>> {
        self.request(Request::Frame).await
    }

    pub(crate) async fn raw_frame(&self) -> Result<RgbImage> {
        self.request(Request::RawFrame).await
    }

    pub async fn retarget(&self, output: &str) -> Result<()> {
        #[cfg(target_os = "linux")]
        return self
            .request(|reply| Request::Retarget(output.to_owned(), reply))
            .await;
        #[cfg(not(target_os = "linux"))]
        bail!("Wayland output {output} is only supported on Linux")
    }

    pub async fn reset(&self) -> Result<()> {
        self.request(Request::Reset).await
    }
}
