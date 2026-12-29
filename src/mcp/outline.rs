//! A short account of a task: one line per window Skydive worked in, not one per command.
use std::{collections::HashMap, mem};

use serde_json::Value;

const MAX_LINES: usize = 12;
const MAX_TITLE: usize = 60;
const MAX_TYPED: usize = 6;

#[derive(Clone, Debug, Default, PartialEq)]
struct Window {
    app: String,
    title: String,
}

impl Window {
    fn new(window: &Value) -> Self {
        let id = window["app_id"].as_str().unwrap_or_default();
        let name = id.rsplit('.').next().unwrap_or_default();
        let mut chars = name.chars();
        let app: String = chars
            .next()
            .map(|c| c.to_uppercase().chain(chars).collect())
            .unwrap_or_default();
        let mut title = one_line(window["title"].as_str().unwrap_or_default());
        // Browsers and editors end their titles with their own name.
        for separator in [" - ", " — ", " – ", " | "] {
            if let Some((page, suffix)) = title.rsplit_once(separator)
                && suffix.eq_ignore_ascii_case(&app)
            {
                title = page.to_owned();
                break;
            }
        }
        if title.eq_ignore_ascii_case(&app) {
            title.clear();
        }
        Self { app, title }
    }

    /// Ignores counters and spinners, which change without the page changing.
    fn same_page(&self, other: &Self) -> bool {
        let letters = |s: &str| s.chars().filter(|c| c.is_alphabetic()).collect::<String>();
        self.app == other.app && letters(&self.title) == letters(&other.title)
    }

    fn label(&self) -> String {
        match (self.app.as_str(), self.title.as_str()) {
            ("", "") => "Desktop".into(),
            (app, "") => app.into(),
            (app, title) => format!("{app}, {}", quote(title, MAX_TITLE)),
        }
    }
}

#[derive(Debug, Default)]
struct Step {
    window: Window,
    launcher: bool,
    clicks: usize,
    typed: Vec<String>,
    /// Text the caller did not supply is only counted: it could be private.
    hidden: usize,
    keys: Vec<(String, usize)>,
    scrolls: usize,
    drags: usize,
    drawings: usize,
    asked: Vec<String>,
    failed: usize,
}

impl Step {
    fn press(&mut self, key: String) {
        match self.keys.last_mut() {
            Some((last, count)) if *last == key => *count += 1,
            _ => self.keys.push((key, 1)),
        }
    }

    fn describe(&self) -> String {
        if self.launcher && !self.typed.is_empty() {
            return format!("Launcher: searched {}", self.typed.join(", "));
        }
        let count = |n: usize, one: &str| match n {
            0 => None,
            1 => Some(format!("1 {one}")),
            n => Some(format!("{n} {one}s")),
        };
        let mut parts: Vec<String> = count(self.clicks, "click").into_iter().collect();
        if !self.typed.is_empty() {
            let more = self.typed.len().saturating_sub(MAX_TYPED);
            let mut typed = self.typed[..self.typed.len() - more].join(", ");
            if more > 0 {
                typed.push_str(&format!(" and {more} more"));
            }
            parts.push(format!("typed {typed}"));
        }
        parts.extend(count(self.hidden, "other character").map(|n| format!("typed {n}")));
        if !self.keys.is_empty() {
            let keys: Vec<_> = self
                .keys
                .iter()
                .take(MAX_TYPED)
                .map(|(key, n)| match n {
                    1 => key.clone(),
                    n => format!("{key} ×{n}"),
                })
                .collect();
            let more = if self.keys.len() > MAX_TYPED {
                ", …"
            } else {
                ""
            };
            parts.push(format!("pressed {}{more}", keys.join(", ")));
        }
        if self.scrolls > 0 {
            parts.push("scrolled".into());
        }
        parts.extend(count(self.drags, "drag"));
        parts.extend(count(self.drawings, "drawing stroke"));
        parts.extend(self.asked.iter().cloned());
        parts.extend(count(self.failed, "failed action"));
        let place = if self.launcher {
            "Launcher".into()
        } else {
            self.window.label()
        };
        format!("{place}: {}", parts.join(", "))
    }
}

