//! The clipboard, between the browser, Wayland clients and X11 clients.
//!
//! Three parties hold a clipboard, and this is the only place they meet. The
//! browser's arrives whole in a [`ClipboardData`] when the user pastes, and is
//! offered to every client as a selection the compositor owns. A Wayland client
//! that copies is read, in the forms a browser can hold (text, HTML, PNG), and
//! the result goes to the browser. An X11 client is bridged to the same seat
//! selection by the window manager, in both directions.
//!
//! Only the clipboard crosses. The primary selection (select to copy) stays
//! between the clients that use it: mirroring it into the browser overwrote the
//! real clipboard every time text was highlighted.

use std::os::fd::OwnedFd;
use std::sync::mpsc::{Sender, channel};
use std::time::{Duration, Instant};

use smithay::input::Seat;
use smithay::wayland::selection::data_device::{
    clear_data_device_selection, current_data_device_selection_userdata,
    request_data_device_client_selection, set_data_device_selection,
};
use smithay::wayland::selection::{SelectionHandler, SelectionSource, SelectionTarget};
use smithay::xwayland::xwm::XwmId;
use webland_protocol::ClipboardData;

use crate::Webland;

/// Text the clipboard is asked for in, best first. Anything else, a file list,
/// is a copy the browser has no way to take, and is left alone.
const TEXT_MIMES: [&str; 6] = [
    "text/plain;charset=utf-8",
    "text/plain",
    "UTF8_STRING",
    "STRING",
    "TEXT",
    "text/plain;charset=UTF-8",
];
const HTML_MIME: &str = "text/html";
const PNG_MIME: &str = "image/png";

/// The most that will be read out of one form of one copy. The whole of it
/// crosses the socket as one message, whose own limit is 64 MiB. A copy over
/// the limit is dropped rather than cut: half a document or half an image is
/// worse than leaving the clipboard as it was.
const MAX_TEXT: usize = 8 << 20;
const MAX_IMAGE: usize = 32 << 20;

/// How long a copy is waited for in total. A client that takes a selection
/// request and never answers must not hold anything up; its read thread stays
/// blocked until it gives up the pipe, which costs one thread and no more.
const COPY_TIMEOUT: Duration = Duration::from_secs(5);

/// The forms of a copy that are carried.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Form {
    Text,
    Html,
    Png,
}

impl Form {
    fn limit(self) -> usize {
        match self {
            Self::Text | Self::Html => MAX_TEXT,
            Self::Png => MAX_IMAGE,
        }
    }
}

/// The best of what a client is offering as text, or nothing when none of it is.
///
/// Order matters: a client that offers both `text/plain` and the utf-8 spelling
/// means the same bytes either way, but one that offers both and means different
/// encodings is answering in whichever was asked for, so ask for the one whose
/// encoding is not a guess.
pub(crate) fn preferred_mime(offered: &[String]) -> Option<&'static str> {
    TEXT_MIMES
        .into_iter()
        .find(|wanted| offered.iter().any(|have| have == wanted))
}

/// Every form worth asking for, with the mime type to ask in.
fn wanted(offered: &[String]) -> Vec<(Form, &'static str)> {
    let has = |mime: &str| offered.iter().any(|have| have == mime);
    let mut out = Vec::new();
    if let Some(mime) = preferred_mime(offered) {
        out.push((Form::Text, mime));
    }
    if has(HTML_MIME) {
        out.push((Form::Html, HTML_MIME));
    }
    if has(PNG_MIME) {
        out.push((Form::Png, PNG_MIME));
    }
    out
}

/// What to advertise for a clipboard the browser handed over: only the forms it
/// actually holds, so a client never asks for an image there is none of.
fn offered(data: &ClipboardData) -> Vec<String> {
    let present = |s: Option<&str>| s.is_some_and(|s| !s.is_empty());
    let mut mimes = Vec::new();
    if present(data.text.as_deref()) {
        mimes.extend(TEXT_MIMES.iter().map(|m| (*m).to_string()));
    }
    if present(data.html.as_deref()) {
        mimes.push(HTML_MIME.to_string());
    }
    if data.png.as_deref().is_some_and(|png| !png.is_empty()) {
        mimes.push(PNG_MIME.to_string());
    }
    mimes
}

