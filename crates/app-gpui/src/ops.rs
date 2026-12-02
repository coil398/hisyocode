//! 作業の継続と PC の資源まわり。スリープ抑止など、画面を持たない常時の処理。

use hisyocode_core::agent::SessionStatus;
use hisyocode_core::sys::KeepAwake;

use super::RootView;

#[derive(Default)]
pub(super) struct Ops {
    awake: Option<KeepAwake>,
    awake_failed: bool,
}

impl RootView {
    /// この PC で AI が作業している間だけスリープを止める。
    pub(super) fn sync_keep_awake(&mut self) {
        let working = self.fill.prefs.keep_awake
            && self
                .live
                .threads
                .iter()
                .any(|thread| thread.status == SessionStatus::Running);
        if !working {
            self.ops.awake = None;
            self.ops.awake_failed = false;
        } else if self.ops.awake.is_none() && !self.ops.awake_failed {
            match KeepAwake::acquire() {
                Ok(awake) => self.ops.awake = Some(awake),
                Err(error) => {
                    self.ops.awake_failed = true;
                    hisyocode_core::dlog::err("app.keep-awake", &error);
                }
            }
        }
    }
}
