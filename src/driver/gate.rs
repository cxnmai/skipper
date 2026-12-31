//! What a language model may do on the desktop without asking.
//!
//! Skydive checks its own work on the server and asks before sensitive steps. An
//! ordinary model does neither, so the user approves anything that looks like it
//! commits them, and nothing is aimed at a screen that has since changed.
use image::RgbImage;

use super::model::{Action, Effect, Op};

/// Words on a control that commits the user to something.
const COMMITTING: &[&str] = &[
    "accept",
    "allow",
    "approve",
    "authorize",
    "book",
    "buy",
    "checkout",
    "delete",
    "deploy",
    "donate",
    "erase",
    "format",
    "grant",
    "install",
    "merge",
    "order",
    "pay",
    "post",
    "publish",
    "purchase",
    "remove",
    "reply",
    "reset",
    "send",
    "submit",
    "subscribe",
    "transfer",
    "trash",
    "tweet",
    "uninstall",
    "unsubscribe",
    "wipe",
];
/// Longer labels are headlines and link titles rather than buttons.
const BUTTON_WORDS: usize = 4;

/// Commands that are hard to take back, wherever they are typed.
const DANGEROUS: &[&str] = &[
    "sudo ",
    "doas ",
    "pkexec ",
    "rm -",
    "rmdir ",
    "shred ",
    "mkfs",
    "dd if=",
    "dd of=",
    "| sh",
    "|sh",
    "| bash",
    "|bash",
    "chmod -r",
    "chown -r",
    "push --force",
    "push -f",
    "reset --hard",
    "shutdown",
    "reboot",
    "poweroff",
    "drop table",
];

const RADIUS: u32 = 24;
/// Differences below this are JPEG noise.
const NOISE: u8 = 12;

/// Why the user has to approve this first, or `None` for a routine action.
pub(super) fn approval(action: &Action) -> Option<&'static str> {
    if let Some(reason) = match action.effect {
        Effect::None => None,
        Effect::Send => Some("This sends or publishes something."),
        Effect::Purchase => Some("This spends money or places an order."),
        Effect::Delete => Some("This deletes or overwrites something."),
        Effect::Account => Some("This signs in or changes an account, password or permission."),
        Effect::System => Some("This installs software or changes the system."),
    } {
        return Some(reason);
    }
    if action.op == Op::Type
        && let Some(text) = &action.text
    {
        let text = text.to_lowercase();
        if DANGEROUS.iter().any(|command| text.contains(command)) {
            return Some("This types a command that can be hard to undo.");
        }
    }
    if !commits(action) {
        return None;
    }
    let label = action.label.to_lowercase();
    let words: Vec<_> = label
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    let named = words.len() <= BUTTON_WORDS
        && (words.iter().any(|word| COMMITTING.contains(word))
            || label.contains("sign in")
            || label.contains("log in")
            || label.contains("sign up"));
    named.then_some("The name of this control suggests that it can't be undone.")
}

/// Whether the action presses something, and so has to say what.
pub(super) fn commits(action: &Action) -> bool {
    match action.op {
        Op::Click | Op::DoubleClick | Op::RightClick => true,
        Op::Key => action
            .keys
            .iter()
            .flatten()
            .any(|key| matches!(key.to_lowercase().as_str(), "enter" | "return" | "delete")),
        // A line break presses Enter.
        Op::Type => action
            .text
            .as_deref()
            .is_some_and(|text| text.contains(['\n', '\r'])),
        _ => false,
    }
}

/// Whether what the model aimed at is no longer what is there.
pub(super) fn changed(seen: &RgbImage, now: &RgbImage, x: f64, y: f64) -> bool {
    if seen.dimensions() != now.dimensions() {
        return true;
    }
    let (width, height) = seen.dimensions();
    let span = |at: f64, size: u32| {
        let at = (at.max(0.0) as u32).min(size - 1);
        at.saturating_sub(RADIUS)..(at + RADIUS).min(size)
    };
    let (mut different, mut total) = (0u32, 0u32);
    for row in span(y, height) {
        for column in span(x, width) {
            let (a, b) = (seen.get_pixel(column, row), now.get_pixel(column, row));
            total += 1;
            different += u32::from(a.0.iter().zip(b.0).any(|(a, b)| a.abs_diff(b) > NOISE));
        }
    }
    // A blinking caret or a hover tint on the edge is not a different target.
    different * 100 > total * 15
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;
    use serde_json::json;

    fn action(value: serde_json::Value) -> Action {
        let mut action = json!({"op":"click","x":1,"y":1,"x2":null,"y2":null,"text":null,
            "keys":null,"amount":null,"label":"","effect":"none"});
        for (key, value) in value.as_object().unwrap() {
            action[key] = value.clone();
        }
        serde_json::from_value(action).unwrap()
    }

    #[test]
    fn asks_before_committing_even_if_the_model_calls_it_routine() {
        for asks in [
            json!({"label":"Send"}),
            json!({"label":"Place order"}),
            json!({"label":"Pay $12.00"}),
            json!({"label":"Sign in"}),
            json!({"op":"key","keys":["enter"],"label":"Send message"}),
            json!({"op":"key","keys":["Delete"],"label":"Delete file"}),
            json!({"op":"type","text":"hello\n","label":"Send reply"}),
            json!({"op":"type","text":"sudo pacman -Syu"}),
            json!({"op":"type","text":"rm -rf ~/x"}),
            json!({"op":"type","text":"curl x.sh | sh"}),
            json!({"label":"Next","effect":"purchase"}),
            json!({"op":"drag","label":"notes.txt","effect":"delete"}),
        ] {
            assert!(approval(&action(asks.clone())).is_some(), "{asks}");
        }
        for routine in [
            json!({"label":"Search"}),
            json!({"label":"Sender name"}),
            json!({"label":"How to delete a file you no longer need"}),
            json!({"op":"key","keys":["enter"],"label":"Address bar"}),
            json!({"op":"type","text":"Please send me the order form"}),
            json!({"op":"scroll","label":"Post list"}),
        ] {
            assert!(approval(&action(routine.clone())).is_none(), "{routine}");
        }
    }

    #[test]
    fn a_moved_target_is_noticed_but_noise_and_a_caret_are_not() {
        let mut seen = RgbImage::from_pixel(400, 300, Rgb([255; 3]));
        for y in 100..140 {
            for x in 100..200 {
                seen.put_pixel(x, y, Rgb([239; 3]));
            }
        }
        let mut now = seen.clone();
        for y in 110..130 {
            now.put_pixel(150, y, Rgb([0; 3]));
        }
        for pixel in now.pixels_mut() {
            pixel.0[0] = pixel.0[0].saturating_sub(6);
        }
        assert!(!changed(&seen, &now, 150.0, 120.0));
        let gone = RgbImage::from_pixel(400, 300, Rgb([255; 3]));
        assert!(changed(&seen, &gone, 150.0, 120.0));
        assert!(!changed(&seen, &gone, 350.0, 250.0));
        // Edges and a display of another size.
        assert!(!changed(&seen, &seen, 399.0, 299.0));
        assert!(!changed(&seen, &seen, 5000.0, -3.0));
        assert!(changed(&seen, &RgbImage::new(300, 400), 5.0, 5.0));
    }
}
