use super::*;
use crate::{
    backend::Backend,
    renderer::Renderer,
    session::{self, ControlCommand, SessionEvent},
};
use anyhow::bail;
use axum::{Json, Router, routing::post};
use clap::Parser;
use tokio::{net::TcpListener, sync::oneshot};

type Asked = (Value, oneshot::Sender<String>);

/// A session on the sandbox with a scripted model behind it.
struct Desk {
    asked: mpsc::UnboundedReceiver<Asked>,
    control: mpsc::Sender<ControlCommand>,
    events: mpsc::UnboundedReceiver<SessionEvent>,
    renderer: Renderer,
}

impl Desk {
    async fn say(&self, text: &str) -> Result<()> {
        Ok(self
            .control
            .send(ControlCommand::SubmitText(text.into()))
            .await?)
    }

    async fn asked(&mut self) -> Result<Asked> {
        self.asked.recv().await.context("Model gone")
    }

    async fn until<T>(&mut self, pick: impl Fn(SessionEvent) -> Option<T>) -> Result<T> {
        while let Some(event) = self.events.recv().await {
            if let Some(found) = pick(event) {
                return Ok(found);
            }
        }
        bail!("Session gone")
    }

    async fn reply(&mut self) -> Result<String> {
        self.until(|event| match event {
            SessionEvent::Reply(text) => Some(text),
            _ => None,
        })
        .await
    }
}

fn click(x: u32, y: u32, label: &str) -> Value {
    json!({"op":"click","x":x,"y":y,"x2":null,"y2":null,"text":null,"keys":null,
        "amount":null,"label":label,"effect":"none"})
}

fn turn(actions: Value, status: &str, say: &str) -> String {
    let arguments = json!({"note":"Working","actions":actions,"status":status,"say":say});
    let item = json!({"type":"response.output_item.done","item":{"type":"function_call",
        "name":"act","call_id":"call","arguments":arguments.to_string()}});
    format!("data: {item}\n\ndata: {{\"type\":\"response.completed\",\"response\":{{}}}}\n\n")
}

/// What the model was told about its last steps.
fn told(request: &Value) -> &str {
    request["input"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|item| item["type"] == "function_call_output")
        .and_then(|item| item["output"][0]["text"].as_str())
        .unwrap_or_default()
        .split("\nPicture:")
        .next()
        .unwrap()
}

