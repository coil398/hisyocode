use super::*;

pub(super) const CARET_INTERVAL: Duration = Duration::from_millis(530);

/// macOS は確定の押下を IME が処理して返すか、同じイベントの中ですぐアプリへ渡す。
/// あとから届く Enter は送信のための押下なので、ガードはこの間だけ効かせる。
#[cfg(target_os = "macos")]
const MAC_IME_KEY_WINDOW: Duration = Duration::from_millis(50);

pub(super) const TEXT_HISTORY_LIMIT: usize = 64;

#[cfg(any(windows, test))]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum ImeDispatch {
    #[default]
    Idle,
    Native,
    AppEnding,
}

#[cfg(any(windows, test))]
impl ImeDispatch {
    pub(super) fn forwards_text(self) -> bool {
        self != Self::AppEnding
    }
}

#[cfg(any(windows, test))]
pub(super) struct ImeDispatchGuard<'a> {
    pub(super) state: &'a std::cell::Cell<ImeDispatch>,
    pub(super) previous: ImeDispatch,
}

#[cfg(any(windows, test))]
impl<'a> ImeDispatchGuard<'a> {
    pub(super) fn native(state: &'a std::cell::Cell<ImeDispatch>) -> Option<Self> {
        state.get().forwards_text().then(|| Self { state, previous: state.replace(ImeDispatch::Native) })
    }

    pub(super) fn app_end(state: &'a std::cell::Cell<ImeDispatch>) -> Option<Self> {
        (state.get() == ImeDispatch::Idle).then(|| Self { state, previous: state.replace(ImeDispatch::AppEnding) })
    }
}

#[cfg(any(windows, test))]
impl Drop for ImeDispatchGuard<'_> {
    fn drop(&mut self) {
        self.state.set(self.previous);
    }
}

#[cfg(any(windows, test))]
thread_local! {
    pub(super) static IME_DISPATCH: std::cell::Cell<ImeDispatch> = const { std::cell::Cell::new(ImeDispatch::Idle) };
}

pub(super) fn native_ime_edit() -> bool {
    #[cfg(any(windows, test))]
    {
        IME_DISPATCH.get() == ImeDispatch::Native
    }
    #[cfg(not(any(windows, test)))]
    {
        false
    }
}

#[cfg(any(windows, test))]
pub(super) fn ime_text_profile(text: &str) -> (String, Option<&str>) {
    let mut classes = [false; 7];
    for ch in text.chars() {
        let class = match ch {
            ch if ch.is_ascii_alphanumeric() => 0,
            '・' | 'ー' | '･' | 'ｰ' => 6,
            '\u{3040}'..='\u{30ff}' | '\u{31f0}'..='\u{31ff}' | '\u{ff66}'..='\u{ff9f}'
            | '\u{1aff0}'..='\u{1b16f}' => 1,
            '々' | '〇' | '〻' | '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}'
            | '\u{f900}'..='\u{faff}' | '\u{20000}'..='\u{2ffff}' | '\u{30000}'..='\u{3347f}' => 2,
            ch if ch.is_alphanumeric() => 3,
            ch if ch.is_control() => 4,
            ch if ch.is_whitespace() => 5,
            _ => 6,
        };
        classes[class] = true;
    }
    let symbols = (classes == [false, false, false, false, false, false, true]).then_some(text);
    let names = ["ascii_alnum", "kana", "kanji", "other_alnum", "control", "space", "symbol"];
    let names = names.into_iter().zip(classes)
        .filter_map(|(name, present)| present.then_some(name))
        .collect::<Vec<_>>().join(",");
    (names, symbols)
}

#[cfg(any(windows, test))]
#[derive(Default)]
pub(super) struct ComposerImeState {
    pub(super) focused: bool,
    pub(super) draft: String,
    pub(super) has_attachments: bool,
}

