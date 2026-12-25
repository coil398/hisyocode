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
