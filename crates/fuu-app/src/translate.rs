//! Local translation of the shown message with PLaMo 3 Translate.
//!
//! One worker thread owns the model (loaded on first use, kept for the
//! session) and downloads it the first time, after the user agreed. Mail text
//! never leaves the computer. The translation is plain text and goes through
//! the sanitiser like any text body before the renderer sees it.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, OnceLock};

use fuu_core::model::{self, ModelFile};
use fuu_i18n::tr;
use fuu_model::{BodyPart, ParsedMessage, SafeDocument};
use slint::ComponentHandle;

use crate::tabs::MessageRef;
use crate::AppWindow;

type Key = (String, String, u32);

fn key(r: &MessageRef) -> Key {
    (r.account_id.clone(), r.folder.clone(), r.uid)
}

/// What the reader banner shows (`translate-state` in Slint).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Idle = 0,
    Downloading = 1,
    Translating = 2,
    Translated = 3,
}

enum Job {
    Download(&'static ModelFile),
    Translate { key: Key, text: String, target: &'static str, model: &'static ModelFile },
}

#[derive(Default)]
struct State {
    /// Finished translations (this session), with the language and model id.
    done: HashMap<Key, (&'static str, &'static str, Rc<SafeDocument>)>,
    /// Messages currently shown translated.
    shown: HashSet<Key>,
    /// The message being translated and its progress (0..1).
    running: Option<(Key, f32)>,
    /// Download progress (0..1) while the model is being fetched.
    downloading: Option<f32>,
    /// Translate this message once the model is in place.
    after_download: Option<(Key, String)>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
    /// The model chosen in the settings.
    static MODEL: RefCell<&'static ModelFile> = RefCell::new(model::translation_model(""));
}

/// The chosen translation model.
pub fn chosen() -> &'static ModelFile {
    MODEL.with(|m| *m.borrow())
}

/// Use the model with this id from now on (a settings change).
pub fn choose(id: &str) {
    MODEL.with(|m| *m.borrow_mut() = model::translation_model(id));
}

/// Fill the model list in the settings: size, download size, and whether it
/// is already on this computer.
pub fn show_models(ui: &AppWindow) {
    let names: Vec<slint::SharedString> = model::TRANSLATION_MODELS
        .iter()
        .map(|m| {
            let size = crate::mail::human_size(m.size);
            if model::installed(m).is_some() {
                tr!("{0} ({1}, downloaded)", m.label, size).into()
            } else {
                tr!("{0} ({1} to download)", m.label, size).into()
            }
        })
        .collect();
    ui.set_translation_model_names(slint::ModelRc::new(slint::VecModel::from(names)));
    let index = model::TRANSLATION_MODELS.iter().position(|m| m.id == chosen().id).unwrap_or(0);
    ui.set_translation_model_index(index as i32);
}

static CANCEL: OnceLock<Arc<AtomicBool>> = OnceLock::new();

fn cancel_flag() -> &'static Arc<AtomicBool> {
    CANCEL.get_or_init(|| Arc::new(AtomicBool::new(false)))
}

/// The model's code for the UI language, or None when it cannot translate
/// into it (the Translate button is then hidden).
pub fn target() -> Option<&'static str> {
    fuu_translate::target_for(fuu_i18n::language())
}

fn worker(ui: slint::Weak<AppWindow>) -> &'static Sender<Job> {
    static WORKER: OnceLock<Sender<Job>> = OnceLock::new();
    WORKER.get_or_init(|| {
        let (tx, rx) = channel::<Job>();
        let spawned = std::thread::Builder::new().name("fuu-translate".into()).spawn(move || {
            // The loaded model and its id; replaced when another one is chosen.
            let mut translator: Option<(&'static str, fuu_translate::Translator)> = None;
            for job in rx {
                match job {
                    Job::Download(model) => download(&ui, model),
                    Job::Translate { key, text, target, model } => translate(&ui, &mut translator, key, &text, target, model),
                }
            }
        });
        if let Err(e) = spawned {
            eprintln!("translate: could not start the worker: {e}");
        }
        tx
    })
}

