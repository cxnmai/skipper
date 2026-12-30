use std::{env, fs, os::unix::fs::PermissionsExt, process::Command};

use anyhow::{Context, Result};
use clap::Parser;

use super::options::{Options, executable};

pub fn isolated_on(
    test: &str,
    socket: &str,
    fixture: impl Future<Output = Result<()>>,
) -> Result<()> {
    if env::var_os("SKIPPER_INPUT_FIXTURE").is_some() {
        assert_eq!(env::var("SKIPPER_INPUT_FIXTURE")?, env::var("PATH")?);
        fs::write("started", test)?;
        let _listeners = if socket == "NIRI_SOCKET" {
            use std::os::unix::net::UnixListener;
            Some((UnixListener::bind("test")?, UnixListener::bind("fixture")?))
        } else {
            None
        };
        return tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(fixture);
    }
    let dir = tempfile::tempdir()?;
    for name in ["niri", "grim", "vicinae"] {
        let exe = dir.path().join(name);
        fs::write(
            &exe,
            r#"#!/bin/sh
echo "${0##*/} $*" >> calls
case "$*" in
    'msg action focus-monitor-next')
        if test -f require-eof && ! test -s stopped; then exit 1; fi ;;
    'msg -j focused-output')
        if test -f fail-focus; then exit 1; fi
        if test -f focus; then exec "$CAT" focus; fi
        echo null ;;
    'msg -j outputs')
        if test -f outputs; then exec "$CAT" outputs; fi
        echo '{"DP-1":{"name":"DP-1","logical":null},"DP-2":{"name":"DP-2","logical":{"x":-2560,"y":0,"width":2560,"height":1440,"transform":"Flipped180"}}}' ;;
    'msg -j focused-window') echo '{"app_id":"editor","title":"Document"}' ;;
    open) if test -f opened; then exit 1; fi; > opened ;;
    'msg -j layers')
        if test -f layers; then exec "$CAT" layers; fi
        if ! test -f opened; then echo '[]'; exit 0; fi
        echo '[{"namespace":"vicinae","output":"DP-2","layer":"Top","keyboard_interactivity":"Exclusive"}]' ;;
    '-c -t jpeg -q 75 -o DP-3 -s 0.375 -') exec "$CAT" portrait.jpg ;;
    '-c -t jpeg -q 75 -o DP-2 -s 0.5 -') exec "$CAT" screen.jpg ;;
    '-c -t ppm -o DP-2 -s 0.5 -') exec "$CAT" screen.ppm ;;
esac
"#,
        )?;
        fs::set_permissions(exe, fs::Permissions::from_mode(0o700))?;
    }
    let child = Command::new(env::current_exe()?)
        .args(["--exact", test, "--nocapture"])
        .current_dir(dir.path())
        .env_clear()
        .env("SKIPPER_INPUT_FIXTURE", dir.path())
        .env("PATH", dir.path())
        .env("SLEEP", executable("sleep").context("missing sleep")?)
        .env("CAT", executable("cat").context("missing cat")?)
        .env(socket, "test")
        .env("WAYLAND_DISPLAY", "fixture")
        .env("XDG_RUNTIME_DIR", dir.path())
        .output()?;
    assert!(
        child.status.success(),
        "fixture test {test} failed ({})\nstdout:\n{}\nstderr:\n{}",
        child.status,
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr),
    );
    assert_eq!(fs::read_to_string(dir.path().join("started"))?, test);
    Ok(())
}

pub fn linux_options() -> Options {
    Options::parse_from(["skipper", "--mode", "linux", "--no-overlay"])
}

pub fn niri_action_options() -> Result<Options> {
    fs::write(
        "config.json",
        serde_json::json!({"actions":{"next":{
            "description":"Focus", "argv":["niri","msg","action","focus-monitor-next"]
        }}})
        .to_string(),
    )?;
    let mut opts = linux_options();
    opts.session_config = Some("config.json".into());
    opts.load_session_config()?;
    Ok(opts)
}

pub fn wayland_worker() -> Result<()> {
    fs::write(
        "skipper-wayland",
        r#"#!/bin/sh
echo "$@" >> output
if test -f fail-start; then exit 1; fi
if test -f block-ready; then > blocked; else echo ready; fi
while IFS= read -r packet; do
    echo "$packet" >> packets
    if test -f lose_ack; then exit 1; fi
    if test -f block-input; then > blocked; continue; fi
    if test -f reject; then echo failed; continue; fi
    echo ok
    if test -f exit-after-ok; then exit 0; fi
done
echo eof >> stopped
if test -f fail-stop; then exit 1; fi
if test -f command-error; then exit 2; fi
if test -f stall; then exec "$SLEEP" 5; fi
if test -f signal; then kill -TERM $$; fi
"#,
    )?;
    fs::set_permissions("skipper-wayland", fs::Permissions::from_mode(0o700))?;
    Ok(())
}

pub fn wayland_packets() -> Result<Vec<serde_json::Value>> {
    Ok(fs::read_to_string("packets")?
        .lines()
        .map(serde_json::from_str)
        .collect::<serde_json::Result<_>>()?)
}
