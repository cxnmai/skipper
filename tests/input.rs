#![cfg(unix)]
#[path = "../src/backend/input_fixture.rs"]
mod input_fixture;
use anyhow::Result;
use clap::Parser;
use input_fixture::{isolated_on, linux_options, wayland_packets, wayland_worker};
use serde_json::json;
use skipper::{
    backend::{Backend, Capture},
    options::{self, Options},
};
use std::fs;
#[test]
fn niri_anchors_only_pointer_starts_and_scroll_at_the_stream_cursor() -> Result<()> {
    isolated_on(
        "niri_anchors_only_pointer_starts_and_scroll_at_the_stream_cursor",
        "NIRI_SOCKET",
        async {
            wayland_worker()?;
            let mut desktop = Backend::open(&linux_options()).await?;
            for cmd in [
                json!({"type":"computer.click"}),
                json!({"type":"computer.drag"}),
                json!({"type":"computer.release","button":"left"}),
                json!({"type":"computer.hold","button":"left"}),
                json!({"type":"computer.scroll","y":-80}),
            ] {
                desktop.execute(&cmd).await?;
            }
            desktop.reset().await?;
            let anchor = json!({"op":"move","x":640,"y":360,"width":1280,"height":720,"transform":"Flipped180"});
            let down = json!({"op":"button","code":272,"down":true});
            let up = json!({"op":"button","code":272,"down":false});
            let scroll = json!({"op":"scroll","dx":0,"dy":2});
            assert_eq!(
                wayland_packets()?,
                [
                    &anchor, &down, &up, &anchor, &down, &up, &anchor, &down, &anchor, &scroll, &up
                ]
                .map(Clone::clone)
            );
            assert_eq!(fs::read_to_string("stopped")?, "eof\n");
            Ok(())
        },
    )
}

