use crate::agent::{location::Location, LocatedLimit, ProviderId, UsageState};
use crate::session::Timestamp;

#[derive(Debug, PartialEq, Eq)]
pub struct Selection {
    pub index: usize,
    pub all_limited: bool,
    pub resets_at_ms: Option<Timestamp>,
}

pub fn choose(
    allowed: &[String],
    limits: &[LocatedLimit],
    location: &Location,
    provider: &ProviderId,
    model: Option<&str>,
    now: Timestamp,
) -> Option<Selection> {
    let model = model.map(str::to_lowercase);
    allowed
        .iter()
        .enumerate()
        .map(|(index, name)| {
            let (used, reset) = usage(limits, location, provider, name, model.as_deref(), now);
            (index, used, reset)
        })
        .min_by(
            |&(_, left_used, left_reset), &(_, right_used, right_reset)| {
                let left_limited = left_used >= 100.0;
                let right_limited = right_used >= 100.0;
                left_limited.cmp(&right_limited).then_with(|| {
                    if left_limited && right_limited {
                        left_reset
                            .unwrap_or(Timestamp::MAX)
                            .cmp(&right_reset.unwrap_or(Timestamp::MAX))
                    } else {
                        left_used.total_cmp(&right_used)
                    }
                })
            },
        )
        .map(|(index, used, resets_at_ms)| Selection {
            index,
            all_limited: used >= 100.0,
            resets_at_ms,
        })
}

fn usage(
    limits: &[LocatedLimit],
    location: &Location,
    provider: &ProviderId,
    name: &str,
    model: Option<&str>,
    now: Timestamp,
) -> (f32, Option<Timestamp>) {
    let snapshot = limits
        .iter()
        .filter_map(|limit| {
            let same_location = match (&limit.location, location) {
                (Location::Wsl { distro: saved }, Location::Wsl { distro }) => {
                    saved.eq_ignore_ascii_case(distro)
                }
                (saved, location) => saved == location,
            };
            if !same_location
                || &limit.provider != provider
                || limit.account.as_deref().unwrap_or("") != name
            {
                return None;
            }
            match &limit.state {
                UsageState::Known { snapshot, at_ms } => Some((snapshot, at_ms)),
                UsageState::Unknown => None,
            }
        })
        .max_by_key(|&(_, at_ms)| at_ms);
    let Some((snapshot, _)) = snapshot else {
        return (0.0, None);
    };

    let mut used: f32 = 0.0;
    let mut reset = Some(now);
    for window in &snapshot.windows {
        if window.label == "7d-overage" || window.resets_at_ms.is_some_and(|at| at <= now) {
            continue;
        }
        if let Some(name) = window.label.strip_suffix("週間") {
            if !model.is_some_and(|model| model.contains(&name.trim().to_lowercase())) {
                continue;
            }
        }
        used = used.max(window.used_percent);
        if window.used_percent >= 100.0 {
            reset = reset
                .zip(window.resets_at_ms)
                .map(|(latest, at)| latest.max(at));
        }
    }
    (used, reset.filter(|_| used >= 100.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{RateLimitSnapshot, RateWindow};

    #[test]
    fn ranks_allowed_accounts_by_active_usage_and_reset_time() {
        let provider = ProviderId("claude".into());
        let allowed = [String::new(), "work".into()];
        let limit =
            |account: Option<&str>, windows: &[(&str, f32, Option<Timestamp>)]| LocatedLimit {
                provider: provider.clone(),
                location: Location::Native,
                account: account.map(str::to_owned),
                state: UsageState::Known {
                    snapshot: RateLimitSnapshot {
                        plan: None,
                        windows: windows
                            .iter()
                            .map(|&(label, used_percent, resets_at_ms)| RateWindow {
                                label: label.into(),
                                used_percent,
                                resets_at_ms,
                                window_minutes: None,
                            })
                            .collect(),
                    },
                    at_ms: 1,
                },
            };
        let general = |account, used, reset| limit(account, &[("5h", used, Some(reset))]);
        let default = || general(None, 40.0, 30);
        let model_limits = || {
            vec![
                limit(
                    None,
                    &[
                        ("7d", 10.0, Some(30)),
                        ("Fable 週間", 100.0, Some(20)),
                        ("7d-overage", 100.0, Some(30)),
                    ],
                ),
                general(Some("work"), 30.0, 30),
            ]
        };
        for (case, limits, model, index, all_limited, resets_at_ms) in [
            (
                "lowest usage",
                vec![default(), general(Some("work"), 20.0, 30)],
                None,
                1,
                false,
                None,
            ),
            (
                "expired usage",
                vec![default(), general(Some("work"), 100.0, 10)],
                None,
                1,
                false,
                None,
            ),
            ("missing observation", vec![default()], None, 1, false, None),
            (
                "tie follows allowed order",
                vec![default(), general(Some("work"), 40.0, 30)],
                None,
                0,
                false,
                None,
            ),
            (
                "earliest available account",
                vec![
                    limit(None, &[("5h", 100.0, Some(20)), ("7d", 100.0, Some(40))]),
                    general(Some("work"), 105.0, 30),
                ],
                None,
                1,
                true,
                Some(30),
            ),
            (
                "missing reset sorts after known reset",
                vec![
                    limit(None, &[("5h", 100.0, None)]),
                    general(Some("work"), 100.0, 30),
                ],
                None,
                1,
                true,
                Some(30),
            ),
            (
                "matching model",
                model_limits(),
                Some("claude-FABLE-5"),
                1,
                false,
                None,
            ),
            (
                "different model",
                model_limits(),
                Some("claude-opus"),
                0,
                false,
                None,
            ),
            ("unspecified model", model_limits(), None, 0, false, None),
        ] {
            assert_eq!(
                choose(&allowed, &limits, &Location::Native, &provider, model, 10),
                Some(Selection {
                    index,
                    all_limited,
                    resets_at_ms
                }),
                "{case}",
            );
        }
    }
}
