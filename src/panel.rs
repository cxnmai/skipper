//! Private, newline-delimited control channel between the Pond panel and the session.
use std::{env, path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    runtime::Handle,
    sync::{Notify, mpsc},
    task::JoinSet,
    time::timeout,
};
use tokio_util::sync::CancellationToken;

use crate::{
    auth::{self, SignInMethod, SignInProgress},
    backend::{
        Backend,
        capture::{Compositor, Monitor, current_compositor},
    },
    native,
    options::Options,
    protocol::Trace,
    session::{ConnectionState, ControlCommand, SessionEvent},
    single_instance::{self, AcquireOutcome},
    usage,
    wake::{WakeEvent, WakeHandle, WakeKind, WakePhase},
};

#[derive(Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
enum Command {
    Submit { text: String },
    Mic { enabled: bool },
    Pause { paused: bool },
    Confirm { id: String, approved: bool },
    Clear,
    Ink { visible: bool },
    Stop,
    Login,
    Usage,
    History,
    Quit,
}

fn shell() -> Result<PathBuf> {
    let exe = env::current_exe()?;
    let bin = exe.parent().context("No Skipper executable directory")?;
    for file in [
        bin.join("../share/skipper/qml/shell.qml"),
        bin.join("../../qml/shell.qml"),
    ] {
        if file.is_file() {
            return Ok(file);
        }
    }
    bail!("Skipper QML not found. Install the binaries and share/skipper/qml together.")
}

async fn output_name() -> Result<String> {
    Monitor::detect(current_compositor())
        .await?
        .output
        .context("No active niri output")
}

pub async fn run(opts: Options) -> Result<()> {
    ensure!(
        current_compositor() == Compositor::Niri,
        "Skipper needs a Pond niri session"
    );
    let activate = Arc::new(Notify::new());
    let _instance = if opts.allow_multiple {
        None
    } else {
        match single_instance::acquire_bar(&opts, &Handle::current())? {
            AcquireOutcome::ActivatedExisting => return Ok(()),
            AcquireOutcome::Primary(mut guard) => {
                let signal = activate.clone();
                guard.start_listener(&Handle::current(), Arc::new(move || signal.notify_one()))?;
                Some(guard)
            }
        }
    };
    let runtime = env::var_os("XDG_RUNTIME_DIR").context("Missing XDG_RUNTIME_DIR")?;
    let dir = tempfile::Builder::new()
        .prefix("skipper-")
        .tempdir_in(runtime)?;
    let path = dir.path().join("panel");
    let listener = UnixListener::bind(&path)?;
    let mut child = tokio::process::Command::new("qs")
        .arg("-p")
        .arg(shell()?)
        .env("SKIPPER_SOCKET", path)
        .env("SKIPPER_OUTPUT", output_name().await?)
        .env_remove("SKIPPER_ACCESS_TOKEN")
        .kill_on_drop(true)
        .spawn()
        .context("Starting Quickshell (qs)")?;
    let (socket, _) = tokio::select! {
        result = timeout(Duration::from_secs(10), listener.accept()) => result.context("Quickshell did not connect")??,
        status = child.wait() => bail!("Quickshell exited before opening the panel: {}", status?),
    };
    ensure!(
        socket.peer_cred()?.pid().map(|pid| pid as u32) == child.id(),
        "Unexpected panel process"
    );
    drop(listener);
    let result = serve(opts, socket, activate).await;
    let _ = child.kill().await;
    result
}

struct Active {
    control: mpsc::Sender<ControlCommand>,
    cancel: CancellationToken,
}

enum Event {
    Update(Value),
    Command(Command),
    Ended(Result<()>),
    Login(Result<()>),
}

fn session_update(event: SessionEvent) -> Option<Value> {
    use SessionEvent::*;
    Some(match event {
        State(ConnectionState::Connected) => json!({"state":"connected"}),
        Working(working) => json!({"working":working}),
        Status { text, .. } => json!({"status":text}),
        Reply(text) => json!({"reply":text}),
        ConfirmPrompt(request) => {
            json!({"confirmation":request.map(|r|json!({"id":r.command_id,"title":r.title,"detail":r.detail}))})
        }
        ActionsPaused(paused) => json!({"paused":paused}),
        OverlayVisible(visible) => json!({"ink":visible}),
        MicLevel(level) => json!({"level":level}),
        Cleared => json!({"reply":""}),
        Planner(status) => json!({"status":status.text}),
        Log(message) if message.starts_with("Command failed:") || message.contains("failed:") => {
            json!({"error":message})
        }
        _ => return None,
    })
}

