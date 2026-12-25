use std::{
    fs,
    io::{BufRead, BufReader, Read, Seek, Write},
    net::{IpAddr, SocketAddr, ToSocketAddrs},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use url::Url;

use crate::agent::location::{self, Location};

pub const MAX_BYTES: usize = 16 * 1024 * 1024;
const CACHE_BYTES: u64 = 128 * 1024 * 1024;
const CACHE_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ConversationImage {
    pub label: String,
    pub source: ImageSource,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageSource {
    Reference(Arc<str>),
    Base64(Arc<str>),
    Stored(Arc<str>),
}

#[derive(Clone, Debug)]
pub struct ImageContext {
    pub cwd: Option<PathBuf>,
    pub location: Location,
}

impl From<&crate::session::Session> for ImageContext {
    fn from(session: &crate::session::Session) -> Self {
        let location = session
            .location
            .clone()
            .or_else(|| {
                let (distro, _) = location::unc_linux(&session.cwd.as_ref()?.to_string_lossy())?;
                Some(Location::Wsl { distro })
            })
            .unwrap_or_default();
        Self {
            cwd: session.cwd.clone(),
            location,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Png,
    Jpeg,
    Gif,
    Webp,
    Bmp,
    Ico,
}

impl Format {
    const EXTENSIONS: [&str; 6] = ["png", "jpg", "gif", "webp", "bmp", "ico"];

    pub fn detect(bytes: &[u8]) -> Option<Self> {
        if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            Some(Self::Png)
        } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
            Some(Self::Jpeg)
        } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
            Some(Self::Gif)
        } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
            Some(Self::Webp)
        } else if bytes.starts_with(b"BM") {
            Some(Self::Bmp)
        } else if bytes.starts_with(&[0, 0, 1, 0]) {
            Some(Self::Ico)
        } else {
            None
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
            Self::Gif => "gif",
            Self::Webp => "webp",
            Self::Bmp => "bmp",
            Self::Ico => "ico",
        }
    }

    fn codec(self) -> image::ImageFormat {
        match self {
            Self::Png => image::ImageFormat::Png,
            Self::Jpeg => image::ImageFormat::Jpeg,
            Self::Gif => image::ImageFormat::Gif,
            Self::Webp => image::ImageFormat::WebP,
            Self::Bmp => image::ImageFormat::Bmp,
            Self::Ico => image::ImageFormat::Ico,
        }
    }

    pub fn mime(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Gif => "image/gif",
            Self::Webp => "image/webp",
            Self::Bmp => "image/bmp",
            Self::Ico => "image/x-icon",
        }
    }
}

pub struct LoadedImage {
    pub format: Format,
    pub bytes: Vec<u8>,
    pub path: Option<PathBuf>,
}

impl ConversationImage {
    pub fn reference(target: &str, label: &str) -> Self {
        if let Some((header, data)) = target
            .strip_prefix("data:")
            .and_then(|rest| rest.split_once(','))
        {
            if header.starts_with("image/") && header.ends_with(";base64") {
                return Self::embedded(data, label);
            }
        }
        let name = if target.starts_with("data:") {
            ""
        } else {
            target
                .split(['?', '#'])
                .next()
                .unwrap_or_default()
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or_default()
        };
        Self {
            label: image_label(label, name),
            source: ImageSource::Reference(target.into()),
        }
    }

    fn embedded(data: &str, label: &str) -> Self {
        Self {
            label: image_label(label, ""),
            source: ImageSource::Base64(data.into()),
        }
    }

    pub fn filename(&self) -> String {
        match &self.source {
            ImageSource::Reference(target) if !target.starts_with("data:") => {
                let name = target
                    .split(['?', '#'])
                    .next()
                    .unwrap_or_default()
                    .rsplit(['/', '\\'])
                    .next()
                    .unwrap_or_default();
                image_label("", name)
            }
            _ => self.label.clone(),
        }
    }

