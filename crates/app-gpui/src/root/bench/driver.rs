use super::*;

pub(super) struct Driver {
    pub(super) run: &'static Run,
    pub(super) root: Entity<RootView>,
    pub(super) window: AnyWindowHandle,
    pub(super) frames: Rc<RefCell<Frames>>,
    pub(super) phase: Option<ActivePhase>,
    pub(super) last_seq: u64,
}

impl Driver {
    pub(super) fn begin(&mut self, name: &'static str, cx: &AsyncApp) {
        let mut frames = self.frames.borrow_mut();
        frames.phase = FrameCounts::default();
        frames.image_phase = name.starts_with("images_");
        self.run.sampler.begin();
        self.phase = Some(ActivePhase {
            name,
            start: Instant::now(),
            log_start: hisyocode_core::sys::now_ms(),
            disk_start: disk_written(),
            journal_start: self.run.journal_bytes(),
            images: cx
                .update(|cx| transcript_image::bench_stats(cx))
                .unwrap_or_default(),
        });
        eprintln!("bench.phase_start phase={name}");
    }

    pub(super) async fn end(&mut self, cx: &AsyncApp, timings: Value) {
        let phase = self.phase.take().unwrap();
        let elapsed = phase.start.elapsed();
        let log_end = hisyocode_core::sys::now_ms();
        let disk_end = disk_written();
        let journal_growth_bytes = self.run.journal_bytes() as i64 - phase.journal_start as i64;
        let samples = self.run.sampler.end();
        let frames = {
            let mut frames = self.frames.borrow_mut();
            frames.watch = ScrollWatch::Off;
            frames.image_phase = false;
            std::mem::take(&mut frames.phase)
        };
        let images = phase.name.starts_with("images_").then(|| {
            let (now, events) = cx
                .update(|cx| {
                    (
                        transcript_image::bench_stats(cx),
                        transcript_image::bench_events(cx, phase.images.event_count),
                    )
                })
                .unwrap_or_default();
            ImagePhase {
                decodes: now.decodes - phase.images.decodes,
                evictions: now.evictions - phase.images.evictions,
                requests: now.requests - phase.images.requests,
                not_ready: now.not_ready - phase.images.not_ready,
                cache: now,
                events,
            }
        });
        let home = &self.run.home;
        let (footprint, logs) = cx
            .background_executor()
            .spawn(async move {
                let footprint = footprint(home);
                dlog::flush();
                let logs = log_counts(home, phase.log_start, log_end);
                (footprint, logs)
            })
            .await;
        let (reloads, owned_loads, dropped) = logs;
        eprintln!(
            "bench.phase_done phase={} ms={:.0} frames={} reloads={} jumps={}",
            phase.name,
            ms(elapsed),
            frames.drawn,
            reloads,
            frames.jump_frames
        );
        if let Err(error) = &footprint {
            eprintln!("bench.footprint_error phase={} error={error}", phase.name);
        }
        let mut report = self.run.report.lock().unwrap();
        report.phases.push(Phase {
            name: phase.name,
            duration_ms: ms(elapsed),
            samples: samples.count,
            last: samples.last,
            max: samples.max,
            footprint,
            events_reload_long: reloads,
            owned_load: owned_loads,
            dropped_log_entries: dropped,
            disk_written_bytes: disk_end
                .zip(phase.disk_start)
                .map(|(end, start)| end.saturating_sub(start)),
            journal_growth_bytes,
            frames,
            images,
            timings,
        });
        report.elapsed_ms = ms(self.run.started.elapsed());
        let _ = self.run.checkpoint(&report);
    }

    pub(super) async fn until<T>(
        &self,
        cx: &AsyncApp,
        within: Duration,
        mut read: impl FnMut() -> Option<T>,
    ) -> Option<T> {
        let end = (Instant::now() + within).min(self.run.started + self.run.limit);
        loop {
            if let Some(value) = read() {
                return Some(value);
            }
            if Instant::now() >= end {
                return None;
            }
            cx.background_executor()
                .timer(Duration::from_millis(8))
                .await;
        }
    }

    pub(super) async fn pause(&self, cx: &AsyncApp, duration: Duration) {
        cx.background_executor().timer(duration).await;
    }

