//! Clipboard, both directions: text, HTML and PNG. The browser hands over a
//! paste without a permission prompt as long as it comes from its own `paste`
//! event, which is why the paste chord's key event is deferred until the
//! clipboard has been sent.
//!
//! That event is not always enough. It only fires where the browser thinks
//! something can be pasted *into*, so copying in an application outside the
//! browser and pressing the chord over a client's surface could reach the
//! compositor with nothing attached; the copy simply did not cross. So the
//! clipboard is also read whenever the page regains focus, which is exactly
//! when the user has come back from copying something somewhere else. That read
//! needs permission, asked for once by the browser; without it the `paste`
//! event remains the path and nothing is worse than before.

use std::cell::RefCell;
use std::rc::Rc;

use js_sys::{Array, Object, Reflect, Uint8Array};
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{Blob, BlobPropertyBag, ClipboardItem, DataTransfer, KeyboardEvent};
use webland_protocol::{ClientMessage, ClipboardData, InputEvent, Press, encode};

use crate::protocol::WebSocketTransport;

use super::wire::send;

/// A key event deferred by the `keydown` handler when a paste chord is
/// detected, so that `wire_paste` can send the clipboard text *first* and the
/// compositor has the selection set before the client sees the keystroke.
pub struct PendingPaste {
    pub keycode: u32,
}

/// Hold a paste chord's key event back until the clipboard text has been sent,
/// so the compositor has the selection set before the client asks for it.
///
/// The timeout is the safety net: a browser that fires no `paste` event at all (
/// an empty clipboard on some of them) would otherwise swallow the keystroke.
pub fn defer(
    transport: &Rc<WebSocketTransport>,
    pending: &Rc<RefCell<Option<PendingPaste>>>,
    keycode: u32,
) {
    *pending.borrow_mut() = Some(PendingPaste { keycode });
    let transport = transport.clone();
    let pending = pending.clone();
    let flush = Closure::once(move || flush_deferred(&transport, &pending));
    if let Some(window) = web_sys::window() {
        let _ = window.set_timeout_with_callback_and_timeout_and_arguments_0(
            flush.as_ref().unchecked_ref(),
            50,
        );
    }
    flush.forget();
}

/// Send a deferred key, if one is still waiting.
fn flush_deferred(transport: &WebSocketTransport, pending: &RefCell<Option<PendingPaste>>) {
    if let Some(paste) = pending.borrow_mut().take() {
        send(
            transport,
            InputEvent::Key {
                keycode: paste.keycode,
                state: Press::Down,
            },
        );
    }
}

/// Is this the chord that pastes, either spelling of it?
pub fn is_paste(event: &KeyboardEvent) -> bool {
    let modified = event.ctrl_key() || event.meta_key();
    (modified && event.code() == "KeyV") || (event.shift_key() && event.code() == "Insert")
}