    pub fn is_remote(&self) -> bool {
        matches!(&self.source, ImageSource::Reference(reference)
            if matches!(reference.split_once(':'), Some(("http" | "https", _))))
    }

    /// The image file on this PC. Embedded and web images have none.
    pub fn file(&self, context: &ImageContext) -> Option<PathBuf> {
        match &self.source {
            ImageSource::Stored(path) => Some(PathBuf::from(path.as_ref())).filter(|path| path.is_file()),
            ImageSource::Reference(reference) if !self.is_remote() => Some(open_local(reference, context)?.1),
            _ => None,
        }
    }

    /// Read the image header without decoding pixels or downloading anything.
    pub fn dimensions(&self, context: &ImageContext) -> Option<(u32, u32)> {
        let file = match &self.source {
            ImageSource::Base64(_) => return self.load(context)?.dimensions(),
            ImageSource::Stored(path) => open_file(Path::new(path.as_ref()))?,
            ImageSource::Reference(reference) if self.is_remote() => {
                open_file(&cached_url(&url_cache_dir()?, &url_key(&Url::parse(reference).ok()?))?)?
            }
            ImageSource::Reference(reference) => open_local(reference, context)?.0,
        };
        header_dimensions(file)
    }

    pub fn load(&self, context: &ImageContext) -> Option<LoadedImage> {
        let (bytes, path) = match &self.source {
            ImageSource::Base64(data) => (decode_base64(data)?, None),
            ImageSource::Stored(path) => {
                let path = PathBuf::from(path.as_ref());
                (read_file(&path)?, Some(path))
            }
            ImageSource::Reference(reference) => {
                if self.is_remote() {
                    let (bytes, path) = load_url(Url::parse(reference).ok()?)?;
                    (bytes, Some(path))
                } else {
                    let (file, path) = open_local(reference, context)?;
                    (read_limited(file)?, Some(path))
                }
            }
        };
        let format = Format::detect(&bytes)?;
        let image = LoadedImage {
            format,
            bytes,
            path,
        };
        image.dimensions()?;
        Some(image)
    }
}

pub(crate) fn decode_base64(data: &str) -> Option<Vec<u8>> {
    if data.len() > MAX_BYTES.div_ceil(3) * 4 {
        return None;
    }
    let bytes = STANDARD.decode(data.as_bytes()).ok()?;
    (bytes.len() <= MAX_BYTES).then_some(bytes)
}

fn image_label(label: &str, fallback: &str) -> String {
    let label = if label.is_empty() { fallback } else { label };
    if label.is_empty() {
        "画像".into()
    } else {
        label.chars().take(180).collect()
    }
}

fn local_path(reference: &str, context: &ImageContext, windows: bool) -> Option<PathBuf> {
    let file_url;
    let reference = if reference.starts_with("file:") {
        let url = Url::parse(reference).ok()?;
        if windows && matches!(context.location, Location::Wsl { .. }) && url.host_str().is_none() {
            file_url = percent_encoding::percent_decode_str(url.path())
                .decode_utf8()
                .ok()?
                .into_owned();
        } else {
            file_url = url.to_file_path().ok()?.to_str()?.to_owned();
        }
        &file_url
    } else {
        reference
    };
    let cwd = context.cwd.as_deref();
    if windows {
        if reference.starts_with(r"\\") || reference.starts_with("//") {
            let unc = reference.replace('/', "\\");
            location::unc_linux(&unc)?;
            return Some(unc.into());
        }
        if let Location::Wsl { distro } = &context.location {
            if reference.starts_with('/') {
                return location::wsl_unc(reference, distro).ok().map(PathBuf::from);
            }
            if let Some(cwd) = cwd
                .and_then(Path::to_str)
                .filter(|cwd| cwd.starts_with('/') && !Path::new(reference).is_absolute())
            {
                return location::wsl_unc(&format!("{cwd}/{reference}"), distro)
                    .ok()
                    .map(PathBuf::from);
            }
        }
    }
    let path = Path::new(reference);
    if path.is_absolute() {
        Some(path.to_owned())
    } else {
        Some(cwd?.join(path))
    }
}

