//! 外部読み上げを直列に送る。

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::Duration;

#[derive(Debug, Default)]
struct Pending {
    messages: VecDeque<Message>,
    stopped: bool,
}

#[derive(Debug)]
struct Message {
    replace_key: Option<String>,
    text: String,
    language: &'static str,
    result: Option<mpsc::Sender<&'static str>>,
}

const MAX_PENDING: usize = 128;

impl Pending {
    fn push(&mut self, message: Message) -> bool {
        if let Some(key) = &message.replace_key {
            self.messages
                .retain(|queued| queued.replace_key.as_ref() != Some(key));
        }
        let full = self.messages.len() == MAX_PENDING;
        if full {
            self.messages.pop_front();
        }
        self.messages.push_back(message);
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
        std::thread::Builder::new()
            .name("screen-reader".into())
            .spawn(move || run(&pending))
            .ok()?;
        Some(Self { queue })
    }

    pub fn send(&self, replace_key: Option<String>, text: String) {
        self.enqueue(Message {
            replace_key,
            text,
            language: "ja",
            result: None,
        });
    }

    pub fn speak(&self, text: String, language: &'static str) -> mpsc::Receiver<&'static str> {
        let (sender, receiver) = mpsc::channel();
        self.enqueue(Message {
            replace_key: None,
            text,
            language,
            result: Some(sender),
        });
        receiver
    }

    fn enqueue(&self, message: Message) {
        let dropped_oldest = self.queue.0.lock().unwrap().push(message);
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
        let mut pending = ready
            .wait_while(queue.lock().unwrap(), |pending| {
                !pending.stopped && pending.messages.is_empty()
            })
            .unwrap();
        if pending.stopped {
            return;
        }
        let Message {
            text,
            language,
            result: report,
            ..
        } = pending.messages.pop_front().unwrap();
        drop(pending);

        let started = std::time::Instant::now();
        let result = match crate::sys::SpeechOutput::start(&text, language, report.is_some()) {
            Ok(Some(mut output)) => loop {
                if let Some(result) = output.finished() {
                    break result;
                }
                let (pending, _) = ready
                    .wait_timeout_while(
                        queue.lock().unwrap(),
                        Duration::from_millis(30),
                        |pending| !pending.stopped,
                    )
                    .unwrap();
                if pending.stopped {
                    break "stopped";
                }
                if started.elapsed() >= Duration::from_secs(60) {
                    break "timeout";
                }
            },
            Ok(None) => "unavailable",
            Err(error) => error,
        };
        if let Some(report) = report {
            let _ = report.send(result);
        }
        crate::dlog::kv(
            "screen_reader.speech",
            &[
                ("result", result),
                ("ms", &started.elapsed().as_millis().to_string()),
            ],
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_reader_queues_distinct_conversations_and_replaces_only_matching_keys() {
        let mut queue = Pending::default();
        let mut push = |key: Option<&str>, text: &str| {
            queue.push(Message {
                replace_key: key.map(str::to_owned),
                text: text.into(),
                language: "ja",
                result: None,
            });
        };
        push(Some("b"), "B、古い通知");
        push(Some("b"), "B、確認が必要です");
        push(Some("c"), "C、作業を始めました");
        push(None, "C、終わりました");
        push(None, "C、作業を始めました");

        assert_eq!(
            queue
                .messages
                .into_iter()
                .map(|message| message.text)
                .collect::<Vec<_>>(),
            [
                "B、確認が必要です",
                "C、作業を始めました",
                "C、終わりました",
                "C、作業を始めました",
            ]
        );
    }
}
