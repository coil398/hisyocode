//! クライアント側の再接続待ち。ジッタ付き指数バックオフ。安定後に回数を戻す。
//! 待ち時間そのものは計算するだけ。sleep は呼び出し側。

/// 既定: 1 秒から始まり、上限 30 秒。30 秒つながったら回数を戻す。
pub const BASE_MS: u64 = 1_000;
pub const MAX_MS: u64 = 30_000;
pub const STABLE_AFTER_MS: u64 = 30_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Backoff {
    pub attempt: u32,
    pub base_ms: u64,
    pub max_ms: u64,
    pub stable_after_ms: u64,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            attempt: 0,
            base_ms: BASE_MS,
            max_ms: MAX_MS,
            stable_after_ms: STABLE_AFTER_MS,
        }
    }
}

impl Backoff {
    /// `jitter_ms` は呼び出し側が用意する（試験で決定的にするため）。
    /// 指数部分は `max_ms` を超えない。ジッタは指数部分までに抑える。
    pub fn delay_ms(&self, jitter_ms: u64) -> u64 {
        delay_ms(self.attempt, self.base_ms, self.max_ms, jitter_ms)
    }

    pub fn fail(&mut self) {
        self.attempt = self.attempt.saturating_add(1);
    }

    /// つながっていた時間が閾値以上なら回数を 0 に戻す。
    pub fn on_connected(&mut self, connected_for_ms: u64) {
        if connected_for_ms >= self.stable_after_ms {
            self.attempt = 0;
        }
    }
}

pub fn delay_ms(attempt: u32, base_ms: u64, max_ms: u64, jitter_ms: u64) -> u64 {
    let shift = attempt.min(16);
    let exp = base_ms.saturating_mul(1u64 << shift).min(max_ms);
    exp.saturating_add(jitter_ms.min(exp))
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_until_the_cap_and_adds_jitter() {
        assert_eq!(delay_ms(0, 1_000, 30_000, 0), 1_000);
        assert_eq!(delay_ms(1, 1_000, 30_000, 0), 2_000);
        assert_eq!(delay_ms(5, 1_000, 30_000, 0), 30_000);
        assert_eq!(delay_ms(2, 1_000, 30_000, 50), 4_050);
        assert_eq!(delay_ms(5, 1_000, 30_000, 80_000), 60_000);
    }

    #[test]
    fn resets_after_a_stable_connection() {
        let mut backoff = Backoff::default();
        backoff.fail();
        backoff.fail();
        assert_eq!(backoff.attempt, 2);
        backoff.on_connected(29_999);
        assert_eq!(backoff.attempt, 2);
        backoff.on_connected(30_000);
        assert_eq!(backoff.attempt, 0);
        assert_eq!(backoff.delay_ms(0), 1_000);
    }

}
