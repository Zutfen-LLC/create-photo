//! Browser clipboard paste for the web build.
//!
//! The desktop app reads the OS clipboard synchronously through `Services`
//! (`clipboard_get_image`), so Edit => Paste imports screenshots and images
//! copied in other apps. Browsers offer no synchronous read: a paste arrives
//! as a DOM `paste` event whose image bytes must be read asynchronously, and
//! eframe's web runner forwards only the text of that event. This module
//! bridges the two: a capture-phase `paste` listener records what was pasted,
//! decodes any image with the same importer files go through, and asks
//! the shell to inject one Paste key tap so the app's own paste command runs
//! exactly once against the decoded pixels. Menu-triggered paste has no DOM
//! event, so it falls back to `navigator.clipboard.read()` where the browser
//! supports it, and otherwise reports why it cannot read and names the
//! keyboard shortcut that works. Nothing is polled and nothing leaves the
//! browser.
//!

use std::sync::{Arc, Mutex, PoisonError};

/// Decoded straight RGBA8 clipboard image: width, height, pixels.
pub(crate) type ClipboardImage = (u32, u32, Vec<u8>);

/// What a paste found, with the reason named when there is nothing to paste:
/// genuinely empty, an image this build cannot use, a denied or unavailable
/// browser read, and an image that failed to decode are reported differently
/// and never as an empty clipboard.
pub(crate) const EMPTY_MESSAGE: &str = "Nothing to paste: the clipboard holds no image";
/// The clipboard held an image in a format this build does not decode.
pub(crate) const UNSUPPORTED_MESSAGE: &str =
    "Nothing to paste: the clipboard holds an image format Photo can't use. Copy a PNG, JPEG, WebP, GIF, BMP or TIFF image instead.";
/// The browser refused the read (permission denied, or the page is not focused).
pub(crate) const DENIED_MESSAGE: &str =
    "Paste was denied by the browser. Allow clipboard access for this site, or click the canvas and press Ctrl+V (Cmd+V on macOS) to paste.";
/// The browser offers no clipboard read the page may call (for example,
/// reading from the Edit menu in Firefox, which has no `clipboard.read`).
#[cfg(any(target_arch = "wasm32", test))]
pub(crate) const UNAVAILABLE_MESSAGE: &str =
    "This browser doesn't allow reading the clipboard from the menu. Click the canvas and press Ctrl+V (Cmd+V on macOS) to paste instead.";
/// A read is in flight; its completion pastes once or replaces this message.
pub(crate) const READING_MESSAGE: &str = "Reading the clipboard to paste…";
/// No capture has handed us the clipboard yet (menu paste before any Ctrl+V).
pub(crate) const NOT_READY_MESSAGE: &str =
    "This browser hasn't handed us the clipboard yet. Click the canvas and press Ctrl+V (Cmd+V on macOS) to paste from the clipboard.";

/// The clipboard state shared by the DOM listener, the `Services` closures
/// and the shell. Browser reads are asynchronous while the app's clipboard
/// services are synchronous, so decoded results land here first.
#[derive(Default)]
pub(crate) struct ClipboardState {
    /// The decoded image a paste reads, if the last capture produced one.
    image: Option<ClipboardImage>,
    /// The text of the last capture, for a type-edit paste no window reply answers.
    text: Option<String>,
    /// The last capture held a clipboard with no image (text or nothing).
    known_empty: bool,
    /// A browser read is under way; a second one must not start.
    read_in_flight: bool,
    /// Bumped by every capture and read start: a completion from an older
    /// generation is stale (the clipboard changed since it began).
    generation: u64,
    /// Strip this frame's egui paste key events: the capture owns the paste
    /// and injects one tap when the image is decoded, so the keydown that
    /// precedes the DOM event cannot paste a stale internal copy first.
    suppress_paste: bool,
    /// Inject one Paste key tap with the next frame's events.
    trigger_paste: bool,
    /// The decoded image may be served: only the tap this state injected
    /// (from a captured paste or a completed menu read) serves the cache.
    /// Any other paste call reads the system clipboard live first, so a
    /// menu paste never inserts an image copied over since the capture.
    serve_once: bool,
    /// The generation whose completion already triggered its one paste.
    /// A keydown can reach the app before its paste event does, starting a
    /// live read for the same gesture the capture then joins; whichever
    /// completion lands first pastes, the other only refreshes the cache.
    triggered: Option<u64>,
    /// A message for the status line, drained by the shell into the app.
    status: Option<(String, bool)>,
    /// Frames drained so far; the clock for duplicate suppression.
    frame: u64,
    /// Fingerprint of the last image a completion pasted, and its frame.
    last_pasted: Option<(u64, u64)>,
}

