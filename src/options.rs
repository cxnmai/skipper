use std::env;

use std::ffi::OsStr;
use std::net::SocketAddrV4;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Result, ensure};
use clap::{Parser, ValueEnum};
use serde::Serialize;

use crate::{
    actions::Actions,
    audio_devices::{normalize_device_name, validate_device_name},
    config::{
        ConfigFile, DEFAULT_FPS, DEFAULT_MODEL, DEFAULT_REASONING_EFFORT, Driver, PlannerConfig,
        PlannerMode, PlannerTools, default_config_dir, parse_rtc_http_proxy, resolve_load_path_in,
        resolve_save_path_in, validate_model,
    },
};

pub const DEFAULT_WAKE_PHRASE: &str = "hey skipper";
pub const DEFAULT_STOP_PHRASE: &str = "stop skipper";
pub const DEFAULT_WAKE_THRESHOLD: f32 = 0.25;

#[derive(Clone, Debug, PartialEq)]
pub struct WakeConfig {
    pub enabled: bool,
    pub start_phrases: Vec<String>,
    pub stop_phrases: Vec<String>,
    pub threshold: f32,
    pub chimes: bool,
    pub model_dir: Option<PathBuf>,
}

impl Default for WakeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            start_phrases: vec![DEFAULT_WAKE_PHRASE.to_owned()],
            stop_phrases: vec![DEFAULT_STOP_PHRASE.to_owned()],
            threshold: DEFAULT_WAKE_THRESHOLD,
            chimes: true,
            model_dir: None,
        }
    }
}

impl WakeConfig {
    pub fn primary_start_phrase(&self) -> &str {
        self.start_phrases
            .first()
            .map(String::as_str)
            .unwrap_or(DEFAULT_WAKE_PHRASE)
    }

