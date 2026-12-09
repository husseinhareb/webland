//! Pointer input. Bound on the document and routed by event target, so a window
//! that opens later needs no wiring of its own.
//!
//! Only the unlocked case is here: the browser routes the event, and the shell
//! forwards what landed on a canvas and leaves its own chrome to Leptos. With the
//! pointer locked there is no routing left to use. See [`super::locked`].

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use leptos::prelude::*;
use web_sys::{Document, Element, HtmlCanvasElement, MouseEvent};
use webland_core::SurfaceId;
use webland_protocol::{InputEvent, Press};

use crate::latency::Latency;
use crate::protocol::WebSocketTransport;
use crate::scene::Scene;

use super::dom::{canvas_surface_id, dispatch_pointer_event, surface_position, target_canvas};
use super::keymap::evdev_button;
use super::locked;
use super::wire::send;

/// Where the last click landed, so the next one can tell a double-click from two.
pub struct ClickState {
    pub time: f64,
    pub x: f64,
    pub y: f64,
    pub window_id: Option<u64>,
    pub is_titlebar: bool,
}

pub type LastClick = Rc<RefCell<Option<ClickState>>>;

/// What the last press landed on, so the release can tell a click from a drag
/// that happened to end on a button.
pub type Pressed = Rc<RefCell<Option<Element>>>;

/// What element is currently hovered by the virtual cursor in pointer-locked mode.
pub type Hovered = Rc<RefCell<Option<Element>>>;

/// Attach the motion, context-menu and button listeners.
pub fn install(
    container: &Element,
    scene: &Scene,
    transport: &Rc<WebSocketTransport>,
    latency: &Rc<Latency>,
) {
    let last_click: LastClick = Rc::new(RefCell::new(None));
    let pressed: Pressed = Rc::new(RefCell::new(None));
    let hovered: Hovered = Rc::new(RefCell::new(None));

    {
        let transport = transport.clone();
        let scene = scene.clone();
        let hovered = hovered.clone();
        on_document("mousemove", move |event: &MouseEvent| {
            let doc = document();
            if let Some(doc) = locked_document(doc.as_ref()) {
                locked::motion(&scene, &transport, Some(doc), event, &hovered);
                return;
            }
            if let Some(prev) = hovered.borrow_mut().take() {
                dispatch_pointer_event(
                    &prev,
                    "pointerleave",
                    event.client_x(),
                    event.client_y(),
                    -1,
                );
                if let Ok(Some(btn)) = prev.closest("button") {
                    dispatch_pointer_event(
                        &btn,
                        "pointerleave",
                        event.client_x(),
                        event.client_y(),
                        -1,
                    );
                }
            }
            scene
                .virtual_cursor
                .set(Some((event.client_x(), event.client_y())));
            // Named, because the window under the cursor is not always the
            // focused one: an unnamed motion went to whatever held the focus, so
            // hovering one window pointed inside another.
            if let Some(canvas) = target_canvas(event)
                && let Some(id) = canvas_surface_id(&canvas)
                && let Some(position) = surface_position(&canvas, event)
            {
                send(
                    &transport,
                    InputEvent::PointerMotion {
                        id: SurfaceId(id),
                        position,
                    },
                );
            }
        });
    }

    release_on_blur(transport.clone());

    // Right-clicking inside Webland belongs to the guest applications, not to
    // the browser's context menu.
    {
        let listener = wasm_bindgen::closure::Closure::<dyn FnMut(MouseEvent)>::new(
            move |event: MouseEvent| event.prevent_default(),
        );
        let _ = container.add_event_listener_with_callback(
            "contextmenu",
            wasm_bindgen::JsCast::unchecked_ref(listener.as_ref()),
        );
        listener.forget();
    }

    for (name, press) in [("mousedown", Press::Down), ("mouseup", Press::Up)] {
        let transport = transport.clone();
        let latency = latency.clone();
        let scene = scene.clone();
        let last_click = last_click.clone();
        let pressed = pressed.clone();
        on_document(name, move |event: &MouseEvent| {
            // The release of a press a client was sent goes to that client,
            // whatever it lands on: the panel, a titlebar, or past the page.
            if press == Press::Up && held(event.button()) {
                forward_button(&transport, &latency, event.button(), press);
                return;
            }
            let doc = document();
            if let Some(doc) = locked_document(doc.as_ref()) {
                // A client holding the pointer for its own camera gets the
                // button raw; nothing of the shell is reachable while it does.
                if locked::grabbed_by_client(&scene) {
                    forward_button(&transport, &latency, event.button(), press);
                    return;
                }
                let at = scene.virtual_cursor.get_untracked().unwrap_or((0.0, 0.0));
                if press == Press::Up {
                    locked::release(&scene, &transport, &pressed, Some(doc), event, at);
                } else {
                    locked::press(
                        &scene,
                        &transport,
                        &latency,
                        (&last_click, &pressed),
                        Some(doc),
                        event,
                        at,
                    );
                }
                return;
            }
            if press == Press::Down
                && let Some(canvas) = target_canvas(event)
            {
                press_canvas(&transport, &latency, &canvas, event);
            }
        });
    }
}