/// Two completions of one paste gesture can land under different
/// generations when the live read finishes before its paste event is
/// captured (Firefox). An identical image completing again within this
/// many frames is that same gesture, not a new paste.
const DUPLICATE_WINDOW_FRAMES: u64 = 120;

fn image_fingerprint(image: &ClipboardImage) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |bytes: &[u8]| {
        for &b in bytes {
            hash = (hash ^ u64::from(b)).wrapping_mul(0x100_0000_01b3);
        }
    };
    mix(&image.0.to_le_bytes());
    mix(&image.1.to_le_bytes());
    mix(&image.2);
    hash
}

pub(crate) type SharedClipboard = Arc<Mutex<ClipboardState>>;

impl ClipboardState {
    pub(crate) fn new_shared() -> SharedClipboard {
        Arc::default()
    }

    /// Record a DOM `paste` capture. Returns the generation an image read
    /// started in this capture belongs to, when it holds an image.
    fn on_paste_event(&mut self, image_mime: Option<&str>, text: Option<String>) -> Option<u64> {
        self.text = text.filter(|t| !t.is_empty());
        match image_mime {
            Some(_) => {
                // A read already under way belongs to this same paste: the
                // keydown reached the app first and started it. Join its
                // generation so the two completions paste once, not twice.
                if !self.read_in_flight {
                    self.generation = self.generation.wrapping_add(1);
                }
                self.image = None;
                self.serve_once = false;
                self.known_empty = false;
                self.read_in_flight = true;
                self.suppress_paste = true;
                Some(self.generation)
            }
            None => {
                // The clipboard no longer holds the image we captured before.
                self.generation = self.generation.wrapping_add(1);
                self.image = None;
                self.known_empty = true;
                None
            }
        }
    }

    /// A decoded image from `generation` is ready: serve it and paste once.
    fn complete_image(&mut self, generation: u64, image: ClipboardImage, text: Option<String>) {
        if generation != self.generation {
            return;
        }
        let fingerprint = image_fingerprint(&image);
        let duplicate = self.last_pasted.is_some_and(|(fp, frame)| fp == fingerprint && self.frame.wrapping_sub(frame) < DUPLICATE_WINDOW_FRAMES);
        self.image = Some(image);
        self.serve_once = false;
        self.text = text.filter(|t| !t.is_empty());
        self.known_empty = false;
        self.read_in_flight = false;
        if self.triggered == Some(generation) {
            // This gesture already pasted; refresh the cache only.
        } else if duplicate {
            self.triggered = Some(generation);
        } else {
            self.triggered = Some(generation);
            self.last_pasted = Some((fingerprint, self.frame));
            self.trigger_paste = true;
        }
    }

    /// Claim one asynchronous `clipboard.read()` if none is under way.
    #[cfg(any(target_arch = "wasm32", test))]
    fn claim_read(&mut self) -> Option<u64> {
        if self.read_in_flight {
            return None;
        }
        self.generation = self.generation.wrapping_add(1);
        self.read_in_flight = true;
        Some(self.generation)
    }

    /// A `clipboard.read()` finished with no usable image: text, empty, or a
    /// refused/unavailable read, each reported as its own message.
    #[cfg(any(target_arch = "wasm32", test))]
    fn complete_read_without_image(&mut self, generation: u64, text: Option<String>, message: (String, bool)) {
        if generation != self.generation || self.triggered == Some(generation) {
            return;
        }
        self.image = None;
        self.text = text.filter(|t| !t.is_empty());
        self.known_empty = true;
        self.read_in_flight = false;
        self.status = Some(message);
    }

    /// A read or decode failed: keep the internal copy usable by reporting
    /// the failure instead of an empty clipboard.
    fn complete_failure(&mut self, generation: u64, message: String) {
        if generation != self.generation || self.triggered == Some(generation) {
            return;
        }
        self.image = None;
        self.read_in_flight = false;
        self.status = Some((message, true));
    }
}

fn lock(state: &SharedClipboard) -> std::sync::MutexGuard<'_, ClipboardState> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the synchronous clipboard service answers from the shared state.
#[derive(Debug, PartialEq)]
pub(crate) enum Get {
    /// Serve this image.
    Image(ClipboardImage),
    /// The clipboard verifiably holds no image right now.
    Empty,
    /// A browser read must start (menu paste with nothing captured yet).
    Read,
    /// Report this message instead of pasting.
    Fail(String),
}

/// Decide a paste read from the state. `known_empty` answers once, so a menu
/// paste long after a text paste tries a real read instead of trusting it.
fn decide(state: &mut ClipboardState) -> Get {
    if state.serve_once
        && let Some(image) = &state.image
    {
        state.serve_once = false;
        return Get::Image(image.clone());
    }
    if state.read_in_flight {
        return Get::Fail(READING_MESSAGE.to_string());
    }
    if state.known_empty {
        state.known_empty = false;
        return Get::Empty;
    }
    Get::Read
}

