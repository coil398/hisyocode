use hisyocode_core::{
    agent::{AgentEvent, DeltaStream, ItemKind, ItemPhase, ThreadEvent, ThreadId, TurnOutcome},
    conversation_image::ConversationImage,
    event_replay::{self, ThreadMeta},
    events,
    queue::QueueStore,
    threads::ThreadKey,
};
use std::{
    fs,
    io::Cursor,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use base64::{engine::general_purpose::STANDARD, Engine};

pub(super) const LONG: &str = "bench-L";
pub(super) const MEDIUM: &str = "bench-M";
pub(super) const SHORT: &str = "bench-S";
pub(super) const IMAGES: &str = "bench-I";
pub(super) const LONG_TURNS: usize = 120;
pub(super) const LONG_EVENTS: u64 = 18_000;
pub(super) const GALLERY_TURN: usize = 36;
const IMAGE_SCALE_ENV: &str = "HISYOCODE_BENCH_IMAGE_SCALE";
const MIB: u64 = 1024 * 1024;
const SEED_FILE: &str = "bench-long-seed.jsonl";

pub(super) fn key(id: &str) -> ThreadKey {
    ThreadKey(format!("codex/{id}"))
}

pub(super) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

pub(super) struct Fixture {
    pub first: ThreadEvent,
    pub queue: QueueStore,
    pub long_bytes: u64,
    pub image_scale: usize,
}

pub(super) fn image_scale() -> Result<usize, String> {
    let value = std::env::var(IMAGE_SCALE_ENV).unwrap_or_else(|_| "1".into());
    let scale = value
        .parse::<usize>()
        .map_err(|_| format!("{IMAGE_SCALE_ENV} は正の整数で指定してください"))?;
    if scale == 0 {
        return Err(format!("{IMAGE_SCALE_ENV} は正の整数で指定してください"));
    }
    9usize
        .checked_mul(scale)
        .and_then(|_| 40usize.checked_mul(scale))
        .ok_or_else(|| format!("{IMAGE_SCALE_ENV} が大きすぎます"))?;
    Ok(scale)
}

pub(super) fn prepare(home: &Path) -> Result<Fixture, String> {
    if !home.is_absolute()
        || !home
            .join(".hisyocode-bench-home")
            .symlink_metadata()
            .is_ok_and(|meta| meta.is_file())
    {
        return Err("絶対パスの HOME に .hisyocode-bench-home が必要です".into());
    }
    for name in [".hisyocode", ".claude", ".codex", "work"] {
        if home
            .join(name)
            .symlink_metadata()
            .is_ok_and(|meta| meta.is_symlink())
        {
            return Err(format!("HOME 内の {name} がシンボリックリンクです"));
        }
    }
    let data = home.join(".hisyocode");
    let seed = data.join(SEED_FILE);
    let image_scale = image_scale()?;
    if !seed.is_file() {
        generate_scaled(home, now_ms() - 3_600_000, image_scale)?;
    }
    let raw = fs::read(&seed).map_err(|err| err.to_string())?;
    let first = serde_json::from_slice(raw.split(|byte| *byte == b'\n').next().unwrap())
        .map_err(|err| err.to_string())?;
    let journal = events::log_path(home, LONG)?;
    let dir = journal.parent().unwrap();
    // A reused HOME starts from the original journal, regardless of how the
    // previous run's append path handled retention.
    events::save_atomic(dir, &journal, &raw)?;
    let queue = fixture_queue(&first)?;
    queue.save(home)?;
    Ok(Fixture {
        first,
        queue,
        long_bytes: raw.len() as u64,
        image_scale,
    })
}

fn fixture_queue(first: &ThreadEvent) -> Result<QueueStore, &'static str> {
    let mut queue = QueueStore::default();
    let key = key(LONG);
    queue.enqueue(key.clone(), "ベンチ用の保留キュー", first.at_ms)?;
    queue.hold(&key);
    Ok(queue)
}

fn generate(home: &Path, start: u64) -> Result<(), String> {
    generate_scaled(home, start, 1)
}

