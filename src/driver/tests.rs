use super::*;
use crate::{
    backend::Backend,
    renderer::Renderer,
    session::{self, ControlCommand, SessionEvent},
};
use anyhow::bail;
use axum::{Json, Router, routing::post};
use clap::Parser;
use std::time::Duration;
use tokio::{
    net::TcpListener,
    sync::oneshot,
    time::{sleep, timeout},
};

type Asked = (Value, oneshot::Sender<String>);

fn captured(at: Instant, shade: u8) -> Arc<Frame> {
    Arc::new(Frame {
        captured_at: at,
        image: VideoFrame::rgb24(2, 2, vec![shade; 12]).unwrap(),
    })
}

/// Publish captures on a virtual clock; no renderer, network or wall-clock waits.
async fn observe(
    initial: Arc<Frame>,
    after_action: Option<Instant>,
    updates: &[(Duration, Arc<Frame>)],
) -> Result<(Arc<Frame>, Duration)> {
    let (send, mut frames) = watch::channel(Some(initial));
    let started = tokio::time::Instant::now();
    let publish = async {
        for (delay, frame) in updates {
            sleep(*delay).await;
            send.send_replace(Some(frame.clone()));
        }
        std::future::pending::<()>().await;
    };
    tokio::select! {
        result = timeout(Duration::from_secs(3), picture(&mut frames, after_action)) => {
            Ok((result??, started.elapsed()))
        }
        _ = publish => unreachable!(),
    }
}