pub(super) struct Outline {
    /// The request, to tell supplied text from anything else that is typed.
    task: String,
    windows: HashMap<u64, Window>,
    focused: Option<u64>,
    launcher: bool,
    held: Vec<String>,
    /// Consecutive text commands usually spell out one entry.
    typing: String,
    steps: Vec<Step>,
}

impl Outline {
    pub fn new(task: &str) -> Self {
        Self {
            task: task.to_lowercase(),
            windows: HashMap::new(),
            focused: None,
            launcher: false,
            held: Vec::new(),
            typing: String::new(),
            steps: Vec::new(),
        }
    }

    /// Follow niri's event stream.
    pub fn window_event(&mut self, event: &Value) {
        if let Some(windows) = event["WindowsChanged"]["windows"].as_array() {
            self.windows.clear();
            self.focused = None;
            windows.iter().for_each(|w| self.window(w));
        } else if let Some(window) = event["WindowOpenedOrChanged"].get("window") {
            self.window(window);
        } else if let Some(change) = event.get("WindowFocusChanged") {
            self.focused = change["id"].as_u64();
        } else if let Some(id) = event["WindowClosed"]["id"].as_u64() {
            self.windows.remove(&id);
            if self.focused == Some(id) {
                self.focused = None;
            }
        }
    }

    fn window(&mut self, window: &Value) {
        if let Some(id) = window["id"].as_u64() {
            self.windows.insert(id, Window::new(window));
            if window["is_focused"] == true {
                self.focused = Some(id);
            }
        }
    }

    fn here(&self) -> Window {
        self.focused
            .and_then(|id| self.windows.get(&id))
            .cloned()
            .unwrap_or_default()
    }

    /// Record a command. Returns the place when it is the first one there.
    pub fn action(&mut self, action: &Value) -> Option<String> {
        let kind = action["type"].as_str().unwrap_or_default();
        let field = |name: &str| action[name].as_str().filter(|s| !s.is_empty());
        let key = field("character").or_else(|| field("key"));
        match kind {
            "computer.hold" if field("button").is_none() => {
                self.held.extend(key.map(key_name));
                return None;
            }
            "computer.release" if field("button").is_none() => {
                match key.map(key_name) {
                    Some(key) => self.held.retain(|k| *k != key),
                    None => self.held.clear(),
                }
                return None;
            }
            "computer.click" | "computer.drag" | "computer.scroll" | "computer.text"
            | "computer.press" | "computer.hotkey" | "computer.confirm" | "draw" => {}
            _ => return None,
        }
        let ok = action["ok"] == true;
        if kind != "computer.text" {
            self.finish_typing();
        }
        if kind == "computer.hotkey" && field("name") == Some("spotlight") {
            self.launcher = ok;
            return None;
        }
        let window = self.here();
        let launcher = self.launcher;
        // The first click on an unfocused window is reported before its focus.
        let mut named = false;
        if let Some(last) = self.steps.last_mut()
            && !launcher
            && !last.launcher
            && last.window == Window::default()
            && window != last.window
        {
            last.window = window.clone();
            named = true;
        }
        let new = self
            .steps
            .last()
            .is_none_or(|s| s.launcher != launcher || !launcher && !s.window.same_page(&window));
        if new {
            self.finish_typing();
            self.steps.push(Step {
                window,
                launcher,
                ..Step::default()
            });
        }
        let step = self.steps.last_mut().unwrap();
        match kind {
            // A refused approval is the user's answer, not a failure.
            "computer.confirm" => {
                let answer = if ok { "approved" } else { "did not approve" };
                let title = quote(field("title").unwrap_or("an action"), MAX_TITLE);
                step.asked.push(format!("user {answer} {title}"));
            }
            _ if !ok => step.failed += 1,
            "computer.click" => step.clicks += 1,
            "computer.drag" => step.drags += 1,
            "computer.scroll" => step.scrolls += 1,
            "draw" => step.drawings += 1,
            "computer.text" => self.typing.push_str(field("text").unwrap_or_default()),
            "computer.press" => {
                let key = key.unwrap_or_default();
                if key.chars().count() == 1 && self.held.iter().all(|k| k == "Shift") {
                    step.hidden += 1;
                } else {
                    let mut keys = self.held.clone();
                    keys.push(key_name(key));
                    step.press(keys.join("+"));
                }
            }
            _ => match field("name") {
                Some(name) => step.press(one_line(name)),
                None => {
                    let keys = action["keys"].as_array().into_iter().flatten();
                    let keys: Vec<_> = keys.filter_map(Value::as_str).map(key_name).collect();
                    step.press(keys.join("+"));
                }
            },
        }
        let ends_launcher = match kind {
            "computer.click" => true,
            "computer.press" => {
                matches!(key.map(key_name).as_deref(), Some("Enter" | "Escape"))
            }
            "computer.text" => self.typing.contains(['\n', '\r']),
            _ => false,
        };
        if launcher && ends_launcher {
            self.launcher = false;
        }
        let step = self.steps.last()?;
        ((new || named) && !launcher && step.window != Window::default())
            .then(|| step.window.label())
    }

