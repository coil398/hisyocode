use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use gpui::{
    canvas, div, img, point, prelude::*, px, rgb, size, Animation, AnimationExt, AnyElement,
    Bounds, ClickEvent, ClipboardItem, Context, Corners, Div, Global, ObjectFit, Pixels,
    RenderImage, StyledImage, WeakEntity, Window,
};
use hisyocode_core::conversation_image::{ConversationImage, Format, ImageContext, ImageSource};
use hisyocode_core::threads::ThreadKey;

use crate::{
    root::RootView,
    theme::{self, Theme},
    ui::{self, ButtonVariant},
};

const THUMBNAIL_BYTES: usize = 24 * 1024 * 1024;
const DECODE_JOBS: usize = 2;

#[derive(Clone)]
struct Request {
    image: ConversationImage,
    context: Arc<ImageContext>,
    full: bool,
}

impl PartialEq for Request {
    fn eq(&self, other: &Self) -> bool {
        self.full == other.full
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
    Ready(Arc<RenderImage>),
    Failed,
}

impl State {
    fn bytes(&self) -> usize {
        match self {
            Self::Ready(image) => image.as_bytes(0).map_or(0, |bytes| bytes.len()),
            _ => 0,
        }
    }
}

#[derive(Default)]
struct Cache {
    entries: VecDeque<(Request, State)>,
    pending: usize,
    bytes: usize,
}
impl Global for Cache {}

#[derive(Clone)]
pub(crate) struct Gallery {
    images: Arc<[ConversationImage]>,
    context: Arc<ImageContext>,
    thread: ThreadKey,
}

impl Gallery {
    pub(crate) fn new(
        images: &[ConversationImage],
        context: Arc<ImageContext>,
        thread: ThreadKey,
    ) -> Self {
        Self {
            images: images.into(),
            context,
            thread,
        }
    }