/// The bytes a client asked for in `mime`, if the browser's clipboard has them.
fn bytes_for(data: &ClipboardData, mime: &str) -> Option<Vec<u8>> {
    if TEXT_MIMES.contains(&mime) {
        data.text.as_ref().map(|text| text.clone().into_bytes())
    } else if mime == HTML_MIME {
        data.html.as_ref().map(|html| html.clone().into_bytes())
    } else if mime == PNG_MIME {
        data.png.clone()
    } else {
        None
    }
}

/// Ask whoever holds the selection for each wanted form, and send the whole
/// copy to `copied` once every form that is coming has arrived.
///
/// `request` asks the holder to write one mime type into a pipe and says
/// whether it took the request. Each pipe is read on a thread of its own: a
/// holder is free to answer in any order, and one that answered the image first
/// while the text was being waited on would otherwise deadlock on a full pipe.
fn collect(
    wanted: Vec<(Form, &'static str)>,
    mut request: impl FnMut(&str, OwnedFd) -> bool,
    copied: Sender<ClipboardData>,
) {
    let mut readers = Vec::new();
    for (form, mime) in wanted {
        let Ok((reader, writer)) = std::io::pipe() else {
            continue;
        };
        if !request(mime, writer.into()) {
            continue;
        }
        let (done, result) = channel();
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let read = std::io::Read::read_to_end(
                &mut std::io::Read::take(reader, form.limit() as u64 + 1),
                &mut bytes,
            );
            let _ = done.send(read.is_ok().then_some(bytes));
        });
        readers.push((form, result));
    }
    if readers.is_empty() {
        return;
    }
    std::thread::spawn(move || {
        let deadline = Instant::now() + COPY_TIMEOUT;
        let mut data = ClipboardData::default();
        for (form, result) in readers {
            let left = deadline.saturating_duration_since(Instant::now());
            let Ok(Some(bytes)) = result.recv_timeout(left) else {
                continue;
            };
            if bytes.len() > form.limit() {
                tracing::warn!(?form, "copy is too large for the clipboard, left out");
                continue;
            }
            match form {
                // Lossy rather than refused: a client that offers `STRING` means
                // latin-1, and a few wrong characters beat losing the copy.
                Form::Text => data.text = Some(String::from_utf8_lossy(&bytes).into_owned()),
                Form::Html => data.html = Some(String::from_utf8_lossy(&bytes).into_owned()),
                Form::Png => data.png = Some(bytes),
            }
        }
        if !data.is_empty() {
            let _ = copied.send(data);
        }
    });
}

/// Hand `bytes` to a client that asked for them. On a thread, for the same
/// reason reads are: a client that does not read its pipe would otherwise block
/// the compositor once the data outgrew the pipe's buffer.
fn write(fd: OwnedFd, bytes: Vec<u8>) {
    std::thread::spawn(move || {
        let mut pipe = std::fs::File::from(fd);
        let _ = std::io::Write::write_all(&mut pipe, &bytes);
    });
}

impl Webland {
    /// The browser pasted: offer what it holds to every client, X11 included.
    pub(crate) fn set_browser_clipboard(&mut self, data: ClipboardData) {
        let mimes = offered(&data);
        if mimes.is_empty() {
            return;
        }
        self.clipboard = data;
        set_data_device_selection(&self.dh.clone(), &self.seat.clone(), mimes.clone(), None);
        self.tell_x11(Some(mimes));
    }

    /// Tell X11 clients what is on offer, or that nothing is.
    fn tell_x11(&mut self, mimes: Option<Vec<String>>) {
        if let Some(xwm) = self.xwm.as_mut()
            && let Err(err) = xwm.new_selection(SelectionTarget::Clipboard, mimes)
        {
            tracing::debug!(%err, "X11 was not told about the clipboard");
        }
    }

