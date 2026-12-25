use std::{
    collections::{HashMap, VecDeque},
    io::Cursor,
    sync::{Arc, Mutex},
};

use hisyocode_core::session::conversation_image::{ConversationImage, Format, ImageContext, ImageSource};
use sha2::{Digest, Sha256};

const MAX_REFERENCES: usize = 2048;
const MAX_EMBEDDED: usize = 64 * 1024 * 1024;
const MAX_THUMBNAILS: usize = 24 * 1024 * 1024;

#[derive(Clone, Default)]
pub(crate) struct PhoneImages(Arc<Mutex<Entries>>);

#[derive(Default)]
struct Entries {
    references: HashMap<String, Entry>,
    order: VecDeque<String>,
    embedded: usize,
    thumbnails: HashMap<String, Arc<[u8]>>,
    thumbnail_order: VecDeque<String>,
    thumbnail_bytes: usize,
}

#[derive(Clone)]
struct Entry {
    image: ConversationImage,
    context: ImageContext,
}

fn embedded_bytes(image: &ConversationImage) -> usize {
    match &image.source {
        ImageSource::Base64(data) => data.len(),
        ImageSource::Reference(_) | ImageSource::Stored(_) => 0,
    }
}

impl PhoneImages {
    /// Only the thread projection registers an image. The HTTP request supplies its ID.
    pub(crate) fn register(
        &self,
        thread: &str,
        context: &ImageContext,
        image: ConversationImage,
    ) -> String {
        let mut hash = Sha256::new();
        hash.update(thread.as_bytes());
        hash.update([0]);
        if let Some(cwd) = &context.cwd {
            hash.update(cwd.as_os_str().as_encoded_bytes());
        }
        hash.update([0]);
        if let hisyocode_core::agent::location::Location::Wsl { distro } = &context.location {
            hash.update(distro.as_bytes());
        }
        let (kind, source) = match &image.source {
            ImageSource::Base64(data) => (0, data),
            ImageSource::Reference(reference) => (1, reference),
            ImageSource::Stored(path) => (2, path),
        };
        hash.update([0, kind]);
        hash.update(source.as_bytes());
        let id = format!("{:x}", hash.finalize());
        let mut entries = self.0.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(pos) = entries.order.iter().position(|key| key == &id) {
            entries.order.remove(pos);
        } else {
            entries.embedded += embedded_bytes(&image);
            entries.references.insert(
                id.clone(),
                Entry {
                    image,
                    context: context.clone(),
                },
            );
        }
        entries.order.push_back(id.clone());
        while entries.order.len() > MAX_REFERENCES || entries.embedded > MAX_EMBEDDED {
            let Some(oldest) = entries.order.pop_front() else {
                break;
            };
            if let Some(entry) = entries.references.remove(&oldest) {
                entries.embedded -= embedded_bytes(&entry.image);
                entries.remove_thumbnail(&oldest);
            }
        }
        id
    }

    pub(crate) fn load(&self, id: &str, thumbnail: bool) -> Option<(Format, Arc<[u8]>)> {
        if id.len() != 64 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        let entry = {
            let entries = self.0.lock().ok()?;
            let entry = entries.references.get(id)?;
            if thumbnail {
                if let Some(bytes) = entries.thumbnails.get(id) {
                    return Some((Format::Png, bytes.clone()));
                }
            }
            entry.clone()
        };
        let loaded = entry.image.load(&entry.context)?;
        if !thumbnail {
            return Some((loaded.format, loaded.bytes.into()));
        }
        let image = loaded.decode(1280, 720)?;
        let mut output = Cursor::new(Vec::new());
        image.write_to(&mut output, image::ImageFormat::Png).ok()?;
        let bytes: Arc<[u8]> = output.into_inner().into();
        let mut entries = self.0.lock().ok()?;
        if entries.references.contains_key(id) && !entries.thumbnails.contains_key(id) {
            entries.thumbnail_bytes += bytes.len();
            entries.thumbnails.insert(id.into(), bytes.clone());
            entries.thumbnail_order.push_back(id.into());
            while entries.thumbnail_bytes > MAX_THUMBNAILS {
                let Some(oldest) = entries.thumbnail_order.front().cloned() else {
                    break;
                };
                entries.remove_thumbnail(&oldest);
            }
        }
        Some((Format::Png, bytes))
    }
}

impl Entries {
    fn remove_thumbnail(&mut self, id: &str) {
        if let Some(bytes) = self.thumbnails.remove(id) {
            self.thumbnail_bytes -= bytes.len();
            self.thumbnail_order.retain(|key| key != id);
        }
    }
}