    pub fn primary_stop_phrase(&self) -> &str {
        self.stop_phrases
            .first()
            .map(String::as_str)
            .unwrap_or(DEFAULT_STOP_PHRASE)
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.threshold.is_finite() && (0.05..=0.95).contains(&self.threshold),
            "Use a wake-word threshold between 0.05 and 0.95"
        );
        ensure!(
            !self.start_phrases.is_empty() && self.start_phrases.len() <= 16,
            "Configure between 1 and 16 wake start phrases"
        );
        ensure!(
            self.stop_phrases.len() <= 16,
            "Configure at most 16 wake stop phrases"
        );
        for phrase in self.start_phrases.iter().chain(&self.stop_phrases) {
            let trimmed = phrase.trim();
            ensure!(
                !trimmed.is_empty()
                    && trimmed.len() <= 120
                    && !trimmed.chars().any(char::is_control),
                "Wake phrases must be non-empty single-line text up to 120 characters"
            );
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Sandbox,
    Linux,
}

impl Mode {
    pub fn is_desktop(self) -> bool {
        self == Self::Linux
    }
}

#[derive(Clone, Debug, clap::Subcommand)]
pub enum Subcommand {
    /// Serve Skipper to other agents as an MCP server on stdin and stdout.
    Mcp,
}

#[derive(Clone, Debug, Parser)]
#[command(
    name = "skipper",
    version,
    about = "A native Pond OS WebRTC client for Skydive"
)]
pub struct Options {
    #[command(subcommand)]
    pub command: Option<Subcommand>,
    /// Check local tools, display session, and account access without starting a session.
    #[arg(long, visible_alias = "doctor")]
    pub probe: bool,
    /// Sign in with ChatGPT (browser OAuth or device code) and verify credentials without starting a session.
    #[arg(long, conflicts_with_all = ["probe", "demo", "bar"])]
    pub login: bool,
    /// Use a named Skipper sign-in for this run, or 'default' for the original account.
    #[arg(long, value_name = "NAME")]
    pub account: Option<String>,
    /// Snapshot the selection before starting any session or wake listener.
    #[arg(skip)]
    pub accounts: crate::auth::Accounts,
    /// Run an offline click-through ink overlay demo without an account.
    #[arg(long)]
    pub demo: bool,
    /// Launch the native control interface.
    #[arg(long)]
    pub bar: bool,
    /// Allow launching another interface alongside an already-running one.
    #[arg(long)]
    pub allow_multiple: bool,
    /// Open hidden for an agent's request and quit once nothing needs the interface.
    #[arg(long, hide = true, requires = "bar")]
    pub(crate) background: bool,
    /// The session belongs to another agent, which is told what Skydive does.
    #[arg(skip)]
    pub(crate) agent: bool,
    /// Carry native WebRTC over ICE-TCP through a loopback HTTP CONNECT proxy, e.g. 127.0.0.1:8080
    /// (overrides SKIPPER_RTC_HTTP_PROXY and config.toml).
    #[arg(long, value_name = "HOST:PORT")]
    rtc_http_proxy: Option<String>,
    /// Send instructions on stdin. /overlay off|on hides/shows ink. /clear erases ink. /quit or EOF disconnects.
    #[arg(long)]
    pub interactive: bool,
    /// Send the default PulseAudio/PipeWire microphone.
    #[arg(long, conflicts_with_all = ["audio_input", "no_mic"])]
    mic: bool,
    /// Do not send the microphone initially (it can be enabled in-session).
    #[arg(long)]
    no_mic: bool,
    /// Microphone device name or PulseAudio/PipeWire source ID (use "default" for system default).
    #[arg(long, value_name = "DEVICE")]
    mic_device: Option<String>,
    /// Share the default PulseAudio/PipeWire desktop output.
    #[arg(long, conflicts_with = "audio_input")]
    system_audio: bool,
    /// Send a 48 kHz mono PCM16 WAV once (Rust).
    #[arg(long, value_name = "WAV")]
    pub audio_input: Option<PathBuf>,
    /// Record incoming WebRTC audio to a new WAV (Rust).
    #[arg(long, value_name = "WAV")]
    pub audio_output: Option<PathBuf>,
    /// Play incoming WebRTC audio through the default speaker (Rust).
    #[arg(long)]
    play_audio: bool,
    /// Speaker device name or PulseAudio/PipeWire sink ID (use "default" for system default).
    #[arg(long, value_name = "DEVICE")]
    speaker_device: Option<String>,
    /// Read ink labels locally using eSpeak NG.
    #[arg(long)]
    speak_labels: bool,
    /// Listen locally on the microphone for a wake word (default: "hey skipper") to start
    /// sessions and a stop phrase (default: "stop skipper") to end them hands-free.
    #[arg(long, conflicts_with_all = ["no_wake_word", "audio_input"])]
    wake_word: bool,
    /// Disable always-listening wake-word mode (overrides config.toml / session.json).
    #[arg(long, conflicts_with = "wake_word")]
    no_wake_word: bool,
    /// Spoken phrase(s) that start a session when wake-word mode is active (repeatable).
    #[arg(long, value_name = "PHRASE")]
    wake_phrase: Vec<String>,
    /// Spoken phrase(s) that immediately stop an active session locally (repeatable).
    #[arg(long, value_name = "PHRASE")]
    stop_phrase: Vec<String>,
    /// Detection threshold (0.05..=0.95) for local wake/stop-word spotting (default: 0.25).
    #[arg(long, value_name = "SCORE")]
    wake_threshold: Option<f32>,
    /// Directory containing the offline Zipformer KWS ONNX model files.
    #[arg(long, value_name = "DIR")]
    wake_model_dir: Option<PathBuf>,
    /// Disable local audio chimes when wake-word triggers start, connect, or stop a session.
    #[arg(long)]
    no_wake_chimes: bool,
    /// Capture target; sandbox is for internal deterministic tests.
    #[cfg_attr(not(test), arg(long, value_enum, default_value = "linux", hide = true))]
    #[cfg_attr(test, arg(long, value_enum, default_value = "sandbox", hide = true))]
    pub mode: Mode,
    /// Initial instruction.
    #[arg(long)]
    prompt: Option<String>,
    /// Extra session instructions, separate from the initial user message.
    #[arg(long, value_name = "TEXT")]
    context: Option<String>,
    /// Show the session instructions locally without signaling or sending input.
    #[arg(long, conflicts_with_all = ["login", "probe", "demo"])]
    pub print_context: bool,
    /// Read settings from TOML or JSON instead of $XDG_CONFIG_HOME/skipper/config.toml (fallback: session.json).
    #[arg(long, visible_alias = "config", value_name = "FILE")]
    pub session_config: Option<PathBuf>,
    #[arg(skip)]
    pub(crate) actions: Actions,
    #[arg(skip)]
    pub loaded_config: ConfigFile,
    #[arg(skip)]
    pub loaded_config_path: Option<PathBuf>,
    #[arg(skip)]
    config_dir_override: Option<Option<PathBuf>>,
    #[arg(skip)]
    session_mic: Option<bool>,
    #[arg(skip)]
    session_system_audio: Option<bool>,
    #[arg(skip)]
    session_overlay: Option<bool>,
    #[arg(skip)]
    session_context: Option<String>,
    /// Send an additional instruction on reaching the second sandbox button.
    #[arg(long, default_value = "", hide = true)]
    pub steer_on_step2: String,
    /// Who operates the desktop: Skydive, or an ordinary vision model that works from screenshots
    /// and takes typed requests only (defaults to config.toml or skydive).
    #[arg(long, value_enum)]
    driver: Option<Driver>,
    /// Model for --driver llm (default: gpt-6-luna). Prefix DeepSeek models with stencil/ for OMP Pass.
    #[arg(long, value_name = "MODEL")]
    model: Option<String>,
    /// Model reasoning effort (defaults to config.toml or low).
    #[arg(long, value_parser = ["none", "xlow", "low", "medium", "high", "xhigh"])]
    reasoning_effort: Option<String>,
    /// Screen captures per second, up to 30 (defaults to config.toml or 10).
    #[arg(long)]
    fps: Option<f64>,
    /// Session limit in seconds. Defaults to 35 for non-interactive sessions, or 300 with --driver llm.
    #[arg(long, value_name = "SECONDS")]
    timeout: Option<f64>,
    /// Disconnect after this many seconds of inactivity in --bar. Disabled by default.
    #[arg(long, requires = "bar", value_name = "SECONDS", value_parser = clap::value_parser!(u32).range(1..))]
    pub(crate) idle_timeout: Option<u32>,
    /// Connect immediately when the control interface opens.
    #[arg(long)]
    auto_connect: bool,
    /// Disable the transparent click-through annotation layer.
    #[arg(long)]
    no_overlay: bool,
    /// Reveal reply text progressively on Wayland layer-shell overlays.
    #[arg(long, conflicts_with = "no_typewriter")]
    typewriter: bool,
    /// Show replies immediately, overriding the typewriter setting.
    #[arg(long, conflicts_with = "typewriter")]
    no_typewriter: bool,
    /// Experimental: save Skydive task records locally and offer them on reconnect.
    #[arg(long, conflicts_with = "no_task_memory")]
    task_memory: bool,
    /// Disable local task memory, overriding config.toml.
    #[arg(long, conflicts_with = "task_memory")]
    no_task_memory: bool,
    /// Delete only this account's local task archive for the chosen mode, then exit.
    #[arg(long, conflicts_with_all = [
        "task_memory", "no_task_memory", "bar", "probe", "login", "demo", "interactive",
        "print_context", "wake_word", "prompt"
    ])]
    pub reset_task_memory: bool,
    /// Append private session events to a JSONL file.
    #[arg(long, value_name = "FILE")]
    pub trace: Option<PathBuf>,
    /// Send typed goals to a parent Codex model that directs Skydive (metered, audio off by default).
    #[arg(
        long,
        help_heading = "Advanced planning",
        conflicts_with = "no_planner"
    )]
    planner: bool,
    /// Disable the planner, overriding config.toml.
    #[arg(long, help_heading = "Advanced planning")]
    no_planner: bool,
    /// With --planner, wait after each directive (step, default) or work through a queue (continuous).
    #[arg(long, value_enum, help_heading = "Advanced planning")]
    planner_mode: Option<PlannerMode>,
    /// Parent tools. Full runs the local Codex agent with live search and unrestricted shell access without approval.
    #[arg(long, value_enum, help_heading = "Advanced planning")]
    planner_tools: Option<PlannerTools>,
    /// Use local Codex and live search to print a pre-session brief for --prompt, then exit without connecting.
    #[arg(long, help_heading = "Advanced planning", conflicts_with_all = ["bar", "interactive", "demo", "login", "probe", "print_context"])]
    pub planner_prepare: bool,
    /// Reference material for the live planner only. Use --context for information shared with Skydive.
    #[arg(long, help_heading = "Advanced planning", value_name = "TEXT")]
    planner_brief: Option<String>,
    /// Vision model for the planner (default: gpt-6.3-astra).
    #[arg(long, help_heading = "Advanced planning", value_name = "MODEL")]
    planner_model: Option<String>,
    /// Reasoning effort for planner turns (default: low). Supported values depend on the model.
    #[arg(long, help_heading = "Advanced planning", value_name = "EFFORT")]
    planner_reasoning_effort: Option<String>,
    /// Codex service tier for planner turns: `fast` for priority processing (more quota), or `default`.
    #[arg(long, help_heading = "Advanced planning", value_name = "TIER")]
    planner_service_tier: Option<String>,
    /// Seconds between routine planner reviews (5..=3600, default: 15).
    #[arg(long, help_heading = "Advanced planning", value_name = "SECONDS")]
    planner_interval: Option<u64>,
    /// Allow Skydive reports to bring the next review forward to 5 seconds (default: true).
    #[arg(long, help_heading = "Advanced planning", value_name = "BOOL")]
    planner_review_on_report: Option<bool>,
    /// Persistent instructions included with every parent turn, separate from Skydive's context.
    #[arg(
        long,
        visible_alias = "planner-meta-prompt",
        help_heading = "Advanced planning",
        value_name = "TEXT"
    )]
    planner_instructions: Option<String>,
}