fn open_local(reference: &str, context: &ImageContext) -> Option<(fs::File, PathBuf)> {
    let path = local_path(reference, context, cfg!(windows))?;
    match open_file(&path) {
        Some(file) => Some((file, path)),
        None if !reference.starts_with("file:") && reference.contains('%') => {
            let target = percent_encoding::percent_decode_str(reference).decode_utf8().ok()?;
            let path = local_path(&target, context, cfg!(windows))?;
            Some((open_file(&path)?, path))
        }
        None => None,
    }
}

fn read_file(path: &Path) -> Option<Vec<u8>> {
    read_limited(open_file(path)?)
}

fn open_file(path: &Path) -> Option<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    if !fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let file = options.open(path).ok()?;
    let info = file.metadata().ok()?;
    (info.is_file() && info.len() <= MAX_BYTES as u64).then_some(file)
}

fn header_dimensions(mut file: fs::File) -> Option<(u32, u32)> {
    let mut magic = Vec::with_capacity(12);
    (&file).take(12).read_to_end(&mut magic).ok()?;
    let format = Format::detect(&magic)?;
    file.rewind().ok()?;
    displayable(image::ImageReader::with_format(BufReader::new(file), format.codec()))
}

fn displayable(reader: image::ImageReader<impl BufRead + Seek>) -> Option<(u32, u32)> {
    let (width, height) = reader.into_dimensions().ok()?;
    (width > 0 && height > 0 && width <= 8192 && height <= 8192).then_some((width, height))
}

fn read_limited(reader: impl Read) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() <= MAX_BYTES).then_some(bytes)
}

fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => match ip.octets() {
            [0 | 10 | 127 | 224..=255, ..]
            | [100, 64..=127, ..]
            | [169, 254, ..]
            | [172, 16..=31, ..]
            | [192, 0 | 168, ..]
            | [192, 88, 99, _]
            | [198, 18 | 19, ..]
            | [198, 51, 100, _]
            | [203, 0, 113, _] => false,
            _ => true,
        },
        IpAddr::V6(ip) => match ip.segments() {
            [0x2001, 0..=0x1ff | 0xdb8, ..] | [0x2002 | 0x3fff, ..] => false,
            [0x2000..=0x3fff, ..] => true,
            _ => false,
        },
    }
}

fn fetch(mut url: Url) -> Option<Vec<u8>> {
    for _ in 0..=4 {
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return None;
        }
        let port = url.port_or_known_default()?;
        let host = url.host_str()?;
        let addresses: Vec<SocketAddr> = match url.host()? {
            url::Host::Ipv4(ip) => vec![SocketAddr::from((ip, port))],
            url::Host::Ipv6(ip) => vec![SocketAddr::from((ip, port))],
            url::Host::Domain(host) => (host, port).to_socket_addrs().ok()?.collect(),
        };
        if addresses.is_empty() || addresses.iter().any(|addr| !public_ip(addr.ip())) {
            return None;
        }
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .resolve_to_addrs(host, &addresses)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(4))
            .timeout(Duration::from_secs(12))
            .build()
            .ok()?;
        let response = client.get(url.clone()).send().ok()?;
        if response.status().is_redirection() {
            url = url
                .join(
                    response
                        .headers()
                        .get(reqwest::header::LOCATION)?
                        .to_str()
                        .ok()?,
                )
                .ok()?;
        } else {
            if !response.status().is_success()
                || response
                    .content_length()
                    .is_some_and(|len| len > MAX_BYTES as u64)
            {
                return None;
            }
            return read_limited(response);
        }
    }
    None
}

fn url_cache_dir() -> Option<PathBuf> {
    Some(dirs::cache_dir()?.join("hisyocode").join("conversation-images"))
}

fn url_key(url: &Url) -> String {
    format!("{:x}", Sha256::digest(url.as_str()))
}