/// The `Services::clipboard_get_image` read: serve the captured/decoded
/// image, start one asynchronous `clipboard.read()` when a menu paste has
/// nothing captured to serve, and fail with an accurate message otherwise.
/// `start_read` runs at most once per in-flight read.
pub(crate) fn get_image(state: &SharedClipboard, start_read: &(dyn Fn() + Send + Sync)) -> Result<Option<ClipboardImage>, String> {
    // The decision is computed and the lock released before `start_read`
    // runs: starting a browser read locks the same state again, and a
    // temporary guard in the match scrutinee would still be held there.
    let decision = decide(&mut lock(state));
    match decision {
        Get::Image(image) => Ok(Some(image)),
        Get::Empty => Ok(None),
        Get::Read => {
            start_read();
            Err(NOT_READY_MESSAGE.to_string())
        }
        Get::Fail(message) => Err(message),
    }
}

/// Take a status message an asynchronous completion left for the app.
pub(crate) fn take_status(state: &SharedClipboard) -> Option<(String, bool)> {
    lock(state).status.take()
}

/// The `Services::clipboard_get_text` read for type-edit pastes.
pub(crate) fn get_text(state: &SharedClipboard) -> Result<Option<String>, String> {
    Ok(lock(state).text.clone().filter(|t| !t.is_empty()))
}

/// Withdraw this frame's egui paste keys while a captured image is being
/// decoded, and inject one Paste tap when a decoded image is waiting. The
/// keydown preceding a DOM paste reaches egui first and would otherwise run
/// the paste command against whatever the internal clipboard holds; the
/// injected tap runs it once the capture is ready. A text paste into a
/// focused field keeps egui's own `Paste` event untouched.
pub(crate) fn drain_paste_events(state: &SharedClipboard, events: &mut Vec<egui::Event>, typing: bool) {
    let (suppress, trigger) = {
        let mut state = lock(state);
        state.frame = state.frame.wrapping_add(1);
        let trigger = std::mem::take(&mut state.trigger_paste);
        if trigger {
            state.serve_once = true;
        }
        (std::mem::take(&mut state.suppress_paste), trigger)
    };
    if suppress {
        events.retain(|e| match e {
            egui::Event::Key { key: egui::Key::V, modifiers, .. } if modifiers.command => false,
            egui::Event::PasteImage(_) => false,
            egui::Event::Paste(_) => typing,
            _ => true,
        });
    }
    if trigger {
        let press = egui::Event::Key { key: egui::Key::V, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::COMMAND };
        let release = egui::Event::Key { key: egui::Key::V, physical_key: None, pressed: false, repeat: false, modifiers: egui::Modifiers::COMMAND };
        events.insert(0, release);
        events.insert(0, press);
    }
}

/// The file name a clipboard image MIME type imports under, or `None` for a
/// type this build does not paste as a layer.
pub(crate) fn mime_extension(mime: &str) -> Option<&'static str> {
    match mime.to_ascii_lowercase().as_str() {
        "image/png" => Some("png"),
        "image/jpeg" => Some("jpg"),
        "image/webp" => Some("webp"),
        "image/gif" => Some("gif"),
        "image/bmp" | "image/x-ms-bmp" => Some("bmp"),
        "image/tiff" => Some("tiff"),
        "image/avif" => Some("avif"),
        "image/x-icon" | "image/vnd.microsoft.icon" => Some("ico"),
        _ => None,
    }
}

/// Decode clipboard image bytes through the file importer, so a paste gets
/// the dimensions, transparency and colour handling of a placed file. The
/// first raster layer's pixels are the clipboard bitmap; a clipboard image
/// has no other layers to flatten.
pub(crate) fn decode_clipboard_image(mime: &str, bytes: &[u8]) -> Result<ClipboardImage, String> {
    let Some(ext) = mime_extension(mime) else {
        return Err(UNSUPPORTED_MESSAGE.to_string());
    };
    let name = format!("clipboard.{ext}");
    let imported = photocraft_io::import_with_options(&name, bytes, &photocraft_io::ImportOptions::default())
        .map_err(|e| format!("Couldn't read the image on the clipboard: {e}"))?;
    let doc = &imported.document;
    let bounds = doc.bounds();
    let (w, h) = (bounds.width(), bounds.height());
    if w == 0 || h == 0 {
        return Err("Couldn't read the image on the clipboard: the image has no size".to_string());
    }
    for layer in &doc.layers {
        if let photocraft_doc::LayerContent::Raster(surface) = &layer.content {
            let mut px = vec![[0u8; 4]; (w as usize) * (h as usize)];
            surface.read_rgba8_into(bounds, &mut px);
            let bytes: Vec<u8> = px.iter().flatten().copied().collect();
            return Ok((w, h, bytes));
        }
    }
    Err("Couldn't read the image on the clipboard: the image has no pixels".to_string())
}

