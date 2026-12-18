//! The web build's Save As asks for the download's name in the editor (#45):
//! the browser's own save dialog can't be shown from a page, so without this
//! the suggested name downloaded at once, with no way to name the file or back
//! out before the (long) encode.
//!
//! A save parked here ([`SaveNameAsk`]) holds the save's continuation; the
//! hosted form ([`KEY`]) edits the name, initialized from the document, and OK
//! normalizes the extension exactly once ([`normalized_download_name`]) before
//! the continuation runs — nothing is encoded or downloaded until then. Cancel
//! drops the save ([`cancel`]). The desktop keeps its platform save dialogs:
//! the host opts in through [`crate::Services::save_name_dialog`].

use craft::ui::contract::{Bind, Show as _};
use craft::ui::display::{Shade, Text};
use craft::ui::patterns::form_dialogs::{DialogFields, Param, ParamDialog, ParamKind, ParamResult};
use craft::ui::runtime::env::Label;
use serde_json::{Value, json};

use crate::PhotocraftApp;

/// The hosted form's key (the "command" its family owns).
pub const KEY: &str = "file.downloadName";

/// What a save waiting on the name form keeps: its continuation and the
/// extension of the format the save already chose.
pub(crate) struct SaveNameAsk {
    /// The save's continuation, run with the confirmed name as the file
    /// dialog's answer would run it.
    pub(crate) then: SaveThen,
    /// The chosen format's extension, lowercase: the saved name's extension,
    /// whatever was typed (the format the save already selected is kept).
    pub(crate) extension: String,
}

/// A parked save's continuation: the name it is run with is the download's.
pub(crate) type SaveThen = Box<dyn FnOnce(&mut PhotocraftApp, String) -> Result<Value, String>>;

/// Whether the hosted name form is open.
pub(crate) fn open(app: &PhotocraftApp) -> bool {
    app.save_name.is_some()
}

/// The extension of `name` (a file name or path), lowercase, when it has one.
fn extension_of(name: &str) -> Option<String> {
    std::path::Path::new(name).extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).filter(|e| !e.is_empty())
}

/// Ask for the download's name in the editor, parking `then` (the save's
/// continuation) until the form is answered; returns what `ask_file` returns
/// for a save dialog. Refuses while another name form is open.
pub(crate) fn ask(
    app: &mut PhotocraftApp,
    suggested: &str,
    then: impl FnOnce(&mut PhotocraftApp, String) -> Result<Value, String> + 'static,
) -> Result<Value, String> {
    if app.save_name.is_some() {
        return Err("a file dialog is already open".into());
    }
    let shown = crate::file_open::display_name(suggested);
    let extension = extension_of(&shown).unwrap_or_else(|| "psd".into());
    let initial = shown.clone();
    let row_extension = extension.clone();
    app.save_name = Some(SaveNameAsk { then: Box::new(then), extension });
    let fields = DialogFields::new();
    crate::dialogs::params::open_param_unsaved(app, KEY, fields, Value::Null, move |fields| {
        ParamDialog::command(
            KEY,
            tl!("Save As").to_owned(),
            vec![Param::new("name", tl!("File name:"), ParamKind::text(initial.clone())).select_on_focus(), type_row(row_extension.clone())],
        )
        .values(Bind::bound(fields))
    });
    Ok(json!({ "fileDialog": "save" }))
}

/// The read-only row naming the format the save already chose, so a typed
/// extension can't look like it changes it.
fn type_row(extension: String) -> Param {
    let label = format!("{} ({})", format_name(&extension), dot(&extension));
    Param::custom("type", tl!("Save as type:").to_owned(), move |ui, _fields, _cx| {
        ui.horizontal(|ui| {
            Text::new(label.clone()).shade(Shade::Muted).show(ui);
        })
        .response
    })
}

/// The extension with its leading dot, or an empty string.
fn dot(extension: &str) -> String {
    if extension.is_empty() { String::new() } else { format!(".{extension}") }
}

/// The format's own name for its extension, as the menus name it.
fn format_name(extension: &str) -> String {
    match extension {
        "psd" | "psb" => tl!("Photoshop").to_owned(),
        "png" => tl!("PNG").to_owned(),
        "jpg" | "jpeg" => tl!("JPEG").to_owned(),
        "tif" | "tiff" => tl!("TIFF").to_owned(),
        "webp" => tl!("WebP").to_owned(),
        "pcraft" => tl!("PhotoCraft").to_owned(),
        "ora" => tl!("OpenRaster").to_owned(),
        other => other.to_owned(),
    }
}