impl Options {
    fn native_audio_ok(&self) -> bool {
        self.audio_input.is_none()
    }

    /// Whether an ordinary model operates the desktop in place of Skydive.
    pub fn llm(&self) -> bool {
        self.driver.or(self.loaded_config.driver) == Some(Driver::Llm)
    }

    pub fn model(&self) -> &str {
        self.model
            .as_deref()
            .or(self.loaded_config.model.as_deref())
            .unwrap_or(DEFAULT_MODEL)
    }

    pub(crate) fn stencil_model(&self) -> Option<&str> {
        if self.llm() {
            self.model().strip_prefix("stencil/")
        } else {
            None
        }
    }

    /// The arguments that make another Skipper process use the same driver.
    pub(crate) fn driver_args(&self) -> Vec<&str> {
        let mut args = Vec::new();
        if let Some(driver) = self.driver {
            args.extend([
                "--driver",
                match driver {
                    Driver::Skydive => "skydive",
                    Driver::Llm => "llm",
                },
            ]);
        }
        if let Some(model) = &self.model {
            args.extend(["--model", model]);
        }
        args
    }

    /// The name of whatever operates the desktop.
    pub(crate) fn operator(&self) -> &str {
        if self.llm() { self.model() } else { "Skydive" }
    }

    pub fn planner_enabled(&self) -> bool {
        let enabled = self.planner
            || self
                .loaded_config
                .planner
                .as_ref()
                .is_some_and(|p| p.enabled);
        // The built-in sandbox demo supplies its own implicit prompt.
        let accepts_text = self.bar
            || self.interactive
            || self.print_context
            || self.prompt.as_deref().is_some_and(|s| !s.trim().is_empty());
        enabled && !self.no_planner && accepts_text
    }