fn on_ui(ui: &slint::Weak<AppWindow>, f: impl FnOnce(&AppWindow) + Send + 'static) {
    let ui = ui.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui.upgrade() {
            f(&ui);
        }
    });
}

fn download(ui: &slint::Weak<AppWindow>, file: &'static ModelFile) {
    let cancel = cancel_flag().clone();
    let result = (|| {
        let dir = model::models_dir().ok_or_else(|| tr!("No folder for application data").to_owned())?;
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
        let mut last = -1i32;
        let progress_ui = ui.clone();
        runtime
            .block_on(model::download(file, &dir, &cancel, |done, total| {
                // Update the banner in 0.5% steps, not on every chunk.
                let step = (done as f64 / total.max(1) as f64 * 200.0) as i32;
                if step != last {
                    last = step;
                    let fraction = step as f32 / 200.0;
                    on_ui(&progress_ui, move |ui| {
                        STATE.with(|s| s.borrow_mut().downloading = Some(fraction));
                        ui.set_translate_progress(fraction);
                    });
                }
            }))
            .map_err(|e| match e {
                model::DownloadError::Cancelled => String::new(),
                other => other.to_string(),
            })
    })();
    on_ui(ui, move |ui| {
        let next = STATE.with(|s| {
            let mut s = s.borrow_mut();
            s.downloading = None;
            s.after_download.take()
        });
        show_models(ui);
        match result {
            Ok(_) => {
                if let Some((key, text)) = next {
                    start(ui, key, text);
                }
            }
            Err(message) => {
                if !message.is_empty() {
                    crate::notify(ui, tr!("Could not download the translation model: {0}", message), true);
                }
            }
        }
        ui.invoke_body_ready();
    });
}

