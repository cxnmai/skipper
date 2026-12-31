//! An ordinary vision model in Skydive's place.
//!
//! It sits where `skipper-rtc` does and speaks the same packets, so commands go
//! through the same executor, pause and panel shield. The model
//! looks at a still picture, answers with a few steps, and looks again.
use std::{
    collections::VecDeque,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use base64::{Engine as _, prelude::BASE64_STANDARD};
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};

use crate::{
    auth,
    frame::VideoFrame,
    options::{Mode, Options},
    process,
    protocol::{SESSION_CONTEXT_UPDATE, Screen, Trace},
    session::{Incoming, Packet},
};

mod model;
mod stale;
mod stencil;
pub(crate) use model::TURNS;
use model::{Action, Model, Op, Status, Turn};
pub(crate) use stencil::key as stencil_key;

const MAX_TURNS: usize = 80;
/// Older pictures are dropped. The steps and notes that followed them stay.
const PICTURES: usize = 2;
/// How long the ripples of a click last, and how far they and the cursor reach
/// into the area that is compared before a click.
const MARKS_FADE: Duration = Duration::from_secs(1);
const MARKS_REACH: f64 = 60.0;

struct Frame {
    captured_at: Instant,
    image: VideoFrame,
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
    Results(Value, Instant),
}