    pub fn planner_config(&self) -> PlannerConfig {
        let mut config = self.loaded_config.planner.clone().unwrap_or_default();
        config.enabled = self.planner_enabled();
        if let Some(mode) = self.planner_mode {
            config.mode = mode;
        }
        if let Some(tools) = self.planner_tools {
            config.tools = tools;
        }
        if let Some(model) = &self.planner_model {
            config.model.clone_from(model);
        }
        if let Some(effort) = &self.planner_reasoning_effort {
            config.reasoning_effort.clone_from(effort);
        }
        if let Some(tier) = &self.planner_service_tier {
            config.service_tier = if tier == "default" {
                String::new()
            } else {
                tier.clone()
            };
        }
        if let Some(interval) = self.planner_interval {
            config.interval_seconds = interval;
        }
        if let Some(enabled) = self.planner_review_on_report {
            config.review_on_report = enabled;
        }
        if let Some(instructions) = &self.planner_instructions {
            config.instructions.clone_from(instructions);
        }
        if let Some(brief) = &self.planner_brief {
            config.brief.clone_from(brief);
        }
        config
    }

    pub(crate) fn planner_text_only(&self) -> bool {
        self.planner_enabled()
            && !self
                .loaded_config
                .planner
                .as_ref()
                .is_some_and(|p| p.use_audio_settings)
    }

    pub(crate) fn has_local_actions(&self) -> bool {
        self.mode.is_desktop() && !self.actions.is_empty()
    }

    pub fn mic(&self) -> bool {
        if self.llm() {
            return false;
        }
        if let Some(enabled) = self.session_mic {
            return enabled;
        }
        if let Some(enabled) = self.configured_mic() {
            return enabled;
        }
        self.native_audio_ok() && !self.demo() && default_mic_available()
    }

    fn configured_mic(&self) -> Option<bool> {
        if self.mic {
            Some(true)
        } else if self.no_mic || self.planner_text_only() {
            Some(false)
        } else if self.native_audio_ok() {
            self.loaded_config.mic
        } else {
            Some(false)
        }
    }

