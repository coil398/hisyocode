//! 音声入力。マイクで録音し、端末内のモデルで文字にして入力欄へ入れる。

use super::*;
use hisyocode_voice::{model, record::Recorder, Size};
use std::sync::{Arc, Mutex};

type Outcome<T> = Arc<Mutex<Option<Result<T, String>>>>;

#[derive(Default)]
pub(crate) struct VoiceState {
    capture: Option<(VoiceSelection, Capture)>,
    download: Option<(Size, Arc<model::Progress>, Outcome<()>)>,
}

impl VoiceState {
    pub(crate) fn recording(&self) -> bool {
        matches!(self.capture, Some((_, Capture::Recording(_))))
    }

    /// 取得中のモデルと進み具合（%）。
    pub(crate) fn downloading(&self) -> Option<(Size, u32)> {
        self.download.as_ref().map(|(size, progress, _)| (*size, progress.percent()))
    }
}

fn take<T>(slot: &Outcome<T>) -> Option<Result<T, String>> {
    slot.lock().unwrap_or_else(|error| error.into_inner()).take()
}

impl RootView {
    pub(crate) fn voice_downloading(&self) -> Option<(Size, u32)> {
        self.voice.downloading()
    }

    pub(crate) fn voice_size(&self) -> Size {
        Size::from_id(&self.fill.prefs.voice.model)
    }

    pub(crate) fn voice_model_installed(&self, size: Size) -> bool {
        size.installed(&hisyocode_core::sys::home_dir())
    }

    /// 録音の開始と、停止して文字にすることを切り替える。
    pub(crate) fn toggle_voice(&mut self) -> Result<(), String> {
        let selection = self.voice_selection();
        if let Some((owner, capture)) = self.voice.capture.take() {
            if owner == selection {
                if let Capture::Recording(recorder) = capture {
                    let size = self.voice_size();
                    let (language, vocabulary) = (self.fill.prefs.voice.language.clone(), self.fill.prefs.voice.vocabulary.clone());
                    let job = refresh::ThreadJob::spawn("voice.transcribe", move || {
                        let started = Instant::now();
                        let result = recorder.finish().and_then(|pcm| {
                            hisyocode_voice::transcribe(&hisyocode_core::sys::home_dir(), size, &pcm, &language, &vocabulary)
                        });
                        log_result("voice.transcribe", started, result.is_ok());
                        result
                    }).map_err(|_| "文字起こしができませんでした")?;
                    self.voice.capture = Some((owner, Capture::Transcribing(job)));
                    self.voice_note("文字にしています");
                } else {
                    self.voice_note("録音をキャンセルしました");
                }
                return Ok(());
            }
        }
        self.voice_conversation.stop_speech();
        if !self.voice_model_installed(self.voice_size()) {
            return Err("文字起こしのモデルを取得していません".into());
        }
        let job = refresh::ThreadJob::spawn("voice.record", move || {
            let started = Instant::now();
            let result = Recorder::start();
            log_result("voice.record", started, result.is_ok());
            result
        }).map_err(|_| "録音を始められませんでした")?;
        self.voice.capture = Some((selection, Capture::Starting(job)));
        self.voice_note("マイクを開いています");
        Ok(())
    }

    fn voice_note(&mut self, note: &'static str) {
        if self.voice_conversation.open {
            self.voice_conversation.notice = Some(note);
        } else {
            self.fill.note(note);
        }
    }

    pub(in crate::root) fn voice_capture_active(&self) -> bool {
        self.voice.capture.is_some()
    }

    pub(in crate::root) fn cancel_voice_capture(&mut self) {
        self.voice.capture = None;
    }

