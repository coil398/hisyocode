//! アーカイブしたスレッドだけが使う「会話の画像」を圧縮する。
//!
//! 画像は中身で形式を見分けるので、名前と会話の記録はそのままにして中身だけを差し替える。

use super::{archived_paths, root, walk_files, CleanupResult};
use image::{imageops::FilterType, DynamicImage, ImageDecoder, ImageReader};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Cursor};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::LazyLock;
use std::time::Duration;

use crate::session::conversation_image::Format;
use crate::threads::{MetaStore, Placement};

const QUALITY: f32 = 30.;
const MAX_EDGE: u32 = 1280;
/// Time to undo an archive before its images lose quality.
const GRACE: Duration = Duration::from_secs(60);

/// Lengths of the archived logs whose images are already WebP.
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Done {
    webp: BTreeMap<PathBuf, u64>,
}

/// Compress in the background. A request during a run starts one more pass.
pub fn start(home: &Path) {
    static RUNNING: AtomicBool = AtomicBool::new(false);
    static AGAIN: AtomicBool = AtomicBool::new(false);
    AGAIN.store(true, Ordering::SeqCst);
    if RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    let home = home.to_owned();
    std::thread::spawn(move || loop {
        while AGAIN.load(Ordering::SeqCst) {
            std::thread::sleep(GRACE);
            AGAIN.store(false, Ordering::SeqCst);
            match compress(&home, crate::sys::now_ms()) {
                Ok((result, unfinished)) => {
                    if result.files > 0 {
                        crate::dlog::kv("archive.images", &[
                            ("files", &result.files.to_string()), ("bytes", &result.bytes.to_string()),
                        ]);
                    }
                    if unfinished {
                        AGAIN.store(true, Ordering::SeqCst);
                    }
                }
                Err(error) => crate::dlog::err("archive.images", &error),
            }
        }
        RUNNING.store(false, Ordering::SeqCst);
        if !AGAIN.load(Ordering::SeqCst) || RUNNING.swap(true, Ordering::SeqCst) {
            return;
        }
    });
}

/// Keys of threads archived before the grace period, and whether later ones are waiting.
fn settled_keys(home: &Path, now_ms: u64) -> Result<(BTreeSet<String>, bool), String> {
    let store = MetaStore::load(home)?;
    let mut waiting = false;
    let mut keys: BTreeSet<_> = store.threads.into_iter().filter_map(|(key, meta)| {
        let Placement::Archived { at } = meta.placement else { return None };
        let settled = at.saturating_add(GRACE.as_millis() as u64) <= now_ms;
        waiting |= !settled;
        settled.then_some(key.0)
    }).collect();
    // A thread that switched AI or account keeps its earlier logs under other keys.
    let switches = crate::providers::provider_switch::load(home);
    keys.extend(switches.hidden_segments().into_iter()
        .filter(|key| keys.contains(&switches.resolve_anchor(key).0)).map(|key| key.0).collect::<Vec<_>>());
    Ok((keys, waiting))
}

/// Compress images used only by archived threads. Returns the files replaced, the bytes freed and
/// whether another pass is needed.
pub fn compress(home: &Path, now_ms: u64) -> Result<(CleanupResult, bool), String> {
    let base = root(home);
    let images = base.join("event-images");
    let mut result = CleanupResult::default();
    if !images.is_dir() {
        return Ok((result, false));
    }
    let lock = File::create(base.join("archive-images.lock")).map_err(|error| error.to_string())?;
    if lock.try_lock().is_err() {
        return Ok((result, true));
    }
    let state = base.join("archive-images.json");
    let Done { webp: done } = fs::read(&state).ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default();
    let (keys, waiting) = settled_keys(home, now_ms)?;
    let archived = archived_paths(home, &keys);
    let current: BTreeMap<PathBuf, u64> = archived.iter().filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .filter_map(|path| Some((path.strip_prefix(&base).ok()?.to_owned(), fs::metadata(path).ok()?.len())))
        .collect();
    if current == done {
        return Ok((result, waiting));
    }
    let mut names = BTreeSet::new();
    for (log, len) in &current {
        if done.get(log) != Some(len) {
            image_names(&base.join(log), &mut names)?;
        }
    }
    if !names.is_empty() {
        let mut logs = Vec::new();
        walk_files(&base.join("events"), &mut logs);
        let mut in_use = BTreeSet::new();
        for log in logs.iter().filter(|path| !archived.contains(*path)) {
            image_names(log, &mut in_use)?;
        }
        let stamp = || fs::metadata(crate::threads::threads_path(home)).and_then(|meta| meta.modified()).ok();
        let mut seen = stamp();
        for name in names.difference(&in_use) {
            let latest = stamp();
            if latest != seen {
                seen = latest;
                // A thread taken out of the archive meanwhile keeps the rest of its images.
                if !settled_keys(home, now_ms)?.0.is_superset(&keys) {
                    return Ok((result, true));
                }
            }
            if let Some(freed) = compress_file(&images, name)? {
                result.files += 1;
                result.bytes += freed;
            }
        }
    }
    let body = serde_json::to_vec(&Done { webp: current }).map_err(|error| error.to_string())?;
    crate::events::save_atomic(&base, &state, &body)?;
    Ok((result, waiting))
}