    fn request(&self, index: usize, full: bool) -> Request {
        Request {
            image: self.images[index].clone(),
            context: self.context.clone(),
            full,
        }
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
                            let request = self.request(index, false);
                            let open = root.clone();
                            let gallery = gallery.clone();
                            let label = request.image.label.clone();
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
                                    request,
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
    request: Request,
    root: WeakEntity<RootView>,
    theme: Theme,
    multiple: bool,
}

impl gpui::RenderOnce for Thumbnail {
    fn render(self, _window: &mut Window, cx: &mut gpui::App) -> impl IntoElement {
        let Self {
            request,
            root,
            theme,
            multiple,
        } = self;
        let state = cached(&request, cx);
        if matches!(state, Some(State::Failed)) {
            return div()
                .w_full()
                .h(px(32.))
                .rounded(theme::R_CARD)
                .border_1()
                .border_color(rgb(theme.line))
                .px_2()
                .flex()
                .items_center()
                .text_color(rgb(theme.fg[1]))
                .text_size(theme::TEXT_XS)
                .truncate()
                .child(request.image.filename());
        }
        let height = match &state {
            Some(State::Ready(image)) => {
                let original = image.size(0);
                let width = u32::from(original.width).max(1) as f32;
                let height = u32::from(original.height) as f32;
                let target_width = if multiple { 210. } else { 510. };
                px((height * (target_width / width).min(1.))
                    .clamp(68., if multiple { 220. } else { 360. }))
            }
            _ => px(if multiple { 144. } else { 200. }),
        };
        div().h(height).w_full().cursor_pointer().child(
            canvas(
                move |bounds, window, cx| {
                    if !bounds.intersects(&window.content_mask().bounds) {
                        return None;
                    }
                    match request_image(request, root, window, cx) {
                        Some(State::Ready(image)) => Some(Some(image)),
                        Some(State::Failed) => None,
                        _ => Some(None),
                    }
                },
                move |bounds, state, window, _| {
                    let Some(state) = state else { return };
                    let bounds = state.as_ref().map_or(bounds, |image| fitted(bounds, image));
                    let corners = Corners::all(theme::R_CARD);
                    window.paint_quad(gpui::quad(
                        bounds,
                        corners,
                        rgb(theme.bg[2]),
                        gpui::Edges::all(px(1.)),
                        rgb(theme.line),
                        gpui::BorderStyle::Solid,
                    ));
                    if let Some(image) = state {
                        let inner = bounds.dilate(-px(1.));
                        let _ = window.paint_image(
                            inner,
                            Corners::all(theme::R_CARD - px(1.)),
                            image,
                            0,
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

fn fitted(bounds: Bounds<Pixels>, image: &RenderImage) -> Bounds<Pixels> {
    let natural = image.size(0);
    let width = u32::from(natural.width).max(1) as f32;
    let height = u32::from(natural.height).max(1) as f32;
    let scale = (f32::from(bounds.size.width) / width)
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
        .find(|(previous, _)| previous == request)
        .map(|(_, state)| state.clone())
}

fn request_image(
    request: Request,
    root: WeakEntity<RootView>,
    window: &mut Window,
    cx: &mut gpui::App,
) -> Option<State> {
    let cache = cx.default_global::<Cache>();
    if let Some(index) = cache
        .entries
        .iter()
        .rposition(|(previous, _)| previous == &request)
    {
        let entry = cache.entries.remove(index)?;
        let state = entry.1.clone();
        cache.entries.push_back(entry);
        return Some(state);
    }
    if cache.pending >= DECODE_JOBS {
        return None;
    }
    cache.pending += 1;
    cache.entries.push_back((request.clone(), State::Pending));
    window.defer(cx, move |window, cx| {
        let handle = window.window_handle();
        let job = cx.background_executor().spawn({
            let request = request.clone();
            async move {
                let _timer = hisyocode_core::dlog::slow("transcript.image.decode");
                let loaded = request.image.load(&request.context)?;
                let (width, height) = if request.full {
                    (2560, 2560)
                } else {
                    (1280, 720)
                };
                let mut pixels = loaded.decode(width, height)?.into_rgba8();
                for pixel in pixels.chunks_exact_mut(4) {
                    pixel.swap(0, 2);
                }
                Some(Arc::new(RenderImage::new([image::Frame::new(pixels)])))
            }
        });
        cx.spawn(async move |cx| {
            let state = job.await.map_or(State::Failed, State::Ready);
            let _ = handle.update(cx, |_, window, cx| {
                let cache = cx.global_mut::<Cache>();
                cache.pending -= 1;
                if let Some(index) = cache.entries.iter().position(|(key, _)| key == &request) {
                    cache.bytes += (!request.full).then(|| state.bytes()).unwrap_or_default();
                    cache.entries[index].1 = state;
                }
                let mut dropped = Vec::new();
                while cache.bytes > THUMBNAIL_BYTES || cache.entries.len() > 96 {
                    let Some(index) = cache
                        .entries
                        .iter()
                        .position(|(key, state)| !key.full && !matches!(state, State::Pending))
                    else {
                        break;
                    };
                    if let Some((_, old)) = cache.entries.remove(index) {
                        cache.bytes -= old.bytes();
                        if let State::Ready(image) = old {
                            dropped.push(image);
                        }
                    }
                }
                for image in dropped {
                    let _ = window.drop_image(image);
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
    reduced_motion: bool,
    animation: usize,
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
            reduced_motion: true,
            animation: 0,
            focus,
        });
        let job = cx.background_executor().spawn(async { reduced_motion() });
        cx.spawn(async move |root, cx| {
            let reduced = job.await;
            let _ = root.update(cx, |root, cx| {
                if let Some(lightbox) = &mut root.lightbox {
                    lightbox.reduced_motion = reduced;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn close_image(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(lightbox) = self.lightbox.take() {
            release_full(&lightbox.gallery.request(lightbox.index, true), window, cx);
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
            release_full(&lightbox.gallery.request(lightbox.index, true), window, cx);
            lightbox.index = index;
            lightbox.animation += 1;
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
        let request = lightbox.gallery.request(lightbox.index, true);
        let can_act = matches!(cached(&request, cx), Some(State::Ready(_)));
        let content: AnyElement = match cached(&request, cx) {
            Some(State::Ready(image)) => {
                let view = window.viewport_size();
                let natural = image.size(0).map(|side| u32::from(side).max(1) as f32);
                let scale = (f32::from(view.width - px(120.)) / natural.width)
                    .min(f32::from(view.height - px(88.)) / natural.height)
                    .max(0.01);
                let width = px(natural.width * scale);
                let height = px(natural.height * scale);
                let picture = img(image).w(width).h(height).object_fit(ObjectFit::Contain);
                let picture = if lightbox.reduced_motion || !window.is_window_active() {
                    picture.into_any_element()
                } else {
                    picture
                        .with_animation(
                            ("image-enter", lightbox.animation),
                            Animation::new(Duration::from_millis(180)),
                            move |picture, t| {
                                picture
                                    .opacity(t)
                                    .w(width * (0.98 + 0.02 * t))
                                    .h(height * (0.98 + 0.02 * t))
                            },
                        )
                        .into_any_element()
                };
                div()
                    .id("image-content")
                    .debug_selector(|| "transcript-full-image".into())
                    .occlude()
                    .w(width)
                    .h(height)
                    .flex()
                    .justify_center()
                    .items_center()
                    .child(picture)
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
            ui::icon_close_button("image-close", theme)
                .tooltip(theme::tooltip("閉じる"))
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
                        .bg(gpui::rgba((theme.bg[1] << 8) | 0xf2))
                        .on_click(cx.listener(|root, _, window, cx| {
                            cx.stop_propagation();
                            root.close_image(window, cx);
                        })),
                )
                .child(
                    div()
                        .absolute()
                        .top(px(52.))
                        .bottom(px(36.))
                        .left(px(60.))
                        .right(px(60.))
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
        let load = executor.spawn(async move {
            let image = request.image.load(&request.context)?;
            Some((image, request.image.filename()))
        });
        cx.spawn_in(window, async move |root, cx| {
            let Some((image, label)) = load.await else {
                return;
            };
            match action {
                ImageAction::Open => {
                    executor
                        .spawn(async move {
                            let path = image
                                .path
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
                                .spawn(async move { std::fs::write(path, image.bytes) })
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
    if let Some(index) = cache.entries.iter().position(|(key, _)| key == request) {
        if let Some((_, State::Ready(image))) = cache.entries.remove(index) {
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

fn reduced_motion() -> bool {
    #[cfg(target_os = "linux")]
    {
        hisyocode_core::sys::cmd("gsettings")
            .args(["get", "org.gnome.desktop.interface", "enable-animations"])
            .output()
            .is_ok_and(|result| result.stdout.starts_with(b"false"))
    }
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            SystemParametersInfoW, SPI_GETCLIENTAREAANIMATION,
        };
        let mut enabled: i32 = 1;
        unsafe {
            SystemParametersInfoW(
                SPI_GETCLIENTAREAANIMATION,
                0,
                (&mut enabled as *mut i32).cast(),
                0,
            )
        };
        enabled == 0
    }
    #[cfg(target_os = "macos")]
    {
        objc2_app_kit::NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion()
    }
}