    fn finish_typing(&mut self) {
        let typed = mem::take(&mut self.typing);
        let Some(step) = self.steps.last_mut() else {
            return;
        };
        for entry in typed.split(['\n', '\r', '\t']).map(str::trim) {
            if entry.is_empty() {
                continue;
            }
            // Two or fewer characters would match almost any request.
            let known = entry.chars().count() > 2 && self.task.contains(&entry.to_lowercase());
            if known || step.launcher {
                step.typed.push(quote(entry, 40));
            } else {
                step.hidden += entry.chars().count();
            }
        }
    }

    /// The finished outline, or nothing if Skydive did not act.
    pub fn render(mut self) -> Vec<String> {
        self.finish_typing();
        let here = self.here();
        let mut lines: Vec<String> = self.steps.iter().map(Step::describe).collect();
        if let Some(last) = self.steps.last()
            && !here.app.is_empty()
            && (last.launcher || !last.window.same_page(&here))
        {
            lines.push(format!("Ended on {}", here.label()));
        }
        if lines.len() > MAX_LINES {
            let dropped = lines.len() - (MAX_LINES - 1);
            lines.splice(4..4 + dropped, [format!("… {dropped} more steps")]);
        }
        lines
    }
}

fn key_name(key: &str) -> String {
    match key.to_ascii_lowercase().as_str() {
        "return" | "enter" => "Enter".into(),
        "esc" | "escape" => "Escape".into(),
        "control" | "ctrl" => "Ctrl".into(),
        "option" | "alt" => "Alt".into(),
        lower => {
            let mut chars = lower.chars();
            chars
                .next()
                .map(|c| c.to_uppercase().chain(chars).collect())
                .unwrap_or_default()
        }
    }
}