fn translate(
    ui: &slint::Weak<AppWindow>, translator: &mut Option<(&'static str, fuu_translate::Translator)>, key: Key, text: &str,
    target: &'static str, file: &'static ModelFile,
) {
    let cancel = cancel_flag().clone();
    let result = (|| {
        if translator.as_ref().is_none_or(|(id, _)| *id != file.id) {
            // Free the old model before loading another.
            *translator = None;
            let path = model::installed(file).ok_or_else(|| tr!("The translation model is not installed").to_owned())?;
            let loaded = fuu_translate::Translator::load(&path).map_err(|e| tr!("Could not load the translation model: {0}", e))?;
            *translator = Some((file.id, loaded));
        }
        let Some((_, translator)) = translator.as_ref() else { unreachable!() };
        let progress_key = key.clone();
        translator
            .translate(text, target, &cancel, |done, total| {
                let fraction = if total == 0 { 1.0 } else { done as f32 / total as f32 };
                let k = progress_key.clone();
                on_ui(ui, move |ui| {
                    let current = STATE.with(|s| {
                        let mut s = s.borrow_mut();
                        match &mut s.running {
                            Some((running, value)) if *running == k => {
                                *value = fraction;
                                true
                            }
                            _ => false,
                        }
                    });
                    if current {
                        ui.set_translate_progress(fraction);
                    }
                });
            })
            .map_err(|e| e.to_string())
    })();
    let cancelled = cancel.load(Ordering::Relaxed);
    on_ui(ui, move |ui| {
        STATE.with(|s| {
            let mut s = s.borrow_mut();
            s.running = None;
            if let Ok(done) = &result {
                s.done.insert(key.clone(), (target, file.id, Rc::new(document(&done.text))));
                s.shown.insert(key.clone());
            }
        });
        match result {
            Ok(done) if done.truncated => {
                crate::notify(ui, tr!("This message is long: only its beginning was translated"), false);
            }
            Ok(_) => {}
            Err(message) => {
                if !cancelled {
                    crate::notify(ui, tr!("Could not translate: {0}", message), true);
                }
            }
        }
        ui.invoke_body_ready();
    });
}

/// A translation as a document: plain text through the sanitiser's text path.
fn document(text: &str) -> SafeDocument {
    fuu_sanitiser::sanitise(&ParsedMessage { body: vec![BodyPart::Text(text.to_owned())], ..Default::default() })
}

fn start(ui: &AppWindow, key: Key, text: String) {
    let Some(target) = target() else { return };
    cancel_flag().store(false, Ordering::Relaxed);
    STATE.with(|s| s.borrow_mut().running = Some((key.clone(), 0.0)));
    ui.set_translate_progress(0.0);
    let _ = worker(ui.as_weak()).send(Job::Translate { key, text, target, model: chosen() });
}

/// The Translate button: show a cached translation, translate, or ask to
/// download the model first.
pub fn request(ui: &AppWindow, r: &MessageRef, text: &str) {
    let k = key(r);
    let busy = STATE.with(|s| {
        let s = s.borrow();
        s.running.is_some() || s.downloading.is_some()
    });
    if STATE.with(|s| s.borrow().done.get(&k).is_some_and(current)) {
        STATE.with(|s| s.borrow_mut().shown.insert(k));
        ui.invoke_body_ready();
        return;
    }
    if busy || text.trim().is_empty() {
        return;
    }
    if model::installed(chosen()).is_none() {
        STATE.with(|s| s.borrow_mut().after_download = Some((k, text.to_owned())));
        ui.set_translate_model_size(crate::mail::human_size(chosen().size).into());
        ui.set_translate_consent(true);
        return;
    }
    start(ui, k, text.to_owned());
    ui.invoke_body_ready();
}

/// The user agreed to download the model.
pub fn accept_download(ui: &AppWindow) {
    cancel_flag().store(false, Ordering::Relaxed);
    STATE.with(|s| s.borrow_mut().downloading = Some(0.0));
    ui.set_translate_progress(0.0);
    let _ = worker(ui.as_weak()).send(Job::Download(chosen()));
    ui.invoke_body_ready();
}

pub fn decline_download() {
    STATE.with(|s| s.borrow_mut().after_download = None);
}

/// Stop the download or translation in progress.
pub fn cancel(ui: &AppWindow) {
    cancel_flag().store(true, Ordering::Relaxed);
    STATE.with(|s| s.borrow_mut().after_download = None);
    ui.invoke_body_ready();
}

pub fn show_original(ui: &AppWindow, r: &MessageRef) {
    STATE.with(|s| s.borrow_mut().shown.remove(&key(r)));
    ui.invoke_body_ready();
}

/// Whether a cached translation matches the current language and model.
fn current(entry: &(&'static str, &'static str, Rc<SafeDocument>)) -> bool {
    Some(entry.0) == target() && entry.1 == chosen().id
}

/// What the reader shows for message `r`: the banner phase, its progress, and
/// the translated document when it is shown instead of the original.
pub fn view(r: &MessageRef) -> (Phase, f32, Option<SafeDocument>) {
    let k = key(r);
    STATE.with(|s| {
        let s = s.borrow();
        if let Some(fraction) = s.downloading {
            if s.after_download.as_ref().is_some_and(|(pending, _)| *pending == k) {
                return (Phase::Downloading, fraction, None);
            }
        }
        if let Some((running, fraction)) = &s.running {
            if *running == k {
                return (Phase::Translating, *fraction, None);
            }
        }
        // A translation into another language (the UI language changed since)
        // is not shown.
        match (s.shown.contains(&k), s.done.get(&k)) {
            (true, Some(entry)) if current(entry) => (Phase::Translated, 1.0, Some((*entry.2).clone())),
            _ => (Phase::Idle, 0.0, None),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translations_are_escaped_text() {
        let doc = document("<img src=x onerror=alert(1)> & <|plamo:tag|>");
        assert!(!doc.html.contains("<img"));
        assert!(doc.html.contains("&lt;img"));
        assert!(doc.resources.entries.is_empty());
        assert!(doc.remote_images.is_empty());
    }
}
