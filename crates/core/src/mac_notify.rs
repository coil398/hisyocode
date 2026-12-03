//! macOS の通知。UNUserNotificationCenter で出し、押されたら登録した処理を呼ぶ。
//! アプリが .app として起動しているときだけ使える。

use std::sync::{mpsc, Mutex, OnceLock};
use std::time::Duration;

use block2::{DynBlock, RcBlock};
use objc2::rc::Retained;
use objc2::runtime::{Bool, ProtocolObject};
use objc2::{define_class, msg_send, AnyThread};
use objc2_foundation::{NSBundle, NSError, NSObject, NSObjectProtocol, NSString};
use objc2_user_notifications::{
    UNAuthorizationOptions, UNMutableNotificationContent, UNNotification, UNNotificationDefaultActionIdentifier,
    UNNotificationPresentationOptions, UNNotificationRequest, UNNotificationResponse, UNNotificationSound, UNUserNotificationCenter,
    UNUserNotificationCenterDelegate,
};

type Activate = Box<dyn FnOnce() + Send>;

const PENDING_LIMIT: usize = 64;
const AUTH_WAIT: Duration = Duration::from_secs(120);
const ADD_WAIT: Duration = Duration::from_millis(400);

static PENDING: Mutex<Vec<(String, Activate)>> = Mutex::new(Vec::new());
static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "HisyocodeNotificationDelegate"]
    struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}

    unsafe impl UNUserNotificationCenterDelegate for Delegate {
        #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
        fn will_present(
            &self,
            _center: &UNUserNotificationCenter,
            _notification: &UNNotification,
            done: &DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
        ) {
            done.call((UNNotificationPresentationOptions::Banner | UNNotificationPresentationOptions::List,));
        }

        #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
        fn did_receive(
            &self,
            _center: &UNUserNotificationCenter,
            response: &UNNotificationResponse,
            done: &DynBlock<dyn Fn()>,
        ) {
            let default_action = unsafe { UNNotificationDefaultActionIdentifier };
            if response.actionIdentifier().isEqualToString(default_action) {
                let id = response.notification().request().identifier().to_string();
                let found = {
                    let mut pending = PENDING.lock().unwrap_or_else(|error| error.into_inner());
                    pending.iter().position(|(key, _)| *key == id).map(|at| pending.remove(at).1)
                };
                if let Some(activate) = found {
                    activate();
                }
            }
            done.call(());
        }
    }
);

struct Installed(#[allow(dead_code)] Retained<Delegate>);
// delegate は状態を持たない。
unsafe impl Send for Installed {}
unsafe impl Sync for Installed {}

/// .app として起動しているか。そうでないと通知センターは使えない。
pub fn available() -> bool {
    NSBundle::mainBundle().bundleIdentifier().is_some()
}

fn center() -> Retained<UNUserNotificationCenter> {
    static DELEGATE: OnceLock<Installed> = OnceLock::new();
    let center = UNUserNotificationCenter::currentNotificationCenter();
    DELEGATE.get_or_init(|| {
        let delegate: Retained<Delegate> = unsafe { msg_send![Delegate::alloc(), init] };
        center.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        Installed(delegate)
    });
    center
}

fn authorized(center: &UNUserNotificationCenter) -> Result<(), String> {
    let (sent, result) = mpsc::channel();
    let handler = RcBlock::new(move |granted: Bool, _error: *mut NSError| {
        let _ = sent.send(granted.as_bool());
    });
    center.requestAuthorizationWithOptions_completionHandler(
        UNAuthorizationOptions::Alert | UNAuthorizationOptions::Sound,
        &handler,
    );
    let granted = result.recv_timeout(AUTH_WAIT).map_err(|_| "通知の許可を確認できませんでした".to_owned())?;
    granted.then_some(()).ok_or_else(denied)
}

fn denied() -> String {
    "通知が許可されていません".into()
}

/// 通知を出す。`activate` は押されたときに一度だけ呼ばれる。
pub fn post(subtitle: &str, body: &str, sound: Option<String>, activate: Option<Activate>) -> Result<(), String> {
    let center = center();
    authorized(&center)?;
    let content = UNMutableNotificationContent::new();
    content.setTitle(&NSString::from_str("HISYOCODE"));
    content.setSubtitle(&NSString::from_str(subtitle));
    content.setBody(&NSString::from_str(body));
    if let Some(name) = sound {
        // 見つからない名前は OS が既定の音にする。鳴らすかどうかは OS の設定に従う。
        let file = if name.contains('.') { name } else { format!("{name}.aiff") };
        content.setSound(Some(&UNNotificationSound::soundNamed(&NSString::from_str(&file))));
    }
    let id = format!(
        "hisyocode-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let request = UNNotificationRequest::requestWithIdentifier_content_trigger(&NSString::from_str(&id), &content, None);
    if let Some(activate) = activate {
        let mut pending = PENDING.lock().unwrap_or_else(|error| error.into_inner());
        if pending.len() >= PENDING_LIMIT {
            drop(pending.remove(0));
        }
        pending.push((id.clone(), activate));
    }
    let (sent, result) = mpsc::channel();
    let handler = RcBlock::new(move |error: *mut NSError| {
        let reason = unsafe { error.as_ref() }.map(|error| error.localizedDescription().to_string());
        let _ = sent.send(reason);
    });
    center.addNotificationRequest_withCompletionHandler(&request, Some(&handler));
    match result.recv_timeout(ADD_WAIT) {
        Ok(Some(reason)) => {
            PENDING.lock().unwrap_or_else(|error| error.into_inner()).retain(|(key, _)| *key != id);
            Err(format!("通知を出せませんでした（{reason}）"))
        }
        _ => Ok(()),
    }
}
