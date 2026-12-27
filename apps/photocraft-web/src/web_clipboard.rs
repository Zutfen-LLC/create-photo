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

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};

use photocraft_doc::DocId;

/// Decoded straight RGBA8 clipboard image: width, height, pixels.
pub(crate) type ClipboardImage = (u32, u32, Vec<u8>);

/// What the browser exposed, not a claim about the whole system clipboard.
/// Neither an empty DataTransfer nor an empty clipboard.read() array proves
/// the OS clipboard is empty: the browser may have filtered all its formats.
#[derive(Clone, Copy, Debug, PartialEq)]
enum NoImage {
    Unknown,
    NonImage,
    Unsupported,
}

impl NoImage {
    fn message(self) -> &'static str {
        match self {
            Self::Unknown => "The browser did not expose usable clipboard data.",
            Self::NonImage => "Nothing to paste as an image: the browser exposed only non-image data.",
            Self::Unsupported => UNSUPPORTED_MESSAGE,
        }
    }

    #[cfg(any(target_arch = "wasm32", test))]
    fn from_types<'a>(types: impl IntoIterator<Item = &'a str>) -> Self {
        let mut feedback = Self::Unknown;
        let mut opaque_file = false;
        for ty in types {
            if mime_extension(ty).is_some() {
                // A supported representation was listed but no readable
                // file/blob was exposed. Do not call it non-image data.
                return Self::Unknown;
            }
            if is_image_type(ty) {
                feedback = Self::Unsupported;
            } else if ty == "Files" {
                opaque_file = true;
            } else if !ty.is_empty() && feedback == Self::Unknown {
                feedback = Self::NonImage;
            }
        }
        if opaque_file && feedback != Self::Unsupported { Self::Unknown } else { feedback }
    }
}

/// The browser exposed an image in a format this build does not decode.
pub(crate) const UNSUPPORTED_MESSAGE: &str = "The browser exposed an unsupported image format. Copy a PNG or JPEG instead.";
/// The browser refused the read (permission denied, or the page is not focused).
pub(crate) const DENIED_MESSAGE: &str =
    "Paste was denied by the browser. Allow clipboard access for this site, or click the canvas and press Ctrl+V (Cmd+V on macOS) to paste.";
/// The browser does not offer a callable clipboard read in this context.
#[cfg(any(target_arch = "wasm32", test))]
pub(crate) const UNAVAILABLE_MESSAGE: &str =
    "This browser doesn't allow reading the clipboard from the menu. Click the canvas and press Ctrl+V (Cmd+V on macOS) to paste instead.";
/// A read is in flight; the browser may still be asking for permission.
pub(crate) const READING_MESSAGE: &str = "Reading clipboard… To paste now, click the canvas and press Ctrl+V (Cmd+V on macOS).";
/// Copying a layer to the system clipboard was refused by the browser.
#[cfg(target_arch = "wasm32")]
pub(crate) const COPY_FAILED_MESSAGE: &str = "Couldn't copy the layer to the clipboard: the browser refused the write.";
/// No capture has handed us the clipboard yet (menu paste before any Ctrl+V).
pub(crate) const NOT_READY_MESSAGE: &str =
    "This browser hasn't handed us the clipboard yet. Click the canvas and press Ctrl+V (Cmd+V on macOS) to paste from the clipboard.";

/// Which completion source satisfies a claimed paste action. A keydown
/// action that started its gesture's read may be satisfied by either
/// source (the read and its paste event race); a keydown queued behind a
/// running read awaits its own paste event; a menu action queued behind
/// a running read shares that read (no event ever arrives for it), and a
/// menu action queued behind a bare decode may be satisfied by it.
#[derive(Clone, Copy, PartialEq)]
enum CompletionNeed {
    Read,
    Event,
    Either,
}

/// One deliberate paste action, retaining its own originating document
/// until a completion satisfies it exactly once.
struct PendingAction {
    generation: u64,
    doc: Option<DocId>,
    menu: bool,
    need: CompletionNeed,
    satisfied: bool,
}

/// A satisfied action's tap, carrying the very image its completion
/// produced, so overlapping completions can never overwrite each other's
/// payload through a shared cache.
struct PendingTap {
    doc: Option<DocId>,
    menu: bool,
    image: ClipboardImage,
}

/// The clipboard state shared by the DOM listener, the `Services` closures
/// and the shell. Browser reads are asynchronous while the app's clipboard
/// services are synchronous, so decoded results land here first.
#[derive(Default)]
pub(crate) struct ClipboardState {
    /// The text of the last capture, for a type-edit paste no window reply answers.
    text: Option<String>,
    /// One-shot feedback from a DOM capture, not an OS clipboard snapshot.
    capture_feedback: Option<String>,
    /// A terminal DOM decode failure may owe a reply to an already-fired key.
    capture_error: Option<String>,
    /// The raw-input hook withheld the fallback key to wait for its DOM data.
    fallback_waiting: bool,
    /// The generation whose asynchronous `clipboard.read()` is under way.
    /// Read and decode flights are tracked separately: a generation has
    /// both completions racing, and neither may clear the other's slot.
    read_in_flight: Option<u64>,
    /// The read started from the menu rather than this keyboard gesture.
    read_started_from_menu: bool,
    /// The generation whose paste-event image decode is under way.
    decode_in_flight: Option<u64>,
    /// Generations of keydown paste gestures whose DOM `paste` event has
    /// not been captured yet, oldest first. Browsers dispatch paste events
    /// in keydown order, so each event matches the oldest outstanding
    /// keydown: that is what tells a late event belonging to an already
    /// completed gesture from a new deliberate paste.
    awaiting_events: VecDeque<u64>,
    /// Paste actions claimed for the current generation (keydown claims,
    /// menu claims, event-only captures), oldest first. Each action is
    /// satisfied by exactly one completion, which stamps its tap with
    /// the action's document and image.
    actions: VecDeque<PendingAction>,
    /// Whether any action of the current generation has been satisfied:
    /// a late failure or empty result must not overwrite that paste.
    generation_pasted: bool,
    /// Ctrl+V/Cmd+V presses the shell counted in raw input but no claim
    /// has consumed yet: the next claim is the keydown's, not the menu's.
    keydowns_pending: u64,
    /// The document active at the last frame boundary, stamped onto each
    /// new action by claims and captures.
    active_doc: Option<DocId>,
    /// Bumped by every capture and read start: a completion from an older
    /// generation is stale (the clipboard changed since it began).
    generation: u64,
    /// Strip this frame's egui paste key events: the capture owns the paste
    /// and injects one tap when the image is decoded, so the keydown that
    /// precedes the DOM event cannot paste a stale internal copy first.
    suppress_paste: bool,
    // An unmatched DOM image arrived before its keyboard command.
    capture_unclaimed: bool,
    /// Taps owed, one per satisfied action, each with its own image and
    /// originating document.
    pending_taps: VecDeque<PendingTap>,
    /// Images armed for injected taps, oldest first. Only a tap this
    /// state injected (for a captured paste or a completed menu read)
    /// serves; any other paste call reads the system clipboard live
    /// first, so a menu paste never inserts an image copied over since
    /// the capture.
    serve_queue: VecDeque<PendingTap>,
    /// A message for the status line, drained by the shell into the app.
    status: Option<(String, bool)>,
    /// A paste key press was withheld from the app ([`drain_paste_events`])
    /// and its release has not been seen yet. The app maps a V release with
    /// no press behind it to a paste of its own, so the release is withheld
    /// with its press, whichever frame it lands in.
    release_owed: bool,
}

/// The outcome of claiming a browser read for a paste action.
#[cfg(any(target_arch = "wasm32", test))]
#[derive(Debug, PartialEq)]
pub(crate) enum Claim {
    /// A new read started for this generation; spawn it.
    Started(u64),
    /// A read is already under way for this generation and the action
    /// queued behind it; its completion pastes for this action too.
    Queued(u64),
    /// A read is under way and this action (a menu paste) coalesces into
    /// it: no second read, and the in-flight message stands.
    Blocked,
}

pub(crate) type SharedClipboard = Arc<Mutex<ClipboardState>>;

impl ClipboardState {
    pub(crate) fn new_shared() -> SharedClipboard {
        Arc::default()
    }

    /// Start a fresh generation: unsatisfied actions of the superseded
    /// generation are dropped with it, but taps already triggered by
    /// completions stay owed — a new deliberate action claiming a fresh
    /// read must not discard the previous action's pending insertion
    /// (its tap carries its own image and document, still guarded at
    /// drain time). Text supersession clears owed taps explicitly.
    fn begin_generation(&mut self) -> u64 {
        let old = self.generation;
        self.generation = self.generation.wrapping_add(1);
        self.actions.clear();
        self.capture_unclaimed = false;
        self.generation_pasted = false;
        self.capture_feedback = None;
        self.capture_error = None;
        self.fallback_waiting = false;
        self.status = None;
        // Keydown gestures of the superseded generation will never match a
        // future event: their events arrive stale by generation instead.
        self.awaiting_events.retain(|g| *g != old);
        self.generation
    }

    fn any_in_flight(&self) -> bool {
        self.read_in_flight.is_some() || self.decode_in_flight.is_some()
    }

    fn menu_read_pending(&self) -> bool {
        self.read_started_from_menu && self.read_in_flight == Some(self.generation)
    }

    /// Retire app ownership without touching the browser's genuine prompt.
    /// A later resolution cannot consume a newer action or report its status.
    fn retire_menu_read(&mut self) {
        self.begin_generation();
        self.read_in_flight = None;
    }

    /// The in-flight actions are only document-less probes (the File > New
    /// clipboard-size read), not deliberate document pastes.
    fn probe_flight(&self) -> bool {
        self.any_in_flight() && self.actions.iter().all(|action| action.doc.is_none())
    }

    /// Forget every paste gesture: the processing notice owns input, so the
    /// app drops the frame's events and nothing a user pressed or pasted
    /// under it may act later. Taps, armed images, claimed actions, counted
    /// keydowns, withheld keys, captured text and queued messages go; the
    /// generation moves on so a read or decode still running completes
    /// stale and is ignored. The first paste after the notice then reads the
    /// clipboard as it is then.
    fn discard_gestures(&mut self) {
        self.begin_generation();
        self.awaiting_events.clear();
        self.read_in_flight = None;
        self.decode_in_flight = None;
        self.pending_taps.clear();
        self.serve_queue.clear();
        self.keydowns_pending = 0;
        self.suppress_paste = false;
        self.release_owed = false;
        self.text = None;
        self.status = None;
    }

    /// Record a DOM `paste` capture. Returns the generation an image read
    /// started in this capture belongs to, when it holds an image. A capture
    /// is tentative until the next raw-input hook: a hook that finds the
    /// processing notice owning input discards it whole (its generation goes
    /// stale, its text goes), while a ready hook keeps it. Deciding at the
    /// hook, not at the listener, is what serves the first legitimate paste
    /// that arrives after the notice-free frame painted but before the next
    /// hook ran, when no between-frames signal yet knows the window is ready.
    #[cfg(test)]
    fn on_paste_event(&mut self, image_mime: Option<&str>, text: Option<String>) -> Option<u64> {
        let feedback = if text.is_some() { NoImage::NonImage } else { NoImage::Unknown };
        self.capture_paste(image_mime, text, feedback)
    }