fn pictures(request: &Value) -> usize {
    request["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["output"].as_array())
        .flatten()
        .filter(|part| part["type"] == "input_image")
        .count()
}

/// Run a script and return how many of the sandbox's two buttons were pressed.
async fn desk(script: impl AsyncFnOnce(&mut Desk) -> Result<()>) -> Result<u8> {
    let opts = Options::parse_from(["skipper", "--driver", "llm", "--bar"]);
    opts.validate()?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let endpoint = format!("http://{}/responses", listener.local_addr()?);
    let (send, asked) = mpsc::unbounded_channel();
    let app = Router::new().route(
        "/responses",
        post(move |Json(request): Json<Value>| async move {
            let (answer, response) = oneshot::channel();
            let _ = send.send((request, answer));
            response.await.unwrap_or_default()
        }),
    );
    let server = tokio::spawn(axum::serve(listener, app).into_future());
    let model = Model::new(reqwest::Client::builder().no_proxy().build()?, &opts).at(endpoint);

    let mut backend = Backend::open(&opts).await?;
    let (observer, events) = mpsc::unbounded_channel();
    let (control, commands) = mpsc::channel(8);
    let mut desk = Desk {
        asked,
        control,
        events,
        renderer: backend.renderer.clone().unwrap(),
    };
    let trace = Trace::default();
    let screen = backend.screen;
    let (session, input, peer) = session::pair(&opts, &trace, &backend.capture);
    let session = session.with_observer(observer);
    timeout(Duration::from_secs(20), async {
        tokio::select! {
            result = session.run_with_control(&mut backend, input, Some(commands)) => result,
            result = drive(&opts, screen, peer.incoming, peer.outgoing, model, &trace) => result,
            result = script(&mut desk) => result,
        }
    })
    .await??;
    server.abort();
    Ok(backend.step - 1)
}

#[tokio::test]
async fn looks_acts_and_answers_then_takes_a_follow_up() -> Result<()> {
    let pressed = desk(async |desk| {
        desk.say("Press both buttons").await?;
        let (request, answer) = desk.asked().await?;
        assert_eq!(request["model"], "gpt-6-luna");
        assert_eq!(request["store"], false);
        assert!(
            request["input"]
                .to_string()
                .contains("The user says: Press both buttons")
        );
        assert_eq!(pictures(&request), 1);
        let steps = json!([click(300, 360, "Green"), click(960, 480, "Blue")]);
        answer.send(turn(steps, "working", "")).unwrap();

        let (request, answer) = desk.asked().await?;
        assert_eq!(
            told(&request),
            "Step 1 (Click): done.\nStep 2 (Click): done."
        );
        answer
            .send(turn(json!([]), "done", "Both pressed."))
            .unwrap();
        assert_eq!(desk.reply().await?, "Both pressed.");

        desk.say("Thanks").await?;
        for _ in 0..2 {
            let (_, answer) = desk.asked().await?;
            answer.send(turn(json!([]), "working", "")).unwrap();
        }
        let (request, _) = desk.asked().await?;
        assert_eq!(pictures(&request), PICTURES);
        let mut open = None;
        for item in request["input"].as_array().unwrap() {
            // The service rejects fields that an item doesn't have, and calls without an answer.
            if item["type"] == "function_call" {
                assert_eq!(open.replace(&item["call_id"]), None);
            } else if item["type"] == "function_call_output" {
                assert_eq!(open.take(), Some(&item["call_id"]));
                assert!(item.get("content").is_none());
            } else {
                // What a page says must not arrive as the user's own words.
                assert_eq!(item["role"], "user");
                assert!(item["content"].is_string() && item.get("output").is_none());
            }
        }
        assert_eq!(open, None);
        Ok(())
    })
    .await?;
    assert_eq!(pressed, 2);
    Ok(())
}

#[tokio::test]
async fn a_committing_step_waits_for_the_user_and_a_refusal_ends_the_request() -> Result<()> {
    let prompt = |event| match event {
        SessionEvent::ConfirmPrompt(Some(request)) => Some(request),
        _ => None,
    };
    let pressed = desk(async |desk| {
        desk.say("Order it").await?;
        let (_, answer) = desk.asked().await?;
        let steps = json!([click(300, 360, "Place order"), click(960, 480, "Blue")]);
        answer.send(turn(steps.clone(), "working", "")).unwrap();
        let request = desk.until(prompt).await?;
        assert_eq!(request.title, "Click “Place order”");
        let respond = |approved| ControlCommand::ConfirmResponse {
            command_id: request.command_id.clone(),
            approved,
        };
        desk.control.send(respond(false)).await?;
        assert!(desk.reply().await?.contains("not approved"));
        assert!(desk.asked.try_recv().is_err());

        desk.say("Actually, do order it, but nothing else").await?;
        let (request, answer) = desk.asked().await?;
        assert!(told(&request).contains("turned down"));
        answer.send(turn(json!([steps[0]]), "working", "")).unwrap();
        let request = desk.until(prompt).await?;
        desk.control
            .send(ControlCommand::ConfirmResponse {
                command_id: request.command_id,
                approved: true,
            })
            .await?;
        let (request, _) = desk.asked().await?;
        assert_eq!(told(&request), "Step 1 (Click): done.");
        Ok(())
    })
    .await?;
    assert_eq!(pressed, 1);
    Ok(())
}

#[tokio::test]
async fn never_clicks_what_changed_while_the_model_was_thinking() -> Result<()> {
    let pressed = desk(async |desk| {
        desk.say("Press green").await?;
        let (_, answer) = desk.asked().await?;
        desk.renderer
            .apply(
                &json!({"type":"computer.ink","tool":"pen","size":80,"color":"red",
                "points":[[200,360],[420,360]]}),
            )
            .await?;
        sleep(Duration::from_millis(400)).await;
        let steps = json!([click(300, 360, "Green"), click(960, 480, "Blue")]);
        answer.send(turn(steps, "working", "")).unwrap();
        let (request, _) = desk.asked().await?;
        assert!(
            told(&request).contains("the screen changed there"),
            "{}",
            told(&request)
        );
        assert!(!told(&request).contains("Step 2"));
        Ok(())
    })
    .await?;
    assert_eq!(pressed, 0);
    Ok(())
}

#[tokio::test]
async fn steps_planned_before_a_pause_are_dropped() -> Result<()> {
    let pressed = desk(async |desk| {
        desk.say("Press green").await?;
        let (_, answer) = desk.asked().await?;
        desk.control
            .send(ControlCommand::PauseActions(true))
            .await?;
        let paused = |event| matches!(event, SessionEvent::ActionsPaused(true)).then_some(());
        desk.until(paused).await?;
        answer
            .send(turn(json!([click(300, 360, "Green")]), "working", ""))
            .unwrap();
        sleep(Duration::from_millis(400)).await;
        // It doesn't go on thinking, and spending, while paused.
        assert!(desk.asked.try_recv().is_err());
        desk.control
            .send(ControlCommand::PauseActions(false))
            .await?;
        let (request, _) = desk.asked().await?;
        assert!(told(&request).contains("the user paused you"));
        Ok(())
    })
    .await?;
    assert_eq!(pressed, 0);
    Ok(())
}

#[tokio::test]
async fn a_correction_replaces_the_answer_it_interrupts() -> Result<()> {
    let pressed = desk(async |desk| {
        desk.say("Press green").await?;
        let (_, stale) = desk.asked().await?;
        desk.say("No, press blue").await?;
        let (request, answer) = desk.asked().await?;
        let _ = stale.send(turn(json!([click(300, 360, "Green")]), "working", ""));
        let input = request["input"].to_string();
        assert!(input.contains("Press green") && input.contains("No, press blue"));
        // An unlabelled press is sent back rather than guessed at.
        answer
            .send(turn(json!([click(960, 480, "")]), "working", ""))
            .unwrap();
        let (request, _) = desk.asked().await?;
        assert!(told(&request).contains("`label`"));
        Ok(())
    })
    .await?;
    assert_eq!(pressed, 0);
    Ok(())
}
