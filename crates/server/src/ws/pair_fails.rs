use super::*;

/// Rejected `/pair` redeems per source address.
/// Five failed redeems inside 60 seconds make the next `/pair` from that
/// address HTTP 429 until 60 seconds after the first failure in the window.
/// Expired rows are dropped. The table keeps at most 1024 addresses and drops
/// the oldest past that. A successful redeem does not change the table.
pub(crate) const PAIR_FAIL_LIMIT: u8 = 5;

pub(super) const PAIR_FAIL_WINDOW: Duration = Duration::from_secs(60);

const PAIR_FAIL_CAP: usize = 1024;

pub(super) struct FailWindow {
    pub(super) started: SystemTime,
    pub(super) count: u8,
}

#[derive(Default)]
pub(crate) struct PairFails {
    pub(super) by_ip: HashMap<IpAddr, FailWindow>,
    pub(super) order: VecDeque<IpAddr>,
    pub(super) in_flight: HashMap<IpAddr, u8>,
}

impl PairFails {
    pub(crate) fn is_blocked(&mut self, ip: IpAddr, now: SystemTime) -> bool {
        self.prune(now);
        match self.by_ip.get(&ip) {
            Some(window) => window.count >= PAIR_FAIL_LIMIT,
            None => false,
        }
    }

    pub(crate) fn record(&mut self, ip: IpAddr, now: SystemTime) {
        self.prune(now);
        if let Some(window) = self.by_ip.get_mut(&ip) {
            window.count = window.count.saturating_add(1);
            return;
        }
        while self.by_ip.len() >= PAIR_FAIL_CAP {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.by_ip.remove(&oldest);
        }
        self.by_ip.insert(
            ip,
            FailWindow {
                started: now,
                count: 1,
            },
        );
        self.order.push_back(ip);
    }

    pub(crate) fn reserve(&mut self, ip: IpAddr, now: SystemTime) -> bool {
        self.prune(now);
        let count = self.by_ip.get(&ip).map_or(0, |window| window.count);
        let in_flight = self.in_flight.get(&ip).copied().unwrap_or_default();
        if count.saturating_add(in_flight) >= PAIR_FAIL_LIMIT {
            return false;
        }
        self.in_flight.insert(ip, in_flight + 1);
        true
    }

    pub(crate) fn release(&mut self, ip: IpAddr) {
        if let Some(count) = self.in_flight.get_mut(&ip) {
            *count -= 1;
            if *count == 0 {
                self.in_flight.remove(&ip);
            }
        }
    }

    pub(super) fn prune(&mut self, now: SystemTime) {
        self.by_ip.retain(|_, window| match now.duration_since(window.started) {
            Ok(age) => age < PAIR_FAIL_WINDOW,
            Err(_) => true,
        });
        self.order.retain(|ip| self.by_ip.contains_key(ip));
    }
}