thread_local! {
    /// What the browser's clipboard held the last time it and the compositor
    /// agreed. A paste that finds the same thing there has nothing to send, and
    /// sending it anyway would replace the application's own copy, which has
    /// every format it offered, with this lesser one.
    static SYNCED: RefCell<ClipboardData> = RefCell::default();
    /// Whether the user has been told once that copies cannot reach their clipboard.
    static WARNED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Is `b` the clipboard `a` already was? Not a byte comparison: a browser
/// sanitises HTML and may re-encode an image on its way through the clipboard,
/// so what comes back is rarely identical to what was written. Text decides
/// when there is any; an image alone is judged by its size.
fn same(a: &ClipboardData, b: &ClipboardData) -> bool {
    if a.text.is_some() || b.text.is_some() {
        a.text == b.text && a.png.is_some() == b.png.is_some()
    } else {
        a.png.as_ref().map(Vec::len) == b.png.as_ref().map(Vec::len)
    }
}

/// Send the browser's clipboard to the compositor, unless there is nothing in
/// it or the compositor already has it.
fn send_clipboard(transport: &WebSocketTransport, data: ClipboardData) {
    if data.is_empty() || SYNCED.with(|synced| same(&synced.borrow(), &data)) {
        return;
    }
    if let Ok(bytes) = encode(&ClientMessage::Clipboard { data: data.clone() }) {
        transport.send(&bytes);
    }
    SYNCED.with(|synced| *synced.borrow_mut() = data);
}

/// Let a held-back paste key through.
fn release(transport: &WebSocketTransport, held: Option<PendingPaste>) {
    if let Some(paste) = held {
        send(
            transport,
            InputEvent::Key {
                keycode: paste.keycode,
                state: Press::Down,
            },
        );
    }
}

/// The text and HTML of a `paste` event, and its image if it carries one. The
/// image is a `File`, whose bytes can only be had asynchronously, but the rest
/// of the event is only readable now, while it is being dispatched.
fn read_event(data: &DataTransfer) -> (ClipboardData, Option<web_sys::File>) {
    let form = |mime: &str| data.get_data(mime).ok().filter(|text| !text.is_empty());
    let image = data.files().and_then(|files| {
        (0..files.length())
            .filter_map(|index| files.get(index))
            .find(|file| file.type_() == "image/png")
    });
    (
        ClipboardData {
            text: form("text/plain"),
            html: form("text/html"),
            png: None,
        },
        image,
    )
}

/// Send the browser's clipboard whenever the browser hands it over.
///
/// A `paste` event carries the clipboard with it, so this needs no permission
/// and no prompt, unlike reading the clipboard directly, which needs both.
///
/// The `keydown` handler defers the paste chord's key event into
/// `pending_paste`. After the clipboard is sent here, the deferred key is
/// released so the compositor processes it *after* the selection is set.
pub fn wire_paste(
    transport: Rc<WebSocketTransport>,
    pending_paste: Rc<RefCell<Option<PendingPaste>>>,
) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let listener = Closure::<dyn FnMut(web_sys::ClipboardEvent)>::new(
        move |event: web_sys::ClipboardEvent| {
            // Taken now, so the timeout that guards against a paste event that
            // never comes cannot let the key through while an image is still
            // being read.
            let held = pending_paste.borrow_mut().take();
            let (mut data, image) = match event.clipboard_data() {
                Some(data) => read_event(&data),
                None => (ClipboardData::default(), None),
            };
            let Some(image) = image else {
                send_clipboard(&transport, data);
                release(&transport, held);
                return;
            };
            let transport = transport.clone();
            wasm_bindgen_futures::spawn_local(async move {
                if let Ok(buffer) = JsFuture::from(image.array_buffer()).await {
                    data.png = Some(Uint8Array::new(&buffer).to_vec());
                }
                send_clipboard(&transport, data);
                release(&transport, held);
            });
        },
    );
    let _ = window.add_event_listener_with_callback("paste", listener.as_ref().unchecked_ref());
    listener.forget();
}

/// One form of one clipboard item, as a blob.
async fn form(item: &ClipboardItem, types: &Array, mime: &str) -> Option<Blob> {
    if !types.iter().any(|t| t.as_string().as_deref() == Some(mime)) {
        return None;
    }
    JsFuture::from(item.get_type(mime))
        .await
        .ok()?
        .dyn_into()
        .ok()
}

/// What the browser's clipboard holds now. Needs the clipboard permission,
/// which the browser asks for once.
async fn read(clipboard: &web_sys::Clipboard) -> Option<ClipboardData> {
    let Ok(items) = JsFuture::from(clipboard.read()).await else {
        // No rich read (a browser without it, or a refusal that text alone
        // would not meet): text is still worth having.
        let text = JsFuture::from(clipboard.read_text())
            .await
            .ok()?
            .as_string()?;
        return Some(ClipboardData {
            text: Some(text),
            ..ClipboardData::default()
        });
    };
    let mut data = ClipboardData::default();
    for item in Array::from(&items).iter() {
        let Ok(item) = item.dyn_into::<ClipboardItem>() else {
            continue;
        };
        let types = item.types();
        if let Some(blob) = form(&item, &types, "text/plain").await {
            data.text = JsFuture::from(blob.text()).await.ok()?.as_string();
        }
        if let Some(blob) = form(&item, &types, "text/html").await {
            data.html = JsFuture::from(blob.text()).await.ok()?.as_string();
        }
        if let Some(blob) = form(&item, &types, "image/png").await
            && let Ok(buffer) = JsFuture::from(blob.array_buffer()).await
        {
            data.png = Some(Uint8Array::new(&buffer).to_vec());
        }
    }
    Some(data)
}

