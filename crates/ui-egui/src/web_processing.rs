//! Work the web build defers one frame so the browser can paint a processing
//! notice first (#43, #45). A large document's import and a large save's encode
//! run inline on the page's only thread: without the deferral the page freezes
//! on whatever was last painted — several seconds of nothing on an ~89 MB
//! layered PSD — while with it, the notice is already on screen when the block
//! starts ([`tick`] runs the work in the next frame's logic, after the browser
//! composited the pass that drew [`overlay`]).
//!
//! The queue holds a set of files opened together: one runs per frame, each
//! under its own painted notice. Input that arrives while a notice is up or
//! during the block is dropped: a click aimed at a static notice must not land
//! on the document that appears under it, and the input the browser queued
//! during the block is delivered to the pass after it, which drops it too.
//!
//! The desktop is unchanged: nothing is queued there ([`opens_deferred`] and
//! [`saves_deferred`] are wasm-only gates), and its worker threads keep their
//! own progress UIs (`jobs_ui`).

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use craft::ui::contract::{Bind, Props as _, Show as _, ShowContainer as _, Sizing};
use craft::ui::dialog::BlockingOverlay;
use craft::ui::display::{Progress, Shade, Text};
use craft::ui::layout::RowAlign;
use craft::ui::layout_components::Row;
use craft::ui::style::TypeRole;
use photocraft_doc::DocId;

use crate::{ExportSettings, PhotocraftApp};

/// The work a deferred item runs, once the notice has been painted.
type DeferredRun = Box<dyn FnOnce(&mut PhotocraftApp, &egui::Context)>;

/// Files at least this size open under the notice: below it an import finishes
/// within a couple of frames, and a notice would only flash. The ~89 MB owner
/// document and every qualification fixture sit far above it.
const OPEN_DEFER_BYTES: usize = 8 * 1024 * 1024;

/// Saves whose export estimate is at least this size encode under the notice.
/// The estimate counts the layer tiles the writer walks
/// (`photocraft_io::estimate_export_bytes`), so it tracks the real encode cost.
const SAVE_DEFER_BYTES: u64 = 32 * 1024 * 1024;

/// How long queued work waits before running. The browser may run the pass that
/// queued the work and the next pass in one rendering update, in which no paint
/// happens between them; holding the work for a few frames guarantees the notice
/// was composited on screen before the block starts, whatever the frame scheduling.
const NOTICE_SETTLE: std::time::Duration = std::time::Duration::from_millis(50);

/// One unit of deferred work: what the notice shows, and the work itself, run
/// with the app and its context once the notice has been painted.
pub(crate) struct Deferred {
    /// The notice's title line ("Opening document…", "Preparing PSD…").
    label: String,
    /// The file's display name.
    name: String,
    /// The file's size when it is known: an opened file's real size. A save shows none, since
    /// only an estimate exists before the write and it can be several times the file on disk.
    bytes: Option<u64>,
    /// A save: [`saving_for`] reports it, and the close paths wait on it as
    /// they wait on a background save.
    save: Option<DocId>,
    /// When the work was queued: it runs no sooner than [`NOTICE_SETTLE`] later,
    /// so the notice is on screen first.
    queued_at: web_time::Instant,
    run: DeferredRun,
}

impl Deferred {
    /// The notice's file line: the name and, when known, its size in MB.
    fn file_line(&self) -> String {
        match self.bytes {
            Some(bytes) => crate::i18n::fmt(tl!("{name}  ({size} MB)"), &[("name", self.name.as_str()), ("size", &format!("{:.0}", bytes as f64 / 1e6))]),
            None => self.name.clone(),
        }
    }
}

/// The app's deferred-work queue and its input-settling passes.
#[derive(Default)]
pub(crate) struct WebWork {
    /// Work waiting to run, one item per frame.
    queue: Vec<Deferred>,
    /// Passes left whose input is dropped (see the module docs). Round 3
    /// arms a block-proportional count: a notice-period key the browser
    /// held during the block reaches the app only after the block ends,
    /// however many slow compositor frames that takes, and the passes keep
    /// dropping it at the raw-input hook ([`owns_input`]) until it is
    /// gone (#43/#45 round 3).
    settle: u8,
    /// The final item's title and file line, without retaining its work or data.
    settling_notice: Option<SettlingNotice>,
}

struct SettlingNotice {
    label: String,
    file: String,
    ready_painted: Arc<AtomicBool>,
}

// Event callbacks can generate several UI passes before the browser paints.
// Only painting the notice-free frame releases the web input gate.
#[cfg(target_arch = "wasm32")]
struct ReadyPaint(Arc<AtomicBool>);

