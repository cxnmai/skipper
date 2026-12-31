//! Private, newline-delimited control channel between the Pond panel and the session.
use std::{env, path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    runtime::Handle,
    sync::mpsc,
    task::JoinSet,
    time::{Instant, sleep_until, timeout},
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
    shield::{Panel, Shield},
    single_instance::{self, AcquireOutcome, Signal},
    usage,
    wake::{WakeEvent, WakeHandle, WakeKind, WakePhase},
};

/// How long a panel opened for an agent stays around for its next request.
const BACKGROUND_LINGER: Duration = Duration::from_secs(30);

/// A request from `skipper mcp`. Closing its connection ends the session.
#[derive(Deserialize, serde::Serialize)]
pub(crate) struct AgentRequest {
    pub client: String,
    pub text: String,
}

#[derive(Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
enum Command {
    Submit { text: String },
    Mic { enabled: bool },
    Pause { paused: bool },
    Confirm { id: String, approved: bool },
    Panel(Panel),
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
    if opts.stencil_model().is_some() {
        crate::driver::stencil_key()?;
    }
    ensure!(
        current_compositor() == Compositor::Niri,
        "Skipper needs a Pond niri session"
    );
    let (signal, signals) = mpsc::unbounded_channel();
    let _instance = if opts.allow_multiple {
        None
    } else {
        match single_instance::acquire_bar(&opts)? {
            AcquireOutcome::AlreadyRunning => return Ok(()),
            AcquireOutcome::Primary(mut guard) => {
                let signal = signal.clone();
                guard.start_listener(
                    &Handle::current(),
                    Arc::new(move |received| {
                        let _ = signal.send(received);
                    }),
                )?;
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
        .env("SKIPPER_HIDDEN", if opts.background { "1" } else { "" })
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
    let result = serve(opts, socket, signals).await;
    let _ = child.kill().await;
    result
}

struct Active {
    control: mpsc::Sender<ControlCommand>,
    cancel: CancellationToken,
}

enum Event {
    Update(Value),
    /// Something Skydive did, for the agent that asked.
    Action(Value),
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
        Pointer { output, x, y, down } => {
            json!({"pointer":{"output":output,"x":x,"y":y,"down":down}})
        }
        Cleared => json!({"reply":""}),
        Planner(status) => json!({"status":status.text}),
        Log(message) if message.starts_with("Command failed:") || message.contains("failed:") => {
            json!({"error":message})
        }
        _ => return None,
    })
}

fn start(
    mut opts: Options,
    voice: bool,
    events: mpsc::UnboundedSender<Event>,
    shield: Shield,
) -> Active {
    opts.set_mic(voice);
    shield.reset();
    let (control, commands) = mpsc::channel(32);
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    tokio::spawn(async move {
        let (observer, mut updates) = mpsc::unbounded_channel();
        let session = async {
            let trace = Trace::open(opts.trace.as_deref())?;
            let mut backend = tokio::select! {
                result = Backend::open(&opts) => result?,
                _ = stop.cancelled() => return Ok(()),
            };
            backend.shield(shield);
            native::run_controlled(&opts, backend, trace, commands, observer, stop).await
        };
        let forward = async {
            while let Some(update) = updates.recv().await {
                if let SessionEvent::Action(action) = update {
                    let _ = events.send(Event::Action(action));
                } else if let Some(value) = session_update(update) {
                    let _ = events.send(Event::Update(value));
                }
            }
        };
        let (result, ()) = tokio::join!(session, forward);
        let _ = events.send(Event::Ended(result));
    });
    Active { control, cancel }
}

/// Relay session updates to an agent, and end the session if it hangs up.
fn attach(stream: UnixStream, cancel: CancellationToken) -> mpsc::UnboundedSender<Value> {
    let (updates, mut queue) = mpsc::unbounded_channel::<Value>();
    tokio::spawn(async move {
        let (mut read, mut write) = stream.into_split();
        let forward = async {
            while let Some(update) = queue.recv().await {
                if write
                    .write_all(format!("{update}\n").as_bytes())
                    .await
                    .is_err()
                {
                    cancel.cancel();
                    break;
                }
            }
        };
        let hangup = async {
            let _ = tokio::io::copy(&mut read, &mut tokio::io::sink()).await;
            cancel.cancel();
            std::future::pending::<()>().await;
        };
        tokio::select! {
            () = forward => {}
            () = hangup => {}
        }
    });
    updates
}

async fn serve(
    opts: Options,
    socket: UnixStream,
    mut signals: mpsc::UnboundedReceiver<Signal>,
) -> Result<()> {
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
    let stencil = opts.stencil_model().is_some();
    let mut signed_in = stencil
        || auth::inspect_status_for(&opts.accounts)
            .await
            .is_signed_in();
    let shield = Shield::default();
    let mut passage = shield.passage();
    let mut active: Option<Active> = None;
    let mut agent: Option<mpsc::UnboundedSender<Value>> = None;
    let mut background = opts.background;
    let mut linger = Instant::now() + BACKGROUND_LINGER;
    let mut login = None::<CancellationToken>;
    let mut checks = JoinSet::new();
    let cancel_checks = CancellationToken::new();
    let mut buffer = Vec::new();
    let mic_available =
        opts.audio_input.is_none() && !opts.llm() && crate::options::default_mic_available();
    tx.send(Event::Update(json!({
        "signedIn": signed_in,
        "account": if stencil { "OMP Pass" } else { opts.accounts.label() },
        "chatgpt": !stencil,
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
                _ = sleep_until(linger), if background && active.is_none() => return Ok(()),
                Some(signal) = signals.recv() => match signal {
                    // Skydive picked Skipper in the launcher.
                    Signal::Activate if active.is_some() && shield.just_launched() => continue,
                    Signal::Activate => {
                        background = false;
                        Event::Update(json!({"activate":output_name().await?}))
                    }
                    Signal::Request(line, stream) => {
                        if !signed_in {
                            signed_in = auth::inspect_status_for(&opts.accounts).await.is_signed_in();
                        }
                        let request = serde_json::from_str::<AgentRequest>(&line);
                        let refusal = match &request {
                            Err(_) => Some("Skipper did not understand the request. Update and restart it"),
                            Ok(_) if active.is_some() || login.is_some() => Some("Skipper is already in use. Wait for the current session to end"),
                            Ok(_) if !signed_in => Some("Skipper is not signed in. Ask the user to open Skipper and sign in with ChatGPT"),
                            Ok(_) => None,
                        };
                        let (Ok(request), None) = (request, refusal) else {
                            let _ = attach(stream, CancellationToken::new()).send(json!({"state":"idle","error":refusal}));
                            continue;
                        };
                        if let Some(handle) = &wake { handle.set_phase(WakePhase::Active); }
                        let session = start(opts.clone().for_agent(), false, tx.clone(), shield.clone());
                        session.control.try_send(ControlCommand::SubmitText(request.text))?;
                        agent = Some(attach(stream, session.cancel.clone()));
                        active = Some(session);
                        // Show the session on the display it is about to control.
                        Event::Update(json!({
                            "output": output_name().await?, "agent": request.client,
                            "state": "connecting", "mic": false, "ink": true, "working": true
                        }))
                    }
                },
                Some(event) = rx.recv() => event,
                Ok(()) = passage.changed() => {
                    Event::Update(json!({"pass":*passage.borrow_and_update()}))
                }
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
            if let Event::Command(Command::Quit | Command::Stop) = &message
                && let Some(agent) = &agent
            {
                let _ = agent.send(json!({"stopped":true}));
            }
            let mut value = match message {
                Event::Command(command) => match command {
                        Command::Quit => return Ok(()),
                        Command::Panel(panel) => {
                            shield.update(panel);
                            continue;
                        }
                        Command::Stop => {
                            if let Some(session) = &active { session.cancel.cancel(); }
                            if let Some(cancel) = &login { cancel.cancel(); }
                            continue;
                        }
                        Command::Login if !stencil && login.is_none() && active.is_none() => {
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
                        Command::Usage if stencil => continue,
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
                                active = Some(start(opts.clone(), voice, tx.clone(), shield.clone()));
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
                Event::Action(action) => {
                    if let Some(agent) = &agent {
                        let _ = agent.send(json!({"action":action}));
                    }
                    continue;
                }
                Event::Ended(result) => {
                    active = None;
                    linger = Instant::now() + BACKGROUND_LINGER;
                    if let Some(handle) = &wake {handle.set_phase(WakePhase::Standby);}
                    json!({"state":"idle","error":result.err().map(|e|format!("{e:#}"))})
                }
                Event::Login(result) => {
                    login = None;
                    signed_in = auth::inspect_status_for(&opts.accounts).await.is_signed_in();
                    json!({"state":"idle","signedIn":signed_in,"error":result.err().map(|e|format!("{e:#}"))})
                }
            };
            if let Some(updates) = &agent {
                let _ = updates.send(value.clone());
                if value["state"] == "idle" {
                    // The agent reports its own failures.
                    agent = None;
                    value["error"] = Value::Null;
                }
            }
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