fn one_line(text: &str) -> String {
    text.split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Quoted, on one line, and cut to `max` characters.
fn quote(text: &str, max: usize) -> String {
    let text = one_line(text);
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("\"{}…\"", text[..end].trim_end()),
        None => format!("\"{text}\""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn act(outline: &mut Outline, mut action: Value) -> Option<String> {
        if action.get("ok").is_none() {
            action["ok"] = true.into();
        }
        outline.action(&action)
    }

    fn focus(outline: &mut Outline, app: &str, title: &str) {
        outline.window_event(&json!({"WindowOpenedOrChanged":{"window":
            {"id":1,"app_id":app,"title":title,"is_focused":true}}}));
    }

    #[test]
    fn a_form_is_one_line_per_page() {
        let mut o = Outline::new("Sign up at example.com as Ada Lovelace, ada@x.com");
        act(&mut o, json!({"type":"computer.hotkey","name":"spotlight"}));
        act(&mut o, json!({"type":"computer.text","text":"Hel"}));
        act(&mut o, json!({"type":"computer.text","text":"ium"}));
        act(&mut o, json!({"type":"computer.press","key":"enter"}));
        focus(&mut o, "helium", "Sign up · Example - Helium");
        let place = act(&mut o, json!({"type":"computer.click"}));
        assert_eq!(place.as_deref(), Some("Helium, \"Sign up · Example\""));
        assert_eq!(act(&mut o, json!({"type":"computer.click"})), None);
        act(
            &mut o,
            json!({"type":"computer.text","text":"Ada Lovelace\tada@x.com"}),
        );
        act(&mut o, json!({"type":"computer.press","key":"tab"}));
        act(&mut o, json!({"type":"computer.press","key":"Tab"}));
        act(&mut o, json!({"type":"computer.click","ok":false}));
        act(
            &mut o,
            json!({"type":"computer.confirm","title":"Submit the form?"}),
        );
        focus(&mut o, "helium", "Thanks - Helium");
        assert_eq!(
            o.render(),
            [
                "Launcher: searched \"Helium\"",
                "Helium, \"Sign up · Example\": 2 clicks, typed \"Ada Lovelace\", \"ada@x.com\", pressed Tab ×2, user approved \"Submit the form?\", 1 failed action",
                "Ended on Helium, \"Thanks\"",
            ]
        );
    }

    #[test]
    fn text_the_caller_did_not_supply_is_counted_not_shown() {
        let mut o = Outline::new("Log in to the router");
        focus(&mut o, "org.gnome.Console", "Console");
        act(&mut o, json!({"type":"computer.text","text":"hunter2!"}));
        act(&mut o, json!({"type":"computer.press","character":"x"}));
        act(&mut o, json!({"type":"computer.hold","key":"ctrl"}));
        act(&mut o, json!({"type":"computer.press","key":"l"}));
        act(&mut o, json!({"type":"computer.release"}));
        assert_eq!(
            o.render(),
            ["Console: typed 9 other characters, pressed Ctrl+L"]
        );
    }

    #[test]
    fn counters_stay_one_step_and_long_tasks_stay_short() {
        let mut o = Outline::new("");
        for title in ["(1) Chat", "(2) Chat", "⠙ Chat"] {
            focus(&mut o, "discord", title);
            act(&mut o, json!({"type":"computer.click"}));
        }
        assert_eq!(o.steps.len(), 1);
        for i in 0..40u8 {
            focus(&mut o, "helium", &"x".repeat(usize::from(i) + 1));
            act(&mut o, json!({"type":"computer.click"}));
        }
        let lines = o.render();
        assert_eq!(lines.len(), MAX_LINES);
        assert_eq!(lines[4], "… 30 more steps");
        assert!(lines[11].starts_with("Helium, \"xxxx"));
    }

    #[test]
    fn a_click_that_focuses_a_window_belongs_to_it() {
        let mut o = Outline::new("");
        assert_eq!(act(&mut o, json!({"type":"computer.click"})), None);
        focus(&mut o, "helium", "News");
        let place = act(&mut o, json!({"type":"computer.click"}));
        assert_eq!(place.as_deref(), Some("Helium, \"News\""));
        assert_eq!(o.render(), ["Helium, \"News\": 2 clicks"]);
    }

    #[test]
    fn nothing_done_is_nothing_shown() {
        let mut o = Outline::new("");
        focus(&mut o, "discord", "x");
        act(&mut o, json!({"type":"computer.move"}));
        assert!(o.render().is_empty());
    }
}