#[cfg(any(windows, test))]
impl ComposerImeState {
    pub(super) fn sync(
        &mut self,
        focused: bool,
        accepts_input: bool,
        draft: &str,
        has_attachments: bool,
    ) -> Option<&'static str> {
        let blurred = self.focused && !focused;
        let draft_changed = self.draft != draft
            || (draft.is_empty() && self.has_attachments && !has_attachments);
        self.focused = focused;
        if self.draft != draft {
            draft.clone_into(&mut self.draft);
        }
        self.has_attachments = has_attachments;
        if blurred {
            Some("composer_blur")
        } else if accepts_input && draft_changed {
            Some(if draft.is_empty() { "draft_cleared" } else { "draft_changed" })
        } else {
            None
        }
    }
}

#[cfg(windows)]
pub(super) mod windows_ime {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        UI::{
            Input::{
                Ime::{
                    ImmGetContext, ImmGetVirtualKey, ImmNotifyIME, ImmReleaseContext, CPS_CANCEL, CPS_COMPLETE,
                    IMN_CHANGECANDIDATE, IMN_CLOSECANDIDATE, IMN_OPENCANDIDATE,
                    IMN_SETCONVERSIONMODE, IMN_SETOPENSTATUS, NI_CLOSECANDIDATE, NI_COMPOSITIONSTR,
                },
                KeyboardAndMouse::*,
            },
            Shell::{DefSubclassProc, GetWindowSubclass, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::{
                WM_CHAR, WM_DEADCHAR, WM_IME_CHAR, WM_IME_COMPOSITION, WM_IME_ENDCOMPOSITION,
                WM_IME_KEYDOWN, WM_IME_KEYUP, WM_IME_NOTIFY, WM_IME_STARTCOMPOSITION,
                WM_KEYDOWN, WM_KEYUP, WM_NCDESTROY, WM_SYSKEYDOWN, WM_SYSKEYUP,
            },
        },
    };

    use super::{CompositionEndKind, ImeDispatchGuard, Window, IME_DISPATCH};

    pub(super) fn install(window: &Window) -> Option<HWND> {
        let RawWindowHandle::Win32(handle) = HasWindowHandle::window_handle(window).ok()?.as_raw() else {
            return None;
        };
        let hwnd = handle.hwnd.get() as HWND;
        // Subclass data is the bitmask of candidate lists reported open by the IME.
        (unsafe { SetWindowSubclass(hwnd, Some(ime_window_proc), 0, 0) } != 0).then_some(hwnd)
    }

    pub(in crate::root::text_input) fn end(hwnd: HWND, kind: Option<CompositionEndKind>, reason: &str) {
        IME_DISPATCH.with(|state| {
            let Some(_guard) = ImeDispatchGuard::app_end(state) else { return };
            let mut candidates = 0;
            unsafe { GetWindowSubclass(hwnd, Some(ime_window_proc), 0, &mut candidates) };
            if kind.is_none() && candidates == 0 {
                return;
            }
            let action = match kind {
                Some(CompositionEndKind::Commit) => "complete",
                Some(CompositionEndKind::Cancel) => "cancel",
                None => "close_candidates",
            };
            // IMM can call the subclass synchronously. The app owns this edit.
            unsafe {
                let context = ImmGetContext(hwnd);
                if context.is_null() {
                    hisyocode_core::dlog::kv("ime.app_end", &[
                        ("reason", reason), ("action", action), ("context", "missing"),
                    ]);
                    return;
                }
                let composition = kind.map(|kind| {
                    let index = match kind {
                        CompositionEndKind::Commit => CPS_COMPLETE,
                        CompositionEndKind::Cancel => CPS_CANCEL,
                    };
                    ImmNotifyIME(context, NI_COMPOSITIONSTR, index, 0) != 0
                });
                // Completion can open predictions. Include the default list even if the IME
                // did not announce it through IMN_OPENCANDIDATE.
                if kind.is_some() {
                    GetWindowSubclass(hwnd, Some(ime_window_proc), 0, &mut candidates);
                    // Include list zero even if the IME did not announce it.
                    candidates |= 1;
                }
                let mut closed = 0;
                while candidates != 0 {
                    let index = candidates.trailing_zeros();
                    candidates &= candidates - 1;
                    if ImmNotifyIME(context, NI_CLOSECANDIDATE, index, 0) != 0 {
                        closed |= 1usize << index;
                    }
                }
                ImmReleaseContext(hwnd, context);
                hisyocode_core::dlog::kv("ime.app_end", &[
                    ("reason", reason), ("action", action),
                    ("composition", composition.map_or("none", |ok| if ok { "ok" } else { "failed" })),
                    ("closed", &format!("{closed:#x}")),
                ]);
            }
        });
    }