fn cached_url(dir: &Path, key: &str) -> Option<PathBuf> {
    Format::EXTENSIONS.iter().map(|extension| dir.join(format!("{key}.{extension}"))).find(|path| {
        fs::metadata(path)
            .ok()
            .and_then(|meta| meta.modified().ok())
            .is_some_and(|at| at.elapsed().is_ok_and(|age| age < CACHE_AGE))
    })
}

fn load_url(url: Url) -> Option<(Vec<u8>, PathBuf)> {
    let dir = url_cache_dir()?;
    let key = url_key(&url);
    if let Some(path) = cached_url(&dir, &key) {
        if let Some(bytes) = read_file(&path).filter(|bytes| Format::detect(bytes).is_some()) {
            return Some((bytes, path));
        }
    }
    let bytes = fetch(url)?;
    let format = Format::detect(&bytes)?;
    let path = dir.join(format!("{key}.{}", format.extension()));
    static CACHE_WRITE: Mutex<()> = Mutex::new(());
    let _guard = CACHE_WRITE.lock().ok()?;
    fs::create_dir_all(&dir).ok()?;
    let mut file = tempfile::NamedTempFile::new_in(&dir).ok()?;
    file.write_all(&bytes).ok()?;
    file.persist(&path).ok()?;
    prune_cache(&dir);
    Some((bytes, path))
}

fn prune_cache(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut entries = entries
        .flatten()
        .filter_map(|entry| {
            let meta = entry.metadata().ok()?;
            let name = entry.file_name();
            let (key, extension) = name.to_str()?.split_once('.')?;
            (meta.is_file()
                && key.len() == 64
                && key.bytes().all(|byte| byte.is_ascii_hexdigit())
                && Format::EXTENSIONS.contains(&extension))
            .then_some((
                meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                meta.len(),
                entry,
            ))
        })
        .collect::<Vec<_>>();
    entries.sort_unstable_by_key(|(at, _, _)| std::cmp::Reverse(*at));
    let mut bytes = 0;
    for (at, len, entry) in entries {
        if at.elapsed().is_ok_and(|age| age >= CACHE_AGE) || bytes + len > CACHE_BYTES {
            let _ = fs::remove_file(entry.path());
        } else {
            bytes += len;
        }
    }
}

/// Claude, MCP and ACP carry tagged image blocks within their respective content arrays.
pub(crate) fn content_images(content: &Value) -> Vec<ConversationImage> {
    let mut images = Vec::new();
    fn visit(content: &Value, images: &mut Vec<ConversationImage>, depth: u8) {
        if depth == 8 {
            return;
        }
        if let Some(parts) = content.as_array() {
            for part in parts {
                visit(part, images, depth + 1);
            }
            return;
        }
        let kind = content["type"].as_str().unwrap_or_default();
        if matches!(kind, "content" | "tool_result") {
            visit(&content["content"], images, depth + 1);
        }
        if !matches!(
            kind,
            "image" | "input_image" | "output_image" | "inputImage" | "outputImage"
        ) {
            return;
        }
        let source = content.get("source").unwrap_or(content);
        let label = content["name"]
            .as_str()
            .or(content["alt"].as_str())
            .unwrap_or("");
        let mime = source["mimeType"]
            .as_str()
            .or(source["media_type"].as_str());
        if let Some(data) = source["data"]
            .as_str()
            .filter(|data| !data.is_empty() && data.len() <= MAX_BYTES.div_ceil(3) * 4)
        {
            if mime.is_some_and(|mime| mime.starts_with("image/")) {
                images.push(ConversationImage::embedded(data, label));
            }
        } else if let Some(target) = ["url", "uri", "imageUrl", "image_url", "path"]
            .into_iter()
            .find_map(|key| source[key].as_str().filter(|s| !s.is_empty()))
        {
            images.push(ConversationImage::reference(target, label));
        }
    }
    visit(content, &mut images, 0);
    images
}