/// Send the browser's clipboard whenever the page is returned to.
///
/// What was last sent or received is remembered (see [`SYNCED`]), so coming
/// back to a tab a dozen times does not send the same paragraph a dozen times,
/// and a copy made inside webland is not handed back to the compositor as if
/// the user had copied it outside.
pub fn sync_on_focus(transport: Rc<WebSocketTransport>) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let listener = Closure::<dyn FnMut()>::new(move || {
        let transport = transport.clone();
        wasm_bindgen_futures::spawn_local(async move {
            // Nothing to read without a secure page, and `navigator.clipboard`
            // is not even defined there.
            let Some(window) = web_sys::window().filter(web_sys::Window::is_secure_context) else {
                return;
            };
            // Denied permission, an empty clipboard, or a format nobody
            // carries: all of them mean there is nothing to send.
            if let Some(data) = read(&window.navigator().clipboard()).await {
                send_clipboard(&transport, data);
            }
        });
    });
    let _ = window.add_event_listener_with_callback("focus", listener.as_ref().unchecked_ref());
    listener.forget();
}

fn blob(part: &JsValue, mime: &str) -> Result<Blob, JsValue> {
    let options = BlobPropertyBag::new();
    options.set_type(mime);
    Blob::new_with_blob_sequence_and_options(&Array::of1(part), &options)
}

/// Everything in `data` as one clipboard item, one blob per form.
fn item(data: &ClipboardData) -> Result<ClipboardItem, JsValue> {
    let record = Object::new();
    if let Some(text) = &data.text {
        let part = JsValue::from_str(text);
        Reflect::set(
            &record,
            &"text/plain".into(),
            &JsValue::from(blob(&part, "text/plain")?),
        )?;
    }
    if let Some(html) = &data.html {
        let part = JsValue::from_str(html);
        Reflect::set(
            &record,
            &"text/html".into(),
            &JsValue::from(blob(&part, "text/html")?),
        )?;
    }
    if let Some(png) = &data.png {
        let part = Uint8Array::from(png.as_slice());
        Reflect::set(
            &record,
            &"image/png".into(),
            &JsValue::from(blob(&part, "image/png")?),
        )?;
    }
    ClipboardItem::new_with_record_from_str_to_blob_promise(&record)
}

/// Put what a client copied onto the browser's own clipboard.
///
/// `failed` is told once if the browser refuses, which is also when a paste
/// here would bring back whatever was on the clipboard before. Browsers only
/// allow the write on a secure page (https or localhost) and while the page
/// still holds the user activation from the copy that caused it.
pub fn set_clipboard(data: ClipboardData, failed: impl FnOnce() + 'static) {
    let failed = move || {
        if !WARNED.with(|warned| warned.replace(true)) {
            failed();
        }
    };
    let Some(window) = web_sys::window().filter(web_sys::Window::is_secure_context) else {
        failed();
        return;
    };
    let clipboard = window.navigator().clipboard();
    // Text alone is written the way every browser allows; anything richer
    // needs the item API.
    let written = match (&data.text, &data.html, &data.png) {
        (Some(text), None, None) => Ok(clipboard.write_text(text)),
        _ => item(&data).map(|item| clipboard.write(&Array::of1(&item))),
    };
    let Ok(written) = written else {
        failed();
        return;
    };
    wasm_bindgen_futures::spawn_local(async move {
        // Only a write that landed counts as in sync: when it did not, the
        // browser's clipboard still holds what it did and a paste of that must
        // not be mistaken for the copy that was just made.
        if JsFuture::from(written).await.is_ok() {
            SYNCED.with(|synced| *synced.borrow_mut() = data);
        } else {
            failed();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(text: &str) -> ClipboardData {
        ClipboardData {
            text: Some(text.to_string()),
            ..ClipboardData::default()
        }
    }

    #[test]
    fn sanitised_html_does_not_make_a_clipboard_new() {
        let written = ClipboardData {
            html: Some(String::from("<b>hi</b>")),
            ..text("hi")
        };
        let read_back = ClipboardData {
            html: Some(String::from("<meta charset=utf-8><b>hi</b>")),
            ..text("hi")
        };
        assert!(same(&written, &read_back));
        assert!(!same(&text("hi"), &text("bye")));
    }

    #[test]
    fn images_are_told_apart_by_presence_and_size() {
        let png = |bytes: usize| ClipboardData {
            png: Some(vec![0; bytes]),
            ..ClipboardData::default()
        };
        assert!(same(&png(10), &png(10)));
        assert!(!same(&png(10), &png(11)));
        // A copied image replacing text is a change.
        assert!(!same(&text("hi"), &png(10)));
    }
}