    pub(super) async fn select(&self, cx: &mut AsyncApp, id: &str) -> Result<f64, String> {
        let key = fixture::key(id);
        self.frames.borrow_mut().ready = None;
        let started = Instant::now();
        self.root
            .update(cx, |root, cx| {
                root.select_key(&key);
                root.focus = Focus::List;
                cx.notify();
            })
            .map_err(|err| err.to_string())?;
        self.until(cx, Duration::from_secs(15), || {
            self.frames
                .borrow()
                .ready
                .as_ref()
                .filter(|(shown, _)| shown == &key)
                .map(|(_, at)| ms(at.duration_since(started)))
        })
        .await
        .ok_or_else(|| format!("{id} の詳細描画を 15 秒以内に確認できませんでした"))
    }

    pub(super) fn scroll(
        &self,
        cx: &mut AsyncApp,
        offset: impl FnOnce(&RootView) -> Result<(), String>,
    ) -> Result<(), String> {
        if self
            .phase
            .is_some_and(|phase| phase.name == "images_scroll")
        {
            self.frames.borrow_mut().watch = ScrollWatch::CapturePosition;
        }
        self.root
            .update(cx, |root, cx| {
                offset(root)?;
                cx.notify();
                Ok(())
            })
            .map_err(|err| err.to_string())?
    }

    async fn after_frame(&self, cx: &AsyncApp, frame: u64) -> Result<(), String> {
        self.until(cx, Duration::from_secs(3), || {
            (self.frames.borrow().total > frame).then_some(())
        })
        .await
        .ok_or_else(|| "スクロール後の描画がありませんでした".into())
    }

    async fn wheel_scroll(&mut self, cx: &mut AsyncApp, images: bool) -> Result<(), String> {
        const INPUTS: u32 = 240;
        const HZ: f64 = 60.;
        const DELTA_PT: f32 = 40.;
        let phase = if images {
            "images_wheel"
        } else {
            "text_wheel"
        };
        let (position, last_offset) = self
            .root
            .read_with(cx, |root, _| {
                let list = &root.detail_list;
                (list.viewport_bounds().center(), list.logical_scroll_top())
            })
            .map_err(|err| err.to_string())?;
        self.begin(phase, cx);
        eprintln!("bench.wheel_start phase={phase} inputs={INPUTS} hz={HZ} delta_pt={DELTA_PT}");
        let start = Instant::now();
        self.frames.borrow_mut().wheel = Some(WheelFrames {
            last_offset,
            last_frame: start,
            intervals_ms: Vec::with_capacity(INPUTS as usize),
        });
        let mut last_input = start;
        let mut input_intervals = Vec::with_capacity(INPUTS as usize - 1);
        for index in 0..INPUTS {
            let due = start + Duration::from_secs_f64(f64::from(index) / HZ);
            if let Some(wait) = due.checked_duration_since(Instant::now()) {
                self.pause(cx, wait).await;
            }
            let now = Instant::now();
            if index > 0 {
                input_intervals.push(ms(now - last_input));
            }
            last_input = now;
            let dy = if index % 120 < 60 { DELTA_PT } else { -DELTA_PT };
            self.window
                .update(cx, |_, window, cx| {
                    window.dispatch_scroll_wheel(
                        ScrollWheelEvent {
                            position,
                            delta: ScrollDelta::Pixels(point(px(0.), px(dy))),
                            modifiers: Default::default(),
                            touch_phase: Default::default(),
                        },
                        cx,
                    );
                    #[cfg(target_os = "macos")]
                    mac::request_display(window);
                })
                .map_err(|err| err.to_string())?;
        }
        self.pause(cx, Duration::from_secs_f64(2. / HZ)).await;
        let intervals = self.frames.borrow_mut().wheel.take().unwrap().intervals_ms;
        if intervals.is_empty() {
            return Err(format!(
                "{phase} でホイール入力後の位置変化を確認できませんでした"
            ));
        }
        let frame = latency(&intervals);
        eprintln!(
            "bench.wheel_done phase={phase} moving_frames={} p95_ms={} max_ms={}",
            intervals.len(), frame["p95_ms"], frame["max_ms"],
        );
        self.end(
            cx,
            serde_json::json!({
                "wheel_inputs": INPUTS,
                "wheel_hz": HZ,
                "wheel_delta_pt": DELTA_PT,
                "moving_frames": intervals.len(),
                "wheel_frame": frame,
                "wheel_input_interval": latency(&input_intervals),
            }),
        )
        .await;
        Ok(())
    }

