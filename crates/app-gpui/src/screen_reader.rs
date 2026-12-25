#[derive(Debug, Default)]
pub(super) struct ScreenReader {
    #[cfg(all(not(test), any(target_os = "linux", windows)))]
    speech: Option<hisyocode_core::desktop::screen_reader::Speech>,
    #[cfg(test)]
    pub(super) sent: Vec<String>,
    #[cfg(test)]
    pub(super) replace_keys: Vec<Option<String>>,
}

impl ScreenReader {
    pub(super) fn send(&mut self, _desktop: bool, messages: Vec<(Option<String>, String)>) {
        if messages.is_empty() {
            return;
        }
        #[cfg(test)]
        for (replace_key, message) in &messages {
            self.replace_keys.push(replace_key.clone());
            self.sent.push(message.clone());
        }
        #[cfg(all(not(test), any(target_os = "macos", target_os = "linux", windows)))]
        if _desktop && std::env::var_os("HISYOCODE_NO_ANNOUNCE").is_none() {
            #[cfg(target_os = "macos")]
            hisyocode_core::sys::announce_to_voiceover(&messages.iter().map(|(_, message)| message.as_str()).collect::<Vec<_>>().join("。"));
            #[cfg(any(target_os = "linux", windows))]
            {
                if self.speech.is_none() {
                    self.speech = hisyocode_core::desktop::screen_reader::Speech::start();
                }
                if let Some(speech) = &self.speech {
                    for (key, text) in messages {
                        speech.send(key, text);
                    }
                }
            }
        }
    }

    pub(super) fn stop(&mut self) {
        #[cfg(all(not(test), any(target_os = "linux", windows)))]
        drop(self.speech.take());
    }
}