    fn log_message(name: &str, flags: LPARAM) {
        hisyocode_core::dlog::kv("ime.msg", &[("message", name), ("flags", &format!("{flags:#x}"))]);
    }

    fn key_label(vk: u16) -> &'static str {
        match vk {
            VK_RETURN => "enter",
            VK_ESCAPE => "escape",
            VK_TAB => "tab",
            VK_BACK => "backspace",
            VK_DELETE => "delete",
            VK_SPACE => "space",
            VK_UP => "up",
            VK_DOWN => "down",
            VK_LEFT => "left",
            VK_RIGHT => "right",
            VK_HOME => "home",
            VK_END => "end",
            VK_PRIOR => "pageup",
            VK_NEXT => "pagedown",
            VK_SHIFT | VK_CONTROL | VK_MENU | VK_LSHIFT | VK_RSHIFT | VK_LCONTROL
            | VK_RCONTROL | VK_LMENU | VK_RMENU | VK_LWIN | VK_RWIN => "modifier",
            VK_PROCESSKEY => "ime_processed",
            VK_PACKET => "packet",
            0x30..=0x39 | 0x60..=0x69 => "digit",
            0x41..=0x5a => "letter",
            _ => "other",
        }
    }

    fn log_key(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM, candidates: usize) {
        let name = match message {
            WM_KEYDOWN => "WM_KEYDOWN",
            WM_KEYUP => "WM_KEYUP",
            WM_SYSKEYDOWN => "WM_SYSKEYDOWN",
            WM_SYSKEYUP => "WM_SYSKEYUP",
            WM_IME_KEYDOWN => "WM_IME_KEYDOWN",
            WM_IME_KEYUP => "WM_IME_KEYUP",
            _ => unreachable!(),
        };
        let vk = wparam as u16;
        let original = if vk == VK_PROCESSKEY && matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN) {
            key_label(unsafe { ImmGetVirtualKey(hwnd) } as u16)
        } else {
            ""
        };
        hisyocode_core::dlog::kv("ime.key", &[
            ("message", name), ("event", key_label(vk)), ("original", original),
            ("held", if lparam & (1 << 30) != 0 { "1" } else { "0" }),
            ("candidates", &format!("{candidates:#x}")),
        ]);
    }

    unsafe extern "system" fn ime_window_proc(
        hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM, id: usize, candidates: usize,
    ) -> LRESULT {
        unsafe {
            match message {
                WM_NCDESTROY => {
                    RemoveWindowSubclass(hwnd, Some(ime_window_proc), id);
                }
                WM_IME_STARTCOMPOSITION => {
                    log_message("WM_IME_STARTCOMPOSITION", lparam);
                    if !IME_DISPATCH.get().forwards_text() {
                        return 0;
                    }
                }
                WM_IME_NOTIFY => {
                    let mask = lparam as u32 as usize;
                    let (name, open) = match wparam as u32 {
                        IMN_OPENCANDIDATE => ("IMN_OPENCANDIDATE", candidates | mask),
                        IMN_CHANGECANDIDATE => ("IMN_CHANGECANDIDATE", candidates | mask),
                        IMN_CLOSECANDIDATE => ("IMN_CLOSECANDIDATE", candidates & !mask),
                        IMN_SETCONVERSIONMODE => ("IMN_SETCONVERSIONMODE", candidates),
                        IMN_SETOPENSTATUS => ("IMN_SETOPENSTATUS", candidates),
                        _ => ("", candidates),
                    };
                    if open != candidates {
                        SetWindowSubclass(hwnd, Some(ime_window_proc), id, open);
                    }
                    if !name.is_empty() {
                        hisyocode_core::dlog::kv("ime.msg", &[
                            ("message", "WM_IME_NOTIFY"),
                            ("command", name),
                            ("flags", &format!("{lparam:#x}")),
                        ]);
                    }
                }
                WM_IME_COMPOSITION | WM_IME_CHAR | WM_CHAR | WM_DEADCHAR => {
                    let name = match message {
                        WM_IME_COMPOSITION => "WM_IME_COMPOSITION",
                        WM_IME_CHAR => "WM_IME_CHAR",
                        WM_CHAR => "WM_CHAR",
                        _ => "WM_DEADCHAR",
                    };
                    log_message(name, if message == WM_IME_COMPOSITION { lparam } else { 0 });
                    return IME_DISPATCH.with(|state| {
                        let Some(_guard) = ImeDispatchGuard::native(state) else { return 0 };
                        DefSubclassProc(hwnd, message, wparam, lparam)
                    });
                }
                WM_IME_ENDCOMPOSITION => {
                    log_message("WM_IME_ENDCOMPOSITION", lparam);
                    return IME_DISPATCH.with(|state| {
                        let native = ImeDispatchGuard::native(state);
                        let result = DefSubclassProc(hwnd, message, wparam, lparam);
                        if native.is_some() {
                            // GPUI 0.2.2 clears preedit on empty WM_IME_COMPOSITION.
                            DefSubclassProc(hwnd, WM_IME_COMPOSITION, 0, 0);
                        }
                        result
                    });
                }
                WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP | WM_IME_KEYDOWN | WM_IME_KEYUP => {
                    log_key(hwnd, message, wparam, lparam, candidates);
                }
                _ => {}
            }
            DefSubclassProc(hwnd, message, wparam, lparam)
        }
    }
}

