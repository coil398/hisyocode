use super::*;

pub(super) struct Writer {
    pub(super) stop: Arc<AtomicBool>,
    pub(super) job: Option<Task<Result<u64, String>>>,
}

impl Writer {
    pub(super) fn start(
        executor: &BackgroundExecutor,
        home: &Path,
        baseline: u64,
        label: &'static str,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_signal = stop.clone();
        let home = home.to_path_buf();
        let timer = executor.clone();
        let job = executor.spawn(async move {
            let turn = format!("append-{label}");
            let mut seq = baseline;
            let mut push = |event| {
                events::append(
                    &home,
                    &ThreadEvent {
                        thread_id: ThreadId(LONG.into()),
                        seq: seq + 1,
                        at_ms: hisyocode_core::sys::now_ms(),
                        event,
                    },
                )
                .map_err(|error| format!("{label} の追記 seq={} error={error}", seq + 1))?;
                seq += 1;
                Ok::<_, String>(())
            };
            push(AgentEvent::TurnStarted {
                turn_id: turn.clone(),
            })?;
            push(fixture::item(
                &turn,
                "user",
                ItemKind::UserMessage,
                "結果の続きをまとめてください。",
            ))?;
            let mut chunk = 0;
            while !stop_signal.load(Ordering::Relaxed) {
                let next = Instant::now() + Duration::from_millis(50);
                push(fixture::delta(
                    &turn,
                    "answer",
                    DeltaStream::Message,
                    fixture::fill(format!("\n\n追記 {chunk:03} "), 200),
                ))?;
                if chunk % 40 == 20 {
                    let tool = format!("command-{chunk}");
                    push(fixture::item(
                        &turn,
                        &tool,
                        ItemKind::Command,
                        "wc -l report.md",
                    ))?;
                    push(fixture::delta(
                        &turn,
                        &tool,
                        DeltaStream::CommandOutput,
                        "42 report.md\n".into(),
                    ))?;
                }
                chunk += 1;
                timer
                    .timer(next.saturating_duration_since(Instant::now()))
                    .await;
            }
            push(AgentEvent::TurnCompleted {
                turn_id: turn,
                outcome: TurnOutcome::Completed,
            })?;
            Ok(seq - baseline)
        });
        Self {
            stop,
            job: Some(job),
        }
    }

