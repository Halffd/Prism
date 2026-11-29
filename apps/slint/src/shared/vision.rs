//! Reading an image on the desktop: OCR and image description.
//!
//! Thin host over `prism_core::vision`: the panel owns no AI logic and
//! no wire rules. It resolves the image (a local path or a data URL the
//! user pasted), asks the core for the messages, streams them through
//! the same transport the chat surface uses, and shows the text that
//! comes back.
//!
//! The two jobs differ only in the instruction the core supplies, so
//! the selector is a task index and nothing else changes.

use crate::shared::{AppWindow, State};
use slint::ComponentHandle;
use prism_core::client::StreamRequest;
use prism_core::vision::{self, ReadTask};
use slint::{SharedString, VecModel};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, TryRecvError};

/// Where the image-reading panel is.
#[derive(Debug, Default)]
pub struct VisionState {
    /// Index into [`vision::ReadTask::all`].
    pub task_idx: usize,
    /// A filesystem path, or a data/remote URL to read as-is.
    pub image: String,
    /// Optional language hint for OCR.
    pub language: String,
    /// True while the request is streaming.
    pub busy: bool,
    /// One-line status for the panel.
    pub status: String,
    /// The text that came back.
    pub result: String,
    /// Receiver for the in-flight stream.
    pub rx: Option<Receiver<prism_core::client::StreamEvent>>,
}

impl VisionState {}

impl VisionState {
    /// The task currently selected.
    pub fn task(&self) -> ReadTask {
        vision::ReadTask::all()
            .get(self.task_idx)
            .copied()
            .unwrap_or(ReadTask::Ocr)
    }
}

/// The task labels, in selector order.
pub fn task_labels() -> Vec<SharedString> {
    vision::ReadTask::all()
        .iter()
        .map(|task| SharedString::from(task.label()))
        .collect()
}

/// Select a task; a running request is left alone.
pub fn select_task(ui: &AppWindow, state: &Rc<RefCell<State>>, idx: i32) {
    {
        let mut st = state.borrow_mut();
        let len = vision::ReadTask::all().len() as i32;
        st.vision.task_idx = idx.clamp(0, len - 1) as usize;
        st.vision.status = String::new();
    }
    let st = state.borrow();
    ui.set_vision_result(st.vision.result.clone().into());
    ui.set_vision_status(st.vision.status.clone().into());
}

/// Read the image and stream the answer.
///
/// The image is either a data URL (used as-is) or a path on this
/// machine, which is read and base64-encoded here: a vision request is
/// bytes on the wire, so the host resolves what the user typed.
pub fn run(ui: &AppWindow, state: &Rc<RefCell<State>>) {
    let (image_field, language, task, settings) = {
        let st = state.borrow();
        (
            st.vision.image.trim().to_string(),
            st.vision.language.trim().to_string(),
            st.vision.task(),
            st.settings.clone(),
        )
    };
    if image_field.is_empty() {
        state.borrow_mut().vision.status = "Give the image path or a data URL.".into();
        ui.set_vision_status("Give the image path or a data URL.".into());
        return;
    }
    let image = if image_field.contains("://") {
        image_field.clone()
    } else {
        match std::fs::read(&image_field) {
            Ok(bytes) => {
                let mime = match image_field.rsplit('.').next().unwrap_or("png") {
                    "jpg" | "jpeg" => "image/jpeg",
                    "webp" => "image/webp",
                    "gif" => "image/gif",
                    _ => "image/png",
                };
                format!(
                    "data:{mime};base64,{}",
                    prism_core::media::base64_encode(&bytes)
                )
            }
            Err(e) => {
                let message = format!("Cannot read {image_field}: {e}");
                state.borrow_mut().vision.status = message.clone();
                ui.set_vision_status(message.into());
                return;
            }
        }
    };

    let resolved = prism_core::providers::find(&settings.provider);
    let base_url = resolved
        .map(|provider| provider.base_url.to_owned())
        .unwrap_or_default();
    let model = if settings.model.trim().is_empty() {
        "gpt-4o".to_string()
    } else {
        settings.model.trim().to_string()
    };
    let messages = vision::read_image_messages(task, &image, Some(&language));
    let req = StreamRequest {
        base_url,
        api_key: settings.key_for(&settings.provider).trim().to_string(),
        model,
        temperature: 0.0,
        messages,
        max_tokens: None,
        top_p: None,
        frequency_penalty: None,
        presence_penalty: None,
    };

    let (tx, rx) = std::sync::mpsc::channel();
    {
        let mut st = state.borrow_mut();
        st.vision.rx = Some(rx);
        st.vision.busy = true;
        st.vision.status = format!("{}…", task.label());
        st.vision.result = String::new();
    }
    ui.set_vision_busy(true);
    ui.set_vision_status(format!("{}…", task.label()).into());
    ui.set_vision_result(SharedString::new());
    prism_core::host::spawn_stream(req, tx);
}