/// Operate the desktop with the instructions that Skydive would get in this `offer`.
pub(crate) async fn run(
    opts: &Options,
    screen: Screen,
    offer: &Value,
    incoming: Incoming,
    outgoing: mpsc::Receiver<Packet>,
    trace: &Trace,
) -> Result<()> {
    let client = if opts.stencil_model().is_some() {
        stencil::client()?
    } else {
        auth::resolve_for(&opts.accounts).await?.client()?
    };
    let model = Model::new(client, opts, offer);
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
        after_action: None,
        looks: 0,
        replied: false,
        drew: false,
        marks: Vec::new(),
        doubted: false,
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
    while let Some(packet) = outgoing.recv().await {
        match packet {
            Packet::Frame(image, delivery) => {
                let captured_at = delivery.captured_at();
                delivery
                    .transmit(async {
                        frames.send_replace(Some(Arc::new(Frame { captured_at, image })));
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
                    Some("computer.command.results") => Event::Results(event, Instant::now()),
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
    /// Only captures started after the last command result can show its outcome.
    after_action: Option<Instant>,
    looks: u64,
    /// A reply is on screen, to be cleared by the next request.
    replied: bool,
    /// So are drawings, which may be wanted for longer.
    drew: bool,
    /// Where the pointer has been. Skipper's own cursor and ripples show there.
    marks: Vec<((f64, f64), Instant)>,
    /// The last step was dropped because its target had changed.
    doubted: bool,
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
        if std::mem::take(&mut self.replied) && !self.drew {
            let _ = self.command(json!({"type":"annotations.clear"})).await?;
        }
        let mut before = None;
        for _ in 0..MAX_TURNS {
            let running = self.incoming.resumed().await?;
            let view = self.look().await?;
            self.show(&view, before.as_ref()).await?;
            let asked = Instant::now();
            let mut reply = tokio::select! {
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
            if self.opts.stencil_model().is_some()
                && let Ok(turn) = &mut reply.turn
            {
                stencil::to_pixels(turn, self.screen);
            }
            let report = match reply.turn {
                Err(error) => format!("Nothing was run: {error:#}."),
                Ok(turn) if turn.actions.is_empty() && turn.status != Status::Working => {
                    self.call = Some((reply.call_id, "Shown to the user.".into()));
                    return Ok(turn.say);
                }
                Ok(turn) => self.act(&turn, &view, running).await?,
            };
            self.call = Some((reply.call_id, report));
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
            Event::Results(_, _) => {}
        }
    }

    /// Show the first capture started after the last command, without waiting for stillness.
    async fn look(&mut self) -> Result<View> {
        let frame = picture(&mut self.frames, self.after_action).await?;
        Ok(View {
            focus: self.focus().await?,
            frame,
        })
    }

    fn latest(&self) -> Result<Arc<Frame>> {
        self.frames.borrow().clone().context("No picture yet")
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
    async fn show(&mut self, view: &View, before: Option<&View>) -> Result<()> {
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
        if self.opts.stencil_model().is_some() {
            // Its positions don't depend on the size, which only confuses it.
            state.push_str("The picture follows.");
        } else {
            state.push_str(&format!(
                "Picture: {}x{}.",
                self.screen.width, self.screen.height
            ));
        }
        if view.focus.id.is_some() {
            state.push_str(&format!(" Focused window: {}.", view.focus.name));
        }
        if before.is_some_and(|b| b.frame.image.same_content(&view.frame.image)) {
            state.push_str(" Nothing on the screen has changed since the last one.");
        }
        // Commands are refused while no new pictures come in, so don't hold them up.
        let image = view.frame.image.clone();
        let jpeg = tokio::task::spawn_blocking(move || image.into_jpeg_bytes()).await??;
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

    async fn act(&mut self, turn: &Turn, view: &View, running: u64) -> Result<String> {
        if !turn.note.trim().is_empty() {
            self.tell(json!({"type":"computer.label.updated","text":turn.note}))
                .await?;
        }
        // The cursor rests where it last was. Older ripples are gone by now.
        let recent = view.frame.captured_at - MARKS_FADE;
        let faded = self.marks.partition_point(|(_, at)| *at < recent);
        self.marks.drain(..faded.saturating_sub(1));
        let mut focus = view.focus.clone();
        let mut report = Vec::new();
        for (index, action) in turn.actions.iter().enumerate() {
            let name = format!("Step {} ({:?})", index + 1, action.op);
            match self.step(action, index, view, &focus, running).await? {
                Step::Done => report.push(format!("{name}: done.")),
                Step::Failed(why) => {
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
        Ok(report.join("\n"))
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
                // Let the step before this one show, including an already delivered capture.
                picture(&mut self.frames, self.after_action).await?
            };
            let same = !stale::changed(&view.frame.image, &now.image, x, y);
            // Skipper's own cursor is no reason to stop, and neither is a target
            // that never holds still.
            let marked = self.marks.iter().any(|((left, top), _)| {
                (x - left).abs() <= MARKS_REACH && (y - top).abs() <= MARKS_REACH
            });
            if !std::mem::take(&mut self.doubted) && !same && !marked {
                self.doubted = true;
                return Ok(Step::Failed(
                    "the screen changed there since your picture".into(),
                ));
            }
        }
        if action.types() && self.focus().await?.id != focus.id {
            return Ok(Step::Failed("another window has the keyboard now".into()));
        }
        // What a scroll moves there is a change worth noticing.
        if action.op != Op::Scroll {
            let spots = [action.x.zip(action.y), action.x2.zip(action.y2)];
            let now = Instant::now();
            self.marks
                .extend(spots.into_iter().flatten().map(|at| (at, now)));
        }
        for command in commands {
            if let Err(why) = self.command(command).await? {
                return Ok(Step::Failed(why));
            }
        }
        match action.op {
            Op::Ink => self.drew = true,
            Op::ClearInk => self.drew = false,
            _ => {}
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
            if let Event::Results(event, completed_at) = &event
                && let Some(result) = event["results"]
                    .as_array()
                    .and_then(|results| results.iter().find(|r| r["command_id"] == *id))
            {
                self.after_action = Some(*completed_at);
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
}

/// Delivery time alone cannot distinguish a fresh picture from an in-flight old capture.
async fn picture(
    frames: &mut watch::Receiver<Option<Arc<Frame>>>,
    after_action: Option<Instant>,
) -> Result<Arc<Frame>> {
    frames
        .wait_for(|frame| {
            frame
                .as_ref()
                .is_some_and(|frame| after_action.is_none_or(|after| frame.captured_at >= after))
        })
        .await
        .context("Session closed")?
        .clone()
        .context("No picture yet")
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