fn generate_scaled(home: &Path, start: u64, image_scale: usize) -> Result<(), String> {
    let work = home.join("work");
    let image_dir = work.join("images");
    fs::create_dir_all(&image_dir).map_err(|err| err.to_string())?;
    let gallery = generate_images(&image_dir, image_scale)?;
    let dir = events::events_dir(home);
    events::ensure_dir(&dir)?;
    let mut long = Vec::new();
    for (id, turns, deltas) in [
        (LONG, LONG_TURNS, 144),
        (MEDIUM, 20, 94),
        (SHORT, 4, 44),
        (IMAGES, 40 * image_scale, 0),
    ] {
        event_replay::save_meta(
            home,
            &ThreadMeta {
                thread_id: id.into(),
                agent: "codex".into(),
                cwd: Some(work.to_string_lossy().into_owned()),
                title: Some(format!("ベンチ {id}")),
                side_session: false,
                account_profile: None,
                location: None,
                native_session_id: None,
                model: None,
                parent: None,
            },
        )?;
        let mut raw = Vec::new();
        let mut seq = 0;
        let mut push = |event| -> Result<(), String> {
            seq += 1;
            let record = ThreadEvent {
                thread_id: ThreadId(id.into()),
                seq,
                at_ms: start + seq * 100,
                event,
            };
            serde_json::to_writer(&mut raw, &record).map_err(|err| err.to_string())?;
            raw.push(b'\n');
            Ok(())
        };
        for index in 0..turns {
            let turn = format!("t{index:03}");
            push(AgentEvent::TurnStarted {
                turn_id: turn.clone(),
            })?;
            push(item(
                &turn,
                "user",
                ItemKind::UserMessage,
                "調査結果をまとめてください。",
            ))?;
            for chunk in 0..deltas {
                let text = if chunk % 12 == 0 {
                    format!("\n\n### 手順 {chunk:03}\n\n```rust\nlet result = {chunk};\n```\n\n")
                } else {
                    String::new()
                };
                push(delta(
                    &turn,
                    "answer",
                    DeltaStream::Message,
                    fill(text, 350),
                ))?;
            }
            push(item(&turn, "command", ItemKind::Command, "wc -l report.md"))?;
            push(delta(
                &turn,
                "command",
                DeltaStream::CommandOutput,
                "42 report.md\n".into(),
            ))?;
            push(item(
                &turn,
                "tool",
                ItemKind::ToolCall,
                "調査結果を確認しました。",
            ))?;
            if id == IMAGES {
                push(AgentEvent::OutputImages {
                    turn_id: turn.clone(),
                    item_id: "tool".into(),
                    images: if index == GALLERY_TURN {
                        gallery[..9].to_vec()
                    } else {
                        vec![gallery[index % gallery.len()].clone()]
                    },
                    tool: true,
                })?;
            }
            push(AgentEvent::TurnCompleted {
                turn_id: turn,
                outcome: TurnOutcome::Completed,
            })?;
        }
        if id == LONG {
            let len = raw.len() as u64;
            if seq != LONG_EVENTS || len <= 8 * MIB || len > (8.6 * MIB as f64) as u64 {
                return Err(format!(
                    "長い履歴のフィクスチャが範囲外です records={seq} bytes={len}"
                ));
            }
            long = raw;
        } else {
            let path = events::log_path(home, id)?;
            events::save_atomic(&dir, &path, &raw)?;
        }
    }
    // Seeding via append would trim L as it crosses the v0.9.63 size limit.
    // Publish the same JSONL in both builds, then use append during measurement.
    let data = home.join(".hisyocode");
    events::save_atomic(&data, &data.join(SEED_FILE), &long)?;
    Ok(())
}

fn generate_images(dir: &Path, image_scale: usize) -> Result<Vec<ConversationImage>, String> {
    let mut random = 0x4b1d_c075u32;
    let mut images = Vec::new();
    for index in 0..9 * image_scale {
        let name = format!("capture-{index}.png");
        if index % 2 == 1 {
            let pixels = image::RgbImage::from_fn(1600, 1000, |x, y| {
                random ^= random << 13;
                random ^= random >> 17;
                random ^= random << 5;
                let noise = (random & 1) as u8;
                image::Rgb([
                    ((x / 7 + index as u32 * 13) as u8).wrapping_add(noise),
                    ((y / 6) as u8).wrapping_add(noise),
                    (((x + y) / 12) as u8).wrapping_add(noise),
                ])
            });
            let mut png = Cursor::new(Vec::new());
            image::DynamicImage::ImageRgb8(pixels)
                .write_to(&mut png, image::ImageFormat::Png)
                .map_err(|err| err.to_string())?;
            let encoded = STANDARD.encode(png.into_inner());
            if !(512 * 1024..=2 * 1024 * 1024).contains(&encoded.len()) {
                return Err(format!(
                    "埋め込み画像のbase64サイズが範囲外です index={index} bytes={}",
                    encoded.len()
                ));
            }
            images.push(ConversationImage::reference(
                &format!("data:image/png;base64,{encoded}"),
                &name,
            ));
            continue;
        }
        let pixels = image::RgbImage::from_fn(2880, 1800, |x, y| {
            random ^= random << 13;
            random ^= random >> 17;
            random ^= random << 5;
            image::Rgb([
                ((x / 12 + index as u32 * 13) as u8).wrapping_add((random & 31) as u8),
                (y / 8) as u8 ^ ((random >> 8) & 31) as u8,
                ((x + y) / 19) as u8 ^ ((random >> 16) & 31) as u8,
            ])
        });
        pixels
            .save(dir.join(&name))
            .map_err(|err| err.to_string())?;
        images.push(ConversationImage::reference(
            &format!("images/{name}"),
            &name,
        ));
    }
    Ok(images)
}

pub(super) fn item(turn: &str, id: &str, kind: ItemKind, text: &str) -> AgentEvent {
    AgentEvent::Item {
        turn_id: turn.into(),
        item_id: id.into(),
        phase: ItemPhase::Completed,
        kind,
        text: text.into(),
        exit_code: None,
        outcome: None,
    }
}

