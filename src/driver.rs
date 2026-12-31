//! An ordinary vision model in Skydive's place.
//!
//! It sits where `skipper-rtc` does and speaks the same packets, so commands go
//! through the same executor, pause, panel shield and approval prompt. The model
//! looks at a still picture, answers with a few steps, and looks again.
use std::{
    collections::VecDeque,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use base64::{Engine as _, prelude::BASE64_STANDARD};
use image::RgbImage;
use serde_json::{Value, json};
use tokio::{
    sync::{mpsc, watch},
    time::{sleep, timeout},
};

use crate::{
    auth,
    frame::VideoFrame,
    options::{Mode, Options},
    process,
    protocol::{SESSION_CONTEXT_UPDATE, Screen, Trace},
    session::{Incoming, Packet},
};

mod gate;
mod model;
use model::{Action, Model, Op, Status, Turn};

const MAX_TURNS: usize = 80;
/// Older pictures are dropped. The steps and notes that followed them stay.
const PICTURES: usize = 2;
/// How long an app may take to react before the model is asked what to do.
const REACT: Duration = Duration::from_millis(700);
/// How long the screen may keep moving before it is shown to the model anyway.
const SETTLE: Duration = Duration::from_millis(1500);
/// How long the panel may take to hand the keyboard back after an approval.
const HAND_BACK: Duration = Duration::from_secs(1);

struct Frame {
    seq: u64,
    image: VideoFrame,
    pixels: OnceLock<Option<RgbImage>>,
}

impl Frame {
    fn pixels(&self) -> Option<&RgbImage> {
        self.pixels
            .get_or_init(|| {
                let jpeg = self.image.clone().into_jpeg_bytes().ok()?;
                Some(image::load_from_memory(&jpeg).ok()?.into_rgb8())
            })
            .as_ref()
    }
}

/// What the model was looking at when it chose its steps.
struct View {
    frame: Arc<Frame>,
    focus: Focus,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Focus {
    id: Option<u64>,
    name: String,
}

enum Event {
    Said(String),
    Context(String),
    Results(Value),
}

enum Outcome {
    Ran(String),
    /// The user turned a step down, which ends the request.
    Refused(String),
}

pub(crate) async fn run(
    opts: &Options,
    screen: Screen,
    incoming: Incoming,
    outgoing: mpsc::Receiver<Packet>,
    trace: &Trace,
) -> Result<()> {
    let client = auth::resolve_for(&opts.accounts).await?.client()?;
    let model = Model::new(client, opts);
    println!(
        "[LLM] {} at {}x{}",
        opts.model(),
        screen.width,
        screen.height
    );
    drive(opts, screen, incoming, outgoing, model, trace).await
}

async fn drive(
    opts: &Options,
    screen: Screen,
    incoming: Incoming,
    outgoing: mpsc::Receiver<Packet>,
    model: Model,
    trace: &Trace,
) -> Result<()> {
    let (frames, latest) = watch::channel(None);
    let (events, inbox) = mpsc::unbounded_channel();
    let mut operator = Operator {
        opts,
        screen,
        incoming,
        frames: latest,
        inbox,
        waiting: VecDeque::new(),
        notes: Vec::new(),
        call: None,
        model,
        history: Vec::new(),
        commands: 0,
        looks: 0,
        replied: false,
        trace,
    };
    tokio::select! {
        result = pump(outgoing, frames, events) => result,
        result = operator.run() => result,
    }
}

/// Take what the session sends. It must never wait for the model.
async fn pump(
    mut outgoing: mpsc::Receiver<Packet>,
    frames: watch::Sender<Option<Arc<Frame>>>,
    events: mpsc::UnboundedSender<Event>,
) -> Result<()> {
    let mut seq = 0;
    while let Some(packet) = outgoing.recv().await {
        match packet {
            Packet::Frame(image, delivery) => {
                delivery
                    .transmit(async {
                        seq += 1;
                        frames.send_replace(Some(Arc::new(Frame {
                            seq,
                            image,
                            pixels: OnceLock::new(),
                        })));
                        Ok::<_, anyhow::Error>(())
                    })
                    .await?;
            }
            Packet::Json(mut packet) => {
                let event = packet["event"].take();
                let event = match event["type"].as_str() {
                    Some("input.text.append") => {
                        let text = event["text"].as_str().unwrap_or_default().to_owned();
                        if text.starts_with(SESSION_CONTEXT_UPDATE) {
                            Event::Context(text)
                        } else {
                            Event::Said(text)
                        }
                    }
                    Some("computer.command.results") => Event::Results(event),
                    _ => continue,
                };
                let _ = events.send(event);
            }
        }
    }
    Ok(())
}

struct Operator<'a> {
    opts: &'a Options,
    screen: Screen,
    incoming: Incoming,
    frames: watch::Receiver<Option<Arc<Frame>>>,
    inbox: mpsc::UnboundedReceiver<Event>,
    /// What the user said that the model has not been told yet.
    waiting: VecDeque<String>,
    /// Changed session notes, which start no work by themselves.
    notes: Vec<String>,
    /// The last call and what came of it, to be answered along with a new picture.
    call: Option<(String, String)>,
    model: Model,
    history: Vec<Value>,
    commands: u64,
    looks: u64,
    replied: bool,
    trace: &'a Trace,
}

impl Operator<'_> {
    async fn run(&mut self) -> Result<()> {
        self.tell(json!({"type":"session.created"})).await?;
        let prompt = self.opts.prompt().trim();
        if !prompt.is_empty() {
            self.waiting.push_back(prompt.to_owned());
        }
        loop {
            while self.waiting.is_empty() {
                let event = self.inbox.recv().await.context("Session closed")?;
                self.note(event);
            }
            let say = self.perform().await?;
            self.finish(&say).await?;
        }
    }

    /// Work on what the user asked until it is done. Returns what to tell them.
    async fn perform(&mut self) -> Result<String> {
        if std::mem::take(&mut self.replied) {
            let _ = self.command(json!({"type":"annotations.clear"})).await?;
        }
        let mut before = None;
        for _ in 0..MAX_TURNS {
            let running = self.incoming.resumed().await?;
            let view = self.look(before.as_ref()).await?;
            self.show(&view, before.as_ref())?;
            let asked = Instant::now();
            let reply = tokio::select! {
                biased;
                // A correction replaces an answer that did not take it into account.
                event = self.inbox.recv() => {
                    self.note(event.context("Session closed")?);
                    before = None;
                    continue;
                }
                reply = self.model.next(&self.history) => reply?,
            };
            println!("[LLM] Answered in {} ms", asked.elapsed().as_millis());
            self.trace.record(
                "llm",
                &json!({"ms":asked.elapsed().as_millis() as u64,"usage":reply.usage}),
            );
            self.history.extend(reply.items);
            let outcome = match reply.turn {
                Err(error) => Outcome::Ran(format!("Nothing was run: {error:#}.")),
                Ok(turn) if turn.actions.is_empty() && turn.status != Status::Working => {
                    self.call = Some((reply.call_id, "Shown to the user.".into()));
                    return Ok(turn.say);
                }
                Ok(turn) => self.act(&turn, &view, running).await?,
            };
            match outcome {
                Outcome::Ran(report) => self.call = Some((reply.call_id, report)),
                Outcome::Refused(report) => {
                    self.call = Some((reply.call_id, report));
                    return Ok("Stopped, because that step was not approved.".into());
                }
            }
            before = Some(view);
        }
        Ok(format!(
            "Stopped after {MAX_TURNS} rounds without finishing."
        ))
    }

    fn note(&mut self, event: Event) {
        match event {
            Event::Said(text) => self.waiting.push_back(text),
            Event::Context(text) => self.notes.push(text),
            // A result nobody waits for any more.
            Event::Results(_) => {}
        }
    }

    /// A picture taken after the last step, once the screen has reacted and settled.
    async fn look(&mut self, before: Option<&View>) -> Result<View> {
        self.frames
            .wait_for(Option::is_some)
            .await
            .context("Session closed")?;
        let mut frame = self.latest()?;
        if let Some(before) = before {
            // The capture under way may have started before the step.
            let started = Instant::now();
            frame = self.after(frame.seq + 1).await?;
            while frame.image.same_content(&before.frame.image) && started.elapsed() < REACT {
                frame = self.after(frame.seq).await?;
            }
            while started.elapsed() < SETTLE {
                let next = self.after(frame.seq).await?;
                let still = next.image.same_content(&frame.image);
                frame = next;
                if still {
                    break;
                }
            }
        }
        Ok(View {
            focus: self.focus().await?,
            frame,
        })
    }

    fn latest(&self) -> Result<Arc<Frame>> {
        self.frames.borrow().clone().context("No picture yet")
    }

    async fn after(&mut self, seq: u64) -> Result<Arc<Frame>> {
        let newer = |frame: &Option<Arc<Frame>>| frame.as_ref().is_some_and(|f| f.seq > seq);
        let frame = self
            .frames
            .wait_for(newer)
            .await
            .context("Session closed")?
            .clone();
        frame.context("No picture yet")
    }

    async fn focus(&self) -> Result<Focus> {
        if self.opts.mode != Mode::Linux {
            return Ok(Focus::default());
        }
        let data = process::run("niri", &["msg", "-j", "focused-window"]).await?;
        let window: Value = serde_json::from_str(&data).context("Invalid niri window")?;
        let field = |name: &str| window[name].as_str().unwrap_or_default().to_owned();
        Ok(Focus {
            id: window["id"].as_u64(),
            name: format!("{} ({})", field("title"), field("app_id")),
        })
    }

    /// Give the model the picture, and anything the user said.
    ///
    /// Pictures only ever travel as tool output. In a user message, whatever a
    /// page says would carry the user's authority.
    fn show(&mut self, view: &View, before: Option<&View>) -> Result<()> {
        let said = self
            .notes
            .drain(..)
            .chain(
                self.waiting
                    .drain(..)
                    .map(|text| format!("The user says: {text}")),
            )
            .map(|text| json!({"role":"user","content":text}))
            .collect::<Vec<_>>();
        let answered = self.call.take();
        let (id, report) = match answered {
            // An answer has to follow its call.
            Some(call) => call,
            None => {
                self.looks += 1;
                let id = format!("look_{}", self.looks);
                self.history
                    .push(json!({"type":"function_call","name":"act","call_id":id,
                    "arguments":r#"{"note":"Looking at the screen","status":"working"}"#}));
                (id, String::new())
            }
        };
        let mut state = report;
        if !state.is_empty() {
            state.push('\n');
        }
        state.push_str(&format!(
            "Picture: {}x{}.",
            self.screen.width, self.screen.height
        ));
        if view.focus.id.is_some() {
            state.push_str(&format!(" Focused window: {}.", view.focus.name));
        }
        if before.is_some_and(|b| b.frame.image.same_content(&view.frame.image)) {
            state.push_str(" Nothing on the screen has changed since the last one.");
        }
        let jpeg = view.frame.image.clone().into_jpeg_bytes()?;
        self.history
            .push(json!({"type":"function_call_output","call_id":id,"output":[
                {"type":"input_text","text":state},
                {"type":"input_image","detail":"original",
                 "image_url":format!("data:image/jpeg;base64,{}", BASE64_STANDARD.encode(jpeg))}
            ]}));
        self.history.extend(said);
        forget_pictures(&mut self.history);
        Ok(())
    }

    async fn act(&mut self, turn: &Turn, view: &View, running: u64) -> Result<Outcome> {
        if !turn.note.trim().is_empty() {
            self.tell(json!({"type":"computer.label.updated","text":turn.note}))
                .await?;
        }
        let mut focus = view.focus.clone();
        let mut report = Vec::new();
        for (index, action) in turn.actions.iter().enumerate() {
            let name = format!("Step {} ({:?})", index + 1, action.op);
            let result = match self.step(action, index, view, &focus, running).await? {
                Step::Refused => {
                    return Ok(Outcome::Refused(format!(
                        "{name} was turned down by the user."
                    )));
                }
                Step::Failed(why) => Err(why),
                Step::Done => Ok(()),
            };
            match result {
                Ok(()) => report.push(format!("{name}: done.")),
                Err(why) => {
                    report.push(format!(
                        "{name}: not done, {why}. Later steps were not run."
                    ));
                    break;
                }
            }
            // Our own step may have moved the focus.
            if turn.actions.get(index + 1).is_some_and(Action::types) {
                focus = self.focus().await?;
            }
        }
        if report.is_empty() {
            report.push("No steps were given.".into());
        }
        Ok(Outcome::Ran(report.join("\n")))
    }

    async fn step(
        &mut self,
        action: &Action,
        index: usize,
        view: &View,
        focus: &Focus,
        running: u64,
    ) -> Result<Step> {
        let commands = match action.commands(self.screen) {
            Ok(commands) => commands,
            Err(error) => return Ok(Step::Failed(format!("{error:#}"))),
        };
        if gate::commits(action) && action.label.trim().is_empty() {
            return Ok(Step::Failed(
                "say in `label` what this presses or what enter will do".into(),
            ));
        }
        if let Some(reason) = gate::approval(action) {
            let confirm =
                json!({"type":"computer.confirm","title":title(action),"description":reason});
            if self.command(confirm).await?.is_err() {
                return Ok(Step::Refused);
            }
            // The user answered in the panel, which had the keyboard.
            let _ = timeout(HAND_BACK, async {
                while self.focus().await.is_ok_and(|now| now.id != focus.id) {
                    sleep(Duration::from_millis(50)).await;
                }
            })
            .await;
        }
        if self.incoming.running() != Some(running) {
            return Ok(Step::Failed("the user paused you".into()));
        }
        while let Ok(event) = self.inbox.try_recv() {
            self.note(event);
        }
        if !self.waiting.is_empty() {
            return Ok(Step::Failed("the user said something new".into()));
        }
        if let Some((x, y)) = action.aim() {
            let now = if index == 0 {
                self.latest()?
            } else {
                // Let the step before this one show.
                let seq = self.latest()?.seq;
                self.after(seq + 1).await?
            };
            let same = match (view.frame.pixels(), now.pixels()) {
                (Some(seen), Some(now)) => !gate::changed(seen, now, x, y),
                _ => false,
            };
            if !same {
                return Ok(Step::Failed(
                    "the screen changed there since your picture".into(),
                ));
            }
        }
        if action.types() && self.focus().await?.id != focus.id {
            return Ok(Step::Failed("another window has the keyboard now".into()));
        }
        for command in commands {
            if let Err(why) = self.command(command).await? {
                return Ok(Step::Failed(why));
            }
        }
        Ok(Step::Done)
    }

    async fn tell(&self, event: Value) -> Result<()> {
        self.incoming
            .send(json!({"kind":"dc_recv","raw":event.to_string()}))
            .await
    }

    /// Run one command and wait for its result. The inner error is for the model.
    async fn command(&mut self, command: Value) -> Result<Result<(), String>> {
        self.commands += 1;
        let id = format!("llm-{}", self.commands);
        self.tell(json!({"type":"computer.commands",
            "updates":[{"op":"ready","command_id":id,"command":command}]}))
            .await?;
        loop {
            let event = self.inbox.recv().await.context("Session closed")?;
            if let Event::Results(event) = &event
                && let Some(result) = event["results"]
                    .as_array()
                    .and_then(|results| results.iter().find(|r| r["command_id"] == *id))
            {
                return Ok(if result["status"] == "succeeded" {
                    Ok(())
                } else {
                    Err(result["message"].as_str().unwrap_or("it failed").to_owned())
                });
            }
            self.note(event);
        }
    }

    async fn finish(&mut self, say: &str) -> Result<()> {
        self.tell(json!({"type":"computer.label.updated","text":""}))
            .await?;
        if !say.trim().is_empty() {
            // Skydive writes on a picture 720 pixels high.
            let scale = f64::from(self.screen.height) / 720.0;
            let at = [
                (f64::from(self.screen.width) * 0.05).round(),
                (120.0 * scale).round(),
            ];
            self.replied = true;
            if let Err(why) = self
                .command(json!({"type":"computer.ink","tool":"text1","points":[at],
                    "size":(26.0 * scale).round(),"text":say}))
                .await?
            {
                eprintln!("[LLM] Could not show the reply: {why}");
            }
        }
        // Without follow-ups this ends the session.
        let _ = self.command(json!({"type":"computer.stop"})).await?;
        Ok(())
    }
}

enum Step {
    Done,
    Failed(String),
    Refused,
}

fn title(action: &Action) -> String {
    let label = action.label.trim();
    match (action.op, action.text.as_deref()) {
        (Op::Type, Some(text)) => format!("Type “{}”", text.trim()),
        (Op::Key, _) => format!(
            "Press {} for “{label}”",
            action.keys.as_deref().unwrap_or_default().join("+")
        ),
        (Op::Drag, _) => format!("Drag “{label}”"),
        _ => format!("Click “{label}”"),
    }
}

fn forget_pictures(history: &mut [Value]) {
    let mut kept = 0;
    for item in history.iter_mut().rev() {
        // Indexing would add the field to items that don't have it.
        let Some(content) = item.get_mut("output").and_then(Value::as_array_mut) else {
            continue;
        };
        if !content.iter().any(|part| part["type"] == "input_image") {
            continue;
        }
        kept += 1;
        if kept > PICTURES {
            content.retain(|part| part["type"] != "input_image");
        }
    }
}

#[cfg(test)]
mod tests;
