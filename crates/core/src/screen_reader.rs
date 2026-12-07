//! 外部読み上げを直列に送る。

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

#[derive(Debug, Default)]
struct Pending {
    messages: VecDeque<(Option<String>, String)>,
    stopped: bool,
}

const MAX_PENDING: usize = 128;

impl Pending {
    fn push(&mut self, replace_key: Option<String>, text: String) -> bool {
        if let Some(key) = &replace_key {
            self.messages.retain(|(queued, _)| queued.as_ref() != Some(key));
        }
        let full = self.messages.len() == MAX_PENDING;
        if full {
            self.messages.pop_front();
        }
        self.messages.push_back((replace_key, text));
        full
    }
}

#[derive(Debug)]
pub struct Speech {
    queue: Arc<(Mutex<Pending>, Condvar)>,
}

impl Speech {
    pub fn start() -> Option<Self> {
        if cfg!(test) || std::env::var_os("HISYOCODE_NO_ANNOUNCE").is_some() {
            return None;
        }
        let queue = Arc::new((Mutex::new(Pending::default()), Condvar::new()));
        let pending = queue.clone();
        std::thread::Builder::new().name("screen-reader".into())
            .spawn(move || run(&pending)).ok()?;
        Some(Self { queue })
    }

    pub fn send(&self, replace_key: Option<String>, text: String) {
        let dropped_oldest = self.queue.0.lock().unwrap().push(replace_key, text);
        self.queue.1.notify_one();
        if dropped_oldest {
            crate::dlog::kv("screen_reader.queue", &[("result", "dropped_oldest")]);
        }
    }
}

impl Drop for Speech {
    fn drop(&mut self) {
        self.queue.0.lock().unwrap().stopped = true;
        self.queue.1.notify_one();
    }
}

fn run((queue, ready): &(Mutex<Pending>, Condvar)) {
    loop {
        let mut pending = ready.wait_while(queue.lock().unwrap(), |pending| {
            !pending.stopped && pending.messages.is_empty()
        }).unwrap();
        if pending.stopped {
            return;
        }
        let (_, text) = pending.messages.pop_front().unwrap();
        drop(pending);

        let started = std::time::Instant::now();
        let mut output = match crate::sys::SpeechOutput::start(&text) {
            Ok(Some(output)) => output,
            Ok(None) => continue,
            Err(result) => {
                crate::dlog::kv("screen_reader.speech", &[("result", result)]);
                continue;
            }
        };
        let result = loop {
            if let Some(result) = output.finished() {
                break result;
            }
            let (pending, _) = ready.wait_timeout_while(
                queue.lock().unwrap(),
                Duration::from_millis(30),
                |pending| !pending.stopped,
            ).unwrap();
            if pending.stopped {
                break "stopped";
            }
            if started.elapsed() >= Duration::from_secs(60) {
                break "timeout";
            }
        };
        drop(output);
        crate::dlog::kv("screen_reader.speech", &[
            ("result", result), ("ms", &started.elapsed().as_millis().to_string()),
        ]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_reader_queues_distinct_conversations_and_replaces_only_matching_keys() {
        let mut queue = Pending::default();
        queue.push(Some("b".into()), "B、古い通知".into());
        queue.push(Some("b".into()), "B、確認が必要です".into());
        queue.push(Some("c".into()), "C、作業を始めました".into());
        queue.push(None, "C、終わりました".into());
        queue.push(None, "C、作業を始めました".into());

        assert_eq!(queue.messages.into_iter().map(|(_, text)| text).collect::<Vec<_>>(), [
            "B、確認が必要です", "C、作業を始めました",
            "C、終わりました", "C、作業を始めました",
        ]);
    }
}