    /// Whether the user can give another request after Skydive finishes one.
    /// Planner sessions still end, since `computer.stop` pauses the planner.
    pub(crate) fn accepts_follow_ups(&self) -> bool {
        // The microphone is on by default and in saved settings, so with a prompt
        // it only counts when requested for this run.
        let mic = self.mic()
            && (self.prompt().trim().is_empty() || self.mic || self.session_mic == Some(true));
        !self.planner_enabled() && (mic || self.bar || self.interactive)
    }

    /// Settings for a request from another agent, which directs Skydive itself
    /// and reads its answer from on-screen labels. No audio is shared.
    pub(crate) fn for_agent(mut self) -> Self {
        self.session_mic = Some(false);
        self.session_system_audio = Some(false);
        self.session_overlay = Some(true);
        self.no_planner = true;
        self.agent = true;
        self
    }

    pub fn set_mic(&mut self, enabled: bool) {
        self.session_mic = Some(enabled);
    }

    pub fn mic_device(&self) -> Option<String> {
        match self.mic_device.as_deref() {
            Some(cli) => normalize_device_name(Some(cli)),
            None => normalize_device_name(self.loaded_config.mic_device.as_deref()),
        }
    }

    pub fn speaker_device(&self) -> Option<String> {
        match self.speaker_device.as_deref() {
            Some(cli) => normalize_device_name(Some(cli)),
            None => normalize_device_name(self.loaded_config.speaker_device.as_deref()),
        }
    }

    pub fn system_audio(&self) -> bool {
        if self.llm() {
            return false;
        }
        if let Some(enabled) = self.session_system_audio {
            return enabled;
        }
        self.system_audio
            || (self.native_audio_ok()
                && self.mode.is_desktop()
                && !self.planner_text_only()
                && self.loaded_config.system_audio.unwrap_or(false))
    }

    pub fn set_system_audio(&mut self, enabled: bool) {
        self.session_system_audio = Some(enabled);
    }

    pub fn play_audio(&self) -> bool {
        if self.llm() {
            false
        } else if self.play_audio {
            true
        } else {
            self.native_audio_ok() && self.loaded_config.play_audio.unwrap_or(false)
        }
    }

    pub fn speak_labels(&self) -> bool {
        self.speak_labels || self.loaded_config.speak_labels.unwrap_or(false)
    }

    pub fn auto_connect(&self) -> bool {
        self.auto_connect || self.loaded_config.auto_connect.unwrap_or(false)
    }

    pub fn overlay(&self) -> bool {
        if let Some(enabled) = self.session_overlay {
            return enabled;
        }
        if self.no_overlay {
            false
        } else {
            self.loaded_config.overlay.unwrap_or(true)
        }
    }

    pub fn no_overlay(&self) -> bool {
        !self.overlay()
    }

    pub fn set_overlay(&mut self, enabled: bool) {
        self.session_overlay = Some(enabled);
    }

    pub(crate) fn can_pause_actions(&self) -> bool {
        self.bar && (self.mode == Mode::Linux || (cfg!(test) && self.mode == Mode::Sandbox))
    }

    pub fn typewriter_enabled(&self) -> bool {
        !self.no_typewriter && (self.typewriter || self.loaded_config.typewriter.unwrap_or(false))
    }

    pub fn task_memory_enabled(&self) -> bool {
        if self.no_task_memory || self.llm() {
            false
        } else {
            self.task_memory || self.loaded_config.task_memory.unwrap_or(false)
        }
    }