/// Forward a press on a client's canvas, pointing at it first: a window that
/// opened or rose under a still pointer has had no motion, so the press went to
/// the window it covered.
fn press_canvas(
    transport: &WebSocketTransport,
    latency: &Latency,
    canvas: &HtmlCanvasElement,
    event: &MouseEvent,
) {
    if let Some(id) = canvas_surface_id(canvas)
        && let Some(position) = surface_position(canvas, event)
    {
        send(
            transport,
            InputEvent::PointerMotion {
                id: SurfaceId(id),
                position,
            },
        );
    }
    forward_button(transport, latency, event.button(), Press::Down);
}

thread_local! {
    /// The DOM buttons a client was sent the press of and not yet the release.
    /// smithay keeps the pointer on the window a button went down in until
    /// every button is back up, so a lost release sent every later click to
    /// that window, however far in the background, until it was closed.
    static HELD: Cell<u8> = const { Cell::new(0) };
}

fn held(button: i16) -> bool {
    evdev_button(button).is_some() && HELD.get() & (1 << button) != 0
}

pub(super) fn forward_button(
    transport: &WebSocketTransport,
    latency: &Latency,
    button: i16,
    press: Press,
) {
    if press == Press::Down && evdev_button(button).is_some() {
        latency.input_sent();
    }
    send_button(transport, button, press);
}

fn send_button(transport: &WebSocketTransport, button: i16, press: Press) {
    let Some(code) = evdev_button(button) else {
        return;
    };
    let bit = 1u8 << button;
    HELD.set(if press == Press::Down {
        HELD.get() | bit
    } else {
        HELD.get() & !bit
    });
    send(
        transport,
        InputEvent::PointerButton {
            button: code,
            state: press,
        },
    );
}

/// A page that loses focus mid-press is never told of the release, so every
/// button a client still holds is let go on the way out.
fn release_on_blur(transport: Rc<WebSocketTransport>) {
    let listener = wasm_bindgen::closure::Closure::<dyn FnMut()>::new(move || {
        release_buttons(&transport);
    });
    if let Some(window) = web_sys::window() {
        let _ = window.add_event_listener_with_callback(
            "blur",
            wasm_bindgen::JsCast::unchecked_ref(listener.as_ref()),
        );
    }
    listener.forget();
}

fn release_buttons(transport: &WebSocketTransport) {
    for button in 0..=2 {
        if held(button) {
            send_button(transport, button, Press::Up);
        }
    }
}

fn document() -> Option<Document> {
    web_sys::window().and_then(|w| w.document())
}

/// The document, but only while it holds the pointer lock.
fn locked_document(doc: Option<&Document>) -> Option<&Document> {
    doc.filter(|d| d.pointer_lock_element().is_some())
}

/// Attach a mouse listener to the document, for the lifetime of the page.
fn on_document(name: &str, mut handler: impl FnMut(&MouseEvent) + 'static) {
    let listener =
        wasm_bindgen::closure::Closure::<dyn FnMut(MouseEvent)>::new(move |event: MouseEvent| {
            handler(&event);
        });
    if let Some(doc) = document() {
        let _ = doc.add_event_listener_with_callback(
            name,
            wasm_bindgen::JsCast::unchecked_ref(listener.as_ref()),
        );
    }
    listener.forget();
}