/// Accumulate the stream into the panel's result text.
pub fn pump(ui: &AppWindow, state: &Rc<RefCell<State>>) {
    let rx = state.borrow_mut().vision.rx.take();
    let Some(rx) = rx else { return };
    let mut keep = false;
    loop {
        match rx.try_recv() {
            Ok(prism_core::client::StreamEvent::Chunk(text)) => {
                let mut st = state.borrow_mut();
                st.vision.result.push_str(&text);
                drop(st);
                let st = state.borrow();
                ui.set_vision_result(st.vision.result.clone().into());
                keep = true;
            }
            Ok(prism_core::client::StreamEvent::Done) => {
                let (status, empty) = {
                    let mut st = state.borrow_mut();
                    st.vision.busy = false;
                    let empty = st.vision.result.trim().is_empty();
                    st.vision.status = if empty {
                        "The model returned no text.".into()
                    } else {
                        format!("{} done.", st.vision.task().label())
                    };
                    (st.vision.status.clone(), empty)
                };
                ui.set_vision_busy(false);
                ui.set_vision_status(status.into());
                if empty {
                    ui.set_vision_result(SharedString::new());
                }
                break;
            }
            Ok(prism_core::client::StreamEvent::Error(message)) => {
                let mut st = state.borrow_mut();
                st.vision.busy = false;
                st.vision.status = message.clone();
                drop(st);
                ui.set_vision_busy(false);
                ui.set_vision_status(message.into());
                break;
            }
            Ok(prism_core::client::StreamEvent::Retrying { attempt, max, delay_ms, reason }) => {
                let status = format!("retry {attempt}/{max} in {delay_ms}ms: {reason}");
                state.borrow_mut().vision.status = status.clone();
                ui.set_vision_status(status.into());
                keep = true;
            }
            Err(TryRecvError::Empty) => {
                keep = true;
                break;
            }
            Err(TryRecvError::Disconnected) => {
                let mut st = state.borrow_mut();
                st.vision.busy = false;
                st.vision.status = "The connection closed before the answer.".into();
                drop(st);
                ui.set_vision_busy(false);
                ui.set_vision_status("The connection closed before the answer.".into());
                break;
            }
        }
    }
    if keep {
        state.borrow_mut().vision.rx = Some(rx);
    }
}

/// Wire the panel's callbacks; the timer pump calls [`pump`].
pub fn init(ui: &AppWindow, state: &Rc<RefCell<State>>) {
    ui.set_vision_task_labels(slint::ModelRc::from(Rc::new(VecModel::from(task_labels()))));
    {
        let ui_w = ui.as_weak();
        let state_c = state.clone();
        ui.on_vision_task_selected(move |idx| {
            let Some(ui) = ui_w.upgrade() else { return };
            select_task(&ui, &state_c, idx);
        });
    }
    {
        let ui_w = ui.as_weak();
        let state_c = state.clone();
        ui.on_vision_run(move || {
            let Some(ui) = ui_w.upgrade() else { return };
            run(&ui, &state_c);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_task_list_matches_the_core_selector() {
        let labels = task_labels();
        assert_eq!(
            labels,
            vec![SharedString::from("OCR"), SharedString::from("Describe")]
        );
    }

    #[test]
    fn an_out_of_range_index_falls_back_to_the_first_task() {
        let state = VisionState {
            task_idx: 9,
            ..Default::default()
        };
        assert_eq!(state.task(), ReadTask::Ocr);
    }
}