    pub(super) async fn finish(&mut self) -> Result<u64, String> {
        self.stop.store(true, Ordering::Relaxed);
        self.job.take().unwrap().await
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[derive(Clone, Copy, Serialize)]
pub(super) struct Memory {
    pub(super) phys_footprint: u64,
    pub(super) process_peak: u64,
    pub(super) graphics: u64,
    pub(super) heap_in_use: u64,
    pub(super) heap_allocated: u64,
}

#[derive(Default)]
pub(super) struct Samples {
    pub(super) last: Option<Memory>,
    pub(super) max: Option<Memory>,
    pub(super) count: usize,
}

impl Samples {
    pub(super) fn add(&mut self, sample: Memory) {
        self.count += 1;
        self.last = Some(sample);
        let max = self.max.get_or_insert(sample);
        max.phys_footprint = max.phys_footprint.max(sample.phys_footprint);
        max.process_peak = max.process_peak.max(sample.process_peak);
        max.graphics = max.graphics.max(sample.graphics);
        max.heap_in_use = max.heap_in_use.max(sample.heap_in_use);
        max.heap_allocated = max.heap_allocated.max(sample.heap_allocated);
    }
}

pub(super) struct Sampler(pub(super) Arc<Mutex<Option<Samples>>>);

impl Sampler {
    pub(super) fn new() -> Self {
        Self(Arc::default())
    }

    pub(super) fn start(&self, executor: &BackgroundExecutor) {
        let observer = self.0.clone();
        let timer = executor.clone();
        executor
            .spawn(async move {
                loop {
                    let next = Instant::now() + Duration::from_millis(100);
                    {
                        let mut phase = observer.lock().unwrap();
                        if let Some(phase) = phase.as_mut() {
                            if let Some(sample) = memory() {
                                phase.add(sample);
                            }
                        }
                    }
                    timer
                        .timer(next.saturating_duration_since(Instant::now()))
                        .await;
                }
            })
            .detach();
    }

    pub(super) fn begin(&self) {
        let mut current = Samples::default();
        if let Some(sample) = memory() {
            current.add(sample);
        }
        *self.0.lock().unwrap() = Some(current);
    }

    pub(super) fn end(&self) -> Samples {
        let mut phase = self.0.lock().unwrap().take().unwrap();
        if let Some(sample) = memory() {
            phase.add(sample);
        }
        phase
    }
}

#[cfg(target_os = "macos")]
pub(super) mod mac {
    use super::Memory;
    use gpui::Window;
    use objc2::{rc::Retained, runtime::ProtocolObject};
    use objc2_app_kit::NSView;
    use objc2_foundation::{NSActivityOptions, NSObjectProtocol, NSProcessInfo, NSString};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use std::ffi::{c_int, c_uint, c_void};

    const TASK_VM_INFO: c_int = 22;
    const RUSAGE_INFO_V4: c_int = 4;

    // macOS SDK mach/task_info.h, TASK_VM_INFO_REV3_COUNT. Keep the fields
    // preceding each used ledger entry in place, including all rev3 ledgers.
    #[repr(C)]
    #[derive(Default)]
    struct VmInfo {
        pub(super) prefix: [u64; 18],
        pub(super) phys_footprint: u64,
        pub(super) min_address: u64,
        pub(super) max_address: u64,
        pub(super) process_peak: i64,
        pub(super) other_ledgers: [i64; 12],
        pub(super) graphics: i64,
        pub(super) graphics_compressed: i64,
        pub(super) remaining_ledgers: [i64; 6],
    }

    #[repr(C)]
    #[derive(Default)]
    struct MallocStatistics {
        blocks_in_use: c_uint,
        size_in_use: usize,
        max_size_in_use: usize,
        size_allocated: usize,
    }

    // macOS SDK sys/resource.h, struct rusage_info_v4 (including the 16-byte UUID).
    #[repr(C)]
    #[derive(Default)]
    struct RUsage {
        prefix: [u64; 19],
        disk_written: u64,
        suffix: [u64; 17],
    }

    unsafe extern "C" {
        static mach_task_self_: c_uint;
        fn task_info(task: c_uint, flavor: c_int, info: *mut c_int, count: *mut c_uint) -> c_int;
        fn malloc_zone_statistics(zone: *const c_void, stats: *mut MallocStatistics);
        fn proc_pid_rusage(pid: c_int, flavor: c_int, buffer: *mut c_void) -> c_int;
    }

    pub(in crate::root::bench) struct Activity {
        process: Retained<NSProcessInfo>,
        token: Retained<ProtocolObject<dyn NSObjectProtocol>>,
    }

    impl Activity {
        pub(in crate::root::bench) fn start() -> Self {
            // App Nap coalesces timers during idle UI periods. Keep the benchmark
            // workload scheduled without changing the system's sleep settings.
            let process = NSProcessInfo::processInfo();
            let token = process.beginActivityWithOptions_reason(
                NSActivityOptions::UserInitiatedAllowingIdleSystemSleep,
                &NSString::from_str("Hisyocode memory benchmark"),
            );
            Self { process, token }
        }
    }

    impl Drop for Activity {
        fn drop(&mut self) {
            // SAFETY: this token was returned by beginActivityWithOptions on this process.
            unsafe { self.process.endActivity(&self.token) };
        }
    }

    pub(in crate::root::bench) fn show(window: &Window) {
        if let Some(window) = view(window).and_then(NSView::window) {
            window.orderFrontRegardless();
        }
        request_display(window);
    }

    pub(in crate::root::bench) fn request_display(window: &Window) {
        if let Some(view) = view(window) {
            view.setNeedsDisplay(true);
        }
    }

    fn view(window: &Window) -> Option<&NSView> {
        let Ok(handle) = HasWindowHandle::window_handle(window) else {
            return None;
        };
        let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
            return None;
        };
        // SAFETY: the handle borrows this live GPUI window's NSView on the main thread.
        Some(unsafe { &*handle.ns_view.cast::<NSView>().as_ptr() })
    }

    pub(in crate::root::bench) fn memory() -> Option<Memory> {
        let mut vm = VmInfo::default();
        let expected = (std::mem::size_of::<VmInfo>() / std::mem::size_of::<c_int>()) as c_uint;
        let mut count = expected;
        // SAFETY: the writable buffer holds count Mach integers and the task port is our own.
        let status = unsafe {
            task_info(
                mach_task_self_,
                TASK_VM_INFO,
                (&mut vm as *mut VmInfo).cast(),
                &mut count,
            )
        };
        if status != 0 || count < expected {
            return None;
        }
        let mut malloc = MallocStatistics::default();
        // SAFETY: null asks libmalloc to sum all zones into this writable statistics struct.
        unsafe { malloc_zone_statistics(std::ptr::null(), &mut malloc) };
        Some(Memory {
            phys_footprint: vm.phys_footprint,
            process_peak: vm.process_peak.max(0) as u64,
            graphics: vm.graphics.saturating_add(vm.graphics_compressed).max(0) as u64,
            heap_in_use: malloc.size_in_use as u64,
            heap_allocated: malloc.size_allocated as u64,
        })
    }

    pub(in crate::root::bench) fn disk_written() -> Option<u64> {
        let mut usage = RUsage::default();
        // SAFETY: the buffer is exactly the size and alignment of rusage_info_v4.
        let status = unsafe {
            proc_pid_rusage(
                std::process::id() as c_int,
                RUSAGE_INFO_V4,
                (&mut usage as *mut RUsage).cast(),
            )
        };
        (status == 0).then_some(usage.disk_written)
    }
}

#[cfg(not(target_os = "macos"))]
pub(super) fn memory() -> Option<Memory> {
    None
}

#[cfg(not(target_os = "macos"))]
pub(super) fn disk_written() -> Option<u64> {
    None
}

#[derive(Serialize)]
pub(super) struct Footprint {
    pub(super) total: u64,
    pub(super) heap: u64,
    pub(super) malloc_dirty: u64,
    pub(super) graphics: u64,
    pub(super) other: u64,
}

pub(super) fn footprint(home: &Path) -> Result<Footprint, String> {
    let path = home.join("bench-footprint.json");
    let stderr = home.join("bench-footprint.stderr");
    let _ = fs::remove_file(&path); // footprint requires a new JSON output file.
    let mut child = hisyocode_core::sys::cmd("/usr/bin/footprint")
        .arg("-j")
        .arg(&path)
        .arg("-p")
        .arg(std::process::id().to_string())
        .stdout(Stdio::null())
        .stderr(File::create(&stderr).map_err(|err| err.to_string())?)
        .spawn()
        .map_err(|err| err.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|err| err.to_string())? {
            break status;
        }
        if Instant::now() >= deadline {
            child.kill().map_err(|err| err.to_string())?;
            child.wait().map_err(|err| err.to_string())?;
            return Err("footprint が 5 秒以内に完了しませんでした".into());
        }
        thread::sleep(Duration::from_millis(20));
    };
    if !status.success() {
        let message = fs::read_to_string(stderr).unwrap_or_default();
        return Err(format!(
            "{status} {}",
            message.lines().take(3).collect::<Vec<_>>().join(" ")
        ));
    }
    let graphics = memory()
        .map(|sample| sample.graphics)
        .ok_or("footprint 直後の graphics ledger を取得できませんでした")?;
    let raw = File::open(path).map_err(|err| err.to_string())?;
    let json: Value = serde_json::from_reader(raw).map_err(|err| err.to_string())?;
    let total = json["total footprint"]
        .as_u64()
        .ok_or("footprint の合計がありません")?;
    let categories = json["processes"]
        .as_array()
        .and_then(|processes| {
            processes
                .iter()
                .find(|process| process["pid"].as_u64() == Some(u64::from(std::process::id())))
        })
        .and_then(|process| process["categories"].as_object())
        .ok_or("footprint のプロセス分類がありません")?;
    let mut malloc_dirty = 0;
    let mut other = 0;
    for (category, bytes) in categories {
        let dirty = bytes["dirty"].as_u64().unwrap_or_default();
        let charge = dirty + bytes["swapped"].as_u64().unwrap_or_default();
        if category.starts_with("Malloc") {
            malloc_dirty += dirty;
        } else if category.starts_with("IOSurface")
            || category.starts_with("IOAccelerator")
            || category.ends_with("(graphics)")
        {
            continue;
        } else {
            other += charge;
        }
    }
    let heap = total.saturating_sub(graphics).saturating_sub(other);
    Ok(Footprint {
        total,
        heap,
        malloc_dirty,
        graphics,
        other,
    })
}
