//! The desktop background, chosen by the user and saved on the server.
//!
//! Picked from the server's own files (see [`browse`]), stored on the server at `$XDG_CONFIG_HOME/webland/wallpaper` and fetched via
//! `/api/wallpaper`. Changes are broadcast to all connected sessions via
//! `ServerMessage::Wallpaper`.

use leptos::prelude::*;
use wasm_bindgen::JsCast;

use crate::scene::Scene;

/// The wallpaper this browser last chose (loaded from server on connect).
#[must_use]
pub fn load() -> Option<String> {
    None
}

/// The `style` attribute for the desktop element.
///
/// Empty when there is no wallpaper, which leaves the stylesheet's gradients in
/// place rather than replacing them with a blank colour.
#[must_use]
pub fn style(wallpaper: Option<&String>) -> String {
    wallpaper.map_or_else(String::new, |url| {
        format!(
            "background-image: url({url}); background-size: cover; \
             background-position: center; background-repeat: no-repeat;"
        )
    })
}

/// A directory on the server: where it is, and its subdirectories (`true`)
/// and images (`false`) by name.
#[derive(Clone, Debug)]
pub struct Listing {
    pub dir: String,
    pub entries: Vec<(bool, String)>,
}

impl Listing {
    /// The directory above, if there is one.
    #[must_use]
    pub fn parent(&self) -> Option<String> {
        let path = self.dir.trim_end_matches('/');
        let cut = path.rfind('/')?;
        Some(if cut == 0 {
            String::from("/")
        } else {
            path[..cut].to_string()
        })
    }

    /// The path of an entry in this directory.
    #[must_use]
    pub fn join(&self, name: &str) -> String {
        format!("{}/{name}", self.dir.trim_end_matches('/'))
    }
}

/// List a directory on the server (its home directory when `dir` is empty).
/// The wallpaper is picked from the machine running webland, not the browser's.
pub fn browse(
    dir: String,
    listing: RwSignal<Option<Listing>>,
    scene: StoredValue<Scene, LocalStorage>,
) {
    wasm_bindgen_futures::spawn_local(async move {
        let url = format!("/api/browse?dir={}", js_sys::encode_uri_component(&dir));
        match request("GET", &url, None).await {
            Ok(text) => {
                let mut lines = text.lines();
                let dir = lines.next().unwrap_or_default().to_string();
                let entries = lines
                    .filter_map(|l| l.split_once('\t'))
                    .map(|(kind, name)| (kind == "d", name.to_string()))
                    .collect();
                listing.set(Some(Listing { dir, entries }));
            }
            Err(_) => scene.with_value(|s| {
                s.show_toast(String::from("Cannot open folder"), Some(dir));
            }),
        }
    });
}

/// Make a file on the server the wallpaper. Every connected browser is told by
/// the server, so there is nothing to do here but report a failure.
pub fn choose(path: String, scene: StoredValue<Scene, LocalStorage>) {
    wasm_bindgen_futures::spawn_local(async move {
        if request("POST", "/api/wallpaper/path", Some(&path))
            .await
            .is_err()
        {
            scene.with_value(|s| {
                s.show_toast(
                    String::from("Failed to set wallpaper"),
                    Some(String::from("the server could not use that image")),
                );
            });
        }
    });
}

/// Back to the stylesheet's gradients on the server and desktop.
pub fn clear(scene: StoredValue<Scene, LocalStorage>) {
    wasm_bindgen_futures::spawn_local(async move {
        if delete().await.is_err() {
            scene.with_value(|s| {
                s.show_toast(
                    String::from("Failed to clear wallpaper"),
                    Some(String::from("server error")),
                );
            });
        }
    });
}

async fn delete() -> Result<(), wasm_bindgen::JsValue> {
    request("DELETE", "/api/wallpaper", None).await.map(drop)
}

async fn request(
    method: &str,
    url: &str,
    body: Option<&str>,
) -> Result<String, wasm_bindgen::JsValue> {
    let window = web_sys::window().ok_or_else(|| wasm_bindgen::JsValue::from_str("no window"))?;
    let init = web_sys::RequestInit::new();
    init.set_method(method);
    if let Some(body) = body {
        init.set_body(&wasm_bindgen::JsValue::from_str(body));
    }
    let request = web_sys::Request::new_with_str_and_init(url, &init)?;
    let resp: web_sys::Response =
        wasm_bindgen_futures::JsFuture::from(window.fetch_with_request(&request))
            .await?
            .dyn_into()?;
    if !resp.ok() {
        return Err(wasm_bindgen::JsValue::from_str("request failed"));
    }
    let text = wasm_bindgen_futures::JsFuture::from(resp.text()?).await?;
    Ok(text.as_string().unwrap_or_default())
}