#[cfg(target_arch = "wasm32")]
impl eframe::egui_wgpu::CallbackTrait for ReadyPaint {
    fn paint(&self, _: egui::PaintCallbackInfo, _: &mut eframe::wgpu::RenderPass<'static>, _: &eframe::egui_wgpu::CallbackResources) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Whether a file of `bytes` opens under the notice. Never on a non-web build,
/// so the inline open path and its tests are unchanged there.
pub(crate) fn opens_deferred(bytes: usize) -> bool {
    cfg!(target_arch = "wasm32") && bytes >= OPEN_DEFER_BYTES
}

/// Whether a save whose export estimate is `estimate` encodes under the
/// notice. Never on a non-web build.
pub(crate) fn saves_deferred(estimate: u64) -> bool {
    cfg!(target_arch = "wasm32") && estimate >= SAVE_DEFER_BYTES
}

/// Whether the notice owns the frame whose input is arriving: work is queued
/// (the notice is up, or this frame runs the final item) or the passes right
/// after it are still settling. The app's raw-input hook drops the frame's
/// key events on this before the runtime's key stage strips them, so a key
/// the user pressed under the notice fires nothing however long the browser
/// held it — queue occupancy at dispatch time can no longer tell, because
/// this frame may drain the final item (#43/#45 round 3).
pub(crate) fn owns_input(app: &PhotocraftApp) -> bool {
    !app.web_work.queue.is_empty() || app.web_work.settling_notice.as_ref().is_some_and(|notice| !notice.ready_painted.load(Ordering::Relaxed))
}

/// Queue an open of `bytes` under the notice; the work runs in the next frame's
/// logic ([`tick`]) through the same open the inline path takes, so prompts,
/// warnings, failures and the document identity all behave exactly as inline.
pub(crate) fn queue_open(
    app: &mut PhotocraftApp,
    name: String,
    bytes: Vec<u8>,
    path: Option<String>,
    slot: Option<usize>,
    order: Option<crate::jobs_ui::OpenOrder>,
) {
    let shown = crate::file_open::display_name(&name);
    let size = bytes.len() as u64;
    let work = Deferred {
        label: tl!("Opening document…").to_owned(),
        name: shown,
        bytes: Some(size),
        save: None,
        queued_at: web_time::Instant::now(),
        run: Box::new(move |app, _ctx| {
            let started = web_time::Instant::now();
            let name = name.clone();
            let r = app.open_bytes_placed(&name, &bytes, path.as_deref(), slot, order);
            log::info!("opened {} ({} bytes) in {} ms", name, bytes.len(), started.elapsed().as_millis());
            if let Err(e) = r {
                app.open_failed(&name, &e);
            }
        }),
    };
    app.web_work.queue.push(work);
    app.ctx().request_repaint();
}

/// Whether a deferred save for `doc` is still queued: the close paths treat it
/// like a save in flight (the platform cannot confirm it wrote until it ran).
pub(crate) fn saving_for(app: &PhotocraftApp, doc: DocId) -> bool {
    app.web_work.queue.iter().any(|w| w.save == Some(doc))
}

/// Whether any deferred save is queued.
pub(crate) fn saving(app: &PhotocraftApp) -> bool {
    app.web_work.queue.iter().any(|w| w.save.is_some())
}

impl PhotocraftApp {
    /// Whether the web build's processing notice owns input this frame: deferred
    /// work is queued or its settling passes are still running. The shell's
    /// clipboard bridge discards paste gestures while this holds, because the
    /// app drops the same frames' events (see [`owns_input`]).
    pub fn owns_input(&self) -> bool {
        owns_input(self)
    }

    /// A runtime paste already fired and will dispatch in the next logic pass.
    pub fn has_pending_paste(&self) -> bool {
        self.framework.fired.iter().any(|fired| fired.command.id.as_str() == "edit.paste")
    }

    /// Queue the save `write_document` decided to defer: the queued work runs
    /// the write the inline path takes, then what a background save's
    /// completion does, so the close paths waiting on it move on.
    pub(crate) fn queue_deferred_save(&mut self, doc: DocId, path: String, settings: &ExportSettings, copy: bool) {
        let settings = settings.clone();
        let label = if matches!(photocraft_engine::file_cmds::extension(&path).as_deref(), Some("psd" | "psb")) {
            tl!("Preparing PSD…")
        } else {
            tl!("Preparing file…")
        }
        .to_owned();
        let work = Deferred {
            label,
            name: crate::file_open::display_name(&path),
            bytes: None,
            save: Some(doc),
            queued_at: web_time::Instant::now(),
            run: Box::new(move |app, ctx| {
                let started = web_time::Instant::now();
                let r = app.with_document(doc, |app| app.write_document_now(path.clone(), &settings, copy));
                match r {
                    Ok(Some((path, warnings))) => {
                        log::info!("wrote {} in {} ms", path, started.elapsed().as_millis());
                        if !warnings.is_empty() {
                            crate::notices::io_warnings(app, &crate::i18n::fmt(tl!("Saved {name}"), &[("name", path.as_str())]), &warnings);
                        }
                        if !copy {
                            crate::discard_ui::saved_document(app, ctx, doc);
                        }
                        crate::jobs_ui::repeat_close_after_saves(app, ctx);
                    }
                    Ok(None) => {}
                    Err(e) => {
                        app.jobs.close_after_saves = false;
                        crate::notices::error(app, crate::i18n::fmt(tl!("Save failed: {error}"), &[("error", e.as_str())]));
                    }
                }
            }),
        };
        self.web_work.queue.push(work);
        self.ctx().request_repaint();
    }
}

/// Runs one deferred item per frame, early in the frame's logic, and keeps
/// frames coming through the last settling pass. Work and settling passes
/// drop their input (the module docs say why). `settle` here is how long
/// queued work must wait before running (see [`NOTICE_SETTLE`]; tests pass
/// zero).
pub(crate) fn tick(app: &mut PhotocraftApp, ctx: &egui::Context) {
    tick_with(app, ctx, NOTICE_SETTLE);
}

/// [`tick`] with an explicit minimum age for queued work.
pub(crate) fn tick_with(app: &mut PhotocraftApp, ctx: &egui::Context, settle: std::time::Duration) {
    if let Some(notice) = &app.web_work.settling_notice {
        if notice.ready_painted.load(Ordering::Relaxed) {
            app.web_work.settling_notice = None;
        } else {
            ctx.input_mut(|i| i.events.clear());
            if ctx.input(|i| i.viewport().visible().unwrap_or(true)) {
                app.web_work.settle = app.web_work.settle.saturating_sub(1);
                ctx.request_repaint();
            }
        }
    }
    let Some(work) = app.web_work.queue.first() else { return };
    // The notice is up across the whole queue: input any of these passes is
    // handed is dropped, so a click aimed at the notice never lands on the
    // document that appears under it and a keypress during a later item's
    // wait starts nothing (#43/#45 round 2). The fired shortcuts are refused
    // separately in `shortcuts::handle`.
    ctx.input_mut(|i| i.events.clear());
    if work.queued_at.elapsed() < settle {
        // The notice is up; let it paint while the work waits out its settle.
        ctx.request_repaint();
        return;
    }
    let work = app.web_work.queue.remove(0);
    if app.web_work.queue.is_empty() {
        app.web_work.settling_notice =
            Some(SettlingNotice { label: work.label.clone(), file: work.file_line(), ready_painted: Arc::new(AtomicBool::new(false)) });
    }
    (work.run)(app, ctx);
    // A block-proportional settle, not a fixed one: a notice-period key the
    // browser held during the block arrives only after the block ends, and
    // how many slow frames that is the browser's own (in qualification a
    // ~19 s SwiftShader block's key landed past a three-pass window). An
    // extra pass per ~250 ms of block, capped at 30, drops it at the
    // raw-input hook ([`owns_input`]) wherever it lands; the block is
    // seconds long by construction, so this is far below its length
    // (#43/#45 round 3).
    let block_passes = work.queued_at.elapsed().as_millis() / 250;
    app.web_work.settle = 3 + block_passes.min(27) as u8;
    ctx.request_repaint();
}

/// The processing notice while deferred work or input settling owns the window.
/// Keep the final item's notice until the pass that presents the ready canvas.
/// No cancel is offered: the work cannot be interrupted.
pub(crate) fn overlay(app: &mut PhotocraftApp, ui: &mut egui::Ui) {
    let work = &app.web_work;
    let (label, file) = if let Some(head) = work.queue.first() {
        (head.label.clone(), head.file_line())
    } else {
        let Some(notice) = &work.settling_notice else { return };
        if work.settle == 0 {
            #[cfg(target_arch = "wasm32")]
            ui.painter().add(eframe::egui_wgpu::Callback::new_paint_callback(ui.clip_rect(), ReadyPaint(notice.ready_painted.clone())));
            #[cfg(not(target_arch = "wasm32"))]
            notice.ready_painted.store(true, Ordering::Relaxed);
            return;
        }
        (notice.label.clone(), notice.file.clone())
    };
    let note = tl!("Processing locally in your browser").to_owned();
    let mut open = true;
    BlockingOverlay::new(label.clone()).opened(Bind::bound(&mut open)).card(true).show(ui, |ui, _| {
        Text::new(label.clone()).role(TypeRole::BodyStrong).show(ui);
        Text::new(file.clone()).shade(Shade::Muted).show(ui);
        Progress::indeterminate().sizing(Sizing::FillWidth).show(ui);
        Row::new().align(RowAlign::SpaceBetween).fill_width().show(ui, |ui, _| {
            Text::new(note.clone()).shade(Shade::Faint).show(ui);
        });
    });
}

/// The queue's length and what it holds, for tests.
#[cfg(test)]
pub(crate) fn queued(app: &PhotocraftApp) -> Vec<(String, String, Option<DocId>)> {
    app.web_work.queue.iter().map(|w| (w.label.clone(), w.name.clone(), w.save)).collect()
}

/// Run the queue as [`tick`] does with no settle, for tests: one item per call.
#[cfg(test)]
pub(crate) fn run_one(app: &mut PhotocraftApp, ctx: &egui::Context) {
    tick_with(app, ctx, std::time::Duration::ZERO);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{cell::RefCell, rc::Rc};

    fn app() -> (Box<PhotocraftApp>, Rc<RefCell<Vec<String>>>) {
        let written = Rc::new(RefCell::new(Vec::new()));
        let w = written.clone();
        let app = PhotocraftApp::new(
            photocraft_engine::Session::new(),
            crate::Services {
                import: Some(Box::new(|name, bytes, opts| {
                    photocraft_io::import_with_options(name, bytes, opts).map(|r| (r.document, r.warnings)).map_err(|e| e.to_string())
                })),
                export: Some(Box::new(|doc, path, _| {
                    photocraft_io::export(doc, path, &Default::default()).map(|r| (r.bytes, r.warnings)).map_err(|e| e.to_string())
                })),
                write: Some(Box::new(move |path, _| {
                    w.borrow_mut().push(path.to_owned());
                    Ok(())
                })),
                ..Default::default()
            },
        );
        (app, written)
    }

    fn run_pass(app: &mut PhotocraftApp, input: egui::RawInput) {
        let ctx = app.ctx().clone();
        crate::testing::run_ui(&ctx, input, |ui| run_one(app, ui.ctx()));
    }

    /// A queued open runs on the next pass and opens the document, exactly as the
    /// inline path does (name, path and warnings included).
    #[test]
    fn a_queued_open_runs_in_the_next_pass_and_opens_the_document() {
        let (mut app, _written) = app();
        let psd = {
            let mut probe = PhotocraftApp::new(
                photocraft_engine::Session::new(),
                crate::Services {
                    export: Some(Box::new(|doc, path, _| {
                        photocraft_io::export(doc, path, &Default::default()).map(|r| (r.bytes, r.warnings)).map_err(|e| e.to_string())
                    })),
                    write: Some(Box::new(|_, _| Ok(()))),
                    ..Default::default()
                },
            );
            probe.run("file.new", json!({ "width": 8, "height": 6, "name": "queued" })).unwrap();
            let bytes = Rc::new(RefCell::new(Vec::new()));
            let b = bytes.clone();
            probe.services.write = Some(Box::new(move |_, data| {
                *b.borrow_mut() = data.to_vec();
                Ok(())
            }));
            probe.save_as(Some("queued.psd".into())).unwrap();
            bytes.borrow().clone()
        };
        queue_open(&mut app, "queued.psd".into(), psd, None, None, None);
        assert_eq!(queued(&app).len(), 1, "the work waits for the next pass");
        assert_eq!(queued(&app)[0].0, "Opening document…");
        run_pass(&mut app, Default::default());
        assert!(queued(&app).is_empty(), "one item runs per pass");
        let st = app.session.active().expect("the document opened");
        assert_eq!(st.doc.name, "queued.psd");
        assert_eq!((st.doc.size.width, st.doc.size.height), (8, 6));
    }

    /// A queued save writes on the next pass and reports as a save while it waits.
    #[test]
    fn a_queued_save_writes_in_the_next_pass_and_is_reported_as_saving() {
        let (mut app, written) = app();
        app.run("file.new", json!({ "width": 4, "height": 4, "name": "Untitled-1" })).unwrap();
        app.run("layer.new.layer", json!({})).unwrap();
        let doc = app.session.active().unwrap().doc.id;
        assert!(!app.saving());
        app.queue_deferred_save(doc, "deferred.psd".into(), &Default::default(), false);
        assert!(app.saving(), "a queued save counts as saving, as a worker's does");
        assert_eq!(queued(&app)[0].0, "Preparing PSD…");
        run_pass(&mut app, Default::default());
        assert!(!app.saving());
        assert_eq!(*written.borrow(), ["deferred.psd"]);
        let st = app.session.active().unwrap();
        assert_eq!(st.path.as_deref(), Some("deferred.psd"));
    }

    /// The pass that runs the work and the one after it drop their input: a click aimed
    /// at the notice must not land on what appears under it.
    #[test]
    fn the_passes_around_the_work_drop_their_input() {
        let (mut app, _written) = app();
        app.run("file.new", json!({ "width": 4, "height": 4, "name": "Untitled-1" })).unwrap();
        let doc = app.session.active().unwrap().doc.id;
        app.queue_deferred_save(doc, "input.psd".into(), &Default::default(), false);
        let mut input = egui::RawInput::default();
        input.events.push(egui::Event::Key { key: egui::Key::B, physical_key: None, pressed: true, repeat: false, modifiers: Default::default() });
        let tool_before = app.ui.tool;
        run_pass(&mut app, input);
        assert_eq!(app.ui.tool, tool_before, "the work pass's input is dropped");
        let mut after = egui::RawInput::default();
        after.events.push(egui::Event::Key { key: egui::Key::E, physical_key: None, pressed: true, repeat: false, modifiers: Default::default() });
        run_pass(&mut app, after);
        assert_eq!(app.ui.tool, tool_before, "the settling pass's input is dropped too");
        run_pass(&mut app, Default::default());
    }

    /// The real frame (`logic_frame` + `ui_frame`, the runtime's input hook
    /// between passes), warmed up and holding `app`: the shortcut path is the
    /// production one — fired commands are recorded before the pass and
    /// dispatched after [`tick`] in the next frame's logic. Each returned
    /// harness step also refreshes the input hook, as eframe's does.
    fn frames(app: Box<PhotocraftApp>) -> egui_kittest::Harness<'static, Box<PhotocraftApp>> {
        use crate::app::framework::BuildApp;
        let ctx = app.ctx().clone();
        let mut h = egui_kittest::Harness::builder().with_size(egui::vec2(1440.0, 900.0)).with_context(ctx).build_app(
            |ui, app: &mut PhotocraftApp| {
                let mut frame = eframe::Frame::_new_kittest();
                app.logic_frame(ui.ctx(), &mut frame);
                app.ui_frame(ui, &mut frame);
            },
            app,
        );
        steps(&mut h, 8);
        h
    }

    /// `n` frame steps, refreshing the input hook between passes as eframe's
    /// raw input hook does.
    fn steps(h: &mut egui_kittest::Harness<'static, Box<PhotocraftApp>>, n: usize) {
        for _ in 0..n {
            h.step();
            let ctx = h.ctx.clone();
            h.state_mut().framework_before_input(&ctx);
        }
    }

    /// A control: with no work queued the same input reaches the save — the
    /// driver itself is live, so the drop test proves the dropping, not a dead
    /// driver.
    #[test]
    fn ctrl_s_saves_when_no_work_is_queued() {
        let (mut app, written) = app();
        app.run("file.new", json!({ "width": 64, "height": 48, "name": "Untitled-1" })).unwrap();
        app.run("layer.new.layer", json!({})).unwrap();
        app.save_as(Some("direct.psd".into())).unwrap();
        assert_eq!(*written.borrow(), ["direct.psd"], "the naming save wrote");
        *written.borrow_mut() = Vec::new();
        let mut h = frames(app);
        for event in ctrl_s() {
            h.event(event);
        }
        steps(&mut h, 2);
        assert_eq!(*written.borrow(), ["direct.psd"], "Ctrl+S saved again with nothing queued");
    }

    /// The Ctrl+S shortcut's events.
    fn ctrl_s() -> Vec<egui::Event> {
        vec![
            egui::Event::ModifiersChanged(egui::Modifiers { ctrl: true, command: true, ..egui::Modifiers::NONE }),
            egui::Event::Key {
                key: egui::Key::S,
                physical_key: Some(egui::Key::S),
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers { ctrl: true, command: true, ..egui::Modifiers::NONE },
            },
        ]
    }

    /// Input arriving during the notice-settle period starts nothing: with a
    /// backlog of large saves queued, a Ctrl+S must not queue a second save or
    /// write again while the notice is up (#43/#45 round 2). A ten-item
    /// backlog keeps the queue busy across the event frames whatever the
    /// runner's frame pacing.
    #[test]
    fn ctrl_s_during_the_settle_wait_starts_no_second_save() {
        let (mut app, written) = app();
        app.run("file.new", json!({ "width": 64, "height": 48, "name": "Untitled-1" })).unwrap();
        app.run("layer.new.layer", json!({})).unwrap();
        app.save_as(Some("direct.psd".into())).unwrap();
        *written.borrow_mut() = Vec::new();
        let mut h = frames(app);
        // Queue a backlog of large saves now: the notice is up across the
        // event frames and nothing may start from the keys while it is.
        let doc = h.state().session.active().unwrap().doc.id;
        for n in 0..10 {
            h.state_mut().queue_deferred_save(doc, format!("deferred-{n}.psd"), &Default::default(), false);
        }
        assert!(h.state().saving(), "the large saves are queued");
        for event in ctrl_s() {
            h.event(event);
        }
        steps(&mut h, 2);
        assert!(!written.borrow().contains(&"direct.psd".to_owned()), "Ctrl+S started a second save during the notice: {:?}", *written.borrow());
        assert!(!queued(h.state()).is_empty(), "the backlog spans the event frames");
        // The backlog itself still drains once the settles are up.
        for _ in 0..60 {
            std::thread::sleep(NOTICE_SETTLE);
            steps(&mut h, 2);
            if queued(h.state()).is_empty() {
                break;
            }
        }
        assert!(queued(h.state()).is_empty(), "the backlog drains");
        assert_eq!(written.borrow().iter().filter(|p| p.starts_with("deferred-")).count(), 10, "every deferred save ran: {:?}", *written.borrow());
        assert!(!written.borrow().contains(&"direct.psd".to_owned()), "Ctrl+S never started a second save: {:?}", *written.borrow());
    }

    /// A tool letter during the notice must not edit the document under it:
    /// the same event that a saved-again Ctrl+S is (correctly) refused for,
    /// reaches the tool switch while the notice is up (#43/#45 round 2).
    #[test]
    fn a_tool_letter_during_the_notice_switches_no_tool() {
        let (mut app, _written) = app();
        app.run("file.new", json!({ "width": 64, "height": 48, "name": "Untitled-1" })).unwrap();
        app.run("layer.new.layer", json!({})).unwrap();
        let mut h = frames(app);
        let doc = h.state().session.active().unwrap().doc.id;
        for n in 0..10 {
            h.state_mut().queue_deferred_save(doc, format!("deferred-{n}.psd"), &Default::default(), false);
        }
        let tool_before = h.state().ui.tool;
        assert_ne!(tool_before, crate::state::Tool::Brush, "the test needs a tool the B key would change away from");
        h.event(egui::Event::Key { key: egui::Key::B, physical_key: Some(egui::Key::B), pressed: true, repeat: false, modifiers: egui::Modifiers::NONE });
        steps(&mut h, 2);
        assert_eq!(h.state().ui.tool, tool_before, "no tool switch while the notice is up");
        // The backlog still drains and the B key is simply gone with it.
        for _ in 0..60 {
            std::thread::sleep(NOTICE_SETTLE);
            steps(&mut h, 2);
            if queued(h.state()).is_empty() {
                break;
            }
        }
        assert!(queued(h.state()).is_empty(), "the backlog drains");
        assert_eq!(h.state().ui.tool, tool_before, "the dropped letter is not delivered after the notice either");
    }

    /// The deterministic settle seam: the production notice waits
    /// [`NOTICE_SETTLE`] of wall clock, and a single harness pass can take
    /// longer than that (a pass carrying key events measured ~360 ms), so no
    /// reset of a past timestamp can hold the notice across a chosen pass.
    /// Holding instead stamps the head item an hour in the future —
    /// `elapsed()` saturates to zero, so every pass holds however slow it is
    /// — and draining stamps it past the settle, so the very next logic pass
    /// runs it. No sleeps.
    #[cfg(test)]
    fn hold_the_notice(app: &mut PhotocraftApp) {
        if let Some(work) = app.web_work.queue.first_mut() {
            work.queued_at = web_time::Instant::now() + std::time::Duration::from_secs(3600);
        }
    }

    /// The drain half of the seam: the head item's settle is due.
    #[cfg(test)]
    fn make_the_head_due(app: &mut PhotocraftApp) {
        if let Some(work) = app.web_work.queue.first_mut() {
            work.queued_at = web_time::Instant::now() - NOTICE_SETTLE - std::time::Duration::from_secs(3600);
        }
    }

    /// A tool letter recorded while the notice is up must not switch tools at
    /// the frame boundary: with one deferred item left, the pass that drains
    /// the queue runs before `shortcuts::handle`, so the handler can no longer
    /// tell from queue occupancy alone that the recorded letter belonged to
    /// the notice (#43/#45 round 3). The open itself must complete, the letter
    /// must not switch on the completion frame nor replay on the frame after
    /// it, and a fresh press after input resumes must still switch.
    #[test]
    fn a_tool_letter_recorded_under_the_notice_switches_no_tool_at_the_frame_boundary() {
        let (mut app, _written) = app();
        app.run("file.new", json!({ "width": 64, "height": 48, "name": "Untitled-1" })).unwrap();
        app.run("layer.new.layer", json!({})).unwrap();
        let psd = {
            let mut probe = PhotocraftApp::new(
                photocraft_engine::Session::new(),
                crate::Services {
                    export: Some(Box::new(|doc, path, _| {
                        photocraft_io::export(doc, path, &Default::default()).map(|r| (r.bytes, r.warnings)).map_err(|e| e.to_string())
                    })),
                    write: Some(Box::new(|_, _| Ok(()))),
                    ..Default::default()
                },
            );
            probe.run("file.new", json!({ "width": 8, "height": 6, "name": "queued" })).unwrap();
            let bytes = Rc::new(RefCell::new(Vec::new()));
            let b = bytes.clone();
            probe.services.write = Some(Box::new(move |_, data| {
                *b.borrow_mut() = data.to_vec();
                Ok(())
            }));
            probe.save_as(Some("queued.psd".into())).unwrap();
            bytes.borrow().clone()
        };
        // Exactly one deferred open, queued after the warm-up: the harness's
        // warm-up passes must not drain it, so the deterministic seam starts
        // here — every pass before the drain has the head item's age reset to
        // zero (held notice), and the drain pass alone has it past the settle.
        let mut h = frames(app);
        let tool_before = h.state().ui.tool;
        assert_ne!(tool_before, crate::state::Tool::Brush, "the test needs a tool the B key would change away from");
        queue_open(h.state_mut(), "queued.psd".into(), psd, None, None, None);
        hold_the_notice(h.state_mut());
        steps(&mut h, 1); // the notice's first painted pass
        assert_eq!(queued(h.state()).len(), 1, "the notice holds the open");
        // A B tap while the notice is up (the `shortcut_dispatch::tests::tap`
        // shape: modifiers, press and release), its pass under the held
        // notice, and then — with no spare frame, as in the browser, whose
        // next logic pass after the key's is the one that drains — the drain.
        h.event(egui::Event::ModifiersChanged(egui::Modifiers::NONE));
        h.event(egui::Event::Key { key: egui::Key::B, physical_key: Some(egui::Key::B), pressed: true, repeat: false, modifiers: egui::Modifiers::NONE });
        h.event(egui::Event::Key { key: egui::Key::B, physical_key: Some(egui::Key::B), pressed: false, repeat: false, modifiers: egui::Modifiers::NONE });
        h.event(egui::Event::ModifiersChanged(egui::Modifiers::NONE));
        steps(&mut h, 1); // the letter's pass: the notice is up, the fired command is recorded
        assert_eq!(queued(h.state()).len(), 1, "the notice spans the letter's pass");
        // The deterministic seam: the very next logic pass drains the queue.
        make_the_head_due(h.state_mut());
        steps(&mut h, 1);
        {
            let st = h.state().session.active().expect("the deferred open completed");
            assert_eq!(st.doc.name, "queued.psd");
            assert_eq!((st.doc.size.width, st.doc.size.height), (8, 6));
        }
        assert!(queued(h.state()).is_empty(), "the one queued item drained");
        assert_eq!(h.state().ui.tool, tool_before, "no tool switch on the completion frame");
        // A second B the user pressed as the document appeared: the browser
        // delivers it to the input-discard pass after the block. It must not
        // replay there, nor on the passes its fired command can still reach
        // the handler from (a held-back press replays one pass later).
        h.event(egui::Event::Key { key: egui::Key::B, physical_key: Some(egui::Key::B), pressed: true, repeat: false, modifiers: egui::Modifiers::NONE });
        h.event(egui::Event::Key { key: egui::Key::B, physical_key: Some(egui::Key::B), pressed: false, repeat: false, modifiers: egui::Modifiers::NONE });
        steps(&mut h, 3);
        assert_eq!(h.state().ui.tool, tool_before, "the letter does not replay after the notice");
        for _ in 0..=30 {
            if !owns_input(h.state()) {
                break;
            }
            steps(&mut h, 1);
        }
        assert!(!owns_input(h.state()), "settling completes without input");
        // Control: a fresh press after input has fully resumed still switches
        // (the tap shape, then the frames that take the key and run its command).
        h.event(egui::Event::ModifiersChanged(egui::Modifiers::NONE));
        h.event(egui::Event::Key { key: egui::Key::B, physical_key: Some(egui::Key::B), pressed: true, repeat: false, modifiers: egui::Modifiers::NONE });
        h.event(egui::Event::Key { key: egui::Key::B, physical_key: Some(egui::Key::B), pressed: false, repeat: false, modifiers: egui::Modifiers::NONE });
        h.event(egui::Event::ModifiersChanged(egui::Modifiers::NONE));
        steps(&mut h, 5);
        assert_eq!(h.state().ui.tool, crate::state::Tool::Brush, "a fresh B after input resumes switches");
    }

    #[test]
    fn the_notice_and_input_settle_end_together_without_new_input() {
        use egui::accesskit::Role;
        use egui_kittest::kittest::{NodeT as _, Queryable};

        let (mut app, written) = app();
        app.run("file.new", json!({ "width": 400, "height": 300 })).unwrap();
        let ctx = app.ctx().clone();
        let mut h = egui_kittest::Harness::builder().with_context(ctx).with_size(egui::vec2(1440.0, 900.0)).build_eframe(move |_| app);
        h.run_steps(8);
        let before = h.state().ui.tool;
        assert_ne!(before, crate::state::Tool::Brush);
        let pointer = h.state().last_canvas_rect.center();
        h.hover_at(pointer);
        h.step();
        let doc = h.state().session.active().unwrap().doc.id;
        h.state_mut().queue_deferred_save(doc, "ready.psd".into(), &Default::default(), false);
        hold_the_notice(h.state_mut());
        h.step();
        let visible = |h: &egui_kittest::Harness<Box<PhotocraftApp>>| {
            h.query_all_by_role(Role::Label).any(|n| n.accesskit_node().label().as_deref() == Some("Processing locally in your browser"))
        };
        assert!(visible(&h), "the queued operation has painted its notice");
        make_the_head_due(h.state_mut());
        h.step();
        assert!(queued(h.state()).is_empty());
        assert_eq!(*written.borrow(), ["ready.psd"]);
        assert!(owns_input(h.state()), "input is still settling after the operation completed");
        for _ in 0..=30 {
            assert_eq!(visible(&h), owns_input(h.state()), "the painted notice must track input readiness");
            if !visible(&h) {
                break;
            }
            assert!(h.ctx.has_requested_repaint(), "settling must keep scheduling frames without input");
            h.step();
        }
        assert!(!visible(&h) && !owns_input(h.state()), "idle repaints must finish settling: notice={}, remaining={}", visible(&h), h.state().web_work.settle);
        let zoom = h.state().current_zoom();
        h.event_modifiers(
            egui::Event::MouseWheel {
                source: egui::MouseWheelSource::Unknown,
                unit: egui::MouseWheelUnit::Line,
                delta: egui::vec2(0.0, 1.0),
                phase: egui::TouchPhase::Move,
                modifiers: egui::Modifiers::ALT,
            },
            egui::Modifiers::ALT,
        );
        h.key_press(egui::Key::B);
        h.step();
        assert_ne!(h.state().current_zoom(), zoom, "the first fresh canvas gesture must zoom");
        h.run_steps(2);
        assert_eq!(h.state().ui.tool, crate::state::Tool::Brush, "the first fresh B must switch tools");
    }

    #[test]
    fn a_long_operation_saturates_settle_before_the_count_can_wrap() {
        let (mut app, _) = app();
        app.web_work.queue.push(Deferred {
            label: "Test work".into(),
            name: String::new(),
            bytes: None,
            save: None,
            queued_at: web_time::Instant::now() - std::time::Duration::from_secs(64),
            run: Box::new(|_, _| {}),
        });
        run_pass(&mut app, Default::default());
        assert_eq!(app.web_work.settle, 30, "64 seconds would wrap a narrowed pass count to zero");
    }

    /// The notice's own frame, as a user sees it: the title, the file line, the bar and the
    /// local-only note are in the pass's accessibility tree (`ui.screenshot`-equivalent
    /// evidence, per the accessibility standard), and no cancel is offered.
    #[test]
    fn the_notice_shows_its_texts_and_no_cancel() {
        use egui::accesskit::Role;
        use egui_kittest::Harness;
        use egui_kittest::kittest::{NodeT as _, Queryable};
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.run("file.new", json!({ "width": 4, "height": 4, "name": "Untitled-1" })).unwrap();
        crate::theme::install_fonts(app.ctx());
        crate::theme::apply(app.ctx(), &crate::theme::AppTheme::pro());
        queue_open(&mut app, "shirt-mockup.psd".into(), vec![0; 9 * 1024 * 1024], None, None, None);
        let mut h = Harness::builder()
            .with_context(app.ctx().clone())
            .with_size(egui::vec2(1440.0, 900.0))
            .build_ui_state(|ui, app: &mut Box<PhotocraftApp>| overlay(app, ui), app);
        h.run_steps(2);
        let texts = |h: &Harness<Box<PhotocraftApp>>| {
            h.query_all_by_role(Role::Label).map(|n| n.accesskit_node().label().unwrap_or_default().to_string()).collect::<Vec<_>>()
        };
        let shown = texts(&h);
        assert!(shown.iter().any(|t| t.contains("Opening document")), "the title: {shown:?}");
        assert!(shown.iter().any(|t| t.contains("shirt-mockup.psd")), "the file line: {shown:?}");
        assert!(shown.iter().any(|t| t.contains("Processing locally in your browser")), "the note: {shown:?}");
        assert!(!shown.iter().any(|t| t.eq_ignore_ascii_case("cancel")), "no cancel is offered: {shown:?}");
        let _ = Role::ProgressIndicator;
    }

    /// The labels the production notice ([`overlay`]) puts in its pass's accessibility tree.
    fn notice_texts(app: Box<PhotocraftApp>) -> Vec<String> {
        use egui::accesskit::Role;
        use egui_kittest::kittest::{NodeT as _, Queryable};
        crate::theme::install_fonts(app.ctx());
        crate::theme::apply(app.ctx(), &crate::theme::AppTheme::pro());
        let mut h = egui_kittest::Harness::builder()
            .with_context(app.ctx().clone())
            .with_size(egui::vec2(1440.0, 900.0))
            .build_ui_state(|ui, app: &mut Box<PhotocraftApp>| overlay(app, ui), app);
        h.run_steps(2);
        h.query_all_by_role(Role::Label).map(|n| n.accesskit_node().label().unwrap_or_default().to_string()).collect()
    }

    /// A deferred save's notice names the file and no size: only an estimate exists before the
    /// write, and it can be several times the file on disk. PSD, PSB and other formats alike.
    #[test]
    fn a_deferred_saves_notice_shows_the_file_name_and_no_size() {
        for name in ["big.psd", "big.psb", "big.png", "big.tif"] {
            let (mut app, _written) = app();
            app.run("file.new", json!({ "width": 4, "height": 4, "name": "Untitled-1" })).unwrap();
            let doc = app.session.active().unwrap().doc.id;
            app.queue_deferred_save(doc, name.into(), &Default::default(), false);
            let shown = notice_texts(app);
            assert!(shown.iter().any(|t| t == name), "{name}: the file line is the bare name: {shown:?}");
            assert!(!shown.iter().any(|t| t.contains("MB")), "{name}: no size is shown: {shown:?}");
        }
    }

    /// A deferred open's notice keeps the input file's real size, in the decimal-MB convention.
    #[test]
    fn a_deferred_opens_notice_keeps_the_actual_input_size() {
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        queue_open(&mut app, "shirt-mockup.psd".into(), vec![0; 12_600_000], None, None, None);
        let shown = notice_texts(app);
        assert!(shown.iter().any(|t| t == "shirt-mockup.psd  (13 MB)"), "the real byte count, in MB: {shown:?}");
    }

    /// The filename-only notice stays up through the settling phase, after the work has run.
    #[test]
    fn a_saves_filename_only_notice_persists_through_settling() {
        let (mut app, written) = app();
        app.run("file.new", json!({ "width": 4, "height": 4, "name": "Untitled-1" })).unwrap();
        let doc = app.session.active().unwrap().doc.id;
        app.queue_deferred_save(doc, "settling.psd".into(), &Default::default(), false);
        run_pass(&mut app, Default::default());
        assert_eq!(*written.borrow(), ["settling.psd"], "the work ran");
        assert!(queued(&app).is_empty() && owns_input(&app), "only settling remains");
        let shown = notice_texts(app);
        assert!(shown.iter().any(|t| t == "settling.psd"), "the settling notice names the file only: {shown:?}");
        assert!(!shown.iter().any(|t| t.contains("MB")), "no size while settling: {shown:?}");
    }

    /// Queued work waits out the settle first: the notice is on screen before the
    /// block, whatever frame scheduling the browser does.
    #[test]
    fn queued_work_waits_out_its_settle_before_running() {
        let (mut app, written) = app();
        app.run("file.new", json!({ "width": 4, "height": 4, "name": "Untitled-1" })).unwrap();
        let doc = app.session.active().unwrap().doc.id;
        app.queue_deferred_save(doc, "settled.psd".into(), &Default::default(), false);
        let ctx = app.ctx().clone();
        crate::testing::run_ui(&ctx, Default::default(), |ui| tick_with(&mut app, ui.ctx(), std::time::Duration::from_secs(1)));
        assert_eq!(queued(&app).len(), 1, "the work waits while its settle is not up");
        assert!(written.borrow().is_empty());
        crate::testing::run_ui(&ctx, Default::default(), |ui| tick_with(&mut app, ui.ctx(), std::time::Duration::ZERO));
        assert!(queued(&app).is_empty(), "it runs once the settle is up");
        assert_eq!(*written.borrow(), ["settled.psd"]);
    }

    /// A failed queued save reports its error and clears the queue.
    #[test]
    fn a_failed_queued_save_reports_and_clears() {
        let (mut app, _written) = app();
        app.run("file.new", json!({ "width": 4, "height": 4, "name": "Untitled-1" })).unwrap();
        app.run("layer.new.layer", json!({})).unwrap();
        let doc = app.session.active().unwrap().doc.id;
        app.services.write = Some(Box::new(|_, _| Err("disk full".into())));
        app.queue_deferred_save(doc, "fails.psd".into(), &Default::default(), false);
        run_pass(&mut app, Default::default());
        assert!(queued(&app).is_empty());
        assert!(app.ui.status.contains("Save failed"), "the failure is reported: {}", app.ui.status);
        assert!(app.session.active().unwrap().is_dirty(), "nothing was saved");
    }
}