/// The extensions a typed name may fold into the chosen format: the formats
/// the editor saves and exports. Any other dotted tail is part of the stem,
/// not an extension (#43/#45 round 2): `shirt.v2` names version two of
/// `shirt`, so the PSD save is `shirt.v2.psd`.
fn is_format_extension(tail: &str) -> bool {
    matches!(tail.to_ascii_lowercase().as_str(), "psd" | "psb" | "png" | "jpg" | "jpeg" | "tif" | "tiff" | "webp" | "pcraft" | "ora")
}

/// The stem `typed` names once its format extension is folded away: the part
/// before the last dot when that dot separates a format extension (in any
/// case), the whole name when it doesn't — a dotted stem the format doesn't
/// own stays in the name — and nothing for a name that is only the extension
/// ("." + a format extension, as a dot file).
fn stem_of(typed: &str) -> &str {
    let typed = typed.trim();
    match typed.rsplit_once('.') {
        Some((head, tail)) if is_format_extension(tail) => head,
        // ".psd": no dot-separated stem, so nothing to keep.
        Some((head, _)) if head.is_empty() => "",
        None => typed,
        // "shirt.v2": not a format extension, so the dots belong to the stem.
        Some(_) => typed,
    }
}

/// The name the download takes: the typed text's stem with `extension` added
/// exactly once. A typed extension of the same format (in any case) folds to
/// the lowercase one; a typed extension of another format is replaced by the
/// selected format's — the browser's export follows the name's extension, so a
/// typed ".png" must not silently turn the layered save chosen into a flat
/// export. A dotted stem that is not a format extension keeps its dots
/// (`shirt.v2` saves as `shirt.v2.psd`). Empty `extension` keeps the typed
/// name as it is.
pub fn normalized_download_name(typed: &str, extension: &str) -> String {
    let stem = stem_of(typed);
    if extension.is_empty() {
        return stem.to_owned();
    }
    format!("{stem}.{extension}")
}

/// Why `typed` cannot name a download, when it can't: blank, a path rather than
/// a name, a control character, a name that is only dots, or a name whose stem
/// (once its extension is folded away) is empty.
pub fn invalid_download_name(typed: &str) -> Option<&'static str> {
    let typed = typed.trim();
    if typed.is_empty() {
        return Some("the name is empty");
    }
    if typed.contains(['/', '\\']) {
        return Some("the name cannot contain a slash or backslash");
    }
    if typed.chars().any(|c| c.is_control()) {
        return Some("the name cannot contain control characters");
    }
    if typed.trim_end_matches('.').is_empty() {
        return Some("the name cannot be only dots");
    }
    if stem_of(typed).is_empty() {
        return Some("the name needs something before its extension");
    }
    None
}

/// The held-OK check: a name that can't be used keeps the form open.
pub(crate) fn check(_app: &mut PhotocraftApp, result: &ParamResult) -> Result<(), Label> {
    let typed = result.fields.text("name").unwrap_or_default();
    match invalid_download_name(typed) {
        Some(why) => Err(Label::from(why.to_owned())),
        None => Ok(()),
    }
}

/// OK: normalize the typed name once and run the parked save with it, reporting
/// its errors like the file dialog's answer does.
pub(crate) fn run(app: &mut PhotocraftApp, _ctx: &egui::Context, result: ParamResult) {
    let Some(ask) = app.save_name.take() else { return };
    let typed = result.fields.text("name").unwrap_or_default().to_owned();
    let name = normalized_download_name(&typed, &ask.extension);
    match (ask.then)(app, name) {
        Ok(_) => {}
        Err(e) if e == crate::file_dialog::CANCELLED => {}
        Err(e) => {
            app.ui.status = e;
            app.ui.status_error = true;
        }
    }
}

/// Cancel (and any close that is not OK): the parked save is dropped, nothing
/// is encoded or downloaded.
pub(crate) fn cancel(app: &mut PhotocraftApp, _ctx: &egui::Context, _id: craft::ui::dialog::DialogId) {
    app.save_name = None;
    app.ui.status = tl!("Save canceled").into();
    app.ui.status_error = false;
}

/// Whether the family owns the dialog `key`.
pub(crate) fn owns(key: &str) -> bool {
    key == KEY
}

/// Park `next` on the answer of the open name form, as
/// [`PhotocraftApp::after_file_dialog`] parks one on a file dialog's answer.
/// The name form's continuation is wrapped, so `next` runs with its result.
pub(crate) fn after(app: &mut PhotocraftApp, next: impl FnOnce(&mut PhotocraftApp, Result<Value, String>) -> Result<Value, String> + 'static) -> bool {
    let Some(ask) = app.save_name.as_mut() else { return false };
    let then = std::mem::replace(&mut ask.then, Box::new(|_, _| Ok(Value::Null)));
    ask.then = Box::new(move |app, name| {
        let r = then(app, name);
        next(app, r)
    });
    true
}
