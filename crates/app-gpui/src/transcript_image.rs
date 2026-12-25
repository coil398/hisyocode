use std::{
    collections::{HashMap, VecDeque},
    hash::{DefaultHasher, Hash, Hasher},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use gpui::{
    canvas, div, img, point, prelude::*, px, rgb, size, AnyElement, Bounds, ClickEvent,
    App, ClipboardItem, Context, Corners, Div, ElementId, Global, ImageCacheProvider,
    Img, ObjectFit, Pixels, RenderImage, StyledImage, WeakEntity, Window,
};
use image::{AnimationDecoder, ImageDecoder};
use hisyocode_core::conversation_image::{ConversationImage, Format, ImageContext, ImageSource, LoadedImage};
use hisyocode_core::threads::ThreadKey;

use crate::{
    root::RootView,
    theme::{self, Theme},
    ui::{self, ButtonVariant},
};

const THUMBNAIL_BYTES: usize = 24 * 1024 * 1024;
const THUMBNAIL_ENTRIES: usize = 96;
const DIMENSION_ENTRIES: usize = 4096;
const DECODE_JOBS: usize = 2;
const UNREADABLE_HEIGHT: Pixels = px(32.);
const LIGHTBOX_VIEWPORT_RATIO: f32 = 0.9;
const ANIMATION_FULL_BYTES: usize = 96 * 1024 * 1024;

fn animate_images(window: &Window, cx: &App) -> bool {
    window.is_window_active() && !theme::reduce_motion(cx)
}

pub(crate) fn preview_image(
    picture: Img,
    id: impl Into<ElementId>,
    window: &Window,
    cx: &App,
) -> AnyElement {
    if animate_images(window, cx) {
        picture.id(id).into_any_element()
    } else {
        picture.into_any_element()
    }
}

pub(crate) fn file_thumbnail(path: PathBuf) -> impl IntoElement + Styled {
    let mut cache = ui::file_image_cache(&path);
    let resource = path.into();
    canvas(
        move |bounds, window, cx| {
            if !bounds.intersects(&window.content_mask().bounds) {
                return None;
            }
            let image = cache.provide(window, cx).load(&resource, window, cx)?.ok()?;
            let id = ("file-thumbnail", image.id.0);
            let mut picture = preview_image(img(image).size_full().object_fit(ObjectFit::Contain), id, window, cx);
            picture.prepaint_as_root(bounds.origin, bounds.size.into(), window, cx);
            Some(picture)
        },
        |_, picture, window, cx| {
            if let Some(mut picture) = picture {
                picture.paint(window, cx);
            }
        },
    )
}

/// A sent attachment, scaled into the element. Decoded images stay in the conversation's shared cache.
pub(crate) fn attachment_thumbnail(path: &Path, root: WeakEntity<RootView>) -> impl IntoElement + Styled {
    let image = ConversationImage { label: String::new(), source: ImageSource::Stored(path.to_string_lossy().into()) };
    let context = Arc::new(ImageContext { cwd: None, location: Default::default() });
    canvas(
        move |bounds, window, cx| {
            if !bounds.intersects(&window.content_mask().bounds) {
                return None;
            }
            let limit = |side: Pixels| (f32::from(side) * window.scale_factor()) as u32;
            let size = DecodeSize::Thumbnail(limit(bounds.size.width), limit(bounds.size.height));
            match request_image(Request::new(image, context, size), root, window, cx) {
                Some(State::Ready(image, _)) => Some(image),
                _ => None,
            }
        },
        |bounds, image, window, _| {
            let Some(image) = image else { return };
            let bounds = ObjectFit::Contain.get_bounds(bounds, image.size(0));
            let _ = window.paint_image(bounds, Corners::default(), image, 0, false);
        },
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DecodeSize {
    Thumbnail(u32, u32),
    Full,
}

impl DecodeSize {
    fn limits(self) -> (u32, u32) {
        match self {
            Self::Thumbnail(width, height) => (width, height),
            Self::Full => (2560, 2560),
        }
    }
}

#[derive(Clone)]
struct Request {
    image: ConversationImage,
    context: Arc<ImageContext>,
    size: DecodeSize,
    source_key: u64,
}

impl Request {
    fn new(image: ConversationImage, context: Arc<ImageContext>, size: DecodeSize) -> Self {
        // The dimensions table does not retain source strings, which can contain embedded images.
        let mut source = DefaultHasher::new();
        match &image.source {
            ImageSource::Base64(data) => {
                0u8.hash(&mut source);
                data.len().hash(&mut source);
                if data.len() <= 32 {
                    data.as_bytes().hash(&mut source);
                } else {
                    let bytes = data.as_bytes();
                    let last = bytes.len() - 32;
                    for sample in 0..16 {
                        let start = (sample * last) / 15;
                        bytes[start..start + 32].hash(&mut source);
                    }
                }
            }
            ImageSource::Reference(reference) => {
                1u8.hash(&mut source);
                reference.hash(&mut source);
            }
            ImageSource::Stored(path) => {
                2u8.hash(&mut source);
                path.hash(&mut source);
            }
        }
        context.cwd.hash(&mut source);
        if let hisyocode_core::agent::location::Location::Wsl { distro } = &context.location {
            distro.hash(&mut source);
        }
        Self {
            image,
            context,
            size,
            source_key: source.finish(),
        }
    }

    fn is_local_reference(&self) -> bool {
        matches!(&self.image.source, ImageSource::Reference(path)
            if !path.starts_with("http:") && !path.starts_with("https:"))
    }

    fn at_output(mut self, output: u64, index: usize) -> Self {
        // A tool can overwrite a file and show the same path again in another row.
        if self.is_local_reference() {
            let mut key = DefaultHasher::new();
            (self.source_key, output, index).hash(&mut key);
            self.source_key = key.finish();
        }
        self
    }

    fn embedded_source_bytes(&self) -> usize {
        match &self.image.source {
            ImageSource::Base64(data) => data.len(),
            _ => 0,
        }
    }
}

impl PartialEq for Request {
    fn eq(&self, other: &Self) -> bool {
        self.size == other.size
            && self.source_key == other.source_key
            && same_source(&self.image.source, &other.image.source)
            && (Arc::ptr_eq(&self.context, &other.context)
                || (self.context.cwd == other.context.cwd
                    && self.context.location == other.context.location))
    }
}

fn same_source(left: &ImageSource, right: &ImageSource) -> bool {
    match (left, right) {
        (ImageSource::Reference(a), ImageSource::Reference(b))
        | (ImageSource::Base64(a), ImageSource::Base64(b))
        | (ImageSource::Stored(a), ImageSource::Stored(b)) => Arc::ptr_eq(a, b) || a == b,
        _ => false,
    }
}

#[derive(Clone)]
enum State {
    Pending,
    Ready(Arc<RenderImage>, Instant),
    Failed,
}

impl State {
    fn bytes(&self) -> usize {
        match self {
            Self::Ready(image, _) => (0..image.frame_count())
                .filter_map(|index| image.as_bytes(index))
                .fold(0usize, |total, bytes| {
                    total
                        .saturating_add(bytes.len())
                        .saturating_add(std::mem::size_of::<image::Frame>())
                }),
            _ => 0,
        }
    }
}

struct Entry {
    request: Request,
    state: State,
    visible_in: u64,
    snapshot: Option<Arc<LoadedImage>>,
}

struct Dimensions {
    /// `None` when the file is missing or cannot be shown.
    original: Option<(u32, u32)>,
    last_seen: u64,
}

#[derive(Default)]
struct Cache {
    entries: VecDeque<Entry>,
    dimensions: HashMap<u64, Dimensions>,
    frame: u64,
    finishing_frame: bool,
    pending: usize,
    full_pending: usize,
    bytes: usize,
    #[cfg(any(test, feature = "bench"))]
    bench: ImageBenchStats,
    #[cfg(feature = "bench")]
    image_ids: HashMap<u64, usize>,
    #[cfg(feature = "bench")]
    painted_heights: HashMap<(u64, bool), f32>,
    #[cfg(feature = "bench")]
    events: Vec<ImageEvent>,
}
impl Global for Cache {}

impl Cache {
    fn snapshot(&self, request: &Request) -> Option<Arc<LoadedImage>> {
        self.entries.iter().rev().find(|entry| {
            entry.snapshot.is_some() && entry.request.source_key == request.source_key
                && same_source(&entry.request.image.source, &request.image.source)
        })?.snapshot.clone()
    }

    fn remember_dimensions(&mut self, source: u64, original: Option<(u32, u32)>) {
        self.dimensions.insert(
            source,
            Dimensions {
                original,
                last_seen: self.frame,
            },
        );
        if self.dimensions.len() > DIMENSION_ENTRIES {
            if let Some((&oldest, _)) = self
                .dimensions
                .iter()
                .filter(|&(&key, _)| key != source)
                .min_by_key(|(_, dimensions)| dimensions.last_seen)
            {
                self.dimensions.remove(&oldest);
            }
        }
    }

    fn trim(&mut self, window: &mut Window) {
        let mut thumbnails = self
            .entries
            .iter()
            .filter(|entry| entry.request.size != DecodeSize::Full)
            .count();
        while self.bytes > THUMBNAIL_BYTES || thumbnails > THUMBNAIL_ENTRIES {
            let Some(index) = self.entries.iter().position(|entry| {
                entry.request.size != DecodeSize::Full
                    && entry.visible_in != self.frame
                    && !matches!(entry.state, State::Pending)
            }) else {
                break;
            };
            let entry = self.entries.remove(index).unwrap();
            thumbnails -= 1;
            self.bytes -= entry.state.bytes() + entry.request.embedded_source_bytes()
                + entry.snapshot.as_ref().map_or(0, |image| image.bytes.len());
            #[cfg(any(test, feature = "bench"))]
            {
                self.bench.evictions += 1;
            }
            #[cfg(feature = "bench")]
            self.record(
                entry.request.source_key,
                ImageEventKind::Evicted {
                    visible: entry.visible_in == self.frame,
                },
            );
            if let State::Ready(image, _) = entry.state {
                let _ = window.drop_image(image);
            }
        }
    }
}

/// Image sizes read from file headers while a history window loads in the background.
pub(crate) struct ImageSizes {
    sizes: HashMap<u64, Option<(u32, u32)>>,
    known: HashMap<u64, Option<(u32, u32)>>,
    thread: ThreadKey,
    context: Arc<ImageContext>,
}

impl ImageSizes {
    pub(crate) fn new(session: &hisyocode_core::session::Session, previous: Option<&Self>) -> Self {
        Self {
            sizes: HashMap::new(),
            known: previous.map_or_else(HashMap::new, |previous| previous.sizes.clone()),
            thread: ThreadKey::of(session),
            context: Arc::new(session.into()),
        }
    }

    /// `id` is the group ID the images are drawn with.
    pub(crate) fn measure(&mut self, id: &str, images: &[ConversationImage]) {
        let gallery = Gallery::new(images, self.context.clone(), self.thread.clone(), id);
        for (index, image) in images.iter().enumerate() {
            let source = gallery.full_request(index).source_key;
            let size = self.known.get(&source).copied().flatten().or_else(|| image.dimensions(&self.context));
            // A web image that is not downloaded yet keeps its nominal height.
            if size.is_some() || !image.is_remote() {
                self.sizes.insert(source, size);
            }
        }
    }

    pub(crate) fn remember(&self, cx: &mut App) {
        let cache = cx.default_global::<Cache>();
        for (&source, &size) in &self.sizes {
            // Decoding reads the file later, so its size wins.
            if cache.dimensions.get(&source).is_none_or(|known| known.original.is_none()) {
                cache.remember_dimensions(source, size);
            }
        }
    }
}

fn begin_thumbnail_frame(window: &Window, cx: &mut gpui::App) {
    // Thumbnail drawing is limited to the cached conversation view; each frame sees all visible images before eviction.
    let cache = cx.default_global::<Cache>();
    if cache.finishing_frame {
        return;
    }
    cache.frame += 1;
    cache.finishing_frame = true;
    // Effects run after the draw, once every thumbnail canvas has seen the viewport.
    window.defer(cx, |window, cx| {
        let cache = cx.global_mut::<Cache>();
        cache.finishing_frame = false;
        cache.trim(window);
    });
}

#[cfg(any(test, feature = "bench"))]
#[derive(Clone, Copy, Default)]
#[cfg_attr(feature = "bench", derive(serde::Serialize))]
pub(crate) struct ImageBenchStats {
    pub decodes: u64,
    pub evictions: u64,
    #[cfg(feature = "bench")]
    pub requests: u64,
    #[cfg(feature = "bench")]
    pub not_ready: u64,
    #[cfg(feature = "bench")]
    pub entries: usize,
    #[cfg(feature = "bench")]
    pub bytes: usize,
    #[cfg(feature = "bench")]
    pub pending: usize,
    #[cfg(feature = "bench")]
    #[serde(skip)]
    pub event_count: usize,
}

#[cfg(feature = "bench")]
pub(crate) fn bench_stats(cx: &gpui::App) -> ImageBenchStats {
    cx.try_global::<Cache>()
        .map_or_else(ImageBenchStats::default, |cache| ImageBenchStats {
            entries: cache.entries.len(),
            bytes: cache.bytes,
            pending: cache.pending,
            event_count: cache.events.len(),
            ..cache.bench
        })
}

#[cfg(feature = "bench")]
#[derive(Clone, serde::Serialize)]
pub(crate) struct ImageEvent {
    elapsed_ms: f64,
    id: usize,
    #[serde(flatten)]
    kind: ImageEventKind,
}

#[cfg(feature = "bench")]
#[derive(Clone, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ImageEventKind {
    DecodeStarted,
    DecodeFinished { ready: bool },
    Evicted { visible: bool },
    HeightChanged { before_pt: f32, after_pt: f32 },
}

#[cfg(feature = "bench")]
impl Cache {
    fn image_id(&mut self, source: u64) -> usize {
        let next = self.image_ids.len() + 1;
        *self.image_ids.entry(source).or_insert(next)
    }

    fn record(&mut self, source: u64, kind: ImageEventKind) {
        if let Some(elapsed_ms) = crate::root::bench::sample_time_ms() {
            let id = self.image_id(source);
            self.events.push(ImageEvent {
                elapsed_ms,
                id,
                kind,
            });
        }
    }

    fn record_height(&mut self, source: u64, multiple: bool, after_pt: f32) {
        self.image_id(source);
        if let Some(before_pt) = self.painted_heights.insert((source, multiple), after_pt) {
            if before_pt != after_pt {
                self.record(
                    source,
                    ImageEventKind::HeightChanged {
                        before_pt,
                        after_pt,
                    },
                );
            }
        }
    }
}

#[cfg(feature = "bench")]
pub(crate) fn bench_events(cx: &gpui::App, start: usize) -> Vec<ImageEvent> {
    cx.try_global::<Cache>()
        .map_or_else(Vec::new, |cache| cache.events[start..].to_vec())
}

#[derive(Clone)]
pub(crate) struct Gallery {
    images: Arc<[ConversationImage]>,
    context: Arc<ImageContext>,
    thread: ThreadKey,
    output: u64,
}

impl Gallery {
    pub(crate) fn new(
        images: &[ConversationImage],
        context: Arc<ImageContext>,
        thread: ThreadKey,
        id: &str,
    ) -> Self {
        let mut output = DefaultHasher::new();
        (&thread, id).hash(&mut output);
        Self {
            images: images.into(),
            context,
            thread,
            output: output.finish(),
        }
    }

    fn full_request(&self, index: usize) -> Request {
        Request::new(
            self.images[index].clone(),
            self.context.clone(),
            DecodeSize::Full,
        ).at_output(self.output, index)
    }

    pub(crate) fn thumbnails(&self, root: WeakEntity<RootView>, theme: Theme, id: &str) -> Div {
        let columns = match self.images.len() {
            0 | 1 => 1,
            2 | 4 => 2,
            _ => 3,
        };
        let gallery = self.clone();
        div().flex().flex_col().gap(theme::SP_2).w_full().children(
            (0..self.images.len())
                .collect::<Vec<_>>()
                .chunks(columns)
                .map(|row| {
                    div().flex().gap(theme::SP_2).w_full().min_w_0().children(
                        row.iter().copied().map(|index| {
                            let image = self.images[index].clone();
                            let open = root.clone();
                            let gallery = gallery.clone();
                            let label = image.label.clone();
                            div()
                                .id(gpui::SharedString::from(format!("{id}-image-{index}")))
                                .debug_selector(|| "transcript-image-thumbnail".into())
                                .flex_1()
                                .min_w_0()
                                .rounded(theme::R_CARD)
                                .tooltip(theme::tooltip(label))
                                .on_click(move |_: &ClickEvent, window, cx| {
                                    let _ = open.update(cx, |root, cx| {
                                        root.open_image(gallery.clone(), index, window, cx)
                                    });
                                })
                                .child(Thumbnail {
                                    image,
                                    output: (self.output, index),
                                    context: self.context.clone(),
                                    root: root.clone(),
                                    theme,
                                    multiple: columns > 1,
                                })
                        }),
                    )
                }),
        )
    }
}

struct Thumbnail {
    output: (u64, usize),
    image: ConversationImage,
    context: Arc<ImageContext>,
    root: WeakEntity<RootView>,
    theme: Theme,
    multiple: bool,
}

fn thumbnail_extent(multiple: bool) -> (f32, f32) {
    if multiple {
        (210., 220.)
    } else {
        (510., 360.)
    }
}

fn thumbnail_size(multiple: bool, scale: f32) -> DecodeSize {
    let (width, height) = thumbnail_extent(multiple);
    DecodeSize::Thumbnail((width * scale) as u32, (height * scale) as u32)
}

fn thumbnail_height(original: Option<(u32, u32)>, multiple: bool) -> Pixels {
    let (target_width, max_height) = thumbnail_extent(multiple);
    px(
        original.map_or(if multiple { 144. } else { 200. }, |(width, height)| {
            (height as f32 * (target_width / width as f32).min(1.)).clamp(68., max_height)
        }),
    )
}

// PNG dimensions are in the first 24 bytes. Read only that much of an
// embedded source so its row reserves the final height before pixel decoding.
fn embedded_png_dimensions(source: &ImageSource) -> Option<(u32, u32)> {
    use base64::{engine::general_purpose::STANDARD, Engine as _};

    let ImageSource::Base64(encoded) = source else { return None };
    if encoded.len() > hisyocode_core::conversation_image::MAX_BYTES.div_ceil(3) * 4 {
        return None;
    }
    let mut header = [0; 24];
    STANDARD.decode_slice(encoded.as_bytes().get(..32)?, &mut header).ok()?;
    if !header.starts_with(b"\x89PNG\r\n\x1a\n") || &header[8..16] != b"\0\0\0\x0dIHDR" {
        return None;
    }
    let width = u32::from_be_bytes(header[16..20].try_into().ok()?);
    let height = u32::from_be_bytes(header[20..24].try_into().ok()?);
    // Match LoadedImage::dimensions and the pixel decoder's dimension limits.
    (width > 0 && height > 0 && width <= 8192 && height <= 8192).then_some((width, height))
}

impl gpui::RenderOnce for Thumbnail {
    fn render(self, window: &mut Window, cx: &mut gpui::App) -> impl IntoElement {
        let Self {
            output,
            image,
            context,
            root,
            theme,
            multiple,
        } = self;
        let request = Request::new(
            image,
            context,
            thumbnail_size(multiple, window.scale_factor()),
        ).at_output(output.0, output.1);
        let known = cx
            .try_global::<Cache>()
            .and_then(|cache| cache.dimensions.get(&request.source_key))
            .map(|dimensions| dimensions.original);
        let original = known.unwrap_or_else(|| embedded_png_dimensions(&request.image.source));
        let height = if known == Some(None) { UNREADABLE_HEIGHT } else { thumbnail_height(original, multiple) };
        if matches!(cached(&request, cx), Some(State::Failed)) {
            let visible_request = request.clone();
            return div()
                .w_full()
                .h(if original.is_some() { height } else { UNREADABLE_HEIGHT })
                .rounded(theme::R_CARD)
                .border_1()
                .border_color(rgb(theme.line))
                .px_2()
                .flex()
                .items_center()
                .text_color(rgb(theme.fg[1]))
                .text_size(theme::TEXT_XS)
                .truncate()
                .child(request.image.filename())
                .relative()
                .child(
                    canvas(
                        move |bounds, window, cx| {
                            if !bounds.intersects(&window.content_mask().bounds) {
                                return None;
                            }
                            begin_thumbnail_frame(window, cx);
                            let cache = cx.global_mut::<Cache>();
                            let frame = cache.frame;
                            if let Some(entry) = cache.entries.iter_mut().find(|entry| entry.request == visible_request) {
                                entry.visible_in = frame;
                            }
                            #[cfg(feature = "bench")]
                            {
                                cache.bench.requests += 1;
                                cache.bench.not_ready += 1;
                            }
                            Some(())
                        },
                        |_, _, _, _| {},
                    )
                    .absolute()
                    .inset_0(),
                );
        }
        #[cfg(feature = "bench")]
        let source = request.source_key;
        div().h(height).w_full().cursor_pointer().child(
            canvas(
                move |bounds, window, cx| {
                    if !bounds.intersects(&window.content_mask().bounds) {
                        return None;
                    }
                    match request_image(request, root, window, cx) {
                        Some(State::Ready(image, ready_at)) => Some(Some((image, ready_at))),
                        Some(State::Failed) => None,
                        _ => Some(None),
                    }
                },
                move |bounds, state, window, _cx| {
                    let Some(state) = state else { return };
                    #[cfg(feature = "bench")]
                    {
                        let cache = _cx.global_mut::<Cache>();
                        cache.bench.requests += 1;
                        cache.bench.not_ready += u64::from(state.is_none());
                        cache.record_height(source, multiple, f32::from(bounds.size.height));
                    }
                    let bounds =
                        original.map_or(bounds, |original| fitted(bounds, original, multiple));
                    let corners = Corners::all(theme::R_CARD);
                    window.paint_quad(gpui::quad(
                        bounds,
                        corners,
                        rgb(theme.bg[2]),
                        gpui::Edges::all(px(1.)),
                        rgb(theme.line),
                        gpui::BorderStyle::Solid,
                    ));
                    if let Some((image, ready_at)) = state {
                        let inner = bounds.dilate(-px(1.));
                        let frame_index = if image.frame_count() > 1 && animate_images(window, _cx) {
                            window.request_animation_frame();
                            animation_frame(&image, ready_at, _cx.background_executor().now())
                        } else {
                            0
                        };
                        let _ = window.paint_image(
                            inner,
                            Corners::all(theme::R_CARD - px(1.)),
                            image,
                            frame_index,
                            false,
                        );
                    }
                },
            )
            .size_full(),
        )
    }
}

impl gpui::IntoElement for Thumbnail {
    type Element = gpui::Component<Self>;
    fn into_element(self) -> Self::Element {
        gpui::Component::new(self)
    }
}

fn fitted(bounds: Bounds<Pixels>, original: (u32, u32), multiple: bool) -> Bounds<Pixels> {
    let width = original.0 as f32;
    let height = original.1 as f32;
    let max_width = thumbnail_extent(multiple).0;
    let scale = (f32::from(bounds.size.width).min(max_width) / width)
        .min(f32::from(bounds.size.height) / height)
        .min(1.);
    let extent = size(px(width * scale), px(height * scale));
    gpui::bounds(
        point(bounds.origin.x, bounds.center().y - extent.height / 2.),
        extent,
    )
}

fn cached(request: &Request, cx: &gpui::App) -> Option<State> {
    cx.try_global::<Cache>()?
        .entries
        .iter()
        .rev()
        .find(|entry| &entry.request == request)
        .map(|entry| entry.state.clone())
}

fn decode_image(request: &Request, snapshot: Option<Arc<LoadedImage>>)
    -> Option<(Arc<RenderImage>, Option<(u32, u32)>, Option<Arc<LoadedImage>>)>
{
    let _timer = hisyocode_core::dlog::slow("transcript.image.decode");
    let loaded = match snapshot {
        Some(image) => image,
        None => Arc::new(request.image.load(&request.context)?),
    };
    let original = (request.size != DecodeSize::Full)
        .then(|| loaded.dimensions())
        .flatten();
    let (width, height) = request.size.limits();
    let mut frames = if loaded.format == Format::Gif {
        let budget = match request.size {
            DecodeSize::Thumbnail(..) => THUMBNAIL_BYTES,
            DecodeSize::Full => ANIMATION_FULL_BYTES,
        };
        decode_gif(&loaded, width, height, budget)?
    } else {
        vec![image::Frame::new(loaded.decode(width, height)?.into_rgba8())]
    };
    for frame in &mut frames {
        for pixel in frame.buffer_mut().chunks_exact_mut(4) {
            pixel.swap(0, 2);
        }
    }
    let snapshot = request.is_local_reference().then_some(loaded);
    Some((Arc::new(RenderImage::new(frames)), original, snapshot))
}

fn decode_gif(
    loaded: &hisyocode_core::conversation_image::LoadedImage,
    width: u32,
    height: u32,
    max_bytes: usize,
) -> Option<Vec<image::Frame>> {
    let mut decoder = image::codecs::gif::GifDecoder::new(std::io::Cursor::new(&loaded.bytes)).ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(96 * 1024 * 1024);
    decoder.set_limits(limits).ok()?;
    let mut frames: Vec<image::Frame> = Vec::new();
    let mut decoded_bytes = 0usize;
    let (source_width, source_height) = decoder.dimensions();
    let mut output_size = (width.min(source_width), height.min(source_height));
    let output_dimensions = |bounds: (u32, u32)| {
        let scale = (f64::from(bounds.0) / f64::from(source_width))
            .min(f64::from(bounds.1) / f64::from(source_height))
            .min(1.);
        (
            (f64::from(source_width) * scale).round().max(1.) as u32,
            (f64::from(source_height) * scale).round().max(1.) as u32,
        )
    };
    let thumbnail_gif_frame = |pixels: image::RgbaImage, dimensions: (u32, u32)| {
        if pixels.dimensions() != dimensions {
            image::DynamicImage::ImageRgba8(pixels)
                .thumbnail_exact(dimensions.0, dimensions.1)
                .into_rgba8()
        } else {
            pixels
        }
    };
    let frame_bytes = |pixels: &image::RgbaImage| {
        pixels
            .as_raw()
            .len()
            .saturating_add(std::mem::size_of::<image::Frame>())
    };
    for frame in decoder.into_frames() {
        let frame = frame.ok()?;
        let delay = frame.delay();
        let mut pixels = thumbnail_gif_frame(frame.into_buffer(), output_dimensions(output_size));
        loop {
            let next_bytes = decoded_bytes
                .checked_add(frame_bytes(&pixels))
                .filter(|bytes| *bytes <= max_bytes);
            if let Some(next_bytes) = next_bytes {
                decoded_bytes = next_bytes;
                break;
            }
            if output_size == (1, 1) {
                return None;
            }
            output_size = ((output_size.0 / 2).max(1), (output_size.1 / 2).max(1));
            let output_dimensions = output_dimensions(output_size);
            for frame in &mut frames {
                let delay = frame.delay();
                let old_pixels = std::mem::replace(
                    frame.buffer_mut(),
                    image::RgbaImage::new(0, 0),
                );
                let pixels = thumbnail_gif_frame(old_pixels, output_dimensions);
                *frame = image::Frame::from_parts(pixels, 0, 0, delay);
            }
            decoded_bytes = frames.iter().fold(0usize, |total, frame| {
                total.saturating_add(frame_bytes(frame.buffer()))
            });
            pixels = thumbnail_gif_frame(pixels, output_dimensions);
        }
        frames.push(image::Frame::from_parts(pixels, 0, 0, delay));
    }
    (!frames.is_empty()).then_some(frames)
}

fn animation_frame(image: &RenderImage, started_at: Instant, now: Instant) -> usize {
    if image.frame_count() < 2 {
        return 0;
    }
    let frame_delay = |index| Duration::from(image.delay(index)).max(Duration::from_millis(10));
    let total = (0..image.frame_count()).fold(Duration::ZERO, |total, index| {
        total.saturating_add(frame_delay(index))
    });
    let elapsed_nanos = now.saturating_duration_since(started_at).as_nanos() % total.as_nanos();
    let mut elapsed = Duration::new(
        (elapsed_nanos / 1_000_000_000) as u64,
        (elapsed_nanos % 1_000_000_000) as u32,
    );
    for index in 0..image.frame_count() {
        let delay = frame_delay(index);
        if elapsed < delay {
            return index;
        }
        elapsed -= delay;
    }
    0
}

fn request_image(
    request: Request,
    root: WeakEntity<RootView>,
    window: &mut Window,
    cx: &mut gpui::App,
) -> Option<State> {
    let state = request_exact(request.clone(), root, window, cx);
    if request.size == DecodeSize::Full || matches!(state, Some(State::Ready(..) | State::Failed)) {
        return state;
    }
    // Keep painting the size on screen while another size decodes.
    let cache = cx.global_mut::<Cache>();
    let frame = cache.frame;
    let shown = cache.entries.iter_mut().rev().find(|entry| {
        matches!(entry.state, State::Ready(..))
            && entry.request.size != DecodeSize::Full
            && entry.request.source_key == request.source_key
            && same_source(&entry.request.image.source, &request.image.source)
    });
    shown.map_or(state, |entry| {
        entry.visible_in = frame;
        Some(entry.state.clone())
    })
}

fn request_exact(
    request: Request,
    root: WeakEntity<RootView>,
    window: &mut Window,
    cx: &mut gpui::App,
) -> Option<State> {
    let thumbnail = request.size != DecodeSize::Full;
    if thumbnail {
        begin_thumbnail_frame(window, cx);
    }
    let cache = cx.default_global::<Cache>();
    let visible_in = if thumbnail { cache.frame } else { 0 };
    if thumbnail {
        if let Some(dimensions) = cache.dimensions.get_mut(&request.source_key) {
            dimensions.last_seen = visible_in;
        }
    }
    if let Some(index) = cache
        .entries
        .iter()
        .rposition(|entry| entry.request == request)
    {
        let mut entry = cache.entries.remove(index)?;
        entry.visible_in = visible_in;
        let state = entry.state.clone();
        cache.entries.push_back(entry);
        return Some(state);
    }
    if (thumbnail && cache.pending >= DECODE_JOBS) || (!thumbnail && cache.full_pending >= 1) {
        return None;
    }
    #[cfg(any(test, feature = "bench"))]
    {
        cache.bench.decodes += 1;
    }
    #[cfg(feature = "bench")]
    cache.record(request.source_key, ImageEventKind::DecodeStarted);
    if thumbnail {
        cache.pending += 1;
    } else {
        cache.full_pending += 1;
    }
    if thumbnail {
        cache.bytes += request.embedded_source_bytes();
    }
    let snapshot = cache.snapshot(&request);
    cache.entries.push_back(Entry {
        snapshot: None,
        request: request.clone(),
        state: State::Pending,
        visible_in,
    });
    window.defer(cx, move |window, cx| {
        let handle = window.window_handle();
        let job = cx.background_executor().spawn({
            let request = request.clone();
            async move { decode_image(&request, snapshot) }
        });
        cx.spawn(async move |cx| {
            let decoded = job.await;
            let _ = handle.update(cx, |_, window, cx| {
                let (state, original, snapshot) = match decoded {
                    Some((image, original, snapshot)) => (
                        State::Ready(image, cx.background_executor().now()),
                        original,
                        snapshot,
                    ),
                    None => (State::Failed, None, None),
                };
                let cache = cx.global_mut::<Cache>();
                if thumbnail {
                    cache.pending -= 1;
                } else {
                    cache.full_pending -= 1;
                }
                #[cfg(feature = "bench")]
                cache.record(
                    request.source_key,
                    ImageEventKind::DecodeFinished {
                        ready: matches!(state, State::Ready(..)),
                    },
                );
                if original.is_some() {
                    cache.remember_dimensions(request.source_key, original);
                }
                if let Some(entry) = cache
                    .entries
                    .iter_mut()
                    .find(|entry| entry.request == request)
                {
                    if thumbnail {
                        cache.bytes += state.bytes() + snapshot.as_ref().map_or(0, |image| image.bytes.len());
                    }
                    entry.snapshot = snapshot;
                    entry.state = state;
                }
                let _ = root.update(cx, |_, cx| cx.notify());
                window.refresh();
            });
        })
        .detach();
    });
    Some(State::Pending)
}

pub(crate) struct Lightbox {
    gallery: Gallery,
    index: usize,
    focus: gpui::FocusHandle,
}

impl Lightbox {
    #[cfg(test)]
    pub(crate) fn image_index(&self) -> usize {
        self.index
    }

    pub(crate) fn focus(&self, window: &mut Window) {
        self.focus.focus(window);
    }
}

impl RootView {
    fn open_image(
        &mut self,
        gallery: Gallery,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let focus = cx.focus_handle();
        focus.focus(window);
        self.lightbox = Some(Lightbox {
            gallery,
            index,
            focus,
        });
        cx.notify();
    }

    pub(crate) fn close_image(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(lightbox) = self.lightbox.take() {
            release_full(&lightbox.gallery.full_request(lightbox.index), window, cx);
            self.ensure_focus(cx).focus(window);
        }
        cx.notify();
    }

    fn step_image(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(lightbox) = &mut self.lightbox else {
            return;
        };
        let index = lightbox
            .index
            .saturating_add_signed(step)
            .min(lightbox.gallery.images.len() - 1);
        if index != lightbox.index {
            release_full(&lightbox.gallery.full_request(lightbox.index), window, cx);
            lightbox.index = index;
            cx.notify();
        }
    }

    pub(crate) fn sync_image_lightbox(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .lightbox
            .as_ref()
            .is_some_and(|lightbox| self.displayed_key().as_ref() != Some(&lightbox.gallery.thread))
        {
            self.close_image(window, cx);
        }
    }

    pub(crate) fn image_key(
        &mut self,
        key: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.lightbox.is_none() {
            return false;
        }
        match key {
            "escape" => self.close_image(window, cx),
            "left" => self.step_image(-1, window, cx),
            "right" => self.step_image(1, window, cx),
            _ => {}
        }
        true
    }

    pub(crate) fn render_image_lightbox(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Stateful<Div>> {
        let lightbox = self.lightbox.as_ref()?;
        if self.displayed_key().as_ref() != Some(&lightbox.gallery.thread) {
            return None;
        }
        let theme = Theme::DARK;
        let toolbar_height = theme::TOPBAR_H.to_pixels(window.rem_size());
        let vertical_margin = toolbar_height * 2.;
        let request = lightbox.gallery.full_request(lightbox.index);
        let cached = cached(&request, cx);
        let can_act = matches!(cached, Some(State::Ready(..)));
        let content: AnyElement = match cached {
            Some(State::Ready(image, ready_at)) => {
                let view = window.viewport_size();
                let natural = image.size(0).map(|side| u32::from(side).max(1) as f32);
                let available_width = view.width * LIGHTBOX_VIEWPORT_RATIO;
                let available_height = (view.height - vertical_margin)
                    .min(view.height * LIGHTBOX_VIEWPORT_RATIO)
                    .max(px(0.));
                let scale = (f32::from(available_width) / natural.width)
                    .min(f32::from(available_height) / natural.height);
                let width = px(natural.width * scale);
                let height = px(natural.height * scale);
                let image_id = image.id.0;
                let picture = preview_image(
                    img(image).w(width).h(height).object_fit(ObjectFit::Contain),
                    ("transcript-image-lightbox-image", image_id), window, cx,
                );
                div()
                    .id("image-content")
                    .debug_selector(|| "transcript-full-image".into())
                    .occlude()
                    .w(width)
                    .h(height)
                    .flex()
                    .justify_center()
                    .items_center()
                    .child(ui::timed_appearance(
                        picture,
                        ready_at,
                        theme::MOTION_POP,
                        theme::MOTION_SHIFT,
                    ))
                    .into_any_element()
            }
            Some(State::Failed) => div()
                .text_color(rgb(theme.fg[1]))
                .child(request.image.filename())
                .into_any_element(),
            _ => {
                let request = request.clone();
                let root = cx.weak_entity();
                canvas(
                    move |_, window, cx| {
                        request_image(request, root, window, cx);
                    },
                    |_, (), _, _| {},
                )
                .w(gpui::relative(0.55))
                .h(gpui::relative(0.55))
                .rounded(theme::R_CARD)
                .bg(rgb(theme.bg[2]))
                .into_any_element()
            }
        };
        let mut controls = div()
            .absolute()
            .top(theme::SP_3)
            .right(theme::SP_3)
            .occlude()
            .flex()
            .gap(theme::SP_2);
        for (action, label, id) in [
            (ImageAction::Open, "ファイルを開く", "image-open-file"),
            (ImageAction::Save, "保存", "image-save"),
            (ImageAction::Copy, "コピー", "image-copy"),
        ] {
            let request = request.clone();
            controls = controls.child(
                ui::compact_button(id, label, ButtonVariant::Secondary, false, can_act, theme)
                    .when(can_act, |button| {
                        button.on_click(cx.listener(move |root, _, window, cx| {
                            root.image_action(action, request.clone(), window, cx);
                        }))
                    }),
            );
        }
        controls = controls.child(
            ui::icon_close_button("image-close", "閉じる", theme)
                .on_click(cx.listener(|root, _, window, cx| root.close_image(window, cx))),
        );
        Some(
            div()
                .absolute()
                .inset_0()
                .size_full()
                .id("transcript-image-lightbox")
                .track_focus(&lightbox.focus)
                .debug_selector(|| "transcript-image-lightbox".into())
                .child(
                    div()
                        .id("image-backdrop")
                        .debug_selector(|| "image-backdrop".into())
                        .absolute()
                        .inset_0()
                        .occlude()
                        .bg(theme.scrim())
                        .on_click(cx.listener(|root, _, window, cx| {
                            cx.stop_propagation();
                            root.close_image(window, cx);
                        })),
                )
                .child(
                    div()
                        .absolute()
                        .top(toolbar_height)
                        .bottom(toolbar_height)
                        .left_0()
                        .right_0()
                        .flex()
                        .justify_center()
                        .items_center()
                        .child(content),
                )
                .when(lightbox.index > 0, |layer| {
                    layer.child(
                        div()
                            .absolute()
                            .left(theme::SP_3)
                            .top(gpui::relative(0.5))
                            .child(
                                ui::compact_button(
                                    "image-prev",
                                    "←",
                                    ButtonVariant::Secondary,
                                    false,
                                    true,
                                    theme,
                                )
                                .occlude()
                                .tooltip(theme::tooltip("前の画像"))
                                .on_click(cx.listener(
                                    |root, _, window, cx| root.step_image(-1, window, cx),
                                )),
                            ),
                    )
                })
                .when(
                    lightbox.index + 1 < lightbox.gallery.images.len(),
                    |layer| {
                        layer.child(
                            div()
                                .absolute()
                                .right(theme::SP_3)
                                .top(gpui::relative(0.5))
                                .child(
                                    ui::compact_button(
                                        "image-next",
                                        "→",
                                        ButtonVariant::Secondary,
                                        false,
                                        true,
                                        theme,
                                    )
                                    .occlude()
                                    .debug_selector(|| "image-next".into())
                                    .tooltip(theme::tooltip("次の画像"))
                                    .on_click(cx.listener(
                                        |root, _, window, cx| root.step_image(1, window, cx),
                                    )),
                                ),
                        )
                    },
                )
                .child(controls),
        )
    }

    fn image_action(
        &mut self,
        action: ImageAction,
        request: Request,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let executor = cx.background_executor().clone();
        let snapshot = cx.global::<Cache>().snapshot(&request);
        let load = executor.spawn(async move {
            let image = snapshot.or_else(|| request.image.load(&request.context).map(Arc::new))?;
            let use_path = !matches!(action, ImageAction::Open) || !request.is_local_reference()
                || request.image.load(&request.context).is_some_and(|file| file.bytes == image.bytes);
            Some((image, request.image.filename(), use_path))
        });
        cx.spawn_in(window, async move |root, cx| {
            let Some((image, label, use_path)) = load.await else {
                return;
            };
            match action {
                ImageAction::Open => {
                    executor
                        .spawn(async move {
                            let path = image
                                .path.clone().filter(|_| use_path)
                                .filter(|path| {
                                    path.extension().and_then(|ext| ext.to_str()).is_some_and(
                                        |ext| {
                                            ext.eq_ignore_ascii_case(image.format.extension())
                                                || (image.format == Format::Jpeg
                                                    && ext.eq_ignore_ascii_case("jpeg"))
                                        },
                                    )
                                })
                                .or_else(|| save_temporary(&image.bytes, image.format));
                            if let Some(path) = path {
                                let _ = hisyocode_core::sys::open_path(&path);
                            }
                        })
                        .await;
                }
                ImageAction::Save => {
                    let proposed = Path::new(&label)
                        .file_stem()
                        .and_then(|name| name.to_str())
                        .unwrap_or("画像");
                    let filename = format!("{proposed}.{}", image.format.extension());
                    let prompt = cx.update(|_, cx| {
                        let folder =
                            dirs::download_dir().unwrap_or_else(hisyocode_core::sys::home_dir);
                        cx.prompt_for_new_path(&folder, Some(&filename))
                    });
                    if let Ok(prompt) = prompt {
                        if let Ok(Ok(Some(path))) = prompt.await {
                            if executor
                                .spawn(async move { std::fs::write(path, &image.bytes) })
                                .await
                                .is_err()
                            {
                                let _ = root.update(cx, |root, cx| {
                                    root.last_error = Some("画像を保存できません".into());
                                    cx.notify();
                                });
                            }
                        }
                    }
                }
                ImageAction::Copy => {
                    let clipboard = executor
                        .spawn(async move {
                            let decoded = image.decode(2560, 2560)?;
                            let mut png = std::io::Cursor::new(Vec::new());
                            decoded.write_to(&mut png, image::ImageFormat::Png).ok()?;
                            Some(gpui::Image::from_bytes(
                                gpui::ImageFormat::Png,
                                png.into_inner(),
                            ))
                        })
                        .await;
                    if let Some(image) = clipboard {
                        let _ = cx.update(|_, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_image(&image))
                        });
                    }
                }
            }
        })
        .detach();
    }
}

fn release_full(request: &Request, window: &mut Window, cx: &mut gpui::App) {
    let cache = cx.default_global::<Cache>();
    if let Some(index) = cache
        .entries
        .iter()
        .position(|entry| &entry.request == request)
    {
        if let State::Ready(image, _) = cache.entries.remove(index).unwrap().state {
            let _ = window.drop_image(image);
        }
    }
}

#[derive(Clone, Copy)]
enum ImageAction {
    Open,
    Save,
    Copy,
}

fn save_temporary(bytes: &[u8], format: Format) -> Option<PathBuf> {
    let dir = dirs::cache_dir()?.join("hisyocode").join("opened-images");
    std::fs::create_dir_all(&dir).ok()?;
    for entry in std::fs::read_dir(&dir).ok()?.flatten() {
        if entry
            .metadata()
            .ok()
            .and_then(|meta| meta.modified().ok())
            .is_some_and(|at| {
                at.elapsed()
                    .is_ok_and(|age| age > Duration::from_secs(86400))
            })
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    let path = dir.join(format!("{}.{}", uuid::Uuid::new_v4(), format.extension()));
    std::fs::write(&path, bytes).ok()?;
    Some(path)
}

#[cfg(test)]
pub(crate) fn attachment_ready(path: &Path, cx: &App) -> bool {
    cx.try_global::<Cache>().is_some_and(|cache| cache.entries.iter().any(|entry|
        matches!(&entry.request.image.source, ImageSource::Stored(stored) if Path::new(stored.as_ref()) == path)
            && matches!(entry.state, State::Ready(..))))
}

#[cfg(test)]
pub(crate) fn test_decodes(cx: &App) -> u64 {
    cx.try_global::<Cache>().map_or(0, |cache| cache.bench.decodes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{AppContext, Render, TestAppContext};

    #[test]
    fn reserves_embedded_png_height_before_decode() {
        use base64::{engine::general_purpose::STANDARD, Engine as _};

        let mut header = *b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR\0\0\0\0\0\0\0\0";
        for (width, height) in [(2040u32, 360u32), (410, 1020)] {
            header[16..20].copy_from_slice(&width.to_be_bytes());
            header[20..24].copy_from_slice(&height.to_be_bytes());
            let source = ImageSource::Base64(STANDARD.encode(header).into());
            let reserved = embedded_png_dimensions(&source);
            assert_eq!(reserved, Some((width, height)));
            for multiple in [false, true] {
                assert_eq!(thumbnail_height(reserved, multiple), thumbnail_height(Some((width, height)), multiple));
            }
        }
        for (width, height) in [(0u32, 1u32), (1, 0), (8193, 1), (1, u32::MAX)] {
            header[16..20].copy_from_slice(&width.to_be_bytes());
            header[20..24].copy_from_slice(&height.to_be_bytes());
            assert_eq!(embedded_png_dimensions(&ImageSource::Base64(STANDARD.encode(header).into())), None);
        }
        header[12] = b'X';
        assert_eq!(embedded_png_dimensions(&ImageSource::Base64(STANDARD.encode(header).into())), None);
        assert_eq!(embedded_png_dimensions(&ImageSource::Base64("not a PNG".into())), None);
        assert_eq!(embedded_png_dimensions(&ImageSource::Reference("file.png".into())), None);
    }

    #[test]
    fn base64_source_key_samples_content_and_is_stable_across_arcs() {
        let context = Arc::new(ImageContext {
            cwd: None,
            location: Default::default(),
        });
        let contents = "a".repeat(4096);
        let request = |contents: String, context: Arc<ImageContext>| {
            Request::new(
                ConversationImage {
                    label: "image".into(),
                    source: ImageSource::Base64(contents.into()),
                },
                context,
                DecodeSize::Full,
            )
        };
        let first = request(contents.clone(), context.clone());
        let same = request(contents.clone(), context.clone());
        let mut changed = contents.into_bytes();
        changed[2180] = b'b';
        let different = request(String::from_utf8(changed).unwrap(), context);

        assert_eq!(first.source_key, same.source_key);
        assert_ne!(first.source_key, different.source_key);
    }

    struct TestGallery {
        images: Vec<ConversationImage>,
        context: Arc<ImageContext>,
        root: WeakEntity<RootView>,
        visible: usize,
    }

    impl Render for TestGallery {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            begin_thumbnail_frame(window, cx);
            div()
                .size_full()
                .children(self.images.iter().take(self.visible).enumerate().map(
                    |(index, image)| {
                        div()
                            .id(index)
                            .debug_selector(move || format!("image-{index}"))
                            .absolute()
                            .left(px((index % 4) as f32 * 510.))
                            .top(px((index / 4) as f32 * 360.))
                            .w(px(510.))
                            .child(Thumbnail {
                                output: (0, index),
                                image: image.clone(),
                                context: self.context.clone(),
                                root: self.root.clone(),
                                theme: Theme::DARK,
                                multiple: false,
                            })
                    },
                ))
        }
    }

    fn write_png(dir: &Path, name: &str, width: u32, height: u32) -> ConversationImage {
        image::RgbImage::new(width, height)
            .save(dir.join(name))
            .unwrap();
        ConversationImage::reference(name, "")
    }

    #[gpui::test]
    fn keeps_visible_thumbnails_over_budget_then_evicts_oldest_offscreen(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let context = Arc::new(ImageContext {
            cwd: Some(dir.path().to_owned()),
            location: Default::default(),
        });
        let tall = write_png(dir.path(), "tall.png", 410, 1020);
        let wide = write_png(dir.path(), "wide.png", 1020, 720);
        let mut images = vec![tall, wide];
        for index in 2..10 {
            let name = format!("wide-{index}.png");
            std::fs::copy(dir.path().join("wide.png"), dir.path().join(&name)).unwrap();
            images.push(ConversationImage::reference(&name, ""));
        }
        let root = cx.new(|_| RootView::new());
        let request = Request::new(
            images[0].clone(),
            context.clone(),
            thumbnail_size(false, 2.),
        ).at_output(0, 0);
        let (gallery, cx) = cx.add_window_view(|_, _| TestGallery {
            images: images.clone(),
            context,
            root: root.downgrade(),
            visible: 0,
        });
        cx.simulate_resize(size(px(2040.), px(1080.)));
        gallery.update(cx, |gallery, cx| {
            gallery.visible = gallery.images.len();
            cx.notify();
        });
        cx.run_until_parked();

        let assert_ready = |cache: &Cache| {
            assert!(cache.bytes > THUMBNAIL_BYTES);
            assert_eq!(cache.entries.len(), 10);
            assert!(cache
                .entries
                .iter()
                .all(|entry| matches!(entry.state, State::Ready(..))));
            assert_eq!(cache.bench.decodes, 10);
            assert_eq!(cache.bench.evictions, 0);
        };
        cx.update(|_, cx| assert_ready(cx.global::<Cache>()));
        let height = cx.debug_bounds("image-0").unwrap().size.height;
        assert_eq!(height, px(360.));
        for _ in 0..3 {
            gallery.update(cx, |_, cx| cx.notify());
            cx.run_until_parked();
        }
        cx.update(|_, cx| assert_ready(cx.global::<Cache>()));

        gallery.update(cx, |gallery, cx| {
            gallery.visible = 0;
            cx.notify();
        });
        cx.update(|_, cx| {
            let cache = cx.global::<Cache>();
            assert!(cache.bytes <= THUMBNAIL_BYTES);
            assert_eq!(cache.bench.evictions, 2);
            let remaining = cache.entries.iter().map(|entry| &entry.request.image);
            assert!(remaining.eq(&images[2..]));
            assert_eq!(
                thumbnail_height(cache.dimensions[&request.source_key].original, false),
                height
            );
        });

        gallery.update(cx, |gallery, cx| {
            gallery.visible = 1;
            cx.notify();
        });
        assert_eq!(cx.debug_bounds("image-0").unwrap().size.height, height);
        cx.run_until_parked();
        assert_eq!(cx.debug_bounds("image-0").unwrap().size.height, height);
        cx.update(|_, cx| assert!(matches!(cached(&request, cx), Some(State::Ready(..)))));
    }

    #[gpui::test]
    fn keeps_visible_failed_thumbnail_over_budget_without_redecoding(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let context = Arc::new(ImageContext {
            cwd: Some(dir.path().to_owned()),
            location: Default::default(),
        });
        let failed = ConversationImage::reference("missing.png", "unavailable");
        let mut images = vec![failed.clone()];
        for index in 0..10 {
            let name = format!("wide-{index}.png");
            if index == 0 {
                write_png(dir.path(), &name, 1020, 720);
            } else {
                std::fs::copy(dir.path().join("wide-0.png"), dir.path().join(&name)).unwrap();
            }
            images.push(ConversationImage::reference(&name, ""));
        }
        let failed_request = Request::new(
            failed,
            context.clone(),
            thumbnail_size(false, 2.),
        ).at_output(0, 0);
        let root = cx.new(|_| RootView::new());
        let (gallery, cx) = cx.add_window_view(|_, _| TestGallery {
            images,
            context,
            root: root.downgrade(),
            visible: 0,
        });
        cx.simulate_resize(size(px(2040.), px(1080.)));
        gallery.update(cx, |gallery, cx| {
            gallery.visible = gallery.images.len();
            cx.notify();
        });
        cx.run_until_parked();

        let assert_stable = |cache: &Cache| {
            assert!(cache.bytes > THUMBNAIL_BYTES);
            assert_eq!(cache.entries.len(), 11);
            assert_eq!(cache.bench.decodes, 11);
            assert_eq!(cache.bench.evictions, 0);
            #[cfg(feature = "bench")]
            assert!(cache.bench.requests >= 11 && cache.bench.not_ready >= 1);
            let entry = cache
                .entries
                .iter()
                .find(|entry| entry.request == failed_request)
                .unwrap();
            assert!(matches!(entry.state, State::Failed));
            assert_eq!(entry.visible_in, cache.frame);
        };
        cx.update(|_, cx| assert_stable(cx.global::<Cache>()));

        for _ in 0..3 {
            gallery.update(cx, |_, cx| cx.notify());
            cx.run_until_parked();
            cx.update(|_, cx| assert_stable(cx.global::<Cache>()));
        }
    }

    #[gpui::test]
    fn keeps_visible_thumbnails_ready_when_root_draws_without_transcript(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let context = Arc::new(ImageContext {
            cwd: Some(dir.path().to_owned()),
            location: Default::default(),
        });
        let first = write_png(dir.path(), "visible.png", 1020, 720);
        let mut images = vec![first];
        for index in 1..10 {
            let name = format!("visible-{index}.png");
            std::fs::copy(dir.path().join("visible.png"), dir.path().join(&name)).unwrap();
            images.push(ConversationImage::reference(&name, ""));
        }
        let root = cx.new(|_| RootView::new());
        let request = Request::new(
            images[0].clone(),
            context.clone(),
            thumbnail_size(false, 2.),
        ).at_output(0, 0);
        let (_gallery, cx) = cx.add_window_view(|_, _| TestGallery {
            images,
            context,
            root: root.downgrade(),
            visible: 10,
        });
        cx.simulate_resize(size(px(2040.), px(1080.)));
        cx.run_until_parked();
        cx.update(|_, cx| {
            let cache = cx.global::<Cache>();
            assert!(cache.bytes > THUMBNAIL_BYTES);
            assert!(cache.entries.iter().all(|entry| matches!(entry.state, State::Ready(..))));
            assert_eq!(cache.bench.evictions, 0);
        });

        let (_, cx) = cx.add_window_view(|_, _| RootView::with_sessions(Vec::new()));
        cx.update(|window, cx| window.draw(cx).clear());
        cx.run_until_parked();
        cx.update(|_, cx| {
            let cache = cx.global::<Cache>();
            assert_eq!(cache.bench.evictions, 0);
            assert!(matches!(cached(&request, cx), Some(State::Ready(..))));
        });
    }

    #[gpui::test]
    fn second_image_keeps_the_first_one_painted(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let context = Arc::new(ImageContext { cwd: Some(dir.path().to_owned()), location: Default::default() });
        let first = write_png(dir.path(), "first.png", 1020, 720);
        let second = write_png(dir.path(), "second.png", 1020, 720);
        let root = cx.new(|_| RootView::new());
        let request = |image: &ConversationImage, index, multiple, window: &Window| Request::new(
            image.clone(), context.clone(), thumbnail_size(multiple, window.scale_factor()),
        ).at_output(7, index);
        let cx = cx.add_empty_window();
        cx.update(|window, cx| { request_image(request(&first, 0, false, window), root.downgrade(), window, cx); });
        cx.run_until_parked();
        cx.update(|window, cx| {
            // The gallery switches to two columns and a smaller decode size.
            let resized = request(&first, 0, true, window);
            assert!(matches!(request_image(resized.clone(), root.downgrade(), window, cx), Some(State::Ready(..))));
            request_image(request(&second, 1, true, window), root.downgrade(), window, cx);
            // Both decode slots are now taken; the painted image still stays.
            assert!(matches!(request_image(resized, root.downgrade(), window, cx), Some(State::Ready(..))));
            let cache = cx.global::<Cache>();
            let shown = cache.entries.iter().find(|entry| matches!(entry.state, State::Ready(..))).unwrap();
            assert_eq!(shown.visible_in, cache.frame, "the painted image can be evicted");
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            let resized = request(&first, 0, true, window);
            assert!(matches!(cached(&resized, cx), Some(State::Ready(..))));
            assert_eq!(cx.global::<Cache>().bench.decodes, 3);
        });
    }

    #[gpui::test]
    fn counts_embedded_source_bytes_with_thumbnail_pixels(cx: &mut TestAppContext) {
        use base64::Engine as _;

        let dir = tempfile::tempdir().unwrap();
        let context = Arc::new(ImageContext {
            cwd: Some(dir.path().to_owned()),
            location: Default::default(),
        });
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbImage::new(2, 3)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let encoded = base64::engine::general_purpose::STANDARD.encode(png.get_ref());
        let image = ConversationImage::reference(
            &format!("data:image/png;base64,{encoded}"),
            "embedded",
        );
        let root = cx.new(|_| RootView::new());
        let source_bytes = encoded.len();
        let (_gallery, cx) = cx.add_window_view(|_, _| TestGallery {
            images: vec![image.clone()],
            context,
            root: root.downgrade(),
            visible: 1,
        });
        cx.run_until_parked();
        cx.update(|_, cx| {
            let cache = cx.global::<Cache>();
            let state = &cache
                .entries
                .iter()
                .find(|entry| entry.request.image == image)
                .unwrap()
                .state;
            assert!(matches!(state, State::Ready(..)));
            assert_eq!(cache.bytes, state.bytes() + source_bytes);
        });
    }

    #[gpui::test]
    fn decodes_to_the_display_pixel_limits_without_enlarging(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let context = Arc::new(ImageContext {
            cwd: Some(dir.path().to_owned()),
            location: Default::default(),
        });
        let large = write_png(dir.path(), "large.png", 1600, 1600);
        let small = write_png(dir.path(), "small.png", 90, 80);
        let cx = cx.add_empty_window();
        cx.update(|window, _| {
            let scale = window.scale_factor();
            for multiple in [false, true] {
                let limits = thumbnail_size(multiple, scale);
                let (max_width, max_height) = thumbnail_extent(multiple);
                assert!(
                    limits.limits() == ((max_width * scale) as u32, (max_height * scale) as u32)
                );
                let request = Request::new(large.clone(), context.clone(), limits);
                let (decoded, original, _) = decode_image(&request, None).unwrap();
                assert_eq!(original, Some((1600, 1600)));
                let decoded_size = decoded.size(0);
                assert_eq!(
                    u32::from(decoded_size.width),
                    (max_width.min(max_height) * scale) as u32
                );
                assert_eq!(decoded_size.height, decoded_size.width);
                let other_scale =
                    Request::new(large.clone(), context.clone(), thumbnail_size(multiple, 1.));
                assert!(request != other_scale);
                assert_eq!(request.source_key, other_scale.source_key);
                let small = Request::new(small.clone(), context.clone(), limits);
                let (decoded, original, _) = decode_image(&small, None).unwrap();
                assert_eq!(decoded.size(0).map(u32::from), size(90, 80));
                let bounds =
                    gpui::bounds(point(px(0.), px(0.)), size(px(max_width), px(max_height)));
                let fitted = fitted(bounds, original.unwrap(), multiple);
                assert_eq!(fitted.size, size(px(90.), px(80.)));
                assert_eq!(fitted.center().y, bounds.center().y);
            }
        });
    }

    #[test]
    fn decodes_gif_with_consistent_aspect_ratio_frames_and_delays() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("animated.gif");
        let mut encoded = std::io::Cursor::new(Vec::new());
        let frames = [
            image::Rgba([0, 0, 255, 255]),
            image::Rgba([255, 0, 0, 255]),
        ]
        .into_iter()
        .map(|color| {
            image::Frame::from_parts(
                image::RgbaImage::from_pixel(1000, 503, color),
                0,
                0,
                image::Delay::from_numer_denom_ms(30, 1),
            )
        });
        image::codecs::gif::GifEncoder::new(&mut encoded)
            .encode_frames(frames)
            .unwrap();
        std::fs::write(&path, encoded.into_inner()).unwrap();
        let context = Arc::new(ImageContext {
            cwd: Some(dir.path().to_owned()),
            location: Default::default(),
        });
        let request = Request::new(
            ConversationImage::reference("animated.gif", ""),
            context.clone(),
            DecodeSize::Thumbnail(510, 360),
        );

        let (image, original, _) = decode_image(&request, None).unwrap();
        assert_eq!(original, Some((1000, 503)));
        assert_eq!(image.frame_count(), 2);
        assert_eq!(image.size(0).map(u32::from), size(510, 257));
        assert_eq!(image.size(1).map(u32::from), size(510, 257));
        assert_ne!(image.as_bytes(0), image.as_bytes(1));
        assert_eq!(Duration::from(image.delay(0)), Duration::from_millis(30));

        let loaded = request.image.load(&request.context).unwrap();
        let frames = decode_gif(&loaded, 510, 360, 700_000).unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].buffer().dimensions(), (255, 128));
        assert_eq!(frames[1].buffer().dimensions(), (255, 128));
        assert_ne!(frames[0].buffer(), frames[1].buffer());
        assert_eq!(Duration::from(frames[0].delay()), Duration::from_millis(30));
        assert_eq!(Duration::from(frames[1].delay()), Duration::from_millis(30));
        let image = RenderImage::new(frames);
        let started_at = Instant::now();
        assert_eq!(animation_frame(&image, started_at, started_at), 0);
        assert_eq!(
            animation_frame(&image, started_at, started_at + Duration::from_millis(30)),
            1
        );
        assert_eq!(
            animation_frame(&image, started_at, started_at + Duration::from_millis(59)),
            1
        );
        assert_eq!(
            animation_frame(&image, started_at, started_at + Duration::from_millis(60)),
            0
        );
    }

    #[gpui::test]
    fn later_output_reads_the_rewritten_file(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let context = Arc::new(ImageContext {
            cwd: Some(dir.path().to_owned()),
            location: Default::default(),
        });
        let image = ConversationImage::reference("chart.png", "");
        let root = cx.new(|_| RootView::new());
        let cx = cx.add_empty_window();
        for (output, dimensions) in [("first", (80, 40)), ("second", (40, 80))] {
            write_png(dir.path(), "chart.png", dimensions.0, dimensions.1);
            let gallery = Gallery::new(std::slice::from_ref(&image), context.clone(), ThreadKey("thread".into()), output);
            let mut request = gallery.full_request(0);
            request.size = thumbnail_size(false, 1.);
            cx.update(|window, cx| {
                request_image(request.clone(), root.downgrade(), window, cx);
            });
            cx.run_until_parked();
            cx.update(|_, cx| {
                let cache = cx.global::<Cache>();
                assert_eq!(cache.dimensions[&request.source_key].original, Some(dimensions));
                assert_eq!(cache.snapshot(&request).unwrap().dimensions(), Some(dimensions));
            });
        }
    }

    #[gpui::test]
    fn full_decode_has_a_slot_while_thumbnail_slots_are_full(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let context = Arc::new(ImageContext {
            cwd: Some(dir.path().to_owned()),
            location: Default::default(),
        });
        let thumbnails = [
            write_png(dir.path(), "thumbnail-1.png", 20, 20),
            write_png(dir.path(), "thumbnail-2.png", 20, 20),
        ];
        let full = write_png(dir.path(), "full.png", 40, 40);
        let root = cx.new(|_| RootView::new());
        let cx = cx.add_empty_window();

        cx.update(|window, cx| {
            for image in thumbnails {
                let request = Request::new(
                    image,
                    context.clone(),
                    thumbnail_size(false, window.scale_factor()),
                );
                assert!(matches!(
                    request_image(request, root.downgrade(), window, cx),
                    Some(State::Pending)
                ));
            }
            let request = Request::new(full, context, DecodeSize::Full);
            assert!(matches!(
                request_image(request, root.downgrade(), window, cx),
                Some(State::Pending)
            ));

            let cache = cx.global::<Cache>();
            assert_eq!(cache.pending, DECODE_JOBS);
            assert_eq!(cache.full_pending, 1);
        });
    }

    #[gpui::test]
    fn only_one_full_decode_can_use_the_lightbox_slot(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let context = Arc::new(ImageContext {
            cwd: Some(dir.path().to_owned()),
            location: Default::default(),
        });
        let first = write_png(dir.path(), "full-1.png", 40, 40);
        let second = write_png(dir.path(), "full-2.png", 40, 40);
        let root = cx.new(|_| RootView::new());
        let cx = cx.add_empty_window();

        cx.update(|window, cx| {
            let first = Request::new(first, context.clone(), DecodeSize::Full);
            let second = Request::new(second, context, DecodeSize::Full);
            assert!(matches!(
                request_image(first, root.downgrade(), window, cx),
                Some(State::Pending)
            ));
            assert!(request_image(second, root.downgrade(), window, cx).is_none());

            let cache = cx.global::<Cache>();
            assert_eq!(cache.full_pending, 1);
            assert_eq!(cache.entries.len(), 1);
            assert_eq!(cache.bench.decodes, 1);
        });
    }
}