fn start(mut opts: Options, voice: bool, events: mpsc::UnboundedSender<Event>) -> Active {
    opts.set_mic(voice);
    let (control, commands) = mpsc::channel(32);
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    tokio::spawn(async move {
        let (observer, mut updates) = mpsc::unbounded_channel();
        let session = async {
            let trace = Trace::open(opts.trace.as_deref())?;
            let backend = tokio::select! {
                result = Backend::open(&opts) => result?,
                _ = stop.cancelled() => return Ok(()),
            };
            native::run_controlled(&opts, backend, trace, commands, observer, stop).await
        };
        let forward = async {
            while let Some(update) = updates.recv().await {
                if let Some(value) = session_update(update) {
                    let _ = events.send(Event::Update(value));
                }
            }
        };
        let (result, ()) = tokio::join!(session, forward);
        let _ = events.send(Event::Ended(result));
    });
    Active { control, cancel }
}

async fn serve(opts: Options, socket: UnixStream, activate: Arc<Notify>) -> Result<()> {
    let (read, mut write) = socket.into_split();
    let mut lines = BufReader::new(read).lines();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (wake_tx, mut wake_rx) = mpsc::unbounded_channel();
    let wake = opts.wake_word_enabled().then(|| {
        WakeHandle::start(
            opts.wake_config(),
            opts.mic_device(),
            WakePhase::Standby,
            wake_tx,
        )
    });
    let mut signed_in = auth::inspect_status_for(&opts.accounts)
        .await
        .is_signed_in();
    let mut active: Option<Active> = None;
    let mut login = None::<CancellationToken>;
    let mut checks = JoinSet::new();
    let cancel_checks = CancellationToken::new();
    let mut buffer = Vec::new();
    let mic_available = opts.audio_input.is_none() && crate::options::default_mic_available();
    tx.send(Event::Update(json!({
        "signedIn": signed_in,
        "account": opts.accounts.label(),
        "canMic": mic_available,
        "hasInk": opts.overlay(),
        "hasHistory": opts.task_memory_enabled(),
        "systemAudio": opts.system_audio(),
        "wake": wake.is_some()
    })))?;
    let result: Result<()> = async {
        let interrupt = crate::interrupt();
        tokio::pin!(interrupt);
        loop {
            let message = tokio::select! {
                signal = &mut interrupt => return signal,
                _ = activate.notified() => Event::Update(json!({"activate":output_name().await?})),
                Some(event) = rx.recv() => event,
                Some(_) = checks.join_next() => continue,
                line = lines.next_line() => Event::Command(match line? {
                    Some(line) => serde_json::from_str(&line)?,
                    None => Command::Quit,
                }),
                Some(event) = wake_rx.recv() => match event {
                    WakeEvent::Triggered(d) if d.kind == WakeKind::Start && active.is_none() => Event::Command(Command::Mic { enabled:true }),
                    WakeEvent::Triggered(d) if d.kind == WakeKind::Stop => Event::Command(Command::Stop),
                    WakeEvent::Error(error) => Event::Update(json!({"wake":false,"error":error})),
                    _ => continue,
                }
            };
            let value = match message {
                Event::Command(command) => match command {
                        Command::Quit => return Ok(()),
                        Command::Stop => {
                            if let Some(session) = &active { session.cancel.cancel(); }
                            if let Some(cancel) = &login { cancel.cancel(); }
                            continue;
                        }
                        Command::Login if login.is_none() && active.is_none() => {
                            let cancel = CancellationToken::new();
                            login = Some(cancel.clone());
                            let events = tx.clone();
                            let accounts = opts.accounts.clone();
                            tokio::spawn(async move {
                                let result = auth::sign_in_for(&accounts, SignInMethod::Auto, cancel, |progress| {
                                    if let SignInProgress::DeviceCode { user_code, verification_url } = progress {
                                        let _ = events.send(Event::Update(json!({"status":format!("Enter {user_code} at {verification_url}")})));
                                    }
                                }).await;
                                let _ = events.send(Event::Login(result.map(|_| ())));
                            });
                            json!({"state":"login","status":"Finish signing in in your browser"})
                        }
                        Command::Login => continue,
                        Command::History => {
                            if !signed_in || !opts.task_memory_enabled() || active.is_some() || login.is_some() {continue;}
                            let events = tx.clone();
                            let accounts = opts.accounts.clone();
                            checks.spawn(async move {
                                let text = match crate::protocol::browse_task_memory(accounts, false, None).await {
                                    Ok(list) if list.rows.is_empty() => "No local history".into(),
                                    Ok(list) => list.rows.iter().map(|(kind, title)| format!("{kind} · {title}")).collect::<Vec<_>>().join("\n"),
                                    Err(e) => format!("Could not read local history: {e:#}"),
                                };
                                let _ = events.send(Event::Update(json!({"history":text})));
                            });
                            continue;
                        }
                        Command::Usage => {
                            if !checks.is_empty() {continue;}
                            let events = tx.clone();
                            let accounts = opts.accounts.clone();
                            let cancel = cancel_checks.clone();
                            checks.spawn(async move {
                                let text = usage::fetch(&accounts, &cancel).await.map(|u|u.to_string()).unwrap_or_else(|_|"Usage unavailable".into());
                                let _ = events.send(Event::Update(json!({"usage":text})));
                            });
                            continue;
                        }
                        _ if login.is_some() => continue,
                        _ if !signed_in => json!({"error":"Sign in with ChatGPT to start"}),
                        _ => {
                            let voice = matches!(command, Command::Mic{enabled:true});
                            if voice && !mic_available {continue;}
                            let mut update = json!({});
                            if active.is_none() {
                                if !voice && !matches!(&command,Command::Submit{text} if !text.trim().is_empty()) {continue;}
                                if let Some(handle) = &wake { handle.set_phase(WakePhase::Active); }
                                active = Some(start(opts.clone(), voice, tx.clone()));
                                update = json!({"state":"connecting","mic":voice,"ink":opts.overlay()});
                                if voice { tx.send(Event::Update(update))?; continue; }
                            }
                            let session = active.as_ref().unwrap();
                            let action = match command {
                                Command::Submit{text} => {update["submitted"]=json!(true); ControlCommand::SubmitText(text)},
                                Command::Mic{enabled} => {update["mic"]=json!(enabled);ControlCommand::Mic(enabled)},
                                Command::Pause{paused} => ControlCommand::PauseActions(paused),
                                Command::Clear => ControlCommand::ClearOverlay,
                                Command::Ink{visible} => ControlCommand::SetOverlayVisible(visible),
                                Command::Confirm{id,approved} => ControlCommand::ConfirmResponse{command_id:id, approved},
                                _ => unreachable!(),
                            };
                            if session.control.try_send(action).is_err() {update=json!({"error":"Session busy. Try again."});}
                            update
                        }
                },
                Event::Update(value) => value,
                Event::Ended(result) => {
                    active = None;
                    if let Some(handle) = &wake {handle.set_phase(WakePhase::Standby);}
                    json!({"state":"idle","error":result.err().map(|e|format!("{e:#}"))})
                }
                Event::Login(result) => {
                    login = None;
                    signed_in = auth::inspect_status_for(&opts.accounts).await.is_signed_in();
                    json!({"state":"idle","signedIn":signed_in,"error":result.err().map(|e|format!("{e:#}"))})
                }
            };
            buffer.clear();
            serde_json::to_writer(&mut buffer, &value)?;
            buffer.push(b'\n');
            write.write_all(&buffer).await?;
        }
    }.await;
    if let Some(cancel) = login {
        cancel.cancel();
    }
    if let Some(session) = active {
        session.cancel.cancel();
        while let Some(event) = rx.recv().await {
            if matches!(event, Event::Ended(_)) {
                break;
            }
        }
    }
    if let Some(handle) = wake {
        handle.stop().await;
    }
    usage::finish_checks(&cancel_checks, &mut checks).await;
    result
}