    fn capture_paste(&mut self, image_mime: Option<&str>, text: Option<String>, feedback: NoImage) -> Option<u64> {
        self.text = text.filter(|t| !t.is_empty());
        match image_mime {
            Some(_) => {
                // The DOM gesture is the fallback offered while a menu read
                // waits. It owns its own payload; the pending menu result is
                // no longer actionable, whether the keydown was claimed or not.
                if self.menu_read_pending() {
                    let key_already_claimed = self.awaiting_events.contains(&self.generation);
                    self.retire_menu_read();
                    let generation = self.generation;
                    self.capture_unclaimed = !key_already_claimed;
                    self.actions.push_back(PendingAction { generation, doc: self.active_doc, menu: false, need: CompletionNeed::Event, satisfied: false });
                    self.decode_in_flight = Some(generation);
                    self.suppress_paste = true;
                    return Some(generation);
                }
                // Match the event to the oldest keydown gesture still
                // awaiting its event. That gesture's generation owns this
                // event whether its read is still running, already pasted
                // (the Firefox race: read first, event second), or already
                // superseded (stale: the decode must not paste or clear a
                // newer generation's state).
                if let Some(joined) = self.awaiting_events.pop_front() {
                    if joined == self.generation {
                        self.capture_feedback = None;
                        self.suppress_paste = true;
                        self.decode_in_flight = Some(joined);
                    }
                    return Some(joined);
                }
                if self.any_in_flight() && self.actions.iter().any(|action| action.doc.is_some()) {
                    // A real paste is under way and this event carries its
                    // own paste action: its decode satisfies the new action
                    // (and, in dispatch order, the keydown actions still
                    // awaiting events), never an action already satisfied.
                    // (Document-less actions are a clipboard-size probe for
                    // File > New, not a paste action: the event below
                    // supersedes the probe instead of joining it.)
                    let generation = self.generation;
                    self.actions.push_back(PendingAction { generation, doc: self.active_doc, menu: false, need: CompletionNeed::Event, satisfied: false });
                    self.decode_in_flight = Some(generation);
                    self.suppress_paste = true;
                    return Some(generation);
                }
                // An event with no keydown claim behind it (the capture
                // beat the keydown's frame, or a browser-native paste):
                // its own gesture and generation.
                let generation = self.begin_generation();
                self.capture_unclaimed = true;
                self.actions.push_back(PendingAction { generation, doc: self.active_doc, menu: false, need: CompletionNeed::Event, satisfied: false });
                self.decode_in_flight = Some(generation);
                self.suppress_paste = true;
                Some(generation)
            }
            None => {
                // Supersede whatever image read was under way: releasing
                // both flight slots here is what keeps a stale completion
                // from blocking later reads, and dropping owed taps keeps
                // the superseded image from pasting over the text. The
                // stale completion arrives by generation and is ignored.
                let fallback_waiting = self.fallback_waiting;
                self.begin_generation();
                self.read_in_flight = None;
                self.decode_in_flight = None;
                // A completed, separate menu action is still owed.
                self.pending_taps.retain(|tap| tap.menu);
                self.serve_queue.retain(|tap| tap.menu);
                if fallback_waiting {
                    self.status = Some((feedback.message().to_owned(), false));
                } else {
                    self.capture_feedback = Some(feedback.message().to_owned());
                }
                None
            }
        }
    }

    /// A decoded image from `generation` is ready, from the browser read
    /// (`from_read`) or the paste-event decode. Each source clears only its
    /// own flight slot. The completion satisfies the actions waiting on
    /// that source, oldest first, and every tap it triggers carries this
    /// completion's own image under the action's originating document:
    ///
    /// - A read satisfies every unsatisfied action that does not await
    ///   its own paste event: the action that started the read plus every
    ///   menu action queued behind it (one read, one insertion per menu
    ///   action — no paste event ever arrives for those).
    /// - A decode satisfies the single oldest unsatisfied action awaiting
    ///   an event (or either source); when no read is in flight for the
    ///   generation, it also satisfies menu actions queued behind the
    ///   decode, which share its snapshot and have no read coming.
    ///
    /// A completion whose actions are all satisfied already is a raced
    /// duplicate of its gesture and pastes nothing.
    fn complete_image(&mut self, generation: u64, from_read: bool, image: ClipboardImage, text: Option<String>) {
        if from_read {
            if self.read_in_flight == Some(generation) {
                self.read_in_flight = None;
            }
        } else if self.decode_in_flight == Some(generation) {
            self.decode_in_flight = None;
        }
        if generation != self.generation {
            return;
        }
        self.text = text.filter(|t| !t.is_empty());
        self.capture_feedback = None;
        let mut satisfied_any = false;
        if from_read {
            for action in self.actions.iter_mut() {
                if action.generation != generation || action.satisfied || action.need == CompletionNeed::Event {
                    continue;
                }
                action.satisfied = true;
                self.pending_taps.push_back(PendingTap { doc: action.doc, menu: action.menu, image: image.clone() });
                satisfied_any = true;
            }
        } else {
            let mut satisfied_one = false;
            for action in self.actions.iter_mut() {
                if action.generation != generation || action.satisfied || action.need == CompletionNeed::Read {
                    continue;
                }
                action.satisfied = true;
                self.pending_taps.push_back(PendingTap { doc: action.doc, menu: action.menu, image: image.clone() });
                satisfied_any = true;
                satisfied_one = true;
                break;
            }
            if satisfied_one && self.read_in_flight != Some(generation) {
                for action in self.actions.iter_mut() {
                    if action.generation != generation || action.satisfied || action.need == CompletionNeed::Event {
                        continue;
                    }
                    action.satisfied = true;
                    self.pending_taps.push_back(PendingTap { doc: action.doc, menu: action.menu, image: image.clone() });
                    satisfied_any = true;
                }
            }
        }
        if satisfied_any {
            self.generation_pasted = true;
        }
    }

    /// Claim a browser read for one paste action. A keydown press the
    /// shell counted makes the claim the keydown's (its DOM event is
    /// expected and queued for matching); otherwise it is a menu claim.
    /// While a read or decode runs for a real document, every further
    /// deliberate action (keydown or menu) queues behind it and pastes
    /// once when a completion triggers it: distinct actions each insert
    /// once, overlapping or not. A document-less flight is an internal
    /// clipboard-size probe (the File > New preset), not a paste action:
    /// a keydown supersedes it, while menu-shaped claims (the dialog's
    /// own repeated sizing reads) coalesce into it so it reads once.
    #[cfg(any(target_arch = "wasm32", test))]
    fn claim_read(&mut self) -> Claim {
        let from_keydown = self.keydowns_pending > 0;
        if from_keydown {
            self.keydowns_pending -= 1;
        }
        if from_keydown && self.menu_read_pending() {
            self.retire_menu_read();
            let generation = self.generation;
            self.actions.push_back(PendingAction { generation, doc: self.active_doc, menu: false, need: CompletionNeed::Event, satisfied: false });
            self.awaiting_events.push_back(generation);
            return Claim::Queued(generation);
        }
        let probe = self.probe_flight();
        if self.any_in_flight() && !probe {
            let generation = self.generation;
            // The running DOM decode already owns this key's action and event.
            if from_keydown && self.decode_in_flight == Some(generation) && std::mem::take(&mut self.capture_unclaimed) {
                return Claim::Queued(generation);
            }
            let need = if from_keydown {
                CompletionNeed::Event
            } else if self.read_in_flight == Some(generation) {
                CompletionNeed::Read
            } else {
                CompletionNeed::Either
            };
            self.actions.push_back(PendingAction { generation, doc: self.active_doc, menu: !from_keydown, need, satisfied: false });
            if from_keydown {
                self.awaiting_events.push_back(generation);
            }
            return Claim::Queued(generation);
        }
        if probe && !from_keydown {
            return Claim::Blocked;
        }
        let generation = self.begin_generation();
        self.actions.push_back(PendingAction { generation, doc: self.active_doc, menu: !from_keydown, need: CompletionNeed::Either, satisfied: false });
        self.read_in_flight = Some(generation);
        // File > New also uses the service, but a document-less sizing probe
        // is not a menu paste and must not take over a later keyboard gesture.
        self.read_started_from_menu = !from_keydown && self.active_doc.is_some();
        if from_keydown {
            self.awaiting_events.push_back(generation);
        }
        Claim::Started(generation)
    }

    /// A `clipboard.read()` finished without a readable image representation.
    #[cfg(any(target_arch = "wasm32", test))]
    fn complete_read_without_image(&mut self, generation: u64, text: Option<String>, feedback: NoImage) {
        if self.read_in_flight == Some(generation) {
            self.read_in_flight = None;
        }
        // The paste-event decode for this generation is still pending and
        // may yet produce the image: stay silent rather than report the
        // read's empty result over it.
        if self.decode_in_flight == Some(generation) {
            return;
        }
        if generation != self.generation || self.generation_pasted {
            return;
        }
        self.text = text.filter(|t| !t.is_empty());
        // This result reports once; a subsequent paste reads live again.
        self.status = Some((feedback.message().to_owned(), false));
    }

    /// A read (`from_read`) or decode failed: keep the internal copy usable
    /// by reporting the failure instead of an empty clipboard. A failure
    /// whose sibling completion for the same generation is still pending
    /// stays silent: that completion may yet succeed.
    fn complete_failure(&mut self, generation: u64, from_read: bool, message: String) {
        if from_read {
            if self.read_in_flight == Some(generation) {
                self.read_in_flight = None;
            }
            if self.decode_in_flight == Some(generation) {
                return;
            }
        } else {
            if self.decode_in_flight == Some(generation) {
                self.decode_in_flight = None;
            }
            if self.read_in_flight == Some(generation) {
                return;
            }
        }
        if generation != self.generation || self.generation_pasted {
            return;
        }
        if !from_read && self.capture_unclaimed {
            self.capture_error = Some(message.clone());
        }
        self.status = Some((message, true));
    }
}

fn lock(state: &SharedClipboard) -> std::sync::MutexGuard<'_, ClipboardState> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the synchronous clipboard service answers from the shared state.
#[derive(Debug, PartialEq)]
enum Get {
    /// Serve this image.
    Image(ClipboardImage),
    /// Browser feedback from this paste event, not the entire clipboard.
    NoImage(String),
    /// A browser read must start (paste with nothing captured yet).
    Read,
    /// A read is already under way for this paste action.
    InFlight,
}

