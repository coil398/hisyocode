//! 音声入力。マイクで録音し、端末内のモデルで文字にして入力欄へ入れる。

use super::*;
use hisyocode_voice::{model, record::Recorder, Size};
use std::sync::{Arc, Mutex};

type Outcome<T> = Arc<Mutex<Option<Result<T, String>>>>;

#[derive(Default)]
pub(crate) struct VoiceState {
    recorder: Option<Recorder>,
    transcribing: Option<Outcome<String>>,
    download: Option<(Size, Arc<model::Progress>, Outcome<()>)>,
}

impl VoiceState {
    pub(crate) fn recording(&self) -> bool {
        self.recorder.is_some()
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
        if let Some(recorder) = self.voice.recorder.take() {
            let pcm = recorder.finish()?;
            let size = self.voice_size();
            let (language, vocabulary) = (self.fill.prefs.voice.language.clone(), self.fill.prefs.voice.vocabulary.clone());
            let outcome: Outcome<String> = Arc::default();
            let slot = Arc::clone(&outcome);
            std::thread::spawn(move || {
                let result = hisyocode_voice::transcribe(&hisyocode_core::sys::home_dir(), size, &pcm, &language, &vocabulary);
                *slot.lock().unwrap_or_else(|error| error.into_inner()) = Some(result);
            });
            self.voice.transcribing = Some(outcome);
            self.fill.note("文字にしています");
            return Ok(());
        }
        if self.voice.transcribing.is_some() {
            return Err("文字にしています".into());
        }
        if !self.voice_model_installed(self.voice_size()) {
            return Err("文字起こしのモデルを取得していません".into());
        }
        self.voice.recorder = Some(Recorder::start()?);
        self.focus_composer();
        self.fill.note("録音を始めました");
        Ok(())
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
        if let Some(outcome) = &self.voice.transcribing {
            if let Some(result) = take(outcome) {
                self.voice.transcribing = None;
                match result {
                    Ok(text) if text.trim().is_empty() => self.fill.note("音声を聞き取れませんでした"),
                    Ok(text) => {
                        self.composer.insert(text.trim());
                        self.focus_composer();
                    }
                    Err(error) => self.last_error = Some(error),
                }
                changed = true;
            }
        }
        changed
    }
}