    pub(super) async fn script(&mut self, cx: &mut AsyncApp) -> Result<(), String> {
        use serde_json::json;
        self.phase = Some(self.run.launch);
        eprintln!("bench.phase_start phase=launch");
        // The window may initially be clamped by a display smaller than the requested size.
        let viewport = self.run.report.lock().unwrap().viewport_px;
        if viewport != Some([1600., 1000.]) {
            return Err(format!(
                "1600×1000 のウィンドウを確保できませんでした viewport={viewport:?}"
            ));
        }
        let listed_at = self
            .until(
                cx,
                Duration::from_secs(60).saturating_sub(self.run.started.elapsed()),
                || self.frames.borrow().listed_at,
            )
            .await
            .ok_or("スレッド一覧の描画が 60 秒以内に完了しませんでした")?;
        self.end(
            cx,
            json!({"startup_ms": ms(listed_at.duration_since(self.run.started))}),
        )
        .await;

        self.begin("open_long", cx);
        let first = self.select(cx, LONG).await?;
        self.pause(cx, Duration::from_secs(2)).await;
        self.end(cx, json!({"first_draw_ms": first})).await;

        self.begin("switch", cx);
        let mut switches = Vec::new();
        let mut rounds = Vec::new();
        for _ in 0..20 * self.run.soak {
            for id in [SHORT, MEDIUM, LONG] {
                switches.push(self.select(cx, id).await?);
            }
            rounds.push(memory().map(|sample| sample.phys_footprint));
        }
        let increments: Vec<_> = rounds
            .windows(2)
            .map(|pair| {
                pair[0]
                    .zip(pair[1])
                    .map(|(previous, current)| current as i64 - previous as i64)
            })
            .collect();
        self.end(
            cx,
            json!({
                "switch": latency(&switches), "round_footprint_bytes": rounds,
                "round_footprint_delta_bytes": increments,
                "footprint_slope_bytes_per_round": slope(&rounds),
            }),
        )
        .await;

        let frame = self.frames.borrow().total;
        self.scroll(cx, |root| {
            root.detail_list.scroll_to(ListOffset {
                item_ix: root.detail_list.item_count(),
                offset_in_item: px(0.),
            });
            Ok(())
        })?;
        self.after_frame(cx, frame).await?;
        self.begin("append_bottom", cx);
        self.frames.borrow_mut().watch = ScrollWatch::Bottom;
        self.stream_for(cx, "bottom", Duration::from_secs(25 * self.run.soak as u64))
            .await?;

        let frame = self.frames.borrow().total;
        self.scroll(cx, |root| {
            let row = root
                .detail_rows
                .iter()
                .position(|row| row.turn_pos() == LONG_TURNS * 3 / 10)
                .ok_or("履歴の 30% の位置に移動できませんでした")?;
            root.detail_list.scroll_to(ListOffset {
                item_ix: row + 1,
                offset_in_item: px(0.),
            });
            Ok(())
        })?;
        self.after_frame(cx, frame).await?;
        let anchor = self
            .until(cx, Duration::from_secs(5), || {
                self.root
                    .read_with(cx, |root, _| {
                        let list = &root.detail_list;
                        let top = list.logical_scroll_top();
                        let row = top
                            .item_ix
                            .checked_sub(1)
                            .and_then(|index| root.detail_rows.get(index))?;
                        (row.turn_pos() == LONG_TURNS * 3 / 10
                            && !matches!(row, TranscriptRow::History(_)))
                        .then(|| ScrollWatch::Position {
                            row: Some(row.clone()),
                            in_row: top.offset_in_item.into(),
                            offset: list.scroll_px_offset_for_scrollbar().y.into(),
                        })
                    })
                    .ok()
                    .flatten()
            })
            .await
            .ok_or("履歴の 30% の位置の本文を表示できませんでした")?;
        self.begin("append_scrolled", cx);
        self.frames.borrow_mut().watch = anchor;
        self.stream_for(cx, "scrolled", Duration::from_secs(15 * self.run.soak as u64))
            .await?;

        self.begin("append_switch", cx);
        let mut writer = Writer::start(
            cx.background_executor(),
            &self.run.home,
            self.last_seq,
            "switch",
        );
        let move_between = async {
            let mut switches = Vec::new();
            let mut footprint = Vec::new();
            for _ in 0..10 * self.run.soak {
                for id in [SHORT, LONG] {
                    switches.push(self.select(cx, id).await?);
                    footprint.push(memory().map(|sample| sample.phys_footprint));
                }
            }
            Ok::<_, String>((switches, footprint))
        }
        .await;
        let count = writer.finish().await?;
        self.last_seq += count;
        let (switches, footprints) = move_between?;
        self.end(
            cx,
            json!({"switch": latency(&switches), "footprint_bytes": footprints, "appended": count}),
        )
        .await;

        self.begin("settle", cx);
        self.pause(cx, Duration::from_secs(75)).await;
        let turns = self
            .root
            .read_with(cx, |root, _| {
                root.list
                    .selected_detail()
                    .filter(|detail| detail.id.0 == LONG)
                    .map(|detail| detail.turns.len())
            })
            .map_err(|err| err.to_string())?;
        self.end(cx, json!({"displayed_long_turns": turns})).await;
        self.history_verdicts(turns, cx).await?;

        self.begin("resources_page", cx);
        let chart_points = self
            .root
            .update(cx, |root, cx| {
                root.settings.open = true;
                root.settings.select_page(crate::settings::Page::Resources);
                cx.notify();
                root.resources.bench_chart().1
            })
            .map_err(|err| err.to_string())?;
        self.pause(cx, Duration::from_secs(3)).await;
        self.root
            .update(cx, |root, cx| {
                root.settings.open = false;
                cx.notify();
            })
            .map_err(|err| err.to_string())?;
        self.pause(cx, Duration::from_secs(3)).await;
        self.end(cx, json!({"chart_points": chart_points})).await;

        self.begin("images_open", cx);
        let opened = Instant::now();
        let first = self.select(cx, IMAGES).await?;
        let target = self.gallery(cx).await?;
        let image_ready = self
            .until(
                cx,
                Duration::from_secs(15).saturating_sub(opened.elapsed()),
                || self.ready_images(target).then_some(ms(opened.elapsed())),
            )
            .await;
        self.end(
            cx,
            json!({"first_draw_ms": first, "all_visible_ms": image_ready,
            "load_elapsed_ms": image_ready.unwrap_or(15000.0), "loaded": image_ready.is_some()}),
        )
        .await;

        self.begin("images_idle", cx);
        self.pause(cx, Duration::from_secs(15)).await;
        self.end(cx, Value::Null).await;

        self.begin("images_scroll", cx);
        let frame = self.frames.borrow().total;
        self.scroll(cx, |root| {
            root.detail_list.scroll_to(ListOffset {
                item_ix: 0,
                offset_in_item: px(0.),
            });
            Ok(())
        })?;
        self.after_frame(cx, frame).await?;
        let anchors = self.scroll_images_forward(cx).await?;
        let forward_steps = anchors.len();
        let backward_steps = self.scroll_images_back(cx, &anchors).await?;
        let restored = self.gallery(cx).await?;
        self.pause(cx, Duration::from_secs(5)).await;
        let ready = self.ready_images(restored);
        self.end(
            cx,
            json!({"restored_images_ready": ready, "forward_steps": forward_steps,
            "backward_steps": backward_steps}),
        )
        .await;
        let mut report = self.run.report.lock().unwrap();
        let idle = report
            .phases
            .iter()
            .find(|phase| phase.name == "images_idle")
            .unwrap()
            .images
            .as_ref()
            .unwrap();
        let scroll = report
            .phases
            .iter()
            .find(|phase| phase.name == "images_scroll")
            .unwrap();
        let pass = image_ready.is_some()
            && ready
            && idle.decodes == 0
            && idle.evictions == 0
            && idle.not_ready == 0
            && scroll.frames.jump_frames == 0
            && scroll.frames.jump_frames_rows_changed == 0;
        let reason = format!(
            "初回全表示={} / 無操作中 デコード={} 退避={} 未表示={} / 復帰後全表示={} / 跳ね={} フレーム 行数変化中の跳ね={} フレーム",
            image_ready.is_some(),
            idle.decodes,
            idle.evictions,
            idle.not_ready,
            ready,
            scroll.frames.jump_frames,
            scroll.frames.jump_frames_rows_changed
        );
        report.verdicts.push(verdict("画像の安定", pass, reason));
        drop(report);

        self.wheel_scroll(cx, true).await?;
        self.select(cx, LONG).await?;
        self.wheel_scroll(cx, false).await?;
        Ok(())
    }