pub(crate) fn codex_images(item: &Value) -> Vec<ConversationImage> {
    match item["type"].as_str().unwrap_or("") {
        "imageView" | "ImageView" | "view_image_tool_call" => {
            let path = item["path"].as_str();
            path.map(|path| ConversationImage::reference(path, ""))
                .into_iter()
                .collect()
        }
        "Extension" | "extension" if item["kind"] == "image_gen.generation" => {
            generated_images(item)
        }
        "imageGeneration"
        | "ImageGeneration"
        | "image_generation_call"
        | "image_generation_end" => generated_images(item),
        "mcpToolCall" | "McpToolCall" | "mcp_tool_call_end" => {
            let result = &item["result"];
            content_images(
                result
                    .get("Ok")
                    .unwrap_or(result)
                    .get("content")
                    .unwrap_or(&Value::Null),
            )
        }
        "dynamicToolCall" | "DynamicToolCall" => content_images(&item["contentItems"]),
        _ => Vec::new(),
    }
}

fn generated_images(item: &Value) -> Vec<ConversationImage> {
    let path = item["savedPath"]
        .as_str()
        .or(item["saved_path"].as_str())
        .filter(|path| !path.is_empty());
    let data = item["result"]
        .as_str()
        .filter(|data| !data.is_empty() && data.len() <= MAX_BYTES.div_ceil(3) * 4);
    let local = path.map(|path| ConversationImage::reference(path, ""));
    let label = local.as_ref().map_or("", |image| image.label.as_str());
    data.map(|data| {
        if data.starts_with("data:") {
            ConversationImage::reference(data, label)
        } else {
            ConversationImage::embedded(data, label)
        }
    })
    .or(local)
    .into_iter()
    .collect()
}

impl LoadedImage {
    fn reader(&self) -> image::ImageReader<std::io::Cursor<&[u8]>> {
        image::ImageReader::with_format(std::io::Cursor::new(self.bytes.as_slice()), self.format.codec())
    }

    pub fn dimensions(&self) -> Option<(u32, u32)> {
        displayable(self.reader())
    }