fn image_names(log: &Path, names: &mut BTreeSet<String>) -> Result<(), String> {
    static NAME: LazyLock<regex::bytes::Regex> =
        LazyLock::new(|| regex::bytes::Regex::new(r"[0-9a-f]{64}\.(?:png|jpg|webp|bmp)").unwrap());
    let mut reader = BufReader::with_capacity(256 * 1024, File::open(log).map_err(|error| error.to_string())?);
    let mut line = Vec::new();
    while reader.read_until(b'\n', &mut line).map_err(|error| error.to_string())? > 0 {
        if [OUTPUT, ATTACHMENT].iter().any(|mark| line.windows(mark.len()).take(400).any(|part| part == *mark)) {
            names.extend(NAME.find_iter(&line).map(|name| String::from_utf8_lossy(name.as_bytes()).into_owned()));
        }
        line.clear();
    }
    Ok(())
}

const OUTPUT: &[u8] = b"\"output_images\"";
/// A user can attach a stored image to another thread. The log then names the same file.
const ATTACHMENT: &[u8] = b"\"type\":\"attachment\"";

/// The bytes freed, or `None` when the file stays as it is.
fn compress_file(dir: &Path, name: &str) -> Result<Option<u64>, String> {
    let path = dir.join(name);
    // The retention sweep can remove an image that an old log still names.
    let Ok(bytes) = fs::read(&path) else { return Ok(None) };
    let Some(smaller) = shrink(&bytes) else { return Ok(None) };
    let modified = fs::metadata(&path).and_then(|meta| meta.modified()).map_err(|error| error.to_string())?;
    crate::events::save_atomic(dir, &path, &smaller)?;
    // Retention counts from when the conversation produced the image.
    File::options().write(true).open(&path).and_then(|file| file.set_modified(modified))
        .map_err(|error| error.to_string())?;
    Ok(Some((bytes.len() - smaller.len()) as u64))
}

