//! Clipboard writes, which browsers allow only in a secure context, so a page
//! served over plain HTTP on a LAN or tailnet address offers no copy button.

use wasm_bindgen_futures::JsFuture;

/// Whether this page may write the clipboard.
pub fn available() -> bool {
    web_sys::window().is_some_and(|window| window.is_secure_context())
}

/// Fire-and-forget clipboard write. Failures are logged, not surfaced.
pub fn copy(text: &str) {
    let Some(window) = web_sys::window() else {
        log::error!("no window object");
        return;
    };
    let promise = window.navigator().clipboard().write_text(text);
    wasm_bindgen_futures::spawn_local(async move {
        if let Err(e) = JsFuture::from(promise).await {
            log::warn!("clipboard write failed: {e:?}");
        }
    });
}