/// Decide a paste read from the state. DOM feedback is consumed once.
fn decide(state: &mut ClipboardState) -> Get {
    // Armed by injected taps: serve the oldest armed image in this
    // document. An arming from another context (a clipboard-size probe
    // completing on the home screen) is dropped, and the paste that
    // brought us reads the clipboard live instead.
    while let Some(front) = state.serve_queue.front() {
        if front.doc == state.active_doc
            && let Some(tap) = state.serve_queue.pop_front()
        {
            return Get::Image(tap.image);
        }
        state.serve_queue.pop_front();
    }
    if state.any_in_flight() {
        return Get::InFlight;
    }
    if let Some(feedback) = state.capture_feedback.take() {
        state.keydowns_pending = state.keydowns_pending.saturating_sub(1);
        return Get::NoImage(feedback);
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
        Get::NoImage(feedback) => Err(feedback),
        Get::Read => {
            start_read();
            Err(if lock(state).any_in_flight() { READING_MESSAGE } else { NOT_READY_MESSAGE }.to_owned())
        }
        Get::InFlight => {
            // Register this paste action with the running read (a keydown
            // queues behind it; a menu action coalesces), then report.
            start_read();
            Err(READING_MESSAGE.to_string())
        }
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

/// Count Ctrl+V/Cmd+V presses in this frame's raw input, so the next
/// claim is attributed to the keydown (whose DOM paste event must still be
/// matched) rather than to a menu paste.
#[cfg(test)]
pub(crate) fn note_keydowns(state: &SharedClipboard, count: u64) {
    if count > 0 {
        lock(state).keydowns_pending += count;
    }
}

/// Stamp the document active at this frame boundary. Claims and captures
/// take their originating document from here; the shell re-checks it when
/// a completion's tap is drained.
pub(crate) fn set_active_doc(state: &SharedClipboard, doc: Option<DocId>) {
    let mut state = lock(state);
    if state.active_doc != doc {
        if state.active_doc.is_some() && state.menu_read_pending() {
            state.retire_menu_read();
        }
        state.capture_feedback = None;
        state.active_doc = doc;
    }
}

/// Withdraw this frame's egui paste keys while a captured image is being
/// decoded, and inject one Paste tap for each decoded image still owed a
/// paste. The keydown preceding a DOM paste reaches egui first and would
/// otherwise run the paste command against whatever the internal clipboard
/// holds; the injected tap runs it once the capture is ready. A text paste
/// into a focused field keeps egui's own `Paste` event untouched.
///
/// A pending tap is dropped when the document has switched or closed since
/// its gesture began, or when focus has moved into a text field: the
/// gesture's context is gone, and the next deliberate paste reads fresh.
#[cfg(test)]
fn drain_paste_events(state: &SharedClipboard, events: &mut Vec<egui::Event>, typing: bool, current_doc: Option<DocId>) {
    drain_frame(state, events, typing, current_doc, false);
}

fn drain_frame(state: &SharedClipboard, events: &mut Vec<egui::Event>, typing: bool, current_doc: Option<DocId>, pending: bool) {
    let (suppress, injected) = {
        let mut state = lock(state);
        let mut taps = 0;
        let suppress = state.suppress_paste;
        if let Some(error) = state.capture_error.take() {
            state.capture_unclaimed = false;
            if !typing && pending {
                // The command already fired. Serve its terminal failure
                // once instead of allowing it to start another browser read.
                state.capture_feedback = Some(error);
            }
        }
        if typing {
            // Focus is in a text field: image taps never inject there.
            state.pending_taps.clear();
            state.capture_feedback = None;
        } else {
            // One tap per owed action whose document is still active;
            // taps from switched-away or closed documents drop here. Each
            // surviving tap arms its own image for its injected paste.
            while let Some(tap) = state.pending_taps.pop_front() {
                if tap.doc == current_doc {
                    state.serve_queue.push_back(tap);
                    taps += 1;
                }
            }
            if taps > 0 {
                // An injected tap accounts for counted keydowns no claim
                // consumed (the capture-first path); saturating because
                // claim-first paths already consumed theirs.
                state.keydowns_pending = state.keydowns_pending.saturating_sub(taps);
            }
        }
        // Keep suppression through empty frames while decoding, but no
        // longer than the physical press (release_owed handles its mate).
        let pressed = events.iter().any(|e| matches!(e, egui::Event::Key { key: egui::Key::V, pressed: true, modifiers, .. } if modifiers.command));
        if !typing && suppress && taps == 0 && pressed {
            // No command can claim these presses. Retire their attribution
            // even if the DOM decode will fail without ever producing a tap.
            let withheld = events
                .iter()
                .filter(|e| matches!(e, egui::Event::Key { key: egui::Key::V, pressed: true, repeat: false, modifiers, .. } if modifiers.command))
                .count() as u64;
            state.keydowns_pending = state.keydowns_pending.saturating_sub(withheld);
        }
        if typing || pressed || taps > 0 || !state.capture_unclaimed || state.decode_in_flight.is_none() {
            state.suppress_paste = false;
        }
        if taps > 0 && state.decode_in_flight.is_none() {
            // A fired keyboard command will consume the first armed image.
            // Never inject its duplicate or absorb an unrelated menu read.
            if pending && state.capture_unclaimed {
                taps -= 1;
            }
            state.capture_unclaimed = false;
        }
        (suppress, taps)
    };
    // A press withheld in an earlier frame takes its release with it, and a
    // new unwithheld V press ends the wait: that gesture's release is its own.
    let mut release_owed = lock(state).release_owed;
    if release_owed {
        events.retain(|e| match e {
            egui::Event::Key { key: egui::Key::V, pressed: false, .. } if release_owed => {
                release_owed = false;
                false
            }
            egui::Event::Key { key: egui::Key::V, pressed: true, .. } => {
                release_owed = false;
                true
            }
            _ => true,
        });
    }
    if suppress {
        events.retain(|e| match e {
            egui::Event::Key { key: egui::Key::V, pressed, modifiers, .. } if modifiers.command => {
                // A withheld press owes the release that follows it, unless
                // that release is withheld in this pass too.
                release_owed = *pressed;
                false
            }
            egui::Event::PasteImage(_) => false,
            egui::Event::Paste(_) => typing,
            _ => true,
        });
    }
    lock(state).release_owed = release_owed;
    for _ in 0..injected {
        let press = egui::Event::Key { key: egui::Key::V, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::COMMAND };
        let release = egui::Event::Key { key: egui::Key::V, physical_key: None, pressed: false, repeat: false, modifiers: egui::Modifiers::COMMAND };
        events.insert(0, release);
        events.insert(0, press);
    }
}

/// The bridge's whole per-frame step, run by the shell's raw-input hook before
/// the app's own hook. `owned` is whether the web build's processing notice
/// owns input this frame (`PhotocraftApp::owns_input`).
pub(crate) fn pre_input(state: &SharedClipboard, pending: bool, owned: bool, typing: bool, current_doc: Option<DocId>, events: &mut Vec<egui::Event>) {
    set_active_doc(state, current_doc);
    if owned {
        // The app drops this frame's events after this hook; the gestures
        // under the notice go with them, completed or not. A command-V press
        // dropped here never reaches the app, so its release owes the same
        // withholding as a press the bridge withheld itself: pair this
        // frame's presses and releases against any debt already owed, and
        // carry what survives the discard. A tap that starts and ends under
        // the notice owes nothing.
        let mut state = lock(state);
        let mut release_owed = state.release_owed;
        for event in events.iter() {
            match event {
                egui::Event::Key { key: egui::Key::V, pressed: true, modifiers, .. } if modifiers.command => release_owed = true,
                egui::Event::Key { key: egui::Key::V, pressed: false, .. } => release_owed = false,
                _ => {}
            }
        }
        state.discard_gestures();
        state.release_owed = release_owed;
        return;
    }
    // Paste keydowns count only outside text fields: a field paste is
    // served by `clipboard_get_text` and never claims a read, so counting it
    // would misattribute the next menu claim to a keydown whose DOM event
    // will never arrive.
    let keydowns = if typing {
        0
    } else {
        events.iter().filter(|e| matches!(e, egui::Event::Key { key: egui::Key::V, pressed: true, repeat: false, modifiers, .. } if modifiers.command)).count()
            as u64
    };
    let pending_keyboard = {
        let mut state = lock(state);
        let pending_keyboard = pending && state.keydowns_pending > 0;
        state.keydowns_pending += keydowns;
        if keydowns > 0 && state.menu_read_pending() {
            // The physical fallback key can reach this hook before the DOM
            // capture. Retire the read now, and keep the key from running
            // against the internal clipboard before the browser replies.
            state.retire_menu_read();
            state.fallback_waiting = true;
            state.suppress_paste = true;
        }
        pending_keyboard
    };
    drain_frame(state, events, typing, current_doc, pending_keyboard);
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

#[cfg(any(target_arch = "wasm32", test))]
fn is_image_type(mime: &str) -> bool {
    mime.get(..6).is_some_and(|prefix| prefix.eq_ignore_ascii_case("image/"))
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
        .map_err(|_| "Couldn't read the image on the clipboard: decoding failed".to_owned())?;
    let doc = &imported.document;
    let bounds = doc.bounds();
    let (w, h) = (bounds.width(), bounds.height());
    if w == 0 || h == 0 {
        return Err("Couldn't read the image on the clipboard: the image has no size".to_string());
    }
    for layer in &doc.layers {
        if let photocraft_doc::LayerContent::Raster(surface) = &layer.content {
            let pixels =
                (w as usize).checked_mul(h as usize).ok_or_else(|| "Couldn't read the image on the clipboard: image dimensions overflow".to_string())?;
            let mut px = vec![[0u8; 4]; pixels];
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

/// Classify the browser's error category without echoing exception details.
#[cfg(any(target_arch = "wasm32", test))]
fn read_failure_message(name: Option<&str>) -> &'static str {
    match name {
        Some("NotAllowedError") => DENIED_MESSAGE,
        Some("SecurityError") => UNAVAILABLE_MESSAGE,
        _ => NoImage::Unknown.message(),
    }
}

#[cfg(target_arch = "wasm32")]
fn read_failure(error: &wasm_bindgen::JsValue) -> String {
    use wasm_bindgen::JsCast as _;
    let name = error.dyn_ref::<web_sys::DomException>().map(web_sys::DomException::name);
    read_failure_message(name.as_deref()).to_owned()
}

#[cfg(target_arch = "wasm32")]
enum BrowserRead {
    Image(ClipboardImage, Option<String>),
    NoImage(NoImage, Option<String>),
}

/// Read the first supported image the browser exposes, along with any text.
#[cfg(target_arch = "wasm32")]
async fn read_system_clipboard() -> Result<BrowserRead, String> {
    use wasm_bindgen::JsCast as _;
    use wasm_bindgen_futures::JsFuture;
    let window = web_sys::window().ok_or_else(|| UNAVAILABLE_MESSAGE.to_owned())?;
    if !window.is_secure_context() {
        return Err(UNAVAILABLE_MESSAGE.to_owned());
    }
    let clipboard = window.navigator().clipboard();
    if clipboard.is_null() || clipboard.is_undefined() {
        return Err(UNAVAILABLE_MESSAGE.to_owned());
    }
    // Keep the browser's normal receiver and gesture gate. Reflective invocation
    // also handles a synchronous exception separately from a missing method.
    let read = js_sys::Reflect::get(clipboard.as_ref(), &wasm_bindgen::JsValue::from_str("read"))
        .map_err(|e| read_failure(&e))?
        .dyn_into::<js_sys::Function>()
        .map_err(|_| UNAVAILABLE_MESSAGE.to_owned())?;
    let unknown = || NoImage::Unknown.message().to_owned();
    let result = read.call0(clipboard.as_ref()).map_err(|e| read_failure(&e))?.dyn_into::<js_sys::Promise>().map_err(|_| unknown())?;
    let items = JsFuture::from(result).await.map_err(|e| read_failure(&e))?;
    let items: js_sys::Array = items.dyn_into().map_err(|_| unknown())?;
    let mut text: Option<String> = None;
    let mut exposed_types = Vec::new();
    for item_value in items.iter() {
        let Ok(item) = item_value.dyn_into::<web_sys::ClipboardItem>() else { continue };
        let types: js_sys::Array = item.types();
        let mut image_mime: Option<String> = None;
        for ty in types.iter() {
            let Some(ty) = ty.as_string() else { continue };
            if ty == "text/plain" && text.is_none() {
                let blob = JsFuture::from(item.get_type(&ty)).await.map_err(|e| read_failure(&e))?;
                let blob: web_sys::Blob = blob.dyn_into().map_err(|_| unknown())?;
                let body = JsFuture::from(blob.text()).await.map_err(|e| read_failure(&e))?;
                text = body.as_string().filter(|t| !t.is_empty());
            } else if mime_extension(&ty).is_some() && image_mime.is_none() {
                image_mime = Some(ty.clone());
            }
            exposed_types.push(ty);
        }
        if let Some(mime) = image_mime {
            let blob = JsFuture::from(item.get_type(&mime)).await.map_err(|e| read_failure(&e))?;
            let blob: web_sys::Blob = blob.dyn_into().map_err(|_| unknown())?;
            let body = JsFuture::from(blob.array_buffer()).await.map_err(|e| read_failure(&e))?;
            let bytes = js_sys::Uint8Array::new(&body).to_vec();
            let image = decode_clipboard_image(&mime, &bytes)?;
            return Ok(BrowserRead::Image(image, text));
        }
    }
    Ok(BrowserRead::NoImage(NoImage::from_types(exposed_types.iter().map(String::as_str)), text))
}

/// Start one `clipboard.read()` for a menu paste that had nothing captured,
/// and paste once when it completes. A no-op while a read is under way.
#[cfg(target_arch = "wasm32")]
pub(crate) fn spawn_read(state: SharedClipboard, ctx: egui::Context) {
    let generation = {
        let mut state = lock(&state);
        match state.claim_read() {
            Claim::Started(generation) => generation,
            // Queued behind a running read, or coalesced into it: the
            // running completion pastes for this action as claimed.
            Claim::Queued(_) | Claim::Blocked => return,
        }
    };
    wasm_bindgen_futures::spawn_local(async move {
        let outcome = read_system_clipboard().await;
        {
            let mut state = lock(&state);
            match outcome {
                Ok(BrowserRead::Image(image, text)) => state.complete_image(generation, true, image, text),
                Ok(BrowserRead::NoImage(feedback, text)) => state.complete_read_without_image(generation, text, feedback),
                Err(message) => state.complete_failure(generation, true, message),
            }
        }
        ctx.request_repaint();
    });
}

/// Image file or safe no-image feedback from a DOM paste's visible data.
#[cfg(target_arch = "wasm32")]
fn pasted_image(data: Option<&web_sys::DataTransfer>) -> Result<(String, web_sys::Blob), NoImage> {
    use wasm_bindgen::JsCast as _;
    let data = data.ok_or(NoImage::Unknown)?;
    let mut types: Vec<_> = data.types().iter().filter_map(|ty| ty.as_string()).collect();
    let items = data.items();
    for i in 0..items.length() {
        let Some(item) = items.get(i) else { continue };
        let mime = item.type_();
        if item.kind() == "file"
            && mime_extension(&mime).is_some()
            && let Ok(Some(file)) = item.get_as_file()
        {
            return Ok((mime, file.unchecked_into::<web_sys::Blob>()));
        }
        types.push(mime);
    }
    Err(NoImage::from_types(types.iter().map(String::as_str)))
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
        let data = event.clipboard_data();
        let text = data.as_ref().and_then(|data| data.get_data("text/plain").ok()).filter(|t: &String| !t.is_empty());
        let (mime, blob) = match pasted_image(data.as_ref()) {
            Ok(image) => image,
            Err(feedback) => {
                lock(&state).capture_paste(None, text, feedback);
                return;
            }
        };
        let generation = lock(&state).capture_paste(Some(&mime), text.clone(), NoImage::Unknown);
        // The capture is tentative until the next raw-input hook: an owned
        // hook discards it stale there (see `on_paste_event`).
        let Some(generation) = generation else { return };
        let state = state.clone();
        let ctx = ctx.clone();
        wasm_bindgen_futures::spawn_local(async move {
            use wasm_bindgen_futures::JsFuture;
            let outcome = JsFuture::from(blob.array_buffer()).await.map_err(|e| read_failure(&e)).and_then(|body| {
                let bytes = js_sys::Uint8Array::new(&body).to_vec();
                decode_clipboard_image(&mime, &bytes)
            });
            {
                let mut state = lock(&state);
                match outcome {
                    Ok(image) => state.complete_image(generation, false, image, text),
                    Err(message) => state.complete_failure(generation, false, message),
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
pub(crate) fn spawn_write_image(state: SharedClipboard, png: Vec<u8>) {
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
        if outcome.is_err() {
            log::warn!("web clipboard write refused");
            // The copy reported success optimistically (the service is
            // synchronous, the write is not): surface the refusal in the
            // status line instead of leaving it log-only.
            lock(&state).status = Some((COPY_FAILED_MESSAGE.to_string(), true));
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

    /// Claim a paste read and return its generation (started or queued).
    fn claim_gen(state: &SharedClipboard) -> u64 {
        match lock(state).claim_read() {
            Claim::Started(generation) | Claim::Queued(generation) => generation,
            Claim::Blocked => panic!("claim must not be blocked here"),
        }
    }

    /// One counted Ctrl+V press, claimed as that keydown's read.
    fn claim_keydown(state: &SharedClipboard) -> u64 {
        note_keydowns(state, 1);
        claim_gen(state)
    }

    /// One shell frame as `WebShell::raw_input_hook` runs it: the bridge's
    /// step, then the app's own hook, which drops every event while the
    /// processing notice owns input. Returns the events the app would see.
    fn shell_frame(state: &SharedClipboard, owned: bool, events: Vec<egui::Event>) -> Vec<egui::Event> {
        let mut events = events;
        pre_input(state, false, owned, false, None, &mut events);
        if owned {
            events.clear();
        }
        events
    }

    fn red() -> ClipboardImage {
        (1, 1, vec![255, 0, 0, 255])
    }

    fn blue() -> ClipboardImage {
        (2, 2, [0, 0, 255, 255].repeat(4))
    }

    /// Nothing a gesture left behind can serve, tap, attribute or report.
    fn assert_nothing_owed(state: &SharedClipboard) {
        let s = lock(state);
        assert!(s.pending_taps.is_empty(), "no tap is owed");
        assert!(s.serve_queue.is_empty(), "no image is armed");
        assert!(s.actions.is_empty(), "no paste action is pending");
        assert!(s.awaiting_events.is_empty(), "no keydown awaits an event");
        assert_eq!(s.keydowns_pending, 0, "no keydown is waiting to be attributed");
        assert!(!s.suppress_paste, "no paste key is being withheld");
        assert!(s.status.is_none(), "no message is queued");
    }

    /// Frames through the shell's bridge and the app's clipboard-key mapping
    /// (`shortcuts::clipboard_keys`, which the app's raw-input hook runs next):
    /// the events the app's shortcuts would see.
    fn through_app_keys(state: &SharedClipboard, ctx: &egui::Context, events: Vec<egui::Event>) -> Vec<egui::Event> {
        let mut raw = egui::RawInput { events, ..Default::default() };
        pre_input(state, false, false, false, None, &mut raw.events);
        photocraft_ui_egui::shortcuts::clipboard_keys(ctx, false, &mut raw, &mut || None);
        raw.events
    }

    fn command_v_presses(events: &[egui::Event]) -> usize {
        events.iter().filter(|e| matches!(e, egui::Event::Key { key: egui::Key::V, pressed: true, modifiers, .. } if modifiers.command)).count()
    }

    #[test]
    fn release_of_a_withheld_paste_key_does_not_paste_again() {
        // The capture beats the keydown's frame, so the bridge withholds the V
        // press and injects its own tap once the image is decoded. The key's
        // release comes later (a person holds Ctrl+V for ~100 ms) while Ctrl is
        // still down: the app maps a V release without a seen press to a paste,
        // which would insert the image a second time from one gesture.
        let state = ClipboardState::new_shared();
        let ctx = egui::Context::default();
        let generation = lock(&state).on_paste_event(Some("image/png"), None).expect("capture");
        let frame_one = through_app_keys(&state, &ctx, vec![command_v(true)]);
        assert_eq!(command_v_presses(&frame_one), 0, "the withheld press runs nothing");
        lock(&state).complete_image(generation, false, red(), None);
        let frame_two = through_app_keys(&state, &ctx, Vec::new());
        assert_eq!(command_v_presses(&frame_two), 1, "the tap pastes once");
        let frame_three = through_app_keys(&state, &ctx, vec![command_v(false)]);
        assert_eq!(command_v_presses(&frame_three), 0, "the release of the withheld press pastes nothing");
        assert!(!frame_three.iter().any(|e| matches!(e, egui::Event::Key { key: egui::Key::V, .. })), "the release is withheld with its press");
    }

    #[test]
    fn release_with_ctrl_already_lifted_is_paired_too() {
        let state = ClipboardState::new_shared();
        let ctx = egui::Context::default();
        let generation = lock(&state).on_paste_event(Some("image/png"), None).expect("capture");
        through_app_keys(&state, &ctx, vec![command_v(true)]);
        lock(&state).complete_image(generation, false, red(), None);
        assert_eq!(command_v_presses(&through_app_keys(&state, &ctx, Vec::new())), 1);
        let late = egui::Event::Key { key: egui::Key::V, physical_key: None, pressed: false, repeat: false, modifiers: egui::Modifiers::NONE };
        assert_eq!(command_v_presses(&through_app_keys(&state, &ctx, vec![late])), 0);
        // The pairing is spent: the next gesture's release is its own.
        let next = lock(&state).on_paste_event(Some("image/png"), None).expect("next capture");
        let again = through_app_keys(&state, &ctx, vec![command_v(true)]);
        assert_eq!(command_v_presses(&again), 0);
        lock(&state).complete_image(next, false, red(), None);
        assert_eq!(command_v_presses(&through_app_keys(&state, &ctx, Vec::new())), 1);
        assert_eq!(command_v_presses(&through_app_keys(&state, &ctx, vec![command_v(false)])), 0);
    }

    #[test]
    fn a_plain_v_release_after_a_paste_is_not_swallowed_twice() {
        // The Move tool's V key: its press and release are the app's own.
        let state = ClipboardState::new_shared();
        let ctx = egui::Context::default();
        let generation = lock(&state).on_paste_event(Some("image/png"), None).expect("capture");
        through_app_keys(&state, &ctx, vec![command_v(true), command_v(false)]);
        lock(&state).complete_image(generation, false, red(), None);
        through_app_keys(&state, &ctx, Vec::new());
        let plain = |pressed| egui::Event::Key { key: egui::Key::V, physical_key: None, pressed, repeat: false, modifiers: egui::Modifiers::NONE };
        let seen = through_app_keys(&state, &ctx, vec![plain(true), plain(false)]);
        assert_eq!(seen.iter().filter(|e| matches!(e, egui::Event::Key { key: egui::Key::V, .. })).count(), 2, "plain V press and release both reach the app");
    }

    #[test]
    fn release_of_a_press_discarded_under_the_notice_pastes_nothing_after_it() {
        // The press lands in a frame the notice owns, so the app drops it
        // unseen. The release comes after readiness, Ctrl still down: the
        // app maps a V release with no press behind it to a paste, so the
        // discarded gesture would paste once on a ready canvas.
        let state = ClipboardState::new_shared();
        let ctx = egui::Context::default();
        let mut events = vec![command_v(true)];
        pre_input(&state, false, true, false, None, &mut events);
        events.clear();
        let frame = through_app_keys(&state, &ctx, vec![command_v(false)]);
        assert_eq!(command_v_presses(&frame), 0, "the release of a discarded press pastes nothing");
        assert!(!frame.iter().any(|e| matches!(e, egui::Event::Key { key: egui::Key::V, .. })), "the release is withheld with its press");
        // The debt is spent: the next legitimate gesture still pastes once.
        let generation = lock(&state).on_paste_event(Some("image/png"), None).expect("capture");
        assert_eq!(command_v_presses(&through_app_keys(&state, &ctx, vec![command_v(true)])), 0);
        lock(&state).complete_image(generation, false, blue(), None);
        assert_eq!(command_v_presses(&through_app_keys(&state, &ctx, Vec::new())), 1, "the next paste inserts once");
        assert_eq!(command_v_presses(&through_app_keys(&state, &ctx, vec![command_v(false)])), 0);
    }

    #[test]
    fn withheld_release_survives_a_notice_that_starts_before_it_lands() {
        // The capture withholds the press in a ready frame (its release is
        // owed), then the notice starts before the release arrives. The
        // release lands after readiness and must not paste; the pre-notice
        // capture completes stale.
        let state = ClipboardState::new_shared();
        let ctx = egui::Context::default();
        let generation = lock(&state).on_paste_event(Some("image/png"), None).expect("capture");
        assert_eq!(command_v_presses(&through_app_keys(&state, &ctx, vec![command_v(true)])), 0, "the press is withheld");
        let mut events = Vec::new();
        pre_input(&state, false, true, false, None, &mut events);
        let frame = through_app_keys(&state, &ctx, vec![command_v(false)]);
        assert_eq!(command_v_presses(&frame), 0, "the owed release pastes nothing after the notice");
        assert!(!frame.iter().any(|e| matches!(e, egui::Event::Key { key: egui::Key::V, .. })), "the release is withheld with its press");
        lock(&state).complete_image(generation, false, red(), None);
        assert_eq!(command_v_presses(&through_app_keys(&state, &ctx, Vec::new())), 0, "the pre-notice capture is stale");
    }

    #[test]
    fn a_tap_discarded_under_the_notice_owes_no_release_withholding() {
        // Press and release both land under the notice and drop together:
        // nothing is owed, so the next legitimate gesture pastes once and
        // its release is its own.
        let state = ClipboardState::new_shared();
        let ctx = egui::Context::default();
        let mut events = vec![command_v(true), command_v(false)];
        pre_input(&state, false, true, false, None, &mut events);
        events.clear();
        assert_eq!(command_v_presses(&through_app_keys(&state, &ctx, Vec::new())), 0, "a ready frame runs first");
        let generation = lock(&state).on_paste_event(Some("image/png"), None).expect("capture");
        assert_eq!(command_v_presses(&through_app_keys(&state, &ctx, vec![command_v(true)])), 0);
        lock(&state).complete_image(generation, false, blue(), None);
        assert_eq!(command_v_presses(&through_app_keys(&state, &ctx, Vec::new())), 1, "the legitimate paste inserts once");
        assert_eq!(command_v_presses(&through_app_keys(&state, &ctx, vec![command_v(false)])), 0);
        assert_eq!(get_image(&state, &|| {}), Ok(Some(blue())));
        assert!(!matches!(get_image(&state, &|| {}), Ok(Some(_))), "inserted exactly once");
    }

    #[test]
    fn first_dom_paste_after_the_notice_free_frame_paints_is_served() {
        // The notice-free frame has painted, so the window is ready, but no
        // raw-input hook has run since: the bridge's owned flag still names
        // the last (owned) frame. The first legitimate DOM paste arrives
        // in that window and must be served, exactly once.
        let state = ClipboardState::new_shared();
        let ctx = egui::Context::default();
        assert!(shell_frame(&state, true, Vec::new()).is_empty());
        let generation = lock(&state).on_paste_event(Some("image/png"), None).expect("the legitimate paste is kept");
        let frame_one = through_app_keys(&state, &ctx, vec![command_v(true)]);
        assert_eq!(command_v_presses(&frame_one), 0, "the capture owns the press");
        lock(&state).complete_image(generation, false, blue(), None);
        assert_eq!(command_v_presses(&through_app_keys(&state, &ctx, Vec::new())), 1, "the paste inserts once");
        assert_eq!(command_v_presses(&through_app_keys(&state, &ctx, vec![command_v(false)])), 0);
        assert_eq!(get_image(&state, &|| {}), Ok(Some(blue())));
        assert!(!matches!(get_image(&state, &|| {}), Ok(Some(_))), "inserted exactly once");
    }

    #[test]
    fn paste_completed_under_the_notice_never_serves_after_it() {
        // The gesture's DOM event and decode finish while the notice owns
        // input: its injected tap is dropped with the frame's events, so
        // the armed image must not outlive the notice and serve the next
        // paste.
        let state = ClipboardState::new_shared();
        let stale = lock(&state).on_paste_event(Some("image/png"), None).expect("capture");
        lock(&state).complete_image(stale, false, red(), None);
        assert!(shell_frame(&state, true, vec![command_v(true), command_v(false)]).is_empty());
        assert!(shell_frame(&state, false, Vec::new()).is_empty(), "no tap injected after the notice");
        assert_nothing_owed(&state);
        assert_eq!(get_image(&state, &|| {}), Err(NOT_READY_MESSAGE.to_string()), "the next paste reads the clipboard live");
    }

    #[test]
    fn paste_event_arriving_under_the_notice_is_ignored() {
        // The listener sees the DOM event while the notice is up, between
        // frames. The capture is tentative: the next owned hook discards it
        // whole, so its completion serves nothing and its text is not kept.
        let state = ClipboardState::new_shared();
        shell_frame(&state, true, Vec::new());
        let generation = lock(&state).on_paste_event(Some("image/png"), Some("ignored".into())).expect("tentative capture");
        lock(&state).on_paste_event(None, Some("ignored text".into()));
        shell_frame(&state, true, Vec::new());
        lock(&state).complete_image(generation, false, red(), Some("ignored".into()));
        assert_eq!(get_text(&state), Ok(None), "no stale text payload");
        assert!(shell_frame(&state, false, Vec::new()).is_empty());
        assert_nothing_owed(&state);
        assert_eq!(get_image(&state, &|| {}), Err(NOT_READY_MESSAGE.to_string()));
    }

    #[test]
    fn decode_started_before_the_flag_and_finishing_after_the_notice_is_stale() {
        // The event beat the frame that discovers the notice, and its decode
        // outlives the notice: the completion belongs to a discarded gesture.
        let state = ClipboardState::new_shared();
        let generation = lock(&state).on_paste_event(Some("image/png"), None).expect("capture");
        shell_frame(&state, true, vec![command_v(true)]);
        shell_frame(&state, false, Vec::new());
        lock(&state).complete_image(generation, false, red(), Some("late".into()));
        assert!(shell_frame(&state, false, Vec::new()).is_empty(), "a late completion injects nothing");
        assert_nothing_owed(&state);
        assert_eq!(get_text(&state), Ok(None));
    }

    #[test]
    fn read_in_flight_across_the_notice_never_pastes_or_reports() {
        let state = ClipboardState::new_shared();
        let generation = claim_keydown(&state);
        shell_frame(&state, true, Vec::new());
        lock(&state).complete_image(generation, true, red(), None);
        shell_frame(&state, true, Vec::new());
        shell_frame(&state, false, Vec::new());
        assert_nothing_owed(&state);
        let failed = claim_gen(&state);
        shell_frame(&state, true, Vec::new());
        lock(&state).complete_failure(failed, true, DENIED_MESSAGE.to_string());
        lock(&state).complete_read_without_image(failed, None, NoImage::Unknown);
        shell_frame(&state, false, Vec::new());
        assert_nothing_owed(&state);
    }

    #[test]
    fn keydowns_under_the_notice_do_not_attribute_the_next_menu_paste() {
        let state = ClipboardState::new_shared();
        shell_frame(&state, true, vec![command_v(true), command_v(false)]);
        shell_frame(&state, false, Vec::new());
        assert_nothing_owed(&state);
        // A menu paste after the notice is a menu claim: it awaits no DOM
        // event, so its read alone satisfies it, once.
        let menu = claim_gen(&state);
        lock(&state).complete_image(menu, true, red(), None);
        let mut events = Vec::new();
        pre_input(&state, false, false, false, None, &mut events);
        assert_eq!(events.len(), 2, "one tap for the one menu paste");
        assert_eq!(get_image(&state, &|| {}), Ok(Some(red())));
        assert_eq!(get_image(&state, &|| {}), Err(NOT_READY_MESSAGE.to_string()), "served once");
    }

    #[test]
    fn first_paste_after_settling_inserts_once_with_current_contents() {
        // A paste under the notice captured the old clipboard; the user then
        // copies something else and pastes once the window is ready.
        let state = ClipboardState::new_shared();
        let stale = lock(&state).on_paste_event(Some("image/png"), None).expect("capture");
        lock(&state).complete_image(stale, false, red(), None);
        shell_frame(&state, true, vec![command_v(true)]);
        shell_frame(&state, true, Vec::new());

        let events = shell_frame(&state, false, vec![command_v(true)]);
        assert_eq!(events.len(), 1, "the keydown reaches the app");
        let generation = claim_keydown_already_counted(&state);
        let event = lock(&state).on_paste_event(Some("image/png"), None).expect("the gesture's event");
        assert_eq!(event, generation);
        lock(&state).complete_image(generation, false, blue(), None);
        let mut events = Vec::new();
        pre_input(&state, false, false, false, None, &mut events);
        assert_eq!(events.len(), 2, "exactly one tap");
        assert_eq!(get_image(&state, &|| {}), Ok(Some(blue())), "the current clipboard, not the discarded one");
        assert!(!matches!(get_image(&state, &|| {}), Ok(Some(_))), "inserted exactly once");
    }

    /// The claim a counted keydown makes when the app's paste command runs.
    fn claim_keydown_already_counted(state: &SharedClipboard) -> u64 {
        claim_gen(state)
    }

    #[test]
    fn app_paste_during_and_after_the_notice_inserts_exactly_once() {
        let state = ClipboardState::new_shared();
        let mut app = app_with_clipboard(state.clone());
        app.run("file.new", serde_json::json!({ "width": 32, "height": 24 })).expect("new document");
        let before = layers(&app);
        let ctx = app.ctx().clone();
        let doc = app.session.active().map(|st| st.doc.id);
        let stale = lock(&state).on_paste_event(Some("image/png"), None).expect("capture");
        lock(&state).complete_image(stale, false, red(), None);
        let mut events = vec![command_v(true)];
        pre_input(&state, false, true, false, doc, &mut events);
        events.clear();
        let mut events = Vec::new();
        pre_input(&state, false, false, false, doc, &mut events);
        assert!(events.is_empty(), "nothing is injected into the first ready frame");
        assert_eq!(layers(&app), before, "the notice-period gesture inserted nothing");
        // The first legitimate paste: the app's command reads the clipboard
        // (nothing armed), then its DOM event and decode complete.
        let _ = photocraft_ui_egui::menus::invoke(&mut app, &ctx, "edit.paste", serde_json::json!({}));
        assert_eq!(layers(&app), before, "nothing served from the discarded gesture");
        let generation = claim_gen(&state);
        lock(&state).complete_image(generation, true, decode_clipboard_image("image/png", PNG_2X2).expect("decode"), None);
        let mut events = Vec::new();
        pre_input(&state, false, false, false, doc, &mut events);
        assert_eq!(events.len(), 2, "one tap for the one paste");
        photocraft_ui_egui::menus::invoke(&mut app, &ctx, "edit.paste", serde_json::json!({})).expect("paste runs");
        assert_eq!(layers(&app), before + 1, "exactly one layer");
        let _ = photocraft_ui_egui::menus::invoke(&mut app, &ctx, "edit.paste", serde_json::json!({}));
        assert_eq!(layers(&app), before + 1, "the armed image served once");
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
        lock(&state).complete_image(generation, false, (1, 1, vec![9, 8, 7, 255]), None);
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
        drain_paste_events(&state, &mut events, false, None);
        assert_eq!(events.len(), 3, "one press, one release, then the frame's own event");
        assert_eq!(get_image(&state, &start).expect("the triggered tap serves the capture"), Some((1, 1, vec![9, 8, 7, 255])));
        assert_eq!(reads.load(Ordering::Relaxed), 1, "the triggered paste needs no browser read");
        let mut again = Vec::new();
        drain_paste_events(&state, &mut again, false, None);
        assert!(again.is_empty(), "a completed capture triggers exactly one paste");
        // A later text-only paste reports its representation once: the next
        // menu paste tries a real read instead.
        lock(&state).on_paste_event(None, Some("words".into()));
        assert_eq!(get_image(&state, &start), Err(NoImage::NonImage.message().to_owned()));
        assert_eq!(get_text(&state).expect("text reads"), Some("words".to_string()));
        assert_eq!(get_image(&state, &start), Err(NOT_READY_MESSAGE.to_string()));
        assert_eq!(reads.load(Ordering::Relaxed), 2, "menu paste starts a browser read");
    }

    #[test]
    fn suppression_strips_only_the_paste_keys_of_the_capture_frame() {
        let state = ClipboardState::new_shared();
        lock(&state).on_paste_event(Some("image/png"), Some("words".into()));
        let mut events = vec![command_v(true), egui::Event::Paste("words".into()), command_v(false), egui::Event::Text("x".into())];
        drain_paste_events(&state, &mut events, false, None);
        assert_eq!(events, [egui::Event::Text("x".into())], "canvas paste keys stand down for the capture");
        // In a text field the text of the same clipboard still arrives.
        lock(&state).on_paste_event(Some("image/png"), Some("words".into()));
        let mut events = vec![command_v(true), egui::Event::Paste("words".into()), command_v(false)];
        drain_paste_events(&state, &mut events, true, None);
        assert_eq!(events, [egui::Event::Paste("words".into())], "a focused field keeps its text paste");
    }

    #[test]
    fn one_gesture_pastes_once_even_when_its_reads_race() {
        // The keydown reaches the app before its paste event: a live read
        // starts for the gesture, then the capture joins it. Both
        // completions land, but only the first triggers a paste.
        let state = ClipboardState::new_shared();
        let read_gen = claim_keydown(&state);
        let capture_gen = lock(&state).on_paste_event(Some("image/png"), None).expect("capture joins the read");
        assert_eq!(capture_gen, read_gen, "the capture adopts the in-flight gesture");
        lock(&state).complete_image(read_gen, true, (1, 1, vec![1, 1, 1, 255]), None);
        lock(&state).complete_image(capture_gen, false, (1, 1, vec![2, 2, 2, 255]), None);
        {
            let state = lock(&state);
            assert_eq!(state.pending_taps.len(), 1, "the first completion triggers the gesture's one paste");
        }
        let mut events = Vec::new();
        drain_paste_events(&state, &mut events, false, None);
        assert_eq!(events.len(), 2, "one press, one release");
        assert_eq!(
            get_image(&state, &|| {}),
            Ok(Some((1, 1, vec![1, 1, 1, 255]))),
            "the tap serves the image from its satisfying (first) completion; the raced duplicate replaces nothing"
        );
        let mut again = Vec::new();
        drain_paste_events(&state, &mut again, false, None);
        assert!(again.is_empty(), "the raced completion does not paste a second time");
    }

    #[test]
    fn repeated_identical_keyboard_pastes_each_insert() {
        // F01: one keypress, two completions (Firefox: the live read lands
        // before its paste event) must insert once; the next deliberate
        // Ctrl+V of the identical image must insert again.
        let state = ClipboardState::new_shared();
        set_active_doc(&state, Some(DocId(1)));
        let image: ClipboardImage = (2, 1, vec![10, 20, 30, 255, 40, 50, 60, 255]);
        let first = claim_keydown(&state);
        lock(&state).complete_image(first, true, image.clone(), None);
        let mut events = Vec::new();
        drain_paste_events(&state, &mut events, false, Some(DocId(1)));
        assert_eq!(events.len(), 2, "the first Ctrl+V inserts once");
        assert_eq!(get_image(&state, &|| {}), Ok(Some(image.clone())));

        let late = lock(&state).on_paste_event(Some("image/png"), None).expect("the gesture's own paste event");
        lock(&state).complete_image(late, false, image.clone(), None);
        let mut events = Vec::new();
        drain_paste_events(&state, &mut events, false, Some(DocId(1)));
        assert!(events.is_empty(), "the same gesture's late event must not insert again");

        let second = claim_keydown(&state);
        lock(&state).complete_image(second, true, image.clone(), None);
        let mut events = Vec::new();
        drain_paste_events(&state, &mut events, false, Some(DocId(1)));
        assert_eq!(events.len(), 2, "a deliberate second Ctrl+V of the same image inserts again");
        assert_eq!(get_image(&state, &|| {}), Ok(Some(image)));
    }

    #[test]
    fn repeated_identical_menu_pastes_each_insert() {
        // F01: two Edit > Paste actions on identical contents insert twice.
        let state = ClipboardState::new_shared();
        let image: ClipboardImage = (1, 1, vec![7, 7, 7, 255]);
        for action in 1..=2 {
            let generation = claim_gen(&state);
            lock(&state).complete_image(generation, true, image.clone(), None);
            let mut events = Vec::new();
            drain_paste_events(&state, &mut events, false, None);
            assert_eq!(events.len(), 2, "menu paste {action} inserts");
            assert_eq!(get_image(&state, &|| {}), Ok(Some(image.clone())));
        }
    }

    #[test]
    fn text_capture_superseding_a_read_unblocks_the_next_paste() {
        // F02: a text-only capture supersedes an in-flight image read. The
        // stale completion must not leave later reads blocked forever.
        let state = ClipboardState::new_shared();
        let stale = claim_keydown(&state);
        lock(&state).on_paste_event(None, Some("words".into()));
        lock(&state).complete_image(stale, true, (1, 1, vec![1, 1, 1, 255]), None);
        let mut events = Vec::new();
        drain_paste_events(&state, &mut events, false, None);
        assert!(events.is_empty(), "a superseded read never pastes");

        let generation = claim_keydown(&state);
        lock(&state).complete_image(generation, true, (1, 1, vec![2, 2, 2, 255]), None);
        let mut events = Vec::new();
        drain_paste_events(&state, &mut events, false, None);
        assert_eq!(events.len(), 2, "the next valid image paste inserts");
        assert_eq!(get_image(&state, &|| {}), Ok(Some((1, 1, vec![2, 2, 2, 255]))));
    }

    #[test]
    fn second_keydown_queued_behind_a_running_read_inserts_twice() {
        // F01: two Ctrl+V actions before the first read lands are two
        // gestures; each completion path pastes once, never three times.
        let state = ClipboardState::new_shared();
        set_active_doc(&state, Some(DocId(1)));
        let image: ClipboardImage = (1, 1, vec![3, 3, 3, 255]);
        let first = claim_keydown(&state);
        let second = claim_keydown(&state);
        assert_eq!(first, second, "the second keydown queues behind the running read");

        lock(&state).complete_image(first, true, image.clone(), None);
        let mut events = Vec::new();
        drain_paste_events(&state, &mut events, false, Some(DocId(1)));
        assert_eq!(events.len(), 2, "the read completion pastes for the first keydown");
        assert_eq!(get_image(&state, &|| {}), Ok(Some(image.clone())));

        let event_one = lock(&state).on_paste_event(Some("image/png"), None).expect("first event joins");
        lock(&state).complete_image(event_one, false, image.clone(), None);
        let mut events = Vec::new();
        drain_paste_events(&state, &mut events, false, Some(DocId(1)));
        assert_eq!(events.len(), 2, "the first event pastes for the second keydown");
        assert_eq!(get_image(&state, &|| {}), Ok(Some(image.clone())));

        let event_two = lock(&state).on_paste_event(Some("image/png"), None).expect("second event joins");
        lock(&state).complete_image(event_two, false, image, None);
        let mut events = Vec::new();
        drain_paste_events(&state, &mut events, false, Some(DocId(1)));
        assert!(events.is_empty(), "no third insertion for two gestures");
    }

    #[test]
    fn keyboard_then_menu_paste_of_the_same_image_insert_twice() {
        // F01: a Ctrl+V followed by Edit > Paste on identical contents.
        let state = ClipboardState::new_shared();
        let image: ClipboardImage = (1, 1, vec![4, 4, 4, 255]);
        let keydown_gen = claim_keydown(&state);
        lock(&state).complete_image(keydown_gen, true, image.clone(), None);
        let mut events = Vec::new();
        drain_paste_events(&state, &mut events, false, None);
        assert_eq!(events.len(), 2, "the keyboard paste inserts");
        assert_eq!(get_image(&state, &|| {}), Ok(Some(image.clone())));

        let menu_gen = claim_gen(&state);
        assert_ne!(menu_gen, keydown_gen);
        lock(&state).complete_image(menu_gen, true, image.clone(), None);
        let mut events = Vec::new();
        drain_paste_events(&state, &mut events, false, None);
        assert_eq!(events.len(), 2, "the menu paste inserts again");
        assert_eq!(get_image(&state, &|| {}), Ok(Some(image)));
    }

    #[test]
    fn undo_then_immediate_repaste_inserts() {
        // F01: undoing a paste and immediately pasting the identical image
        // again must insert, not be treated as a duplicate of the undone one.
        let state = ClipboardState::new_shared();
        let mut app = app_with_clipboard(state.clone());
        app.run("file.new", serde_json::json!({ "width": 32, "height": 24 })).expect("new document");
        let before = layers(&app);
        let image = decode_clipboard_image("image/png", PNG_2X2).expect("decode");
        for attempt in 1..=2 {
            let generation = claim_keydown(&state);
            lock(&state).complete_image(generation, true, image.clone(), None);
            drain_paste_events(&state, &mut Vec::new(), false, None);
            let ctx = app.ctx().clone();
            photocraft_ui_egui::menus::invoke(&mut app, &ctx, "edit.paste", serde_json::json!({})).expect("paste runs");
            assert_eq!(layers(&app), before + 1, "paste attempt {attempt} inserts one layer");
            if attempt == 1 {
                app.run("edit.undo", serde_json::json!({})).expect("undo the paste");
                assert_eq!(layers(&app), before, "undo removes the pasted layer");
            }
        }
    }

    #[test]
    fn completion_for_another_document_never_pastes() {
        // F03: the document switched while the read was pending; the tap
        // must not land in the newly active document.
        let state = ClipboardState::new_shared();
        set_active_doc(&state, Some(DocId(1)));
        let generation = claim_keydown(&state);
        lock(&state).complete_image(generation, true, (1, 1, vec![5, 5, 5, 255]), None);
        let mut events = Vec::new();
        drain_paste_events(&state, &mut events, false, Some(DocId(2)));
        assert!(events.is_empty(), "no tap for the switched-to document");
        assert_eq!(get_image(&state, &|| {}), Err(NOT_READY_MESSAGE.to_string()), "the stale cache is not served");
        // Switching back does not resurrect the dropped gesture either.
        let mut events = Vec::new();
        drain_paste_events(&state, &mut events, false, Some(DocId(1)));
        assert!(events.is_empty());
    }

    #[test]
    fn completion_after_document_close_never_pastes() {
        // F03: the originating document closed while the read was pending.
        let state = ClipboardState::new_shared();
        set_active_doc(&state, Some(DocId(1)));
        let generation = lock(&state).on_paste_event(Some("image/png"), None).expect("capture");
        lock(&state).complete_image(generation, false, (1, 1, vec![6, 6, 6, 255]), None);
        let mut events = Vec::new();
        drain_paste_events(&state, &mut events, false, None);
        assert!(events.is_empty(), "no tap when the originating document is gone");
    }

    #[test]
    fn completion_landing_in_a_text_field_does_not_inject_an_image_paste() {
        // F03: focus moved into a text field while the read was pending.
        let state = ClipboardState::new_shared();
        set_active_doc(&state, Some(DocId(1)));
        let generation = lock(&state).on_paste_event(Some("image/png"), Some("words".into())).expect("capture");
        lock(&state).complete_image(generation, false, (1, 1, vec![7, 7, 7, 255]), Some("words".into()));
        let mut events = Vec::new();
        drain_paste_events(&state, &mut events, true, Some(DocId(1)));
        assert!(events.is_empty(), "no image tap injected into the text field");
        assert_eq!(get_text(&state).expect("text reads"), Some("words".to_string()), "the field keeps its own text paste");
    }

    #[test]
    fn document_less_probe_read_never_steals_a_real_paste() {
        // File > New's clipboard-size probe claims a read with no document
        // open. A later Ctrl+V in a real document must insert exactly once
        // for the probe's generation and its own, never twice.
        let state = ClipboardState::new_shared();
        let image: ClipboardImage = (1, 1, vec![9, 9, 9, 255]);
        let probe = claim_gen(&state);

        set_active_doc(&state, Some(DocId(1)));
        // The keydown claim supersedes the probe flight.
        let keydown = claim_keydown(&state);
        assert_ne!(keydown, probe, "the keydown starts its own generation");
        lock(&state).complete_image(probe, true, image.clone(), None);
        lock(&state).complete_image(keydown, true, image.clone(), None);
        let mut events = Vec::new();
        drain_paste_events(&state, &mut events, false, Some(DocId(1)));
        assert_eq!(events.len(), 2, "exactly one insertion for the Ctrl+V");
        assert_eq!(get_image(&state, &|| {}), Ok(Some(image.clone())));
        let mut events = Vec::new();
        drain_paste_events(&state, &mut events, false, Some(DocId(1)));
        assert!(events.is_empty(), "the probe completion inserted nothing");

        // And a paste event arriving while only the probe is in flight is
        // its own gesture, not a second action joined to the probe.
        let state = ClipboardState::new_shared();
        let probe = claim_gen(&state);
        set_active_doc(&state, Some(DocId(1)));
        let event_gen = lock(&state).on_paste_event(Some("image/png"), None).expect("event gesture");
        assert_ne!(event_gen, probe, "the event supersedes the probe");
        lock(&state).complete_image(probe, true, image.clone(), None);
        lock(&state).complete_image(event_gen, false, image.clone(), None);
        let mut events = Vec::new();
        drain_paste_events(&state, &mut events, false, Some(DocId(1)));
        assert_eq!(events.len(), 2, "exactly one insertion for the event");
        assert_eq!(get_image(&state, &|| {}), Ok(Some(image)));
    }

    #[test]
    fn probe_completion_armed_on_the_home_screen_never_serves_into_a_document() {
        // The File > New clipboard-size probe completes while no document
        // is open: its tap arms serve_once for the dialog's own import.
        // Creating a document must disarm it, so the first real Ctrl+V
        // inserts exactly once (its own gesture), not the armed probe
        // image plus its own.
        let state = ClipboardState::new_shared();
        let image: ClipboardImage = (1, 1, vec![8, 8, 8, 255]);
        let probe = claim_gen(&state);
        lock(&state).complete_image(probe, true, image.clone(), None);
        let mut events = Vec::new();
        drain_paste_events(&state, &mut events, false, None);
        assert_eq!(events.len(), 2, "the probe tap arms the dialog import on the home screen");

        set_active_doc(&state, Some(DocId(1)));
        assert_eq!(get_image(&state, &|| {}), Err(NOT_READY_MESSAGE.to_string()), "the armed probe image is not served into the document");

        let generation = lock(&state).on_paste_event(Some("image/png"), None).expect("the real Ctrl+V event");
        lock(&state).complete_image(generation, false, image.clone(), None);
        let mut events = Vec::new();
        drain_paste_events(&state, &mut events, false, Some(DocId(1)));
        assert_eq!(events.len(), 2, "the Ctrl+V inserts exactly once");
        assert_eq!(get_image(&state, &|| {}), Ok(Some(image)));
        let mut events = Vec::new();
        drain_paste_events(&state, &mut events, false, Some(DocId(1)));
        assert!(events.is_empty(), "no second insertion from the probe");
    }

    #[test]
    fn menu_paste_during_a_pending_read_inserts_once_more() {
        // Review finding: a menu paste queued behind a running read is a
        // distinct deliberate action and must insert exactly once when the
        // queued completions land — both taps before a single drain.
        let state = ClipboardState::new_shared();
        set_active_doc(&state, Some(DocId(1)));
        let image: ClipboardImage = (1, 1, vec![11, 11, 11, 255]);
        let generation = claim_keydown(&state);
        let menu_gen = claim_gen(&state);
        assert_eq!(menu_gen, generation, "the menu paste queues behind the running read");

        let joined = lock(&state).on_paste_event(Some("image/png"), None).expect("the keydown's event joins");
        lock(&state).complete_image(generation, true, image.clone(), None);
        lock(&state).complete_image(joined, false, image.clone(), None);
        let mut events = Vec::new();
        drain_paste_events(&state, &mut events, false, Some(DocId(1)));
        assert_eq!(events.len(), 4, "one tap per action, neither collapsed");
        assert_eq!(get_image(&state, &|| {}), Ok(Some(image.clone())), "the keydown tap serves");
        assert_eq!(get_image(&state, &|| {}), Ok(Some(image.clone())), "the menu tap serves");
        assert_eq!(get_image(&state, &|| {}), Err(NOT_READY_MESSAGE.to_string()), "no third serving");
    }

    #[test]
    fn two_menu_pastes_sharing_one_read_each_insert() {
        // F05: two exclusively menu-triggered pastes share one generation
        // and one asynchronous read. No paste event ever arrives, so the
        // single read completion must account for BOTH deliberate actions.
        let state = ClipboardState::new_shared();
        set_active_doc(&state, Some(DocId(1)));
        let image: ClipboardImage = (1, 1, vec![21, 21, 21, 255]);
        let first = claim_gen(&state);
        let second = claim_gen(&state);
        assert_eq!(second, first, "the second menu paste queues behind the running read");

        lock(&state).complete_image(first, true, image.clone(), None);
        let mut events = Vec::new();
        drain_paste_events(&state, &mut events, false, Some(DocId(1)));
        assert_eq!(events.len(), 4, "one tap per menu action, neither lost");
        assert_eq!(get_image(&state, &|| {}), Ok(Some(image.clone())), "the first menu tap serves");
        assert_eq!(get_image(&state, &|| {}), Ok(Some(image)), "the second menu tap serves");
        assert_eq!(get_image(&state, &|| {}), Err(NOT_READY_MESSAGE.to_string()), "no third serving");
    }

    #[test]
    fn new_claim_does_not_drop_an_undrained_tap() {
        // F05 browser analog (Chromium, Geekom): the first read completes
        // before its tap's frame drains, and a second deliberate menu
        // paste claims a fresh read in between. Starting the new
        // generation must not discard the first action's owed tap: both
        // actions insert, each with its own image.
        let state = ClipboardState::new_shared();
        set_active_doc(&state, Some(DocId(1)));
        let image_a: ClipboardImage = (1, 1, vec![41, 0, 0, 255]);
        let image_b: ClipboardImage = (1, 1, vec![42, 0, 0, 255]);
        let first = claim_gen(&state);
        lock(&state).complete_image(first, true, image_a.clone(), None);
        // No drain yet: the second menu paste arrives now.
        let second = claim_gen(&state);
        assert_ne!(second, first, "nothing is in flight, so the second paste starts its own read");
        lock(&state).complete_image(second, true, image_b.clone(), None);
        let mut events = Vec::new();
        drain_paste_events(&state, &mut events, false, Some(DocId(1)));
        assert_eq!(events.len(), 4, "both menu actions paste, neither tap lost to the new generation");
        assert_eq!(get_image(&state, &|| {}), Ok(Some(image_a)), "the first tap serves its own image A");
        assert_eq!(get_image(&state, &|| {}), Ok(Some(image_b)), "the second tap serves its own image B");
    }

    #[test]
    fn overlapping_completions_keep_their_own_image() {
        // F06: each accepted paste retains its own decoded image. Two
        // completions landing before either tap serves must not overwrite
        // each other's payload through a shared cache.
        let image_a: ClipboardImage = (1, 1, vec![31, 0, 0, 255]);
        let image_b: ClipboardImage = (1, 1, vec![32, 0, 0, 255]);

        // Order 1: read (A) completes first, paste-event decode (B) second.
        // Keydown 1 owns the read; keydown 2 awaits its own event.
        let state = ClipboardState::new_shared();
        set_active_doc(&state, Some(DocId(1)));
        let generation = claim_keydown(&state);
        let _queued = claim_keydown(&state);
        let event_one = lock(&state).on_paste_event(Some("image/png"), None).expect("first event joins");
        lock(&state).complete_image(generation, true, image_a.clone(), None);
        lock(&state).complete_image(event_one, false, image_b.clone(), None);
        let mut events = Vec::new();
        drain_paste_events(&state, &mut events, false, Some(DocId(1)));
        assert_eq!(events.len(), 4, "both actions paste");
        assert_eq!(get_image(&state, &|| {}), Ok(Some(image_a.clone())), "the first tap serves its own image A");
        assert_eq!(get_image(&state, &|| {}), Ok(Some(image_b.clone())), "the second tap serves its own image B");

        // Order 2: the event decode (B) lands before the read (A) that a
        // queued menu paste is waiting on.
        let state = ClipboardState::new_shared();
        set_active_doc(&state, Some(DocId(1)));
        let generation = claim_keydown(&state);
        let _menu = claim_gen(&state);
        let joined = lock(&state).on_paste_event(Some("image/png"), None).expect("event joins");
        lock(&state).complete_image(joined, false, image_b.clone(), None);
        lock(&state).complete_image(generation, true, image_a.clone(), None);
        let mut events = Vec::new();
        drain_paste_events(&state, &mut events, false, Some(DocId(1)));
        assert_eq!(events.len(), 4, "both actions paste");
        assert_eq!(get_image(&state, &|| {}), Ok(Some(image_b)), "the keydown tap serves its own image B");
        assert_eq!(get_image(&state, &|| {}), Ok(Some(image_a)), "the menu tap serves its own image A");
    }

    #[test]
    fn read_failure_stays_silent_while_the_decode_can_still_succeed() {
        // Review finding: the two completions of one generation race; a
        // read failure must not report (or clear the way for) while the
        // paste-event decode for the same generation is still pending.
        let state = ClipboardState::new_shared();
        set_active_doc(&state, Some(DocId(1)));
        let image: ClipboardImage = (1, 1, vec![12, 12, 12, 255]);
        let generation = claim_keydown(&state);
        let joined = lock(&state).on_paste_event(Some("image/png"), None).expect("event joins");
        lock(&state).complete_failure(generation, true, DENIED_MESSAGE.to_string());
        assert_eq!(take_status(&state), None, "no error while the decode is pending");
        lock(&state).complete_image(joined, false, image.clone(), None);
        let mut events = Vec::new();
        drain_paste_events(&state, &mut events, false, Some(DocId(1)));
        assert_eq!(events.len(), 2, "the decode completion pastes");
        assert_eq!(get_image(&state, &|| {}), Ok(Some(image)));
    }

    #[test]
    fn superseding_text_capture_drops_owed_image_taps() {
        // Review finding: a tap owed by a superseded generation must not
        // fire after the clipboard changed to text.
        let state = ClipboardState::new_shared();
        set_active_doc(&state, Some(DocId(1)));
        let generation = claim_keydown(&state);
        lock(&state).complete_image(generation, true, (1, 1, vec![13, 13, 13, 255]), None);
        lock(&state).on_paste_event(None, Some("words".into()));
        let mut events = Vec::new();
        drain_paste_events(&state, &mut events, false, Some(DocId(1)));
        assert!(events.is_empty(), "the superseded generation's tap never fires");
    }

    #[test]
    fn queued_paste_from_another_document_inserts_there() {
        // Review finding: a keydown in document B queued behind document
        // A's read must paste into B, not be dropped (or land in A).
        let state = ClipboardState::new_shared();
        let image: ClipboardImage = (1, 1, vec![14, 14, 14, 255]);
        set_active_doc(&state, Some(DocId(1)));
        let generation = claim_keydown(&state);
        set_active_doc(&state, Some(DocId(2)));
        let queued = claim_keydown(&state);
        assert_eq!(queued, generation, "B's keydown queues behind A's read");

        let first = lock(&state).on_paste_event(Some("image/png"), None).expect("first event joins");
        lock(&state).complete_image(generation, true, image.clone(), None);
        lock(&state).complete_image(first, false, image.clone(), None);
        let mut events = Vec::new();
        drain_paste_events(&state, &mut events, false, Some(DocId(2)));
        assert_eq!(events.len(), 2, "only B's tap injects in B");
        assert_eq!(get_image(&state, &|| {}), Ok(Some(image)), "B's tap serves in B");
    }

    #[test]
    fn text_field_paste_never_misattributes_the_next_menu_claim() {
        // Review finding: a paste into a text field never claims a read
        // (the shell no longer counts its keydown), so the next menu claim
        // is a menu claim: no phantom keydown token may swallow the next
        // real paste event.
        let state = ClipboardState::new_shared();
        lock(&state).on_paste_event(None, Some("words".into()));
        assert_eq!(get_text(&state).expect("field text"), Some("words".to_string()));

        set_active_doc(&state, Some(DocId(1)));
        let image: ClipboardImage = (1, 1, vec![15, 15, 15, 255]);
        let generation = claim_gen(&state);
        assert!(lock(&state).awaiting_events.is_empty(), "a menu claim queues no keydown token");
        lock(&state).complete_image(generation, true, image.clone(), None);
        let event_gen = lock(&state).on_paste_event(Some("image/png"), None).expect("the real Ctrl+V event is its own gesture");
        assert_ne!(event_gen, generation, "the event is distinct from the already completed menu read");
        lock(&state).complete_image(event_gen, false, image.clone(), None);
        let mut events = Vec::new();
        drain_paste_events(&state, &mut events, false, Some(DocId(1)));
        assert_eq!(events.len(), 4, "menu action and keydown event each paste once");
        assert_eq!(get_image(&state, &|| {}), Ok(Some(image.clone())));
        assert_eq!(get_image(&state, &|| {}), Ok(Some(image)));
    }

    #[test]
    fn keyboard_text_and_no_exposed_data_report_different_image_outcomes() {
        let feedback = |text| {
            let state = ClipboardState::new_shared();
            lock(&state).on_paste_event(None, text);
            get_image(&state, &|| panic!("captured gesture must not start another read")).expect_err("no image must carry the browser's actual observation")
        };
        let text = feedback(Some("private text".into()));
        let unknown = feedback(None);
        assert!(text.contains("non-image"), "{text}");
        assert!(!text.contains("private text"), "feedback must not contain clipboard content");
        assert!(unknown.contains("browser"), "{unknown}");
        assert_ne!(text, unknown);
    }

    #[test]
    fn browser_read_feedback_is_qualified_by_the_exposed_representations() {
        for (types, expected) in [
            (&[][..], NoImage::Unknown),
            (&["text/plain"][..], NoImage::NonImage),
            (&["text/html"][..], NoImage::NonImage),
            (&["Files"][..], NoImage::Unknown),
            (&["text/plain", "Files"][..], NoImage::Unknown),
            (&["text/html", "image/x-example"][..], NoImage::Unsupported),
            (&["text/plain", "image/png"][..], NoImage::Unknown),
        ] {
            let state = ClipboardState::new_shared();
            let generation = claim_gen(&state);
            let feedback = NoImage::from_types(types.iter().copied());
            lock(&state).complete_read_without_image(generation, None, feedback);
            assert_eq!(take_status(&state), Some((expected.message().to_owned(), false)), "types={types:?}");
        }
    }

    #[test]
    fn denial_restriction_and_unclassified_error_do_not_share_feedback() {
        let denied = read_failure_message(Some("NotAllowedError"));
        let restricted = read_failure_message(Some("SecurityError"));
        let unknown = read_failure_message(Some("DataError"));
        assert!(denied.contains("denied"));
        assert!(restricted.contains("Ctrl+V") && !restricted.contains("denied"));
        assert_eq!(unknown, NoImage::Unknown.message());
        assert_ne!(denied, restricted);
        assert_ne!(unknown, restricted);
        assert_eq!(read_failure_message(None), unknown);
    }

    #[test]
    fn focused_text_capture_does_not_answer_the_next_menu_image_paste() {
        let state = ClipboardState::new_shared();
        let doc = Some(DocId(1));
        set_active_doc(&state, doc);
        lock(&state).on_paste_event(None, Some("words".into()));
        let paste = egui::Event::Paste("words".into());
        let mut events = vec![paste.clone()];
        pre_input(&state, false, false, true, doc, &mut events);
        assert_eq!(events, [paste]);
        assert_eq!(get_text(&state), Ok(Some("words".into())));
        let message = get_image(&state, &|| {
            claim_gen(&state);
        })
        .unwrap_err();
        assert!(message.contains("Reading"), "{message}");
    }

    #[test]
    fn pending_menu_read_offers_keyboard_fallback_immediately() {
        let state = ClipboardState::new_shared();
        set_active_doc(&state, Some(DocId(1)));
        let message = get_image(&state, &|| {
            claim_gen(&state);
        })
        .unwrap_err();
        assert!(message.contains("Reading") && message.contains("Ctrl+V") && message.contains("Cmd+V"), "{message}");
        assert!(!message.contains("denied"), "{message}");
    }

    #[test]
    fn keyboard_fallback_retires_the_pending_menu_result() {
        let doc = Some(DocId(1));
        for key_first in [false, true] {
            let state = ClipboardState::new_shared();
            set_active_doc(&state, doc);
            let menu = claim_gen(&state);
            if key_first {
                claim_keydown(&state);
            }
            let capture = lock(&state).on_paste_event(Some("image/png"), None).unwrap();
            lock(&state).complete_image(capture, false, blue(), None);
            let mut events = Vec::new();
            drain_paste_events(&state, &mut events, false, doc);
            assert_eq!(events.len(), 2, "only the keyboard image has been received");
            assert_eq!(get_image(&state, &|| panic!("no second read")), Ok(Some(blue())));
            let next = match lock(&state).claim_read() {
                Claim::Started(next) => next,
                _ => panic!("independent menu paste must not queue behind the abandoned read"),
            };
            lock(&state).complete_image(menu, true, red(), None);
            events.clear();
            drain_paste_events(&state, &mut events, false, doc);
            assert!(events.is_empty(), "late menu success must not insert (key_first={key_first})");
            assert_eq!(take_status(&state), None, "late completion must not replace newer feedback");
            lock(&state).complete_image(next, true, red(), None);
            drain_paste_events(&state, &mut events, false, doc);
            assert_eq!(events.len(), 2, "a later menu paste works independently");
            assert_eq!(get_image(&state, &|| panic!("no second read")), Ok(Some(red())));
        }
    }

    #[test]
    fn late_menu_rejection_does_not_replace_keyboard_decode_feedback() {
        let state = ClipboardState::new_shared();
        set_active_doc(&state, Some(DocId(1)));
        let menu = claim_gen(&state);
        let capture = lock(&state).on_paste_event(Some("image/png"), None).unwrap();
        let error = decode_clipboard_image("image/png", b"corrupt").unwrap_err();
        lock(&state).complete_failure(capture, false, error.clone());
        lock(&state).complete_failure(menu, true, DENIED_MESSAGE.to_string());
        assert_eq!(take_status(&state), Some((error, true)), "the latest gesture owns feedback");
    }

    #[test]
    fn switching_away_and_back_invalidates_a_pending_menu_read() {
        let state = ClipboardState::new_shared();
        let doc = Some(DocId(1));
        set_active_doc(&state, doc);
        let menu = claim_gen(&state);
        set_active_doc(&state, Some(DocId(2)));
        set_active_doc(&state, doc);
        lock(&state).complete_image(menu, true, red(), None);
        let mut events = Vec::new();
        drain_paste_events(&state, &mut events, false, doc);
        assert!(events.is_empty(), "a departed menu context cannot paste later");
    }

    #[test]
    fn keyboard_press_before_dom_capture_retires_menu_and_withholds_the_command() {
        let state = ClipboardState::new_shared();
        let doc = Some(DocId(1));
        set_active_doc(&state, doc);
        let menu = claim_gen(&state);
        let mut keys = vec![command_v(true)];
        pre_input(&state, false, false, false, doc, &mut keys);
        assert!(keys.is_empty(), "the fallback must not run against the internal clipboard before its DOM event");
        lock(&state).complete_image(menu, true, red(), None);
        let capture = lock(&state).on_paste_event(Some("image/png"), None).unwrap();
        lock(&state).complete_image(capture, false, blue(), None);
        let mut keys = vec![command_v(false)];
        pre_input(&state, false, false, false, doc, &mut keys);
        assert_eq!(keys, [command_v(true), command_v(false)], "only the decoded image's tap survives");
        assert_eq!(get_image(&state, &|| panic!("capture owns the paste")), Ok(Some(blue())));
        assert_eq!(lock(&state).keydowns_pending, 0);
    }

    #[test]
    fn corrupt_capture_is_not_retried_by_an_already_fired_shortcut() {
        let state = ClipboardState::new_shared();
        let doc = Some(DocId(1));
        let mut keys = vec![command_v(true), command_v(false)];
        pre_input(&state, false, false, false, doc, &mut keys);
        let capture = lock(&state).on_paste_event(Some("image/png"), None).unwrap();
        let error = decode_clipboard_image("image/png", b"corrupt").unwrap_err();
        lock(&state).complete_failure(capture, false, error.clone());
        let mut events = Vec::new();
        pre_input(&state, true, false, false, doc, &mut events);
        assert!(events.is_empty());
        take_status(&state); // The shell drains it before dispatching the command.
        assert_eq!(get_image(&state, &|| panic!("a failed capture must not restart a read")), Err(error));
        assert_eq!(lock(&state).keydowns_pending, 0);
    }

    #[test]
    fn failed_decode_after_withheld_press_cannot_claim_the_next_menu_action() {
        let state = ClipboardState::new_shared();
        let doc = Some(DocId(1));
        set_active_doc(&state, doc);
        let capture = lock(&state).on_paste_event(Some("image/png"), None).unwrap();
        let mut keys = vec![command_v(true)];
        pre_input(&state, false, false, false, doc, &mut keys);
        assert!(keys.is_empty());
        lock(&state).complete_failure(capture, false, "decode failed".into());
        pre_input(&state, false, false, false, doc, &mut Vec::new());
        claim_gen(&state);
        assert!(lock(&state).awaiting_events.is_empty(), "a withheld key cannot make a later menu read expect a DOM event");
    }

    #[test]
    fn non_image_capture_does_not_drop_an_undrained_successful_menu_paste() {
        let state = ClipboardState::new_shared();
        let doc = Some(DocId(1));
        set_active_doc(&state, doc);
        let menu = claim_gen(&state);
        lock(&state).complete_image(menu, true, red(), None);
        lock(&state).on_paste_event(None, Some("words".into()));
        let mut events = Vec::new();
        pre_input(&state, false, false, false, doc, &mut events);
        assert_eq!(events, [command_v(true), command_v(false)], "completed menu action is still owed");
        assert_eq!(get_image(&state, &|| panic!("completed menu action serves its buffer")), Ok(Some(red())));
    }

    #[test]
    fn in_flight_and_failure_report_instead_of_empty() {
        let state = ClipboardState::new_shared();
        lock(&state).on_paste_event(Some("image/png"), None);
        assert_eq!(get_image(&state, &|| {}), Err(READING_MESSAGE.to_string()));
        let generation = lock(&state).generation;
        lock(&state).complete_failure(generation, false, DENIED_MESSAGE.to_string());
        assert_eq!(take_status(&state), Some((DENIED_MESSAGE.to_string(), true)));
        // A menu read is claimed once; a second menu paste while it runs
        // queues behind it instead of starting a second read.
        set_active_doc(&state, Some(DocId(1)));
        let claimed = claim_keydown(&state);
        assert_eq!(lock(&state).claim_read(), Claim::Queued(claimed));
        lock(&state).complete_read_without_image(claimed, Some("words".into()), NoImage::NonImage);
        assert_eq!(take_status(&state), Some((NoImage::NonImage.message().to_owned(), false)));
        assert_eq!(get_text(&state).expect("the read text is kept"), Some("words".to_string()));
    }

    #[test]
    fn empty_read_result_does_not_short_circuit_the_next_paste() {
        // F07a (Chromium, Geekom): a read that completes with no image —
        // the File > New size probe on an empty clipboard is the field
        // case — reported "empty", and the NEXT deliberate paste (with
        // read permission since denied) also reported "empty" without
        // attempting a read. Only the attempt after that named the
        // denial. An empty read result must report once and never arm
        // the next paste to skip its own read.
        let state = ClipboardState::new_shared();
        set_active_doc(&state, Some(DocId(1)));
        let generation = claim_gen(&state);
        lock(&state).complete_read_without_image(generation, None, NoImage::Unknown);
        assert_eq!(take_status(&state), Some((NoImage::Unknown.message().to_owned(), false)), "no exposed data is not proof of an empty clipboard");

        let reads = AtomicUsize::new(0);
        let start = || {
            reads.fetch_add(1, Ordering::Relaxed);
        };
        assert_eq!(get_image(&state, &start), Err(NOT_READY_MESSAGE.to_string()), "the next paste attempts a real read, not a stale empty answer");
        assert_eq!(reads.load(Ordering::Relaxed), 1);

        let denied = claim_gen(&state);
        lock(&state).complete_failure(denied, true, DENIED_MESSAGE.to_string());
        assert_eq!(take_status(&state), Some((DENIED_MESSAGE.to_string(), true)), "the denial is reported as a denial");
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
        lock(&state).complete_image(generation, false, decode_clipboard_image("image/png", PNG_2X2).expect("decode"), None);
        // The shell's tap for this capture: it alone serves the decoded image.
        drain_paste_events(&state, &mut Vec::new(), false, None);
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
        assert_ne!(app.ui.status, NoImage::NonImage.message(), "status: {}", app.ui.status);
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

    #[test]
    fn already_claimed_event_does_not_suppress_the_next_chord() {
        let state = ClipboardState::new_shared();
        let doc = Some(DocId(1));
        set_active_doc(&state, doc);
        let generation = claim_keydown(&state);
        assert_eq!(lock(&state).on_paste_event(Some("image/png"), None), Some(generation));
        pre_input(&state, false, false, false, doc, &mut Vec::new());
        let mut keys = vec![command_v(true), command_v(false)];
        pre_input(&state, false, false, false, doc, &mut keys);
        assert_eq!(keys.len(), 2, "the second gesture needs its own fallback command");
    }

    #[test]
    fn capture_first_claims_do_not_consume_the_next_event() {
        let state = ClipboardState::new_shared();
        let doc = Some(DocId(1));
        set_active_doc(&state, doc);
        for pixel in [1, 2] {
            let image = (1, 1, vec![pixel, 0, 0, 255]);
            let generation = lock(&state).on_paste_event(Some("image/png"), None).unwrap();
            note_keydowns(&state, 1);
            assert!(matches!(lock(&state).claim_read(), Claim::Queued(g) if g == generation));
            lock(&state).complete_image(generation, false, image.clone(), None);
            let mut events = Vec::new();
            pre_input(&state, false, false, false, doc, &mut events);
            assert_eq!(events.len(), 2);
            assert_eq!(get_image(&state, &|| panic!("unexpected read")), Ok(Some(image)));
            assert!(lock(&state).awaiting_events.is_empty(), "the key's event already arrived");
        }
    }

    #[test]
    fn late_chord_on_injection_frame_is_not_a_second_tap() {
        let state = ClipboardState::new_shared();
        let doc = Some(DocId(1));
        set_active_doc(&state, doc);
        let generation = lock(&state).on_paste_event(Some("image/png"), None).unwrap();
        pre_input(&state, false, false, false, doc, &mut Vec::new());
        let image = (1, 1, vec![3, 0, 0, 255]);
        lock(&state).complete_image(generation, false, image.clone(), None);
        let mut events = vec![command_v(true), command_v(false)];
        pre_input(&state, false, false, false, doc, &mut events);
        assert_eq!(events.len(), 2, "only the injected pair");
        assert_eq!(get_image(&state, &|| panic!("unexpected read")), Ok(Some(image)));
        assert_eq!(lock(&state).keydowns_pending, 0);
    }

    #[test]
    fn pending_keyboard_command_uses_capture_without_injection() {
        let state = ClipboardState::new_shared();
        let doc = Some(DocId(1));
        let mut keys = vec![command_v(true), command_v(false)];
        pre_input(&state, false, false, false, doc, &mut keys);
        assert_eq!(keys.len(), 2);
        let generation = lock(&state).on_paste_event(Some("image/png"), None).unwrap();
        let image = (1, 1, vec![4, 0, 0, 255]);
        lock(&state).complete_image(generation, false, image.clone(), None);
        let mut events = Vec::new();
        pre_input(&state, true, false, false, doc, &mut events);
        assert!(events.is_empty(), "the previous frame already fired paste");
        assert_eq!(get_image(&state, &|| panic!("unexpected read")), Ok(Some(image)));
        assert_eq!(lock(&state).keydowns_pending, 0);
    }
}
