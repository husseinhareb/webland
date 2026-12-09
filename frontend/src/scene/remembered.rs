//! Where the windows were, so a reload does not scatter them.
//!
//! The scene is browser-side state, position, workspace, whether a window is
//! minimized, and the compositor neither knows nor can be asked. Reloading the
//! page therefore threw all of it away and re-cascaded every surface from the
//! top left, which is the one thing that made the desktop feel like a web page.
//!
//! `sessionStorage`, not `localStorage`: this belongs to the tab showing the
//! desktop, and a tab opened tomorrow against a compositor that has been
//! restarted should not inherit the placements of windows that no longer exist.
//!
//! Snapping and maximizing are remembered too, and re-applied on the way back
//! (see `desktop::connect`): a window that came back floating at full-screen
//! size no longer followed the screen, so a resize left it hanging off it.

use std::collections::HashMap;

use super::{SnapZone, WindowState};

/// Where one window sat.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placement {
    pub x: i32,
    pub y: i32,
    pub workspace: u32,
    pub minimized: bool,
    pub snap: Option<SnapZone>,
}

const KEY: &str = "webland.layout";

/// Read back what the last load of this tab left.
#[must_use]
pub fn load() -> HashMap<u64, Placement> {
    storage()
        .and_then(|storage| storage.get_item(KEY).ok().flatten())
        .map_or_default(|text| parse(text.as_str()))
}

/// Remember where the windows are now.
///
/// Popups are left out: they are placed by their client against a parent, and
/// none of them outlives a reload.
pub fn save(windows: &[WindowState]) {
    let Some(storage) = storage() else {
        return;
    };
    let _ = storage.set_item(KEY, &format(windows));
}

fn storage() -> Option<web_sys::Storage> {
    web_sys::window()?.session_storage().ok().flatten()
}

/// `id,x,y,workspace,minimized,snap;...`; small enough not to want a JSON
/// parser. Snap is 0 for none, then 1, 2, 3 for maximized, left, right.
fn format(windows: &[WindowState]) -> String {
    windows
        .iter()
        .filter(|window| window.is_window())
        .map(|window| {
            let snap = match window.snap {
                None => 0,
                Some(SnapZone::Maximize) => 1,
                Some(SnapZone::Left) => 2,
                Some(SnapZone::Right) => 3,
            };
            format!(
                "{},{},{},{},{},{snap}",
                window.id,
                window.x,
                window.y,
                window.workspace,
                u8::from(window.minimized)
            )
        })
        .collect::<Vec<_>>()
        .join(";")
}

/// Anything malformed is dropped rather than guessed at: a window in the wrong
/// place is worse than a window in the default one.
fn parse(text: &str) -> HashMap<u64, Placement> {
    text.split(';')
        .filter_map(|entry| {
            let mut fields = entry.split(',');
            let id = fields.next()?.parse().ok()?;
            let placement = Placement {
                x: fields.next()?.parse().ok()?,
                y: fields.next()?.parse().ok()?,
                workspace: fields.next()?.parse().ok()?,
                minimized: fields.next()? == "1",
                // Absent in what an older page saved, which floated everything.
                snap: match fields.next() {
                    Some("1") => Some(SnapZone::Maximize),
                    Some("2") => Some(SnapZone::Left),
                    Some("3") => Some(SnapZone::Right),
                    _ => None,
                },
            };
            Some((id, placement))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{SnapZone, parse};

    #[test]
    fn snap_survives_and_an_older_entry_still_reads() {
        let placements = parse("7,10,20,1,0,3;8,5,6,0,1");
        assert_eq!(placements[&7].snap, Some(SnapZone::Right));
        assert_eq!((placements[&7].x, placements[&7].workspace), (10, 1));
        assert_eq!(placements[&8].snap, None);
        assert!(placements[&8].minimized);
    }
}