/// Encode RGBA8 pixels as PNG for `Services::clipboard_set_image` (Copy out
/// to the system clipboard), through the same codecs files are written with.
pub(crate) fn encode_png(w: u32, h: u32, rgba: &[u8]) -> Result<Vec<u8>, String> {
    let image = photocraft_codecs::Image::from_raw(w, h, photocraft_codecs::ChannelLayout::Rgba, photocraft_codecs::SampleType::U8, rgba.to_vec())
        .map_err(|e| e.to_string())?;
    photocraft_codecs::encode(&image, photocraft_codecs::Format::Png, &photocraft_codecs::EncodeOptions::default()).map_err(|e| e.to_string())
}

#[cfg(target_arch = "wasm32")]
fn js_error(error: &wasm_bindgen::JsValue) -> String {
    use wasm_bindgen::JsCast as _;
    error.dyn_ref::<web_sys::DomException>().map_or_else(|| format!("{error:?}"), |e| format!("{}: {}", e.name(), e.message()))
}

/// Map a failed `clipboard.read()` to the message that names the failure:
/// a refused permission is not an empty clipboard, and a browser without
/// the read API is not either.
#[cfg(target_arch = "wasm32")]
fn read_failure(error: &wasm_bindgen::JsValue) -> String {
    use wasm_bindgen::JsCast as _;
    match error.dyn_ref::<web_sys::DomException>().map(|e| e.name()) {
        Some(name) if name == "NotAllowedError" || name == "SecurityError" => DENIED_MESSAGE.to_string(),
        _ => UNAVAILABLE_MESSAGE.to_string(),
    }
}

/// Read the system clipboard with `navigator.clipboard.read()`: the first
/// image item decoded, with any text it carries. Both are `None` when the
/// clipboard holds neither.
#[cfg(target_arch = "wasm32")]
async fn read_system_clipboard() -> Result<(Option<ClipboardImage>, Option<String>), String> {
    use wasm_bindgen::JsCast as _;
    use wasm_bindgen_futures::JsFuture;
    let window = web_sys::window().ok_or_else(|| UNAVAILABLE_MESSAGE.to_string())?;
    if !window.is_secure_context() {
        return Err(UNAVAILABLE_MESSAGE.to_string());
    }
    let navigator = window.navigator();
    let clipboard = navigator.clipboard();
    // Firefox has a clipboard object but no `read`: calling through the
    // generated binding would throw, so ask what the browser offers first.
    let read_fn = js_sys::Reflect::get(clipboard.as_ref(), &wasm_bindgen::JsValue::from_str("read")).map_err(|e| read_failure(&e))?;
    if !read_fn.is_function() {
        return Err(UNAVAILABLE_MESSAGE.to_string());
    }
    let items = JsFuture::from(clipboard.read()).await.map_err(|e| read_failure(&e))?;
    let items: js_sys::Array = items.dyn_into().map_err(|_| UNAVAILABLE_MESSAGE.to_string())?;
    let mut text: Option<String> = None;
    for item_value in items.iter() {
        let Ok(item) = item_value.dyn_into::<web_sys::ClipboardItem>() else { continue };
        let types: js_sys::Array = item.types();
        let mut image_mime: Option<String> = None;
        for ty in types.iter() {
            let Some(ty) = ty.as_string() else { continue };
            if ty == "text/plain" && text.is_none() {
                let blob = JsFuture::from(item.get_type(&ty)).await.map_err(|e| read_failure(&e))?;
                let blob: web_sys::Blob = blob.dyn_into().map_err(|_| UNAVAILABLE_MESSAGE.to_string())?;
                let body = JsFuture::from(blob.text()).await.map_err(|e| read_failure(&e))?;
                text = body.as_string().filter(|t| !t.is_empty());
            } else if ty.starts_with("image/") && image_mime.is_none() {
                image_mime = Some(ty);
            }
        }
        if let Some(mime) = image_mime {
            let blob = JsFuture::from(item.get_type(&mime)).await.map_err(|e| read_failure(&e))?;
            let blob: web_sys::Blob = blob.dyn_into().map_err(|_| UNAVAILABLE_MESSAGE.to_string())?;
            let body = JsFuture::from(blob.array_buffer()).await.map_err(|e| read_failure(&e))?;
            let bytes = js_sys::Uint8Array::new(&body).to_vec();
            let image = decode_clipboard_image(&mime, &bytes)?;
            return Ok((Some(image), text));
        }
    }
    Ok((None, text))
}