impl RootView {
    #[cfg(windows)]
    pub(super) fn sync_windows_ime(&mut self, window: &Window, target: Option<InputField>) {
        let input = &mut self.text_input;
        if input.ime_window.is_none() {
            input.ime_window = windows_ime::install(window);
        }
        let composer_focused = target == Some(InputField::Composer) && self.focus == Focus::Composer
            && self.pending_confirm.is_none() && window.is_window_active();
        // Send, queue edits and other direct draft mutations bypass the input handler.
        let reason = input.composer_ime.sync(
            composer_focused,
            target == Some(InputField::Composer) && input.target == target,
            &self.composer.draft,
            !self.composer.attachments.is_empty(),
        );
        if let Some(reason) = reason {
            if input.composition.as_ref().is_some_and(|value| {
                value.field != InputField::Composer && Some(value.field) == target
            }) {
                return;
            }
            input.composition = None;
            input.notify_ime_end(Some(CompositionEndKind::Cancel), reason);
        }
    }

    /// 送信欄の下書きを差し替えたあと、前の文の選択・変換中の文字・取り消し履歴を持ち越さない。
    pub(in crate::root) fn reset_composer_input(&mut self) {
        let input = &mut self.text_input;
        input.composer_popup_selection = None;
        if input.selection.as_ref().is_some_and(|state| state.field == InputField::Composer) {
            input.selection = None;
        }
        if input.composition.as_ref().is_some_and(|value| value.field == InputField::Composer) {
            input.end_composition(CompositionEndKind::Cancel, "draft_switched");
        }
        input.history.remove(&(InputField::Composer, None));
        input.composer_scroll.set_offset(Point::default());
    }

    pub(in crate::root) fn reset_commit_input(&mut self) {
        let input = &mut self.text_input;
        if input.selection.as_ref().is_some_and(|state| state.field == InputField::CommitMessage) {
            input.selection = None;
        }
        if input.composition.as_ref().is_some_and(|value| value.field == InputField::CommitMessage) {
            input.end_composition(CompositionEndKind::Cancel, "draft_switched");
        }
        input.history.remove(&(InputField::CommitMessage, None));
        input.commit_scroll.set_offset(Point::default());
    }