    pub fn task_memory_cli_override(&self) -> Option<&'static str> {
        if self.task_memory {
            Some("--task-memory")
        } else if self.no_task_memory {
            Some("--no-task-memory")
        } else {
            None
        }
    }

    pub fn wake_word_enabled(&self) -> bool {
        if self.no_wake_word || self.llm() {
            false
        } else if self.wake_word {
            true
        } else if self.planner_text_only()
            || self.interactive
            || self.audio_input.is_some()
            || self.demo
            || self.probe
            || self.login
        {
            false
        } else {
            self.loaded_config.resolved_wake_config().enabled
        }
    }

    pub fn wake_config(&self) -> WakeConfig {
        let mut cfg = self.loaded_config.resolved_wake_config();
        cfg.enabled = self.wake_word_enabled();
        if !self.wake_phrase.is_empty() {
            cfg.start_phrases = self
                .wake_phrase
                .iter()
                .map(|p| p.trim().to_owned())
                .collect();
        }
        if !self.stop_phrase.is_empty() {
            cfg.stop_phrases = self
                .stop_phrase
                .iter()
                .map(|p| p.trim().to_owned())
                .collect();
        }
        if let Some(threshold) = self.wake_threshold {
            cfg.threshold = threshold;
        }
        if let Some(dir) = &self.wake_model_dir {
            cfg.model_dir = Some(dir.clone());
        }
        if self.no_wake_chimes {
            cfg.chimes = false;
        }
        cfg
    }

    pub fn log_details(&self) -> bool {
        self.loaded_config.log_details.unwrap_or(false)
    }

    pub fn close_to_tray(&self) -> bool {
        self.loaded_config.close_to_tray.unwrap_or(false)
    }

    pub fn reasoning_effort(&self) -> &str {
        self.reasoning_effort
            .as_deref()
            .or(self.loaded_config.reasoning_effort.as_deref())
            .unwrap_or(DEFAULT_REASONING_EFFORT)
    }

    pub fn rtc_http_proxy(&self) -> Result<Option<SocketAddrV4>> {
        self.rtc_http_proxy_with(env::var("SKIPPER_RTC_HTTP_PROXY").ok())
    }

    fn rtc_http_proxy_with(&self, env: Option<String>) -> Result<Option<SocketAddrV4>> {
        self.rtc_http_proxy
            .clone()
            .or(env.filter(|value| !value.trim().is_empty()))
            .or_else(|| self.loaded_config.rtc_http_proxy.clone())
            .map(|value| parse_rtc_http_proxy(&value))
            .transpose()
    }

    pub fn fps(&self) -> f64 {
        self.fps.or(self.loaded_config.fps).unwrap_or(DEFAULT_FPS)
    }

    pub fn timeout_secs(&self) -> Option<f64> {
        self.timeout.or(self.loaded_config.timeout)
    }

    pub fn context(&self) -> Option<&str> {
        self.context
            .as_deref()
            .or(self.loaded_config.context.as_deref())
    }

    pub fn session_context(&self) -> Option<&str> {
        self.session_context
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    pub fn set_session_context(&mut self, context: Option<String>) {
        self.session_context = context
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
    }

    /// CLI flag names currently overriding persistent config values for this process.
    pub fn cli_config_override_flags(&self) -> Vec<&'static str> {
        [
            (self.mic, "--mic"),
            (self.no_mic, "--no-mic"),
            (self.mic_device.is_some(), "--mic-device"),
            (self.system_audio, "--system-audio"),
            (self.no_overlay, "--no-overlay"),
            (self.typewriter, "--typewriter"),
            (self.no_typewriter, "--no-typewriter"),
            (self.task_memory, "--task-memory"),
            (self.no_task_memory, "--no-task-memory"),
            (self.auto_connect, "--auto-connect"),
            (self.play_audio, "--play-audio"),
            (self.speaker_device.is_some(), "--speaker-device"),
            (self.speak_labels, "--speak-labels"),
            (self.driver.is_some(), "--driver"),
            (self.model.is_some(), "--model"),
            (self.reasoning_effort.is_some(), "--reasoning-effort"),
            (self.fps.is_some(), "--fps"),
            (self.timeout.is_some(), "--timeout"),
            (self.context.is_some(), "--context"),
            (self.planner, "--planner"),
            (self.no_planner, "--no-planner"),
            (self.planner_mode.is_some(), "--planner-mode"),
            (self.planner_tools.is_some(), "--planner-tools"),
            (self.planner_brief.is_some(), "--planner-brief"),
            (self.planner_model.is_some(), "--planner-model"),
            (
                self.planner_reasoning_effort.is_some(),
                "--planner-reasoning-effort",
            ),
            (
                self.planner_service_tier.is_some(),
                "--planner-service-tier",
            ),
            (self.planner_interval.is_some(), "--planner-interval"),
            (
                self.planner_review_on_report.is_some(),
                "--planner-review-on-report",
            ),
            (
                self.planner_instructions.is_some(),
                "--planner-instructions",
            ),
            (self.wake_word, "--wake-word"),
            (self.no_wake_word, "--no-wake-word"),
            (!self.wake_phrase.is_empty(), "--wake-phrase"),
            (!self.stop_phrase.is_empty(), "--stop-phrase"),
            (self.wake_threshold.is_some(), "--wake-threshold"),
            (self.wake_model_dir.is_some(), "--wake-model-dir"),
            (self.no_wake_chimes, "--no-wake-chimes"),
        ]
        .into_iter()
        .filter_map(|(set, flag)| set.then_some(flag))
        .collect()
    }

    fn effective_config_dir(&self) -> Option<PathBuf> {
        match &self.config_dir_override {
            Some(dir) => dir.clone(),
            None => default_config_dir(),
        }
    }

    pub fn save_config_path(&self) -> Result<PathBuf> {
        let dir = self.effective_config_dir();
        resolve_save_path_in(dir.as_deref(), self.session_config.as_deref())
    }

    pub fn resolve_reload_path(&self) -> Option<PathBuf> {
        let dir = self.effective_config_dir();
        resolve_load_path_in(dir.as_deref(), self.session_config.as_deref())
    }

    pub fn load_session_config(&mut self) -> Result<()> {
        let dir = default_config_dir();
        self.load_session_config_from(dir.as_deref())
    }

    pub fn load_session_config_in(&mut self, config_dir: Option<&Path>) -> Result<()> {
        self.config_dir_override = Some(config_dir.map(Path::to_path_buf));
        self.load_session_config_from(config_dir)
    }

    fn load_session_config_from(&mut self, config_dir: Option<&Path>) -> Result<()> {
        if self.login || self.reset_task_memory || self.probe {
            return Ok(());
        }
        let Some(path) = resolve_load_path_in(config_dir, self.session_config.as_deref()) else {
            return Ok(());
        };
        let config = ConfigFile::load_from_path(&path)?;
        if self.demo {
            self.loaded_config.typewriter = config.typewriter;
            return Ok(());
        }
        self.loaded_config_path = Some(path);
        self.apply_config(&config);
        Ok(())
    }

    /// Apply a freshly edited `ConfigFile` onto live options (e.g. from `--bar` Settings).
    /// Explicit CLI flags retain precedence over `cfg`.
    pub fn apply_config(&mut self, cfg: &ConfigFile) {
        self.loaded_config = cfg.clone();
        self.actions = cfg.actions.clone();
    }

    pub fn validate(&self) -> Result<()> {
        if self.reset_task_memory {
            return Ok(());
        }
        self.planner_config().validate()?;
        if self.llm() {
            validate_model(self.model())?;
            ensure!(
                !self.planner_enabled(),
                "The planner directs Skydive. Turn it off to use the llm driver"
            );
            ensure!(
                !self.mic
                    && !self.system_audio
                    && !self.play_audio
                    && !self.wake_word
                    && self.audio_input.is_none(),
                "The llm driver takes typed requests only, without audio"
            );
        } else {
            ensure!(self.model.is_none(), "--model requires --driver llm");
        }
        if self.planner_prepare {
            ensure!(
                self.prompt.as_deref().is_some_and(|s| !s.trim().is_empty()),
                "--planner-prepare requires a goal via --prompt"
            );
            return Ok(());
        }
        ensure!(
            !self.planner || self.planner_enabled(),
            "--planner needs a typed goal via --prompt, --bar or --interactive"
        );
        let fps = self.fps();
        ensure!(
            fps > 0.0 && fps <= 30.0 && Duration::try_from_secs_f64(1.0 / fps).is_ok(),
            "Use a positive frame rate up to 30"
        );
        if let Some(seconds) = self.timeout_secs() {
            ensure!(
                Duration::try_from_secs_f64(seconds).is_ok_and(
                    |d| !d.is_zero() && std::time::Instant::now().checked_add(d).is_some()
                ),
                "Use a positive, finite timeout"
            );
        }
        ensure!(!(self.demo && self.bar), "Choose either --demo or --bar");
        ensure!(
            !self.demo || (!self.probe && !self.interactive),
            "--demo cannot be combined with --probe or --interactive"
        );
        ensure!(
            !self.bar || (!self.probe && !self.interactive),
            "--bar cannot be combined with --probe or --interactive"
        );
        ensure!(
            !self.system_audio() || self.mode.is_desktop(),
            "--system-audio requires a Linux session"
        );
        self.rtc_http_proxy()?;
        if let Some(device) = &self.mic_device {
            validate_device_name(device)?;
        }
        if let Some(device) = &self.speaker_device {
            validate_device_name(device)?;
        }
        self.wake_config().validate()?;
        if self.wake_word {
            ensure!(
                !self.probe && !self.login && !self.demo && !self.interactive,
                "--wake-word cannot be combined with --probe, --login, --demo or --interactive"
            );
        }
        if self.wake_word_enabled() && !self.bar && !self.print_context {
            ensure!(
                self.audio_input.is_none(),
                "Wake-word mode cannot be combined with --audio-input"
            );
        }
        if let Some(path) = &self.audio_output {
            ensure!(!path.exists(), "Choose a new file for --audio-output");
        }

        if self.speak_labels() {
            ensure!(
                executable("espeak-ng").is_some(),
                "Local readback requires espeak-ng"
            );
        }

        if self.mic()
            || self.system_audio()
            || self.play_audio()
            || self.speak_labels()
            || (self.wake_word_enabled() && !self.bar && !self.print_context)
        {
            ensure!(
                executable("pacat").is_some(),
                "Install pacat for microphone, system audio or speaker access"
            );
        }
        Ok(())
    }

    pub fn limit(&self) -> Option<Duration> {
        self.timeout_secs()
            .map(Duration::from_secs_f64)
            .or_else(|| {
                let seconds = if self.llm() { 300 } else { 35 };
                (!self.bar && !self.wake_word_enabled()).then_some(Duration::from_secs(seconds))
            })
    }

    pub(crate) fn demo(&self) -> bool {
        self.prompt.is_none()
            && self.mode == Mode::Sandbox
            && !self.demo
            && !self.bar
            && !self.interactive
            && self.session_mic.or(self.configured_mic()) != Some(true)
            && !self.wake_word_enabled()
            && self.audio_input.is_none()
    }

    pub fn set_prompt(&mut self, prompt: Option<String>) {
        self.prompt = prompt;
    }

    pub fn sandbox_task(&self) -> bool {
        self.demo() && self.steer_on_step2.is_empty()
    }

    pub fn prompt(&self) -> &str {
        if self.demo() {
            "Complete the on-screen task steps in order. Wait after ALL STEPS COMPLETE."
        } else {
            self.prompt.as_deref().unwrap_or_default()
        }
    }
}

