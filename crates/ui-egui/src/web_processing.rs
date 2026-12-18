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

/// One unit of deferred work: what the notice shows, and the work itself, run
/// with the app and its context once the notice has been painted.
pub(crate) struct Deferred {
    /// The notice's title line ("Opening document…", "Preparing PSD…").
    label: String,
    /// The file's display name.
    name: String,
    /// The file's size when it is known (a save shows its estimate).
    bytes: Option<u64>,
    /// A save: [`saving_for`] reports it, and the close paths wait on it as
    /// they wait on a background save.
    save: Option<DocId>,
    run: DeferredRun,
}

impl Deferred {
    /// The notice's file line: the name and, when known, its size in MB.
    fn file_line(&self) -> String {
        match self.bytes {
            Some(bytes) => crate::i18n::fmt(tl!("{name}  ({size} MB)"), &[("name", self.name.as_str()), ("size", &format!("{bytes:.0}"))]),
            None => self.name.clone(),
        }
    }
}

/// The app's deferred-work queue and its input-settling passes.
#[derive(Default)]
pub(crate) struct WebWork {
    /// Work waiting to run, one item per frame.
    queue: Vec<Deferred>,
    /// Passes left whose input is dropped (see the module docs).
    settle: u8,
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
    /// Queue the save `write_document` decided to defer: the queued work runs
    /// the write the inline path takes, then what a background save's
    /// completion does, so the close paths waiting on it move on.
    pub(crate) fn queue_deferred_save(&mut self, doc: DocId, path: String, settings: &ExportSettings, copy: bool, estimate: u64) {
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
            bytes: Some(estimate),
            save: Some(doc),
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
/// frames coming while any is left. The pass that runs the work and the one
/// after it drop their input (the module docs say why).
pub(crate) fn tick(app: &mut PhotocraftApp, ctx: &egui::Context) {
    if app.web_work.settle > 0 {
        app.web_work.settle -= 1;
        ctx.input_mut(|i| i.events.clear());
    }
    if app.web_work.queue.is_empty() {
        return;
    }
    let work = app.web_work.queue.remove(0);
    (work.run)(app, ctx);
    ctx.input_mut(|i| i.events.clear());
    app.web_work.settle = 1;
    if !app.web_work.queue.is_empty() {
        ctx.request_repaint();
    }
}

/// The processing notice over the window while deferred work is queued: the
/// head item's title, its file line and an indeterminate bar, with the
/// local-only note. No cancel is offered: the work cannot be interrupted, and
/// an inactive control would only mislead.
pub(crate) fn overlay(app: &mut PhotocraftApp, ui: &mut egui::Ui) {
    let Some(work) = app.web_work.queue.first() else { return };
    let (label, file) = (work.label.clone(), work.file_line());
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

/// Run the queue exactly as [`tick`] does, for tests: one item per call.
#[cfg(test)]
pub(crate) fn run_one(app: &mut PhotocraftApp, ctx: &egui::Context) {
    tick(app, ctx);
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
        app.queue_deferred_save(doc, "deferred.psd".into(), &Default::default(), false, 64 * 1024 * 1024);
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
        app.queue_deferred_save(doc, "input.psd".into(), &Default::default(), false, 64 * 1024 * 1024);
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

    /// A failed queued save reports its error and clears the queue.
    #[test]
    fn a_failed_queued_save_reports_and_clears() {
        let (mut app, _written) = app();
        app.run("file.new", json!({ "width": 4, "height": 4, "name": "Untitled-1" })).unwrap();
        app.run("layer.new.layer", json!({})).unwrap();
        let doc = app.session.active().unwrap().doc.id;
        app.services.write = Some(Box::new(|_, _| Err("disk full".into())));
        app.queue_deferred_save(doc, "fails.psd".into(), &Default::default(), false, 64 * 1024 * 1024);
        run_pass(&mut app, Default::default());
        assert!(queued(&app).is_empty());
        assert!(app.ui.status.contains("Save failed"), "the failure is reported: {}", app.ui.status);
        assert!(app.session.active().unwrap().is_dirty(), "nothing was saved");
    }
}