fn shrink(bytes: &[u8]) -> Option<Vec<u8>> {
    let format = Format::detect(bytes)?;
    if !matches!(format, Format::Png | Format::Jpeg | Format::Webp | Format::Bmp) {
        return None;
    }
    let mut decoder = ImageReader::new(Cursor::new(bytes)).with_guessed_format().ok()?.into_decoder().ok()?;
    let (width, height) = decoder.dimensions();
    // Encoding a small WebP again only loses quality.
    if format == Format::Webp && width.max(height) <= MAX_EDGE {
        return None;
    }
    let orientation = decoder.orientation().ok()?;
    let mut image = DynamicImage::from_decoder(decoder).ok()?;
    image.apply_orientation(orientation);
    if image.width().max(image.height()) > MAX_EDGE {
        image = image.resize(MAX_EDGE, MAX_EDGE, FilterType::CatmullRom);
    }
    let image = image.to_rgba8();
    let out = webp::Encoder::from_rgba(&image, image.width(), image.height()).encode_simple(false, QUALITY).ok()?;
    (out.len() < bytes.len()).then(|| out.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{AgentEvent, ThreadEvent, ThreadId};
    use crate::session::conversation_image::{ConversationImage, ImageSource};
    use base64::Engine as _;
    use std::time::SystemTime;

    fn png(seed: u32, alpha: u8) -> Vec<u8> {
        let image = image::RgbaImage::from_fn(2000, 500, |x, y| {
            let noise = (x.wrapping_mul(31) ^ y.wrapping_mul(17) ^ seed).wrapping_mul(2_654_435_761) >> 24;
            image::Rgba([noise as u8, (x / 8) as u8, (y / 2) as u8, alpha])
        });
        let mut out = Cursor::new(Vec::new());
        image.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    fn save(home: &Path, thread: &str, seq: u64, image: &[u8]) -> PathBuf {
        crate::events::append(home, &ThreadEvent {
            thread_id: ThreadId(thread.into()), seq, at_ms: seq,
            event: AgentEvent::OutputImages {
                turn_id: "t".into(), item_id: format!("i{seq}"), tool: true,
                images: vec![ConversationImage {
                    label: "画像".into(),
                    source: ImageSource::Base64(base64::engine::general_purpose::STANDARD.encode(image).into()),
                }],
            },
        }).unwrap();
        use sha2::Digest;
        root(home).join("event-images").join(format!("{:x}.png", sha2::Sha256::digest(image)))
    }

    fn place(home: &Path, thread: &str, archived: bool) {
        crate::threads::MetaStore::edit_saved(home, |store| {
            let key = crate::threads::ThreadKey(format!("claude/{thread}"));
            if archived { store.archive(key, 1) } else { store.unarchive(key, 1) };
            ((), true)
        }).unwrap();
    }

    #[test]
    fn only_images_of_archived_threads_shrink_and_keep_their_name_and_age() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let (own, shared, clear, open) = (png(1, 255), png(2, 255), png(3, 128), png(4, 255));
        let own_path = save(home, "h-1", 1, &own);
        let shared_path = save(home, "h-1", 2, &shared);
        let clear_path = save(home, "h-1", 3, &clear);
        save(home, "h-2", 1, &shared);
        let open_path = save(home, "h-2", 2, &open);
        let attached = png(5, 255);
        let attached_path = save(home, "h-1", 4, &attached);
        crate::events::append(home, &ThreadEvent {
            thread_id: ThreadId("h-4".into()), seq: 1, at_ms: 1,
            event: AgentEvent::Attachment { path: attached_path.clone() },
        }).unwrap();
        let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        File::options().write(true).open(&own_path).unwrap().set_modified(old).unwrap();

        let sweep = || compress(home, 100_000).unwrap();
        assert_eq!(sweep(), (CleanupResult::default(), false));
        place(home, "h-1", true);
        // There is time to undo the archive.
        assert_eq!(compress(home, 60_000).unwrap(), (CleanupResult::default(), true));
        assert_eq!(fs::read(&own_path).unwrap(), own);
        let (result, unfinished) = sweep();
        assert!(!unfinished);
        let small = fs::read(&own_path).unwrap();
        let small_clear = fs::read(&clear_path).unwrap();
        assert_eq!((result.files, result.bytes),
            (2, (own.len() - small.len() + clear.len() - small_clear.len()) as u64));
        assert_eq!(image::load_from_memory(&small_clear).unwrap().to_rgba8().get_pixel(0, 0)[3], 128);
        assert_eq!(Format::detect(&small), Some(Format::Webp));
        assert_eq!(image::load_from_memory(&small).unwrap().width(), MAX_EDGE);
        assert_eq!(fs::metadata(&own_path).unwrap().modified().unwrap(), old);
        // Open threads show these.
        assert_eq!(fs::read(&shared_path).unwrap(), shared);
        assert_eq!(fs::read(&attached_path).unwrap(), attached);
        assert_eq!(fs::read(&open_path).unwrap(), open);

        place(home, "h-2", true);
        assert_eq!(sweep().0.files, 2);
        assert_eq!(fs::read(&own_path).unwrap(), small);
        // Reopening and archiving again must not lose more quality.
        place(home, "h-1", false);
        sweep();
        place(home, "h-1", true);
        assert_eq!(sweep(), (CleanupResult::default(), false));
        assert_eq!(fs::read(&own_path).unwrap(), small);

        // The same image in an open thread comes back in full.
        save(home, "h-3", 1, &own);
        assert_eq!(fs::read(&own_path).unwrap(), own);
        let (mime, _) = crate::agent::prompt::encode_image(&open_path).unwrap();
        assert_eq!(mime, "image/webp");
    }
}
