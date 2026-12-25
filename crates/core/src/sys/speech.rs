#[cfg(unix)]
use super::*;

#[cfg(target_os = "macos")]
pub fn announce_to_voiceover(text: &str) {
    use objc2::{class, msg_send, rc::Retained, runtime::AnyObject, MainThreadMarker};
    use objc2_foundation::NSString;

    #[link(name = "AppKit", kind = "framework")]
    extern "C" {
        static NSAccessibilityAnnouncementKey: &'static NSString;
        static NSAccessibilityPriorityKey: &'static NSString;
        static NSAccessibilityAnnouncementRequestedNotification: &'static NSString;

        fn NSAccessibilityPostNotificationWithUserInfo(
            element: &AnyObject,
            notification: &NSString,
            user_info: &AnyObject,
        );
    }

    let Some(_main) = MainThreadMarker::new() else { return };
    let message = NSString::from_str(text);
    // AppKit requires the main thread. The dictionary retains both values.
    unsafe {
        let app: Retained<AnyObject> = msg_send![class!(NSApplication), sharedApplication];
        // NSAccessibilityPriorityMedium
        let priority: Retained<AnyObject> = msg_send![class!(NSNumber), numberWithInteger: 50isize];
        let message: &AnyObject = &message;
        let values = [message as *const AnyObject, &*priority as *const AnyObject];
        let keys = [
            NSAccessibilityAnnouncementKey as *const NSString,
            NSAccessibilityPriorityKey as *const NSString,
        ];
        let info: Retained<AnyObject> = msg_send![
            class!(NSDictionary),
            dictionaryWithObjects: values.as_ptr(),
            forKeys: keys.as_ptr(),
            count: keys.len()
        ];
        NSAccessibilityPostNotificationWithUserInfo(
            &app, NSAccessibilityAnnouncementRequestedNotification, &info,
        );
    }
}

#[cfg(unix)]
pub(crate) enum SpeechOutput {
    Process(std::process::Child),
    #[cfg(target_os = "linux")]
    Dispatcher(speech_dispatcher::Playback),
}

#[cfg(windows)]
pub(super) mod windows_speech {
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};
    use windows_sys::core::{GUID, HRESULT, IUnknown_Vtbl};
    use windows_sys::Win32::Foundation::{S_FALSE, S_OK};
    use windows_sys::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
    };

    const CLSID_SP_VOICE: GUID = GUID::from_u128(0x96749377_3391_11d2_9ee3_00c04f797396);
    const IID_I_SP_VOICE: GUID = GUID::from_u128(0x6c44df74_72b9_4992_a1ec_ef996e0422d4);
    const SPF_ASYNC: u32 = 1;
    const SPF_PURGEBEFORESPEAK: u32 = 2;
    const SPF_IS_NOT_XML: u32 = 16;

    // ISpVoice's COM ABI (sapi.h). Unused slots preserve the inherited and
    // intervening methods without exposing them to callers.
    #[repr(C)]
    struct VoiceVTable {
        pub(super) unknown: IUnknown_Vtbl,
        pub(super) notify_source: [unsafe extern "system" fn(); 7],
        pub(super) event_source: [unsafe extern "system" fn(); 3],
        pub(super) output_and_voice: [unsafe extern "system" fn(); 7],
        pub(super) speak: unsafe extern "system" fn(*mut c_void, *const u16, u32, *mut u32) -> HRESULT,
        pub(super) stream_and_settings: [unsafe extern "system" fn(); 11],
        pub(super) wait_until_done: unsafe extern "system" fn(*mut c_void, u32) -> HRESULT,
    }

    pub(crate) struct SpeechOutput(*mut c_void);

    impl SpeechOutput {
        pub(crate) fn start(text: &str, _language: &str, _cancellable: bool) -> Result<Option<Self>, &'static str> {
            // The worker owns the COM apartment and releases the voice on the same thread.
            unsafe {
                if CoInitializeEx(null(), COINIT_MULTITHREADED as u32) < 0 {
                    return Err("com_init_failed");
                }
                let mut raw = null_mut();
                if CoCreateInstance(&CLSID_SP_VOICE, null_mut(), CLSCTX_INPROC_SERVER, &IID_I_SP_VOICE, &mut raw) < 0 {
                    CoUninitialize();
                    return Err("voice_unavailable");
                }
                let voice = Self(raw);
                let text: Vec<_> = text.encode_utf16().chain([0]).collect();
                if (voice.vtable().speak)(raw, text.as_ptr(), SPF_ASYNC | SPF_IS_NOT_XML, null_mut()) < 0 {
                    return Err("speak_failed");
                }
                Ok(Some(voice))
            }
        }

        fn vtable(&self) -> &VoiceVTable {
            // CoCreateInstance supplied the ISpVoice interface, whose first word is its vtable.
            unsafe { &**self.0.cast::<*const VoiceVTable>() }
        }

        pub(crate) fn finished(&mut self) -> Option<&'static str> {
            match unsafe { (self.vtable().wait_until_done)(self.0, 0) } {
                S_OK => Some("sent"),
                S_FALSE => None,
                _ => Some("wait_failed"),
            }
        }
    }

    impl Drop for SpeechOutput {
        fn drop(&mut self) {
            unsafe {
                let vtable = self.vtable();
                (vtable.speak)(self.0, null(), SPF_ASYNC | SPF_PURGEBEFORESPEAK, null_mut());
                (vtable.unknown.Release)(self.0);
                CoUninitialize();
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn pick_voice() -> String {
    let out = cmd("say").args(["-v", "?"]).output().ok();
    let list = out
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    for name in ["Kyoko (Enhanced)", "Kyoko", "Otoya", "Siri"] {
        if list
            .lines()
            .any(|l| l.split_whitespace().next() == Some(name) || l.contains(name))
        {
            return name.into();
        }
    }
    String::new()
}

/// テキストを読み上げる。読み上げ手段がないOSでは Err を返す。
#[cfg(target_os = "macos")]
pub fn speak(text: &str) -> Result<(), String> {
    let voice = pick_voice();
    let mut cmd = cmd("say");
    if !voice.is_empty() {
        cmd.args(["-v", &voice]);
    }
    cmd.args(["-r", "185", text]);
    let st = cmd.status().map_err(|e| e.to_string())?;
    if !st.success() {
        return Err("読めません".into());
    }
    Ok(())
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn speak(text: &str) -> Result<(), String> {
    if has_bin("spd-say") {
        let st = cmd("spd-say")
            .args(["-l", "ja", text])
            .status()
            .map_err(|e| e.to_string())?;
        return if st.success() {
            Ok(())
        } else {
            Err("読めません".into())
        };
    }
    for bin in ["espeak-ng", "espeak"] {
        if has_bin(bin) {
            let st = cmd(bin)
                .args(["-v", "ja", text])
                .status()
                .map_err(|e| e.to_string())?;
            return if st.success() {
                Ok(())
            } else {
                Err("読めません".into())
            };
        }
    }
    Err("読み上げコマンドがありません".into())
}

#[cfg(target_os = "windows")]
pub fn speak(_text: &str) -> Result<(), String> {
    Err("読み上げコマンドがありません".into())
}