/// Start one `clipboard.read()` for a menu paste that had nothing captured,
/// and paste once when it completes. A no-op while a read is under way.
#[cfg(target_arch = "wasm32")]
pub(crate) fn spawn_read(state: SharedClipboard, ctx: egui::Context) {
    let generation = {
        let mut state = lock(&state);
        state.claim_read()
    };
    let Some(generation) = generation else { return };
    wasm_bindgen_futures::spawn_local(async move {
        let outcome = read_system_clipboard().await;
        {
            let mut state = lock(&state);
            match outcome {
                Ok((Some(image), text)) => state.complete_image(generation, image, text),
                Ok((None, text)) => state.complete_read_without_image(generation, text, (EMPTY_MESSAGE.to_string(), false)),
                Err(message) => state.complete_failure(generation, message),
            }
        }
        ctx.request_repaint();
    });
}

/// The first image file in a paste event's clipboard data, with its MIME type.
#[cfg(target_arch = "wasm32")]
fn pasted_image(event: &web_sys::ClipboardEvent) -> Option<(String, web_sys::Blob)> {
    use wasm_bindgen::JsCast as _;
    let data = event.clipboard_data()?;
    let items = data.items();
    for i in 0..items.length() {
        let Some(item) = items.get(i) else { continue };
        if item.kind() != "file" || !item.type_().starts_with("image/") {
            continue;
        }
        if let Ok(Some(file)) = item.get_as_file() {
            return Some((item.type_(), file.unchecked_into::<web_sys::Blob>()));
        }
    }
    None
}

/// Listen for DOM `paste` events and capture each one into the shared state.
/// The listener only observes: it never prevents the event, so eframe still
/// delivers text to a focused field and the shell still decides, by focus,
/// whether the frame's own paste keys stand or the capture pastes instead.
#[cfg(target_arch = "wasm32")]
pub(crate) fn listen_paste(state: SharedClipboard, ctx: egui::Context) {
    use wasm_bindgen::JsCast as _;
    use wasm_bindgen::closure::Closure;
    let Some(document) = web_sys::window().and_then(|w| w.document()) else { return };
    let cb = Closure::<dyn FnMut(web_sys::ClipboardEvent)>::new(move |event: web_sys::ClipboardEvent| {
        if crate::web::STOPPED.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        let text = event.clipboard_data().and_then(|data| data.get_data("text/plain").ok()).filter(|t: &String| !t.is_empty());
        let pasted = pasted_image(&event);
        let generation = lock(&state).on_paste_event(pasted.as_ref().map(|(mime, _)| mime.as_str()), text.clone());
        let Some((mime, blob)) = pasted else { return };
        let generation = generation.unwrap_or_default();
        let state = state.clone();
        let ctx = ctx.clone();
        wasm_bindgen_futures::spawn_local(async move {
            use wasm_bindgen_futures::JsFuture;
            let outcome = JsFuture::from(blob.array_buffer()).await.map_err(|e| js_error(&e)).and_then(|body| {
                let bytes = js_sys::Uint8Array::new(&body).to_vec();
                decode_clipboard_image(&mime, &bytes)
            });
            {
                let mut state = lock(&state);
                match outcome {
                    Ok(image) => state.complete_image(generation, image, text),
                    Err(message) => state.complete_failure(generation, message),
                }
            }
            ctx.request_repaint();
        });
    });
    if document.add_event_listener_with_callback_and_bool("paste", cb.as_ref().unchecked_ref(), true).is_ok() {
        cb.forget();
    }
}

