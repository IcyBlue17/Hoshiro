//! Default sink mute through `pactl`, which talks to PulseAudio and to PipeWire's pulse server alike.
use std::process::Command;

pub struct Muted {
    sink: String,
}

fn pactl(args: &[&str]) -> Option<String> {
    // pactl localizes its yes/no answers ("静音：是"): force the C locale so `is_muted` can parse them.
    let out = Command::new("pactl")
        .env("LC_ALL", "C")
        .env("LANGUAGE", "C")
        .args(args)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn is_muted(sink: &str) -> Option<bool> {
    parse_mute(&pactl(&["get-sink-mute", sink])?)
}

/// "Mute: yes" / "Mute: no" (C locale). Anything else is unknown rather than "not muted".
pub(super) fn parse_mute(out: &str) -> Option<bool> {
    match out.split_whitespace().last()? {
        "yes" => Some(true),
        "no" => Some(false),
        _ => None,
    }
}

pub fn mute() -> Option<Muted> {
    let sink = pactl(&["get-default-sink"]).filter(|s| !s.is_empty())?;
    if is_muted(&sink)? {
        return None; // already muted by the user
    }
    pactl(&["set-sink-mute", &sink, "1"])?;
    log::debug!("muted sink {sink}");
    Some(Muted { sink })
}

pub fn restore(state: &Muted) {
    // Only undo our own change, on the sink we muted even if it is no longer the default.
    if is_muted(&state.sink) == Some(true) {
        let _ = pactl(&["set-sink-mute", &state.sink, "0"]);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn mute_answers() {
        assert_eq!(super::parse_mute("Mute: yes"), Some(true));
        assert_eq!(super::parse_mute("Mute: no\n"), Some(false));
        // A localized answer must not read as "not muted" (that left the system muted forever).
        assert_eq!(super::parse_mute("静音：是"), None);
    }
}