    pub(crate) fn restore_composer_popup_selection(&mut self) {
        if let Some(selection) = self.text_input.composer_popup_selection.take() {
            self.text_input.selection = Some(selection);
            self.text_input.reveal_caret = true;
        }
    }

    pub(in crate::root) fn reset_text_caret(&mut self) {
        self.text_input.caret.reset();
        self.text_input.caret_timer = None;
    }

    pub(in crate::root) fn is_composing(&self) -> bool {
        self.composition_for(self.input_target()).is_some()
    }

    pub(in crate::root) fn ime_commit_key(&mut self, key: &str, cx: &Context<Self>) -> bool {
        let ended = self.text_input.composition_ended;
        let swallowed = self.ime_commit_key_inner(key, cx.background_executor().now());
        if key == "enter" && self.input_target() == Some(InputField::Composer) {
            let since = ended.map_or_else(|| "none".to_string(), |end| format!(
                "{:?}:{}ms", end.kind,
                cx.background_executor().now().saturating_duration_since(end.at).as_millis()));
            hisyocode_core::dlog::kv("ime.enter", &[
                ("composing", if self.is_composing() { "1" } else { "0" }),
                ("ended", &since),
                ("swallowed", if swallowed { "1" } else { "0" }),
            ]);
        }
        swallowed
    }

    fn ime_commit_key_inner(&mut self, key: &str, _now: std::time::Instant) -> bool {
        // Windows では確定の Enter の押下が解放よりあとに届くことがある。
        // 遅延時間にかかわらず、次の非修飾キー押下でガードを使い切る。
        if matches!(key, "shift" | "control" | "alt" | "super" | "meta") {
            return false;
        }
        let Some(end) = self.text_input.composition_ended.take() else {
            return false;
        };
        #[cfg(target_os = "macos")]
        if _now.saturating_duration_since(end.at) > MAC_IME_KEY_WINDOW {
            return false;
        }
        if self.input_target() != Some(end.field) || self.focus != end.focus {
            return false;
        }
        match end.kind {
            CompositionEndKind::Commit => key == "enter",
            CompositionEndKind::Cancel => matches!(key, "enter" | "escape"),
        }
    }

    pub(in crate::root) fn ime_cancel_key_up(&mut self) {
        if self.text_input.composition_ended.is_some_and(|end| end.kind == CompositionEndKind::Cancel) {
            self.text_input.composition_ended = None;
        }
    }

    pub(super) fn note_composition_end(&mut self, field: InputField, kind: CompositionEndKind, cx: &Context<Self>) {
        let native = native_ime_edit();
        if field == InputField::Composer {
            hisyocode_core::dlog::kv("ime.end", &[
                ("end", &format!("{kind:?}")), ("native", if native { "1" } else { "0" }),
            ]);
        }
        // Windows GPUI filters VK_PROCESSKEY before dispatching command keys.
        // A native result can also come from a click or a different typing key.
        self.text_input.composition_ended = (!native).then(|| CompositionEnd {
            field,
            focus: self.focus,
            kind,
            at: cx.background_executor().now(),
        });
    }

    pub(super) fn recent_composition_end(&self, field: InputField) -> bool {
        self.text_input.composition_ended.is_some_and(|end| end.field == field)
    }

    pub(super) fn cancel_composition(&mut self, field: InputField, cx: &mut Context<Self>) {
        if self.composition_for(Some(field)).is_some() {
            self.text_input.end_composition(CompositionEndKind::Cancel, "cancel_composition");
            self.note_composition_end(field, CompositionEndKind::Cancel, cx);
            self.text_input.reveal_caret = true;
            self.reset_text_caret();
            self.notify_text_input(Some(field), cx);
        }
    }

    pub(super) fn composition_for(&self, field: Option<InputField>) -> Option<&Composition> {
        self.text_input
            .composition
            .as_ref()
            .filter(|value| Some(value.field) == field)
    }
}