    /// Decode a single frame with limits before allocating the display image.
    pub fn decode(&self, width: u32, height: u32) -> Option<image::DynamicImage> {
        let mut reader = self.reader();
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(8192);
        limits.max_image_height = Some(8192);
        limits.max_alloc = Some(96 * 1024 * 1024);
        reader.limits(limits);
        let decoded = reader.decode().ok()?;
        if decoded.width() > width || decoded.height() > height {
            Some(decoded.thumbnail(width, height))
        } else {
            Some(decoded)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn extracts_claude_mcp_and_acp_image_blocks() {
        let claude = json!({"type":"tool_result","content":[{"type":"image","source":
            {"type":"base64","media_type":"image/png","data":"dGVzdA=="}}]});
        let mcp = json!({"type":"mcpToolCall","result":{"content":[
            {"type":"text","text":"result"},{"type":"image","mimeType":"image/png","data":"dGVzdA=="}]}});
        let acp = json!([{"type":"content","content":{"type":"image","mimeType":"image/png","data":"dGVzdA=="}}]);
        let expected = [ConversationImage::embedded("dGVzdA==", "")];
        assert_eq!(content_images(&claude), expected);
        assert_eq!(codex_images(&mcp), expected);
        assert_eq!(content_images(&acp), expected);
        assert!(
            content_images(&json!({"type":"text","data":"dGVzdA==","mimeType":"image/png"}))
                .is_empty()
        );
    }

    #[test]
    fn extracts_codex_image_generation_view_and_dynamic_tool_results() {
        let expected = [ConversationImage::reference("/work/photo.png", "")];
        assert_eq!(
            codex_images(&json!({"type":"imageView","path":"/work/photo.png"})),
            expected
        );
        assert_eq!(
            codex_images(&json!({"type":"image_generation_end","saved_path":"/work/photo.png"})),
            expected
        );
        assert_eq!(
            codex_images(
                &json!({"type":"Extension","kind":"image_gen.generation","savedPath":"/work/photo.png"})
            ),
            expected
        );
        let embedded = [ConversationImage::embedded("dGVzdA==", "")];
        assert_eq!(
            codex_images(&json!({"type":"imageGeneration","result":"dGVzdA=="})),
            embedded
        );
        assert_eq!(
            codex_images(&json!({"type":"dynamicToolCall","contentItems":[
            {"type":"inputImage","imageUrl":"data:image/png;base64,dGVzdA=="}]})),
            embedded
        );
    }

    #[test]
    fn resolves_local_and_wsl_image_paths() {
        let context = ImageContext {
            cwd: Some("/work/project".into()),
            location: Location::Native,
        };
        assert_eq!(
            local_path("out/plot.png", &context, false),
            Some("/work/project/out/plot.png".into())
        );
        #[cfg(unix)]
        assert_eq!(
            local_path("file:///tmp/a%20b.png", &context, false),
            Some("/tmp/a b.png".into())
        );
        let wsl = ImageContext {
            location: Location::Wsl {
                distro: "Ubuntu".into(),
            },
            ..context
        };
        assert_eq!(
            local_path("out/plot.png", &wsl, true),
            Some(r"\\wsl.localhost\Ubuntu\work\project\out\plot.png".into())
        );
        assert_eq!(
            local_path("/mnt/c/a.png", &wsl, true),
            Some(r"\\wsl.localhost\Ubuntu\mnt\c\a.png".into())
        );
        assert!(local_path(r"\\external\share\image.png", &wsl, true).is_none());
    }

    #[test]
    fn remote_images_require_public_addresses_and_local_images_require_raster_headers() {
        for ip in [
            "127.0.0.1",
            "192.168.1.1",
            "100.100.100.100",
            "::1",
            "::ffff:127.0.0.1",
            "fc00::1",
        ] {
            assert!(!public_ip(ip.parse().unwrap()), "{ip}");
        }
        assert!(public_ip("1.1.1.1".parse().unwrap()));
        assert!(public_ip("2606:4700::1111".parse().unwrap()));
        let directory = tempfile::tempdir().unwrap();
        let context = ImageContext {
            cwd: Some(directory.path().into()),
            location: Location::Native,
        };
        let target = directory.path().join("test.png");
        fs::write(&target, b"<svg></svg>").unwrap();
        assert!(ConversationImage::reference("test.png", "")
            .load(&context)
            .is_none());
        fs::write(&target, b"\x89PNG\r\n\x1a\n").unwrap();
        assert!(ConversationImage::reference("test.png", "")
            .load(&context)
            .is_none());
        image::RgbImage::from_pixel(800, 400, image::Rgb([12, 71, 93]))
            .save(target)
            .unwrap();
        let loaded = ConversationImage::reference("test.png", "")
            .load(&context)
            .unwrap();
        assert_eq!(loaded.format, Format::Png);
        assert_eq!(loaded.decode(200, 200).unwrap().width(), 200);
        assert_eq!(loaded.decode(200, 200).unwrap().height(), 100);
    }

    #[test]
    fn reads_the_size_of_every_supported_format_from_its_header() {
        let directory = tempfile::tempdir().unwrap();
        let context = ImageContext { cwd: Some(directory.path().into()), location: Location::Native };
        let pixels = image::DynamicImage::ImageRgba8(image::RgbaImage::new(120, 80));
        for name in ["a.png", "b.jpg", "c.gif", "d.webp", "e.bmp", "f.ico", "with space.png"] {
            let path = directory.path().join(name);
            match name {
                "b.jpg" => pixels.to_rgb8().save(&path).unwrap(),
                _ => pixels.save(&path).unwrap(),
            }
            let image = ConversationImage::reference(&name.replace(' ', "%20"), "");
            assert_eq!(image.dimensions(&context), Some((120, 80)), "{name}");
            let decoded = image.load(&context).unwrap().decode(60, 60).unwrap();
            assert_eq!((decoded.width(), decoded.height()), (60, 40), "{name}");
        }
        assert_eq!(ConversationImage::reference("missing.png", "").dimensions(&context), None);
    }
}