pub(super) fn delta(turn: &str, id: &str, stream: DeltaStream, text: String) -> AgentEvent {
    AgentEvent::Delta {
        turn_id: turn.into(),
        item_id: id.into(),
        stream,
        text,
    }
}

pub(super) fn fill(mut text: String, bytes: usize) -> String {
    const LINE: &str = "計測する処理の入力をそろえます。**確認結果**を保存します。\n";
    while text.len() + LINE.len() <= bytes {
        text.push_str(LINE);
    }
    let end = LINE.floor_char_boundary(bytes - text.len());
    text.push_str(&LINE[..end]);
    while text.len() < bytes {
        text.push(' ');
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use hisyocode_core::conversation_image::ImageSource;
    use hisyocode_core::{agent::ITEM_TEXT_MAX_BYTES, queue::ThreadState};
    use image::GenericImageView;

    #[test]
    fn bench_requires_marker_before_writing() {
        let home = tempfile::tempdir().unwrap();
        assert!(crate::test_home::isolated(home.path()));
        assert!(prepare(home.path()).is_err());
        assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
    }

    #[test]
    fn bench_fixture_counts_size_and_determinism() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        generate(a.path(), 1_800_000_000_000).unwrap();
        generate(b.path(), 1_800_000_000_000).unwrap();
        for home in [&a, &b] {
            fs::write(home.path().join(".hisyocode-bench-home"), []).unwrap();
            let fixture = prepare(home.path()).unwrap();
            assert!(fixture.long_bytes > 8 * MIB);
            assert!(fixture.long_bytes <= (8.6 * MIB as f64) as u64);
            for state in [ThreadState::Idle, ThreadState::Busy] {
                assert!(fixture.queue.next_to_send(&key(LONG), state).is_none());
            }
            assert_eq!(fixture.queue.list(&key(LONG)).len(), 1);
        }
        for (id, len, turns) in [
            (LONG, 18_000, 120),
            (MEDIUM, 2_000, 20),
            (SHORT, 200, 4),
            (IMAGES, 280, 40),
        ] {
            let read = |home: &Path| events::load(home, id).unwrap();
            let records = read(a.path());
            assert_eq!(records.len(), len, "{id}");
            assert_eq!(records, read(b.path()));
            let session = event_replay::replay(a.path(), id).unwrap();
            assert_eq!(session.turns.len(), turns, "{id}");
            for record in records {
                if let AgentEvent::Item { text, .. } | AgentEvent::Delta { text, .. } = record.event
                {
                    assert!(text.len() <= ITEM_TEXT_MAX_BYTES);
                }
            }
        }
        let images_log = events::log_path(a.path(), IMAGES).unwrap();
        let images_log_bytes = fs::metadata(images_log).unwrap().len();
        assert!(images_log_bytes <= 64 * MIB);
        for index in 0..9 {
            if index % 2 == 0 {
                let relative = format!("work/images/capture-{index}.png");
                let path = a.path().join(&relative);
                assert_eq!(image::image_dimensions(&path).unwrap(), (2880, 1800));
                let bytes = fs::read(path).unwrap();
                assert!(bytes.len() > 1024 * 1024);
                assert_eq!(bytes, fs::read(b.path().join(relative)).unwrap());
            } else {
                let records_a = events::load(a.path(), IMAGES).unwrap();
                let records_b = events::load(b.path(), IMAGES).unwrap();
                let image = records_a
                    .iter()
                    .find_map(|record| match &record.event {
                        AgentEvent::OutputImages { images, .. } => images
                            .iter()
                            .find(|image| image.label == format!("capture-{index}.png")),
                        _ => None,
                    })
                    .unwrap();
                let ImageSource::Base64(encoded) = &image.source else {
                    panic!("奇数番目の画像が埋め込み形式ではありません")
                };
                assert!((512 * 1024..=2 * 1024 * 1024).contains(&encoded.len()));
                let decoded = STANDARD.decode(encoded.as_bytes()).unwrap();
                assert_eq!(
                    image::load_from_memory(&decoded).unwrap().dimensions(),
                    (1600, 1000)
                );
                let image_b = records_b
                    .iter()
                    .find_map(|record| match &record.event {
                        AgentEvent::OutputImages { images, .. } => images
                            .iter()
                            .find(|image| image.label == format!("capture-{index}.png")),
                        _ => None,
                    })
                    .unwrap();
                assert_eq!(image, image_b);
            }
        }
    }

    #[test]
    fn bench_fixture_image_scale_two_is_deterministic() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        generate_scaled(a.path(), 1_800_000_000_000, 2).unwrap();
        generate_scaled(b.path(), 1_800_000_000_000, 2).unwrap();
        let records_a = events::load(a.path(), IMAGES).unwrap();
        let records_b = events::load(b.path(), IMAGES).unwrap();
        assert_eq!(records_a, records_b);
        assert_eq!(event_replay::replay(a.path(), IMAGES).unwrap().turns.len(), 80);
        let unique: std::collections::HashSet<_> = records_a
            .iter()
            .filter_map(|record| match &record.event {
                AgentEvent::OutputImages { images, .. } => images.first().map(|image| image.label.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(unique.len(), 18);
    }
}