    pub(in crate::root) fn voice_record_button(&self) -> &'static str {
        match self.voice.capture.as_ref().map(|(_, capture)| capture) {
            Some(Capture::Recording(_)) => "録音を止める",
            Some(_) => "キャンセル",
            None => "録音を始める",
        }
    }

    pub(crate) fn download_voice_model(&mut self) -> Result<(), String> {
        let size = self.voice_size();
        if self.voice.download.is_some() {
            return Err("取得中です".into());
        }
        if self.voice_model_installed(size) {
            return Err("もう取得しています".into());
        }
        let progress = Arc::new(model::Progress::default());
        let outcome: Outcome<()> = Arc::default();
        let (job_progress, slot) = (Arc::clone(&progress), Arc::clone(&outcome));
        std::thread::spawn(move || {
            let result = model::download(&hisyocode_core::sys::home_dir(), size, &job_progress);
            *slot.lock().unwrap_or_else(|error| error.into_inner()) = Some(result);
        });
        self.voice.download = Some((size, progress, outcome));
        self.fill.note("モデルの取得を始めました");
        Ok(())
    }

    pub(crate) fn set_voice_model(&mut self, size: Size) -> Result<(), String> {
        self.fill.prefs.voice.model = size.id().into();
        self.save_ui_preferences()
    }

    pub(crate) fn set_voice_language(&mut self, language: &str) -> Result<(), String> {
        self.fill.prefs.voice.language = language.into();
        self.save_ui_preferences()
    }

    pub(crate) fn set_voice_vocabulary(&mut self) -> Result<(), String> {
        self.fill.prefs.voice.vocabulary = self.palette_query().trim().to_owned();
        self.save_ui_preferences()?;
        self.fill.note("語彙を保存しました");
        Ok(())
    }

    /// 取得と文字起こしの結果を拾う。画面の更新が要るときは true。
    pub(crate) fn poll_voice(&mut self) -> bool {
        let mut changed = self.voice.download.is_some();
        if let Some((_, _, outcome)) = &self.voice.download {
            if let Some(result) = take(outcome) {
                self.voice.download = None;
                match result {
                    Ok(()) => self.fill.note("モデルを取得しました"),
                    Err(error) => self.last_error = Some(error),
                }
                changed = true;
            }
        }
        let Some((owner, capture)) = self.voice.capture.take() else { return changed };
        if owner != self.voice_selection() {
            if owner.conversation.is_none() {
                self.voice_note("録音をキャンセルしました");
            }
            return true;
        }
        match capture {
            Capture::Starting(job) => match job.poll() {
                Some(Ok(recorder)) => {
                    self.voice.capture = Some((owner, Capture::Recording(recorder)));
                    if !self.voice_conversation.open { self.focus_composer(); }
                    self.voice_note("録音を始めました");
                    true
                }
                Some(Err(error)) => {
                    let label = match error.as_str() {
                        "マイクが見つかりませんでした" => "マイクが見つかりませんでした",
                        "このマイクの形式には対応できませんでした" => "このマイクの形式には対応できませんでした",
                        error if error.starts_with("マイクを開けませんでした") => "マイクを開けませんでした",
                        _ => "録音を始められませんでした",
                    };
                    self.voice_note(label);
                    true
                }
                None => {
                    self.voice.capture = Some((owner, Capture::Starting(job)));
                    changed
                }
            },
            Capture::Transcribing(job) => match job.poll() {
                Some(Ok(text)) => {
                    self.finish_voice_transcript(owner, &text);
                    true
                }
                Some(Err(_)) => {
                    self.voice_note("文字起こしができませんでした");
                    true
                }
                None => {
                    self.voice.capture = Some((owner, Capture::Transcribing(job)));
                    changed
                }
            },
            capture => {
                self.voice.capture = Some((owner, capture));
                changed
            }
        }
    }

    pub(in crate::root) fn finish_voice_transcript(&mut self, owner: VoiceSelection, text: &str) {
        if owner != self.voice_selection() {
            return;
        }
        if text.trim().is_empty() {
            self.voice_note("音声を聞き取れませんでした");
        } else if self.voice_conversation.open {
            self.handle_voice_request(text);
        } else {
            self.composer.insert(text.trim());
            self.focus_composer();
        }
    }
}

use super::voice_conversation_ui::VoiceSelection;

enum Capture {
    Starting(refresh::ThreadJob<Recorder>),
    Recording(Recorder),
    Transcribing(refresh::ThreadJob<String>),
}

fn log_result(event: &str, started: Instant, ok: bool) {
    hisyocode_core::dlog::kv(event, &[
        ("result", if ok { "ok" } else { "failed" }),
        ("ms", &started.elapsed().as_millis().to_string()),
    ]);
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regular_voice_capture_is_canceled_with_a_notice_when_switching_conversations() {
        let first = super::super::test_session("first", "First", TurnStatus::Completed);
        let second = super::super::test_session("second", "Second", TurnStatus::Completed);
        let (first_key, second_key) = (ThreadKey::of(&first), ThreadKey::of(&second));
        let mut root = RootView::with_sessions(vec![first, second]);
        root.select_key(&first_key);
        let (tx, rx) = mpsc::channel();
        root.voice.capture = Some((root.voice_selection(), Capture::Starting(refresh::ThreadJob(rx))));
        root.select_key(&second_key);
        assert!(root.poll_voice());
        assert!(!root.voice_capture_active());
        assert_eq!(root.fill.status.as_deref(), Some("録音をキャンセルしました"));
        assert!(tx.send(Err("the capture was dropped".into())).is_err());
        assert!(root.composer.draft.is_empty());
    }
}