#[test]
fn niri_context_describes_launcher_without_workspace_hotkeys() -> Result<()> {
    isolated_on(
        "niri_context_describes_launcher_without_workspace_hotkeys",
        "NIRI_SOCKET",
        async {
            fs::write("focus", r#"{"name":"DP-1","logical":null}"#)?;
            let opts = linux_options();
            let desktop = Backend::open(&opts).await?;
            let session = desktop
                .screen
                .prepare_session(&opts, &desktop.capture)
                .await?;
            let context = session["context"].as_str().unwrap();
            for phrase in ["Ctrl", "hotkey spotlight"] {
                assert!(context.contains(phrase), "{context}");
            }
            assert!(!context.contains("Super"));
            assert!(!context.contains("space_left") && !context.contains("space_right"));
            assert!(!context.contains("Displays:"));
            assert_eq!(
                fs::read_to_string("calls")?,
                "niri msg -j focused-output\nniri msg -j outputs\nniri msg -j outputs\n"
            );
            Ok(())
        },
    )
}

#[test]
fn niri_focus_errors_do_not_select_another_output() -> Result<()> {
    isolated_on(
        "niri_focus_errors_do_not_select_another_output",
        "NIRI_SOCKET",
        async {
            wayland_worker()?;
            for (file, contents) in [
                ("focus", "{"),
                ("focus", "{}"),
                ("focus", r#"{"logical":null}"#),
                ("focus", r#"{"name":"","logical":null}"#),
                (
                    "focus",
                    r#"{"name":"DP-1","logical":[0,0,1920,1080,"Normal"]}"#,
                ),
                ("fail-focus", ""),
            ] {
                fs::write(file, contents)?;
                fs::write("calls", "")?;
                assert!(Backend::open(&linux_options()).await.is_err());
                assert_eq!(fs::read_to_string("calls")?, "niri msg -j focused-output\n");
                assert!(!std::path::Path::new("output").exists());
            }
            Ok(())
        },
    )
}

async fn verify_dp2_capture(capture: &Capture) -> Result<()> {
    image::RgbImage::new(1280, 720).save("screen.jpg")?;
    assert_eq!(capture.jpeg().await?, fs::read("screen.jpg")?);
    Ok(())
}

async fn assert_capture_stopped(capture: &Capture) -> Result<()> {
    assert_eq!(
        capture.jpeg().await.unwrap_err().to_string(),
        "Display unavailable"
    );
    let calls = fs::read_to_string("calls")?;
    assert_eq!(
        calls
            .lines()
            .filter(|line| line.starts_with("grim "))
            .collect::<Vec<_>>(),
        ["grim -c -t jpeg -q 75 -o DP-2 -s 0.5 -"]
    );
    Ok(())
}

#[test]
fn niri_action_waits_for_release_and_refuses_unconfirmed_shutdown() -> Result<()> {
    isolated_on(
        "niri_action_waits_for_release_and_refuses_unconfirmed_shutdown",
        "NIRI_SOCKET",
        async {
            wayland_worker()?;
            let opts = input_fixture::niri_action_options()?;
            fs::write(
                "focus",
                r#"{"name":"DP-2","logical":{"x":-2560,"y":0,"width":2560,"height":1440,"transform":"Flipped180"}}"#,
            )?;
            fs::write("require-eof", "")?;
            let action = json!({"type":"computer.text","text":"@ff next"});
            for fault in ["fail-stop", "signal", "stall", "command-error"] {
                fs::write("calls", "")?;
                let mut desktop = Backend::open(&opts).await?;
                verify_dp2_capture(&desktop.capture).await?;
                desktop.renderer =
                    Backend::open(&Options::parse_from(["skipper", "--mode", "sandbox"]))
                        .await?
                        .renderer;
                desktop
                    .execute(&json!({"type":"computer.hold","key":"ctrl"}))
                    .await?;
                desktop
                    .execute(&json!({"type":"computer.hold","button":"left"}))
                    .await?;
                fs::write("stopped", "")?;
                fs::write(fault, "")?;
                let result = desktop.execute(&action).await;
                fs::remove_file(fault)?;
                if fault == "command-error" {
                    result?;
                    assert!(desktop.modifiers().is_empty());
                    assert!(fs::read_to_string("calls")?.contains("focus-monitor-next"));
                    desktop.reset().await?;
                } else {
                    let reason = "Wayland input release was not confirmed";
                    assert_eq!(result.unwrap_err().to_string(), reason);
                    assert_capture_stopped(&desktop.capture).await?;
                    assert_eq!(desktop.reset().await.unwrap_err().to_string(), reason);
                    for command in [&action, &json!({"type":"computer.press","key":"l"})] {
                        assert_eq!(
                            desktop.execute(command).await.unwrap_err().to_string(),
                            reason
                        );
                    }
                    assert_eq!(desktop.modifiers(), ["ctrl"]);
                    assert!(!fs::read_to_string("calls")?.contains("focus-monitor-next"));
                }
            }
            Ok(())
        },
    )
}

#[test]
fn niri_invalid_focus_or_failed_overlay_switch_stops_capture_and_input() -> Result<()> {
    isolated_on(
        "niri_invalid_focus_or_failed_overlay_switch_stops_capture_and_input",
        "NIRI_SOCKET",
        async {
            wayland_worker()?;
            let action = json!({
                "description":"Focus a monitor",
                "argv":["niri","msg","action","focus-monitor-next"]
            });
            fs::write(
                "config.json",
                json!({"actions":{"custom":action}}).to_string(),
            )?;
            let mut opts = linux_options();
            opts.session_config = Some("config.json".into());
            opts.load_session_config()?;
            for (focus, expected) in [
                ("null", "Missing Niri output name"),
                (
                    r#"{"name":"disabled","logical":null}"#,
                    "Focused Niri output is disabled",
                ),
                (
                    r#"{"name":"DP-3","logical":{"x":0,"y":0,"width":1920,"height":1080,"transform":"Normal"}}"#,
                    "Sandbox has no Wayland output",
                ),
            ] {
                fs::write("focus", "null")?;
                fs::write("stopped", "")?;
                fs::write("calls", "")?;
                let mut desktop = Backend::open(&opts).await?;
                let sandbox =
                    Backend::open(&Options::parse_from(["skipper", "--mode", "sandbox"])).await?;
                desktop.renderer = sandbox.renderer;
                let capture = desktop.capture.clone();
                verify_dp2_capture(&capture).await?;
                desktop
                    .execute(&json!({"type":"computer.hold","button":"left"}))
                    .await?;
                fs::write("focus", focus)?;
                let err = desktop
                    .execute(&json!({"type":"computer.text","text":"@ff custom"}))
                    .await
                    .unwrap_err();
                assert!(err.to_string().contains(expected), "{err:#}");
                assert_eq!(fs::read_to_string("stopped")?, "eof\n");
                assert_capture_stopped(&capture).await?;
                let calls = fs::read_to_string("calls")?;
                assert!(
                    desktop
                        .execute(&json!({"type":"computer.text","text":"@ff custom"}))
                        .await
                        .is_err()
                );
                assert_eq!(fs::read_to_string("calls")?, calls);
                assert!(
                    desktop
                        .execute(&json!({"type":"computer.click"}))
                        .await
                        .is_err()
                );
            }
            Ok(())
        },
    )
}

#[test]
fn vicinae_open_is_idempotent_and_types_physical_keys() -> Result<()> {
    isolated_on(
        "vicinae_open_is_idempotent_and_types_physical_keys",
        "NIRI_SOCKET",
        async {
            wayland_worker()?;
            let mut desktop = Backend::open(&linux_options()).await?;
            for cmd in [
                json!({"type":"computer.hotkey","name":"spotlight"}),
                json!({"type":"computer.hotkey","name":"spotlight"}),
                json!({"type":"computer.text","text":"Yes"}),
                json!({"type":"computer.press","key":"enter"}),
            ] {
                desktop.execute(&cmd).await?;
            }
            assert_eq!(
                fs::read_to_string("calls")?
                    .lines()
                    .filter(|line| line.starts_with("vicinae "))
                    .collect::<Vec<_>>(),
                ["vicinae open"]
            );
            assert_eq!(
                wayland_packets()?,
                [
                    json!({"op":"press","code":21,"mods":1}),
                    json!({"op":"press","code":18,"mods":0}),
                    json!({"op":"press","code":31,"mods":0}),
                    json!({"op":"press","code":28,"mods":0}),
                ]
            );
            desktop.reset().await
        },
    )
}

#[test]
fn vicinae_missing_or_wrong_output_blocks_keyboard() -> Result<()> {
    isolated_on(
        "vicinae_missing_or_wrong_output_blocks_keyboard",
        "NIRI_SOCKET",
        async {
            wayland_worker()?;
            let mut desktop = Backend::open(&linux_options()).await?;
            for layers in [
                "[]",
                r#"[{"namespace":"vicinae","output":"DP-1","keyboard_interactivity":"Exclusive"}]"#,
                r#"[{"namespace":"vicinae","output":"DP-2","keyboard_interactivity":"None"}]"#,
            ] {
                fs::write("layers", layers)?;
                if std::path::Path::new("opened").exists() {
                    fs::remove_file("opened")?;
                }
                let error = desktop
                    .execute(&json!({"type":"computer.hotkey","name":"spotlight"}))
                    .await
                    .unwrap_err();
                assert!(
                    error.to_string().contains("Vicinae did not appear"),
                    "{error:#}"
                );
                for cmd in [
                    json!({"type":"computer.text","text":"secret"}),
                    json!({"type":"computer.press","key":"enter"}),
                ] {
                    assert!(desktop.execute(&cmd).await.is_err());
                }
            }
            assert!(!std::path::Path::new("packets").exists());
            Ok(())
        },
    )
}

#[test]
fn niri_capture_and_input_share_the_enabled_output() -> Result<()> {
    isolated_on(
        "niri_capture_and_input_share_the_enabled_output",
        "NIRI_SOCKET",
        async {
            wayland_worker()?;
            let mut desktop = Backend::open(&linux_options()).await?;
            verify_dp2_capture(&desktop.capture).await?;
            for cmd in [
                json!({"type":"computer.click","x":41,"y":67}),
                json!({"type":"computer.hold","key":"ctrl"}),
                json!({"type":"computer.scroll","delta_y":-80}),
                json!({"type":"computer.press","key":"l"}),
                json!({"type":"computer.release"}),
                json!({"type":"computer.text","text":"hello"}),
                json!({"type":"computer.inspect"}),
                json!({"type":"computer.hotkey","name":"space_left"}),
                json!({"type":"computer.hotkey","name":"space_right"}),
            ] {
                desktop.execute(&cmd).await?;
            }
            desktop.reset().await?;
            assert_eq!(fs::read_to_string("output")?, "--output DP-2\n");
            let packets = wayland_packets()?;
            assert_eq!(
                packets,
                [
                    json!({"op":"move","x":41,"y":67,"width":1280,"height":720,"transform":"Flipped180"}),
                    json!({"op":"button","code":272,"down":true}),
                    json!({"op":"button","code":272,"down":false}),
                    json!({"op":"modifiers","mods":4}),
                    json!({"op":"move","x":41,"y":67,"width":1280,"height":720,"transform":"Flipped180"}),
                    json!({"op":"scroll","dx":0,"dy":2}),
                    json!({"op":"press","code":38,"mods":4}),
                    json!({"op":"modifiers","mods":0}),
                    json!({"op":"press","code":35,"mods":0}),
                    json!({"op":"press","code":18,"mods":0}),
                    json!({"op":"press","code":38,"mods":0}),
                    json!({"op":"press","code":38,"mods":0}),
                    json!({"op":"press","code":24,"mods":0}),
                ]
            );
            assert_eq!(
                fs::read_to_string("calls")?,
                concat!(
                    "niri msg -j focused-output\n",
                    "niri msg -j outputs\n",
                    "grim -c -t jpeg -q 75 -o DP-2 -s 0.5 -\n",
                    "niri msg -j focused-window\n",
                    "niri msg action focus-workspace-up\n",
                    "niri msg action focus-workspace-down\n",
                )
            );
            Ok(())
        },
    )
}
#[test]
fn wayland_hold_requires_a_ready_worker() -> Result<()> {
    isolated_on(
        "wayland_hold_requires_a_ready_worker",
        "NIRI_SOCKET",
        async {
            wayland_worker()?;
            let mut desktop = Backend::open(&linux_options()).await?;
            let hold = json!({"type":"computer.hold","key":"ctrl"});
            fs::write("fail-start", "")?;
            assert!(desktop.execute(&hold).await.is_err());
            assert!(desktop.modifiers().is_empty());
            fs::remove_file("fail-start")?;
            desktop.execute(&hold).await?;
            assert_eq!(desktop.modifiers(), ["ctrl"]);
            desktop.reset().await?;
            Ok(())
        },
    )
}

#[test]
fn wayland_worker_exit_clears_acknowledged_modifiers_on_recovery() -> Result<()> {
    isolated_on(
        "wayland_worker_exit_clears_acknowledged_modifiers_on_recovery",
        "NIRI_SOCKET",
        async {
            wayland_worker()?;
            let mut desktop = Backend::open(&linux_options()).await?;
            fs::write("exit-after-ok", "")?;
            desktop
                .execute(&json!({"type":"computer.hold","key":"ctrl"}))
                .await?;
            assert!(
                desktop
                    .execute(&json!({"type":"computer.hold","key":"shift"}))
                    .await
                    .is_err()
            );
            assert!(desktop.modifiers().is_empty());
            fs::remove_file("exit-after-ok")?;
            desktop
                .execute(&json!({"type":"computer.scroll","delta_y":-80}))
                .await?;
            desktop.reset().await?;
            assert_eq!(
                fs::read_to_string("output")?,
                "--output DP-2\n--output DP-2\n"
            );
            assert_eq!(
                wayland_packets()?,
                [
                    json!({"op":"modifiers","mods":4}),
                    json!({"op":"move","x":640,"y":360,"width":1280,"height":720,"transform":"Flipped180"}),
                    json!({"op":"scroll","dx":0,"dy":2}),
                ]
            );
            Ok(())
        },
    )
}