#[tokio::test(start_paused = true)]
async fn observation_first_look_uses_the_available_picture() -> Result<()> {
    let frame = captured(Instant::now(), 1);
    let (seen, elapsed) = observe(frame.clone(), None, &[]).await?;
    assert_eq!(seen.image, frame.image);
    assert_eq!(elapsed, Duration::ZERO);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn observation_reuses_an_already_captured_post_action_picture() -> Result<()> {
    let action = Instant::now();
    let ready = captured(action + Duration::from_millis(1), 2);
    let (seen, elapsed) = observe(ready.clone(), Some(action), &[]).await?;
    assert_eq!(seen.image, ready.image);
    assert_eq!(elapsed, Duration::ZERO);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn observation_instantly_changed_screen_needs_only_one_capture() -> Result<()> {
    let action = Instant::now();
    let old = captured(action - Duration::from_millis(1), 1);
    let ready = captured(action + Duration::from_millis(10), 2);
    let (seen, elapsed) = observe(
        old,
        Some(action),
        &[(Duration::from_millis(10), ready.clone())],
    )
    .await?;
    assert_eq!(seen.image, ready.image);
    assert_eq!(elapsed, Duration::from_millis(10));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn observation_unchanged_screen_needs_no_reaction_or_settle_wait() -> Result<()> {
    let action = Instant::now();
    let old = captured(action - Duration::from_millis(1), 1);
    let unchanged = captured(action + Duration::from_millis(10), 1);
    let (seen, elapsed) = observe(
        old,
        Some(action),
        &[(Duration::from_millis(10), unchanged.clone())],
    )
    .await?;
    assert_eq!(seen.image, unchanged.image);
    assert_eq!(seen.captured_at, unchanged.captured_at);
    assert_eq!(elapsed, Duration::from_millis(10));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn observation_continually_animating_screen_does_not_wait_for_stillness() -> Result<()> {
    let action = Instant::now();
    let old = captured(action - Duration::from_millis(1), 0);
    let moving: Vec<_> = (1..=200)
        .map(|n| {
            (
                Duration::from_millis(10),
                captured(action + Duration::from_millis(n * 10), n as u8),
            )
        })
        .collect();
    let (seen, elapsed) = observe(old, Some(action), &moving).await?;
    assert_eq!(seen.image, moving[0].1.image);
    assert_eq!(elapsed, Duration::from_millis(10));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn observation_rejects_an_in_flight_pre_action_capture() -> Result<()> {
    let action = Instant::now();
    let old = captured(action - Duration::from_millis(20), 1);
    // This different picture is delivered after the action, but capture started before it.
    let in_flight = captured(action - Duration::from_millis(1), 2);
    let ready = captured(action + Duration::from_millis(10), 3);
    let (seen, elapsed) = observe(
        old,
        Some(action),
        &[
            (Duration::from_millis(10), in_flight),
            (Duration::from_millis(10), ready.clone()),
        ],
    )
    .await?;
    assert_eq!(seen.image, ready.image);
    assert_eq!(elapsed, Duration::from_millis(20));
    Ok(())
}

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

fn click(x: u32, y: u32) -> Value {
    json!({"op":"click","x":x,"y":y})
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
    desk_with("gpt-6-luna", script).await
}

async fn desk_with(name: &str, script: impl AsyncFnOnce(&mut Desk) -> Result<()>) -> Result<u8> {
    let opts = Options::parse_from(["skipper", "--driver", "llm", "--bar", "--model", name]);
    opts.validate()?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let route = if opts.stencil_model().is_some() {
        "/chat/completions"
    } else {
        "/responses"
    };
    let endpoint = format!("http://{}{route}", listener.local_addr()?);
    let (send, asked) = mpsc::unbounded_channel();
    let app = Router::new().route(
        route,
        post(move |Json(request): Json<Value>| async move {
            let (answer, response) = oneshot::channel();
            let _ = send.send((request, answer));
            response.await.unwrap_or_default()
        }),
    );
    let server = tokio::spawn(axum::serve(listener, app).into_future());
    let mut backend = Backend::open(&opts).await?;
    let offer = backend.screen.session(&opts);
    let client = reqwest::Client::builder().no_proxy().build()?;
    let model = Model::new(client, &opts, &offer).at(endpoint);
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
async fn deepseek_sees_a_screenshot_and_gets_its_action_result() -> Result<()> {
    let answer = |id: &str, actions: Value, status: &str, say: &str| {
        let arguments = json!({"actions":actions,"status":status,"say":say});
        json!({"choices":[{"finish_reason":"tool_calls","message":{"tool_calls":[{
            "id":id,"type":"function","function":{"name":"act","arguments":arguments.to_string()}
        }]}}]})
        .to_string()
    };
    let pressed = desk_with("stencil/deepseek/deepseek-v4.1-flash", async |desk| {
        desk.say("Press green").await?;
        let (request, respond) = desk.asked().await?;
        assert_eq!(request["model"], "deepseek/deepseek-v4.1-flash");
        let messages = request["messages"].as_array().context("Missing messages")?;
        let picture = &messages[messages.len() - 2];
        assert!(
            picture["content"][1]["image_url"]["url"]
                .as_str()
                .unwrap()
                .starts_with("data:image/jpeg;base64,")
        );
        assert_eq!(
            messages.last().unwrap()["content"],
            "The user says: Press green"
        );
        let system = messages[0]["content"].as_str().unwrap();
        assert!(system.contains("from 0 to 1000") && !system.contains("image pixels"));
        // The middle of the green button, in thousandths of 1280x720.
        respond
            .send(answer("click_1", json!([click(234, 500)]), "working", ""))
            .unwrap();
        let (request, respond) = desk.asked().await?;
        let result = request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["tool_call_id"] == "click_1")
            .context("Missing click result")?;
        assert_eq!(result["role"], "tool");
        assert!(
            result["content"]
                .as_str()
                .unwrap()
                .starts_with("Step 1 (Click): done.")
        );
        respond
            .send(answer("done_1", json!([]), "done", "Pressed green."))
            .unwrap();
        assert_eq!(desk.reply().await?, "Pressed green.");
        Ok(())
    })
    .await?;
    assert_eq!(pressed, 1);
    Ok(())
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
        let steps = json!([click(300, 360), click(960, 480)]);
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
async fn requested_actions_run_without_application_approval_prompts() -> Result<()> {
    let pressed = desk(async |desk| {
        desk.say("Send the message and delete the draft").await?;
        let (_, answer) = desk.asked().await?;
        answer
            .send(turn(
                json!([
                    click(300, 360),
                    {"op":"type","text":"sudo example\n"},
                    click(960, 480)
                ]),
                "working",
                "",
            ))
            .unwrap();
        let (request, _) = desk.asked().await?;
        assert_eq!(
            told(&request),
            "Step 1 (Click): done.\nStep 2 (Type): done.\nStep 3 (Click): done."
        );
        while let Ok(event) = desk.events.try_recv() {
            assert!(!matches!(event, SessionEvent::ConfirmPrompt(Some(_))));
        }
        Ok(())
    })
    .await?;
    assert_eq!(pressed, 2);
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
        let steps = json!([click(300, 360), click(960, 480)]);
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

/// Cover the green button, as a page that moved would, or Skipper's own cursor.
async fn cover_green(desk: &Desk, color: &str) -> Result<()> {
    desk.renderer
        .apply(
            &json!({"type":"computer.ink","tool":"pen","size":80,"color":color,
            "points":[[200,360],[420,360]]}),
        )
        .await?;
    sleep(Duration::from_millis(400)).await;
    Ok(())
}

#[tokio::test]
async fn a_target_that_keeps_changing_is_refused_only_once() -> Result<()> {
    let pressed = desk(async |desk| {
        desk.say("Press green").await?;
        for (color, outcome) in [("red", "the screen changed there"), ("blue", "done")] {
            let (_, answer) = desk.asked().await?;
            cover_green(desk, color).await?;
            answer
                .send(turn(json!([click(300, 360)]), "working", ""))
                .unwrap();
            let (request, answer) = desk.asked().await?;
            assert!(told(&request).contains(outcome), "{}", told(&request));
            answer.send(turn(json!([]), "working", "")).unwrap();
        }
        Ok(())
    })
    .await?;
    assert_eq!(pressed, 1);
    Ok(())
}

#[tokio::test]
async fn its_own_cursor_does_not_stop_the_next_click_there() -> Result<()> {
    let pressed = desk(async |desk| {
        desk.say("Press green, then blue").await?;
        let (_, answer) = desk.asked().await?;
        answer
            .send(turn(json!([click(300, 360)]), "working", ""))
            .unwrap();
        let (_, answer) = desk.asked().await?;
        cover_green(desk, "red").await?;
        // Next to the first click, where the cursor and its ripples are.
        let steps = json!([click(310, 350), click(960, 480)]);
        answer.send(turn(steps, "working", "")).unwrap();
        let (request, _) = desk.asked().await?;
        assert_eq!(
            told(&request),
            "Step 1 (Click): done.\nStep 2 (Click): done."
        );
        Ok(())
    })
    .await?;
    assert_eq!(pressed, 2);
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
            .send(turn(json!([click(300, 360)]), "working", ""))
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
        let _ = stale.send(turn(json!([click(300, 360)]), "working", ""));
        let input = request["input"].to_string();
        assert!(input.contains("Press green") && input.contains("No, press blue"));
        // A step it can't carry out is explained.
        answer
            .send(turn(json!([click(5000, 480)]), "working", ""))
            .unwrap();
        let (request, _) = desk.asked().await?;
        assert!(told(&request).contains("outside"));
        Ok(())
    })
    .await?;
    assert_eq!(pressed, 0);
    Ok(())
}