pub(crate) fn default_data_dir() -> Option<PathBuf> {
    env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("share")))
}

pub(crate) fn default_mic_available() -> bool {
    executable("pacat").is_some()
}

fn executable_in(name: &str, path_env: Option<&OsStr>) -> Option<PathBuf> {
    env::split_paths(path_env?)
        .map(|dir| dir.join(name))
        .find(|path| {
            path.metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

pub fn executable(name: &str) -> Option<PathBuf> {
    executable_in(name, env::var_os("PATH").as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bar_opened_for_an_agent_keeps_the_chosen_driver() -> Result<()> {
        let chosen = Options::parse_from(["skipper", "--driver", "llm", "--model", "gpt-x", "mcp"]);
        let bar =
            Options::try_parse_from(["skipper", "--bar"].into_iter().chain(chosen.driver_args()))?;
        bar.validate()?;
        assert!(bar.llm());
        assert_eq!(bar.operator(), "gpt-x");
        let plain = Options::parse_from(["skipper", "mcp"]);
        assert!(plain.driver_args().is_empty() && !plain.llm());
        Ok(())
    }

    #[test]
    fn only_skydive_listens() {
        let mut opts = Options::parse_from(["skipper", "--bar", "--driver", "llm"]);
        opts.set_mic(true);
        opts.set_system_audio(true);
        assert!(!opts.mic() && !opts.system_audio());
        for clash in ["--mic", "--wake-word", "--system-audio", "--planner"] {
            let opts = Options::parse_from(["skipper", "--bar", "--driver", "llm", clash]);
            assert!(opts.validate().is_err(), "{clash}");
        }
    }

    #[test]
    fn mic_can_be_enabled_after_starting_disabled() {
        let mut opts = Options::parse_from(["skipper", "--no-mic"]);
        assert!(!opts.mic());
        opts.set_mic(true);
        assert!(opts.mic());
        opts.set_mic(false);
        assert!(!opts.mic());
    }

    #[test]
    fn unsupported_platform_and_transport_flags_are_rejected() {
        for args in [
            vec!["skipper", "--ui"],
            vec!["skipper", "--transport", "chrome"],
            vec!["skipper", "--mode", "windows"],
            vec!["skipper", "--monitors", "all"],
            vec!["skipper", "--update"],
        ] {
            assert!(Options::try_parse_from(args).is_err());
        }
        assert_eq!(Options::parse_from(["skipper"]).mode, Mode::Sandbox);
    }

    #[test]
    fn session_mic_override_takes_precedence_over_config() {
        let mut opts = Options::parse_from(["skipper"]);
        opts.loaded_config.mic = Some(false);
        assert!(!opts.mic());
        opts.set_mic(true);
        assert!(opts.mic());
    }
}