    async fn stream_for(
        &mut self,
        cx: &AsyncApp,
        label: &'static str,
        duration: Duration,
    ) -> Result<(), String> {
        let mut writer = Writer::start(
            cx.background_executor(),
            &self.run.home,
            self.last_seq,
            label,
        );
        self.pause(cx, duration).await;
        let count = writer.finish().await?;
        self.last_seq += count;
        self.end(cx, serde_json::json!({"appended": count})).await;
        Ok(())
    }

    async fn history_verdicts(&self, turns: Option<usize>, cx: &AsyncApp) -> Result<(), String> {
        let run = self.run;
        let expected = self.last_seq as usize;
        let (len, first, queue) = cx
            .background_executor()
            .spawn(async move {
                let records = events::load(&run.home, LONG)?;
                let queue = QueueStore::load(&run.home)?;
                Ok::<_, &'static str>((
                    records.len(),
                    records.first() == Some(&run.fixture.first),
                    queue,
                ))
            })
            .await?;
        let mut report = run.report.lock().unwrap();
        let append = report
            .phases
            .iter()
            .filter(|phase| phase.name.starts_with("append_"));
        let reloads: u64 = append.clone().map(|phase| phase.events_reload_long).sum();
        let dropped: u64 = append.map(|phase| phase.dropped_log_entries).sum();
        let (jumps, scroll_samples) = report
            .phases
            .iter()
            .filter(|phase| matches!(phase.name, "append_bottom" | "append_scrolled"))
            .fold((0, 0), |(jumps, samples), phase| {
                (
                    jumps + phase.frames.jump_frames,
                    samples + phase.frames.scroll_samples,
                )
            });
        report.verdicts.extend([
            verdict(
                "会話履歴の再読込",
                reloads == 0 && dropped == 0,
                format!("追記中の L 全件再読込 {reloads} 件 / ログ欠落 {dropped} 件"),
            ),
            verdict(
                "スクロールの跳ね",
                jumps == 0 && scroll_samples > 0,
                format!("全 {scroll_samples} 描画中 {jumps} フレーム"),
            ),
            verdict(
                "履歴の保持",
                len == expected && first && turns == Some(LONG_TURNS + 3),
                format!(
                    "イベント {len}/{expected} 件 / 先頭一致={first} / 画面のターン={turns:?}/{}",
                    LONG_TURNS + 3
                ),
            ),
            verdict(
                "キューの保持",
                queue == run.fixture.queue,
                format!(
                    "L の保留キュー {} 件 / 保存内容一致={}",
                    queue.list(&fixture::key(LONG)).len(),
                    queue == run.fixture.queue
                ),
            ),
        ]);
        Ok(())
    }

    pub(super) async fn gallery(&self, cx: &mut AsyncApp) -> Result<u64, String> {
        let gallery_row = |root: &RootView| {
            root.detail_rows.iter().position(|row| {
            matches!(row, TranscriptRow::WorkImages { turn, .. } if *turn == fixture::GALLERY_TURN)
        })
        };
        if self
            .root
            .read_with(cx, |root, _| gallery_row(root))
            .map_err(|err| err.to_string())?
            .is_none()
        {
            // Bring the archived turn within the normal history prefetch window.
            self.scroll(cx, |root| {
                let row = root
                    .detail_rows
                    .iter()
                    .position(|row| row.turn_pos() == fixture::GALLERY_TURN)
                    .ok_or("画像ギャラリーのターンがありません")?;
                root.detail_list.scroll_to(ListOffset {
                    item_ix: row + 1,
                    offset_in_item: px(0.),
                });
                Ok(())
            })?;
            self.until(cx, Duration::from_secs(5), || {
                self.root
                    .read_with(cx, |root, _| gallery_row(root))
                    .ok()
                    .flatten()
            })
            .await
            .ok_or("画像ギャラリーの本文を表示できませんでした")?;
        }

        let frame = self.frames.borrow().total;
        self.scroll(cx, |root| {
            let row = gallery_row(root).ok_or("画像ギャラリー行がありません")?;
            root.detail_list.scroll_to(ListOffset {
                item_ix: row + 1,
                offset_in_item: px(0.),
            });
            Ok(())
        })?;
        self.after_frame(cx, frame).await?;
        Ok(frame)
    }

    fn ready_images(&self, after: u64) -> bool {
        self.frames
            .borrow()
            .image_frame
            .is_some_and(|(frame, visible, missing)| {
                frame > after && visible >= MIN_VISIBLE_IMAGES && missing == 0
            })
    }

    async fn scroll_images_forward(
        &self,
        cx: &mut AsyncApp,
    ) -> Result<Vec<(Option<TranscriptRow>, gpui::Pixels)>, String> {
        let mut anchors = Vec::new();
        loop {
            let anchor = self
                .root
                .read_with(cx, |root, _| {
                    let list = &root.detail_list;
                    let top = list.logical_scroll_top();
                    let end = top.item_ix == list.item_count()
                        || list
                            .bounds_for_item(list.item_count().saturating_sub(1))
                            .is_some_and(|bounds| {
                                bounds.bottom() <= list.viewport_bounds().bottom() + px(1.)
                            });
                    (!end).then(|| {
                        let row = top
                            .item_ix
                            .checked_sub(1)
                            .and_then(|index| root.detail_rows.get(index));
                        (row.cloned(), top.offset_in_item)
                    })
                })
                .map_err(|err| err.to_string())?;
            let Some(anchor) = anchor else { break };
            anchors.push(anchor);
            let frame = self.frames.borrow().total;
            self.scroll(cx, |root| {
                root.detail_list.scroll_by(px(300.));
                Ok(())
            })?;
            self.pause(cx, Duration::from_millis(200)).await;
            self.after_frame(cx, frame).await?;
        }
        eprintln!(
            "bench.images_scroll direction=forward steps={}",
            anchors.len()
        );
        Ok(anchors)
    }

    async fn scroll_images_back(
        &self,
        cx: &mut AsyncApp,
        anchors: &[(Option<TranscriptRow>, gpui::Pixels)],
    ) -> Result<usize, String> {
        for (anchor, offset) in anchors.iter().rev() {
            let frame = self.frames.borrow().total;
            self.scroll(cx, |root| {
                // The list drops measured heights when a history window is
                // evicted. Replay the forward 300 px positions so the return
                // trip still visits those parts of the conversation.
                let position = if let Some(anchor) = anchor {
                    let exact = root
                        .detail_rows
                        .iter()
                        .position(|row| row.same_slot(anchor));
                    let row = exact
                        .or_else(|| {
                            root.detail_rows
                                .iter()
                                .position(|row| row.turn_pos() == anchor.turn_pos())
                        })
                        .ok_or("復路のスクロール位置が見つかりませんでした")?;
                    ListOffset {
                        item_ix: row + 1,
                        offset_in_item: exact.map_or(px(0.), |_| *offset),
                    }
                } else {
                    ListOffset {
                        item_ix: 0,
                        offset_in_item: *offset,
                    }
                };
                root.detail_list.scroll_to(position);
                Ok(())
            })?;
            self.pause(cx, Duration::from_millis(200)).await;
            self.after_frame(cx, frame).await?;
        }
        eprintln!(
            "bench.images_scroll direction=backward steps={}",
            anchors.len()
        );
        Ok(anchors.len())
    }
}