/// Write a PNG to the system clipboard for Copy out. The service is
/// synchronous and the browser write is not, so the result is reported in
/// the console only; the editor's internal copy stays authoritative either
/// way, and a refused write leaves it unmirrored, never lost.
#[cfg(target_arch = "wasm32")]
pub(crate) fn spawn_write_image(png: Vec<u8>) {
    wasm_bindgen_futures::spawn_local(async move {
        let outcome = async move {
            let window = web_sys::window().ok_or_else(|| "no window".to_string())?;
            if !window.is_secure_context() {
                return Err("clipboard write needs a secure context".to_string());
            }
            let array = js_sys::Uint8Array::from(png.as_slice());
            let parts = js_sys::Array::of1(&array);
            let options = web_sys::BlobPropertyBag::new();
            options.set_type("image/png");
            let blob = web_sys::Blob::new_with_u8_array_sequence_and_options(&parts, &options).map_err(|e| js_error(&e))?;
            let record = js_sys::Object::new();
            js_sys::Reflect::set(&record, &wasm_bindgen::JsValue::from_str("image/png"), &blob).map_err(|e| js_error(&e))?;
            let item = web_sys::ClipboardItem::new_with_record_from_str_to_blob_promise(&record).map_err(|e| js_error(&e))?;
            let items = js_sys::Array::of1(&item);
            wasm_bindgen_futures::JsFuture::from(window.navigator().clipboard().write(&items)).await.map_err(|e| js_error(&e))?;
            Ok::<(), String>(())
        }
        .await;
        if let Err(e) = outcome {
            log::warn!("web clipboard write: {e}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A 2x2 RGBA PNG written by an independent encoder (zlib): opaque red,
    /// transparent green, half-transparent blue, opaque dark. Transparency
    /// and dimensions must survive the clipboard decode.
    const PNG_2X2: &[u8] = &[
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 2, 0, 0, 0, 2, 8, 6, 0, 0, 0, 114, 182, 13, 36, 0, 0, 0, 24, 73, 68, 65, 84,
        120, 156, 99, 248, 207, 192, 240, 159, 225, 63, 3, 8, 252, 111, 224, 18, 145, 251, 15, 0, 53, 0, 5, 184, 146, 245, 234, 187, 0, 0, 0, 0, 73, 69, 78,
        68, 174, 66, 96, 130,
    ];

    fn command_v(pressed: bool) -> egui::Event {
        egui::Event::Key { key: egui::Key::V, physical_key: None, pressed, repeat: false, modifiers: egui::Modifiers::COMMAND }
    }

    #[test]
    fn transparent_png_decodes_with_dimensions_and_alpha() {
        let (w, h, px) = decode_clipboard_image("image/png", PNG_2X2).expect("a PNG copied from another app decodes");
        assert_eq!((w, h), (2, 2));
        assert_eq!(px, [255, 0, 0, 255, 0, 255, 0, 0, 0, 0, 255, 128, 10, 20, 30, 255]);
    }

    #[test]
    fn undecodable_and_unsupported_images_are_not_an_empty_clipboard() {
        let decode = decode_clipboard_image("image/png", b"not a png").expect_err("garbage bytes are a decode failure");
        assert!(decode.starts_with("Couldn't read the image on the clipboard:"), "{decode}");
        let unsupported = decode_clipboard_image("image/x-example", PNG_2X2).expect_err("an unmapped type is unsupported");
        assert_eq!(unsupported, UNSUPPORTED_MESSAGE);
        assert_eq!(mime_extension("IMAGE/JPEG"), Some("jpg"));
        assert_eq!(mime_extension("text/plain"), None);
    }

    #[test]
    fn captured_image_pastes_once_and_text_capture_replaces_it() {
        let state = ClipboardState::new_shared();
        let generation = lock(&state).on_paste_event(Some("image/png"), None).expect("an image capture starts a read");
        assert!(lock(&state).suppress_paste, "the keydown frame must not paste first");
        lock(&state).complete_image(generation, (1, 1, vec![9, 8, 7, 255]), None);
        let reads = AtomicUsize::new(0);
        let start = || {
            reads.fetch_add(1, Ordering::Relaxed);
        };
        // The cache alone is not served: a paste that did not come from this
        // capture's tap reads the system clipboard live instead of inserting
        // an image copied over since.
        assert_eq!(get_image(&state, &start), Err(NOT_READY_MESSAGE.to_string()));
        assert_eq!(reads.load(Ordering::Relaxed), 1, "an untriggered paste starts one browser read");
        // The injected tap pastes once: draining again injects nothing more.
        let mut events = vec![egui::Event::Text("x".into())];
        drain_paste_events(&state, &mut events, false);
        assert_eq!(events.len(), 3, "one press, one release, then the frame's own event");
        assert_eq!(get_image(&state, &start).expect("the triggered tap serves the capture"), Some((1, 1, vec![9, 8, 7, 255])));
        assert_eq!(reads.load(Ordering::Relaxed), 1, "the triggered paste needs no browser read");
        let mut again = Vec::new();
        drain_paste_events(&state, &mut again, false);
        assert!(again.is_empty(), "a completed capture triggers exactly one paste");
        // A later text-only paste on the canvas makes the capture empty, and
        // only once: the next menu paste tries a real read instead.
        lock(&state).on_paste_event(None, Some("words".into()));
        assert_eq!(get_image(&state, &start), Ok(None));
        assert_eq!(get_text(&state).expect("text reads"), Some("words".to_string()));
        assert_eq!(get_image(&state, &start), Err(NOT_READY_MESSAGE.to_string()));
        assert_eq!(reads.load(Ordering::Relaxed), 2, "menu paste starts a browser read");
    }

    #[test]
    fn suppression_strips_only_the_paste_keys_of_the_capture_frame() {
        let state = ClipboardState::new_shared();
        lock(&state).on_paste_event(Some("image/png"), Some("words".into()));
        let mut events = vec![command_v(true), egui::Event::Paste("words".into()), command_v(false), egui::Event::Text("x".into())];
        drain_paste_events(&state, &mut events, false);
        assert_eq!(events, [egui::Event::Text("x".into())], "canvas paste keys stand down for the capture");
        // In a text field the text of the same clipboard still arrives.
        lock(&state).on_paste_event(Some("image/png"), Some("words".into()));
        let mut events = vec![command_v(true), egui::Event::Paste("words".into()), command_v(false)];
        drain_paste_events(&state, &mut events, true);
        assert_eq!(events, [egui::Event::Paste("words".into())], "a focused field keeps its text paste");
    }

    #[test]
    fn one_gesture_pastes_once_even_when_its_reads_race() {
        // The keydown reaches the app before its paste event: a live read
        // starts for the gesture, then the capture joins it. Both
        // completions land, but only the first triggers a paste.
        let state = ClipboardState::new_shared();
        let read_gen = lock(&state).claim_read().expect("menu/keydown read claimed");
        let capture_gen = lock(&state).on_paste_event(Some("image/png"), None).expect("capture joins the read");
        assert_eq!(capture_gen, read_gen, "the capture adopts the in-flight gesture");
        lock(&state).complete_image(read_gen, (1, 1, vec![1, 1, 1, 255]), None);
        lock(&state).complete_image(capture_gen, (1, 1, vec![2, 2, 2, 255]), None);
        {
            let state = lock(&state);
            assert!(state.trigger_paste, "the first completion triggers the gesture's one paste");
        }
        let mut events = Vec::new();
        drain_paste_events(&state, &mut events, false);
        assert_eq!(events.len(), 2, "one press, one release");
        assert_eq!(get_image(&state, &|| {}), Ok(Some((1, 1, vec![2, 2, 2, 255]))), "the cache holds the later completion");
        let mut again = Vec::new();
        drain_paste_events(&state, &mut again, false);
        assert!(again.is_empty(), "the raced completion does not paste a second time");
    }

    #[test]
    fn identical_image_racing_under_a_new_generation_pastes_once() {
        // Firefox can finish the live read before its paste event is
        // captured, so the capture lands under a new generation. The
        // identical image must not paste twice for one keypress, but a
        // deliberate re-paste after the window does.
        let state = ClipboardState::new_shared();
        let image: ClipboardImage = (2, 1, vec![10, 20, 30, 255, 40, 50, 60, 255]);
        let read_gen = lock(&state).claim_read().expect("read claimed");
        lock(&state).complete_image(read_gen, image.clone(), None);
        let mut events = Vec::new();
        drain_paste_events(&state, &mut events, false);
        assert_eq!(events.len(), 2, "the read completion pastes once");
        assert_eq!(get_image(&state, &|| {}), Ok(Some(image.clone())));

        let capture_gen = lock(&state).on_paste_event(Some("image/png"), None).expect("late capture");
        assert_ne!(capture_gen, read_gen);
        lock(&state).complete_image(capture_gen, image.clone(), None);
        let mut events = Vec::new();
        drain_paste_events(&state, &mut events, false);
        assert!(events.is_empty(), "the raced duplicate does not paste again");

        for _ in 0..DUPLICATE_WINDOW_FRAMES + 5 {
            let mut tick = Vec::new();
            drain_paste_events(&state, &mut tick, false);
        }
        let again_gen = lock(&state).claim_read().expect("later read claimed");
        lock(&state).complete_image(again_gen, image, None);
        let mut events = Vec::new();
        drain_paste_events(&state, &mut events, false);
        assert_eq!(events.len(), 2, "a deliberate re-paste after the window pastes");
    }

    #[test]
    fn in_flight_and_failure_report_instead_of_empty() {
        let state = ClipboardState::new_shared();
        lock(&state).on_paste_event(Some("image/png"), None);
        assert_eq!(get_image(&state, &|| {}), Err(READING_MESSAGE.to_string()));
        let generation = lock(&state).generation;
        lock(&state).complete_failure(generation, DENIED_MESSAGE.to_string());
        assert_eq!(take_status(&state), Some((DENIED_MESSAGE.to_string(), true)));
        // A menu read is claimed once; a second claim while it runs is refused.
        let claimed = lock(&state).claim_read().expect("the first menu read is claimed");
        assert_eq!(lock(&state).claim_read(), None);
        lock(&state).complete_read_without_image(claimed, Some("words".into()), (EMPTY_MESSAGE.to_string(), false));
        assert_eq!(take_status(&state), Some((EMPTY_MESSAGE.to_string(), false)));
        assert_eq!(get_text(&state).expect("the read text is kept"), Some("words".to_string()));
        assert_ne!(UNAVAILABLE_MESSAGE, EMPTY_MESSAGE, "unavailable is not reported as empty: {UNAVAILABLE_MESSAGE}");
    }

    /// An app whose clipboard services are this module's, as the web shell
    /// wires them (the browser read itself is the only piece left out).
    fn app_with_clipboard(state: SharedClipboard) -> Box<photocraft_ui_egui::PhotocraftApp> {
        let services = photocraft_ui_egui::Services {
            clipboard_get_image: Some(Box::new({
                let state = state.clone();
                move || get_image(&state, &|| {})
            })),
            clipboard_get_text: Some(Box::new({
                let state = state.clone();
                move || get_text(&state)
            })),
            ..Default::default()
        };
        photocraft_ui_egui::PhotocraftApp::new(photocraft_engine::Session::new(), services)
    }

    fn layers(app: &photocraft_ui_egui::PhotocraftApp) -> usize {
        app.session.active().map_or(0, |st| st.doc.layers.len())
    }

    #[test]
    fn external_image_pastes_as_one_layer_with_undo_and_redo() {
        let state = ClipboardState::new_shared();
        let generation = lock(&state).on_paste_event(Some("image/png"), None).expect("capture");
        lock(&state).complete_image(generation, decode_clipboard_image("image/png", PNG_2X2).expect("decode"), None);
        // The shell's tap for this capture: it alone serves the decoded image.
        drain_paste_events(&state, &mut Vec::new(), false);
        let mut app = app_with_clipboard(state);
        app.run("file.new", serde_json::json!({ "width": 32, "height": 24 })).expect("new document");
        let before = layers(&app);
        let ctx = app.ctx().clone();
        photocraft_ui_egui::menus::invoke(&mut app, &ctx, "edit.paste", serde_json::json!({})).expect("Edit > Paste runs");
        assert_eq!(layers(&app), before + 1, "one paste action, one new layer");
        app.run("edit.undo", serde_json::json!({})).expect("undo the paste");
        assert_eq!(layers(&app), before);
        app.run("edit.redo", serde_json::json!({})).expect("redo the paste");
        assert_eq!(layers(&app), before + 1);
    }

    #[test]
    fn internal_copy_still_pastes_when_the_system_clipboard_is_empty() {
        let state = ClipboardState::new_shared();
        let mut app = app_with_clipboard(state.clone());
        app.run("file.new", serde_json::json!({ "width": 32, "height": 24 })).expect("new document");
        let before = layers(&app);
        app.run("select.rect", serde_json::json!({ "x": 0, "y": 0, "width": 8, "height": 4 })).expect("select an area to copy");
        app.run("edit.copy", serde_json::json!({})).expect("copy the selection");
        lock(&state).on_paste_event(None, Some("external text".into()));
        let ctx = app.ctx().clone();
        photocraft_ui_egui::menus::invoke(&mut app, &ctx, "edit.paste", serde_json::json!({})).expect("internal paste runs");
        assert_eq!(layers(&app), before + 1, "the internal copy is not replaced by an empty system clipboard");
        assert_ne!(app.ui.status, EMPTY_MESSAGE, "status: {}", app.ui.status);
    }

    #[test]
    fn menu_paste_without_a_capture_names_the_keyboard_shortcut() {
        let state = ClipboardState::new_shared();
        let mut app = app_with_clipboard(state);
        app.run("file.new", serde_json::json!({ "width": 32, "height": 24 })).expect("new document");
        let before = layers(&app);
        let ctx = app.ctx().clone();
        // The unread clipboard fails the command with the guidance as the
        // reason (the app's contract for a clipboard read error), so the
        // status line names the working shortcut instead of an empty paste.
        let refused =
            photocraft_ui_egui::menus::invoke(&mut app, &ctx, "edit.paste", serde_json::json!({})).expect_err("menu paste without a capture is refused");
        assert!(refused.contains(NOT_READY_MESSAGE), "{refused}");
        assert_eq!(layers(&app), before, "no layer from an unread clipboard");
        assert_eq!(app.ui.status, NOT_READY_MESSAGE);
    }

    #[test]
    fn png_round_trips_through_the_copy_out_encoder() {
        let png = encode_png(2, 2, &[255, 0, 0, 255, 0, 255, 0, 0, 0, 0, 255, 128, 10, 20, 30, 255]).expect("encode");
        let (w, h, px) = decode_clipboard_image("image/png", &png).expect("decode the copy-out PNG");
        assert_eq!((w, h), (2, 2));
        assert_eq!(px[7], 0, "transparency survives copy-out");
        assert_eq!(px[11], 128);
    }
}