    /// Read the selection that was just set, whoever owns it, and queue it for
    /// the browser. Runs from the event loop and not from the handler that saw
    /// the selection arrive: smithay announces a new selection *before* it is
    /// installed, so a request made from the handler reads the previous one.
    fn read_selection(&mut self, offered: &[String]) {
        let wanted = wanted(offered);
        if wanted.is_empty() {
            return;
        }
        let copied = self.copied.clone();
        // `None`: no compositor-owned selection, so a Wayland client holds it.
        let owner = current_data_device_selection_userdata(&self.seat).map(|owner| *owner);
        match owner {
            // The browser's own clipboard has nothing to bring back.
            Some(None) => {}
            Some(Some(_)) => {
                let handle = self.loop_handle.clone();
                if let Some(xwm) = self.xwm.as_mut() {
                    collect(
                        wanted,
                        |mime, fd| {
                            xwm.send_selection::<Webland>(
                                SelectionTarget::Clipboard,
                                mime.to_string(),
                                fd,
                                handle.clone(),
                            )
                            .is_ok()
                        },
                        copied,
                    );
                }
            }
            None => {
                let seat = self.seat.clone();
                collect(
                    wanted,
                    |mime, fd| {
                        request_data_device_client_selection::<Webland>(&seat, mime.to_string(), fd)
                            .is_ok()
                    },
                    copied,
                );
            }
        }
    }

    /// Queue [`Self::read_selection`] for after the selection is installed.
    fn read_selection_soon(&mut self, offered: Vec<String>) {
        self.loop_handle
            .insert_idle(move |state| state.read_selection(&offered));
    }
}

impl SelectionHandler for Webland {
    /// Which X11 window manager owns the selection, or `None` when the browser
    /// does: the two kinds of selection the compositor sets itself.
    type SelectionUserData = Option<XwmId>;

    /// A Wayland client copied something.
    fn new_selection(
        &mut self,
        ty: SelectionTarget,
        source: Option<SelectionSource>,
        _seat: Seat<Self>,
    ) {
        if ty != SelectionTarget::Clipboard {
            return;
        }
        let mimes = source.as_ref().map(SelectionSource::mime_types);
        self.tell_x11(mimes.clone());
        if let Some(mimes) = mimes {
            self.read_selection_soon(mimes);
        }
    }

    /// A client is pasting something the compositor owns: the browser's
    /// clipboard, or an X11 client's copy.
    fn send_selection(
        &mut self,
        ty: SelectionTarget,
        mime_type: String,
        fd: OwnedFd,
        _seat: Seat<Self>,
        owner: &Self::SelectionUserData,
    ) {
        if ty != SelectionTarget::Clipboard {
            return;
        }
        if owner.is_none() {
            if let Some(bytes) = bytes_for(&self.clipboard, &mime_type) {
                write(fd, bytes);
            }
        } else {
            let handle = self.loop_handle.clone();
            if let Some(xwm) = self.xwm.as_mut()
                && let Err(err) = xwm.send_selection::<Webland>(ty, mime_type, fd, handle)
            {
                tracing::debug!(%err, "X11 clipboard read failed");
            }
        }
    }
}

/// The X11 half: an X client copying sets the seat selection, and one pasting
/// is answered from whoever holds it.
impl Webland {
    pub(crate) fn x11_copied(&mut self, xwm: XwmId, mime_types: Vec<String>) {
        set_data_device_selection(
            &self.dh.clone(),
            &self.seat.clone(),
            mime_types.clone(),
            Some(xwm),
        );
        self.read_selection_soon(mime_types);
    }

    pub(crate) fn x11_cleared(&mut self) {
        let x11_owned =
            current_data_device_selection_userdata(&self.seat).is_some_and(|owner| owner.is_some());
        if x11_owned {
            clear_data_device_selection(&self.dh.clone(), &self.seat.clone());
        }
    }

    /// An X client wants the selection that is on the seat.
    pub(crate) fn x11_paste(&mut self, mime_type: String, fd: OwnedFd) {
        let owner = current_data_device_selection_userdata(&self.seat).map(|owner| *owner);
        match owner {
            Some(None) => {
                if let Some(bytes) = bytes_for(&self.clipboard, &mime_type) {
                    write(fd, bytes);
                }
            }
            // Its own copy, which it reads from itself.
            Some(Some(_)) => {}
            None => {
                let _ = request_data_device_client_selection::<Webland>(&self.seat, mime_type, fd);
            }
        }
    }
}

