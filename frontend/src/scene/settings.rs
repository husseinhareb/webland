//! The viewer's preferences.
//!
//! `localStorage`, unlike the window layout's `sessionStorage`: these belong to
//! the person at this browser, and should still be theirs tomorrow and in the
//! next tab. The keyboard layout is here for the same reason: it describes the
//! keyboard in front of the viewer, which is not necessarily the host's.

use std::fmt;
use std::str::FromStr;

use leptos::prelude::*;

/// Seconds a notification stays when its application leaves it to us.
pub const NOTIFICATION_SECONDS: u32 = 5;

/// Pick a region, then save it where GNOME keeps its screenshots.
pub const SCREENSHOT_COMMAND: &str = "mkdir -p ~/Pictures/Screenshots && grim -g \"$(slurp)\" ~/Pictures/Screenshots/$(date +%Y-%m-%d-%H%M%S).png";

#[derive(Clone, Copy, Debug)]
pub struct Settings {
    pub clock_24h: RwSignal<bool>,
    pub show_stats: RwSignal<bool>,
    /// The bottom bar is out of the way; a tab at the screen's edge brings it back.
    pub hide_panel: RwSignal<bool>,
    /// Application notifications are dropped rather than shown.
    pub do_not_disturb: RwSignal<bool>,
    pub notification_seconds: RwSignal<u32>,
    /// xkb names; an empty layout means the host's.
    pub layout: RwSignal<String>,
    pub variant: RwSignal<String>,
    /// Run by the panel's screenshot button and by Print.
    pub screenshot: RwSignal<String>,
    /// The viewer's own shortcuts, each a chord and the command it runs.
    pub bindings: RwSignal<Bindings>,
}

/// Shortcuts, stored one per line as the chord, a tab, and the command. A
/// text field holds neither a tab nor a newline, so neither needs escaping.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Bindings(pub Vec<(String, String)>);

impl FromStr for Bindings {
    type Err = std::convert::Infallible;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Ok(Self(
            text.lines()
                .filter_map(|line| line.split_once('\t'))
                .map(|(chord, command)| (chord.to_owned(), command.to_owned()))
                .collect(),
        ))
    }
}

impl fmt::Display for Bindings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (chord, command) in &self.0 {
            writeln!(f, "{chord}\t{command}")?;
        }
        Ok(())
    }
}

impl Settings {
    /// Read back what this browser chose, and keep writing it as it changes.
    #[must_use]
    pub fn load() -> Self {
        Self {
            clock_24h: persisted("webland.clock-24h", true),
            show_stats: persisted("webland.show-stats", true),
            hide_panel: persisted("webland.hide-panel", false),
            do_not_disturb: persisted("webland.do-not-disturb", false),
            notification_seconds: persisted("webland.notification-seconds", NOTIFICATION_SECONDS),
            layout: persisted("webland.layout", String::new()),
            variant: persisted("webland.variant", String::new()),
            screenshot: persisted("webland.screenshot", SCREENSHOT_COMMAND.to_owned()),
            bindings: persisted("webland.bindings", Bindings::default()),
        }
    }
}

/// A signal that starts from `localStorage` and is written back on change.
/// A stored value that no longer parses is ignored for the default.
fn persisted<T>(key: &'static str, default: T) -> RwSignal<T>
where
    T: FromStr + ToString + Send + Sync + 'static,
{
    let value = storage()
        .and_then(|storage| storage.get_item(key).ok().flatten())
        .and_then(|text| text.parse().ok())
        .unwrap_or(default);
    let signal = RwSignal::new(value);
    Effect::new(move |_| {
        let text = signal.with(ToString::to_string);
        if let Some(storage) = storage() {
            let _ = storage.set_item(key, &text);
        }
    });
    signal
}

fn storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok().flatten()
}

#[cfg(test)]
mod tests {
    use super::Bindings;

    #[test]
    fn bindings_round_trip() {
        let bindings = Bindings(vec![
            ("Ctrl+Alt+T".into(), "foot".into()),
            ("Print".into(), "grim -g \"$(slurp)\" - | wl-copy".into()),
            (String::new(), String::new()),
        ]);
        assert_eq!(bindings.to_string().parse::<Bindings>().unwrap(), bindings);
    }
}