/// Selection requests from X, answered by the methods above.
pub(crate) fn allow_x11(selection: SelectionTarget) -> bool {
    selection == SelectionTarget::Clipboard
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offers(mimes: &[&str]) -> Vec<String> {
        mimes.iter().map(|m| (*m).to_string()).collect()
    }

    #[test]
    fn preferred_mime_asks_for_text_and_nothing_else() {
        // The utf-8 spelling wins even when it is offered second.
        assert_eq!(
            preferred_mime(&offers(&["text/plain", "text/plain;charset=utf-8"])),
            Some("text/plain;charset=utf-8")
        );
        assert_eq!(preferred_mime(&offers(&["text/plain"])), Some("text/plain"));
        assert_eq!(
            preferred_mime(&offers(&["image/png", "text/uri-list"])),
            None
        );
        assert_eq!(preferred_mime(&[]), None);
    }

    #[test]
    fn wanted_takes_every_carried_form_and_ignores_the_rest() {
        let all = wanted(&offers(&[
            "text/uri-list",
            "image/png",
            "text/html",
            "text/plain",
        ]));
        assert_eq!(
            all,
            [
                (Form::Text, "text/plain"),
                (Form::Html, HTML_MIME),
                (Form::Png, PNG_MIME)
            ]
        );
        // A file list is not something a browser can take.
        assert_eq!(wanted(&offers(&["text/uri-list", "image/jpeg"])), []);
    }

    #[test]
    fn offered_advertises_only_what_the_browser_holds() {
        let png = ClipboardData {
            png: Some(vec![1, 2, 3]),
            ..ClipboardData::default()
        };
        assert_eq!(offered(&png), [PNG_MIME]);
        let both = ClipboardData {
            text: Some(String::from("hi")),
            html: Some(String::from("<b>hi</b>")),
            png: None,
        };
        let mimes = offered(&both);
        assert!(mimes.iter().any(|m| m == "text/plain;charset=utf-8"));
        assert!(mimes.iter().any(|m| m == HTML_MIME));
        assert!(!mimes.iter().any(|m| m == PNG_MIME));
        // Empty strings are not a form: pasting nothing must not offer text.
        let empty = ClipboardData {
            text: Some(String::new()),
            ..ClipboardData::default()
        };
        assert_eq!(offered(&empty), Vec::<String>::new());
    }

    #[test]
    fn bytes_follow_the_mime_that_was_asked_for() {
        let data = ClipboardData {
            text: Some(String::from("hi")),
            html: Some(String::from("<b>hi</b>")),
            png: Some(vec![9]),
        };
        assert_eq!(bytes_for(&data, "text/plain"), Some(b"hi".to_vec()));
        assert_eq!(bytes_for(&data, "UTF8_STRING"), Some(b"hi".to_vec()));
        assert_eq!(bytes_for(&data, HTML_MIME), Some(b"<b>hi</b>".to_vec()));
        assert_eq!(bytes_for(&data, PNG_MIME), Some(vec![9]));
        assert_eq!(bytes_for(&data, "image/jpeg"), None);
        assert_eq!(bytes_for(&ClipboardData::default(), PNG_MIME), None);
    }

    #[test]
    fn collect_gathers_every_form_and_drops_the_oversized() {
        use std::io::Write;
        let (tx, rx) = channel();
        // A holder that answers each request with a fixed payload, the image
        // first and the text second to prove the order does not matter.
        collect(
            vec![(Form::Png, PNG_MIME), (Form::Text, "text/plain")],
            |mime, fd| {
                let payload: Vec<u8> = if mime == PNG_MIME {
                    vec![7; 300_000]
                } else {
                    b"hello".to_vec()
                };
                std::thread::spawn(move || {
                    let _ = std::fs::File::from(fd).write_all(&payload);
                });
                true
            },
            tx,
        );
        let data = rx.recv_timeout(Duration::from_secs(5)).expect("a copy");
        assert_eq!(data.text.as_deref(), Some("hello"));
        assert_eq!(data.png.as_deref().map(<[u8]>::len), Some(300_000));
        assert_eq!(data.html, None);
    }
}
