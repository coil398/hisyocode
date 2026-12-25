use crate::git::pr_open::{Check, CheckState, PrStatus};
use std::{collections::BTreeSet, path::PathBuf};

type FailedCheck = (String, Option<String>, Option<u64>);

#[derive(Clone, Debug)]
struct Observation {
    pending: usize,
    failed: BTreeSet<FailedCheck>,
    head: String,
    review: Option<String>,
}

#[derive(Clone, Debug)]
pub struct PrWatch {
    pub cwd: PathBuf,
    pub number: u64,
    last: Option<Observation>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WatchEvent {
    ChecksDone { passed: usize, failed: Vec<String>, new_failures: Vec<Check> },
    ReviewChanged(String),
}

impl PrWatch {
    pub fn new(cwd: PathBuf, number: u64) -> Self {
        Self {
            cwd,
            number,
            last: None,
        }
    }

    pub fn step(&mut self, status: &PrStatus) -> Option<WatchEvent> {
        let pending = status
            .checks
            .iter()
            .filter(|c| c.state == CheckState::Pending)
            .count();
        let passed = status
            .checks
            .iter()
            .filter(|c| c.state == CheckState::Passed)
            .count();
        let mut failures = BTreeSet::new();
        let mut failed = Vec::new();
        let mut new_failures = Vec::new();
        for check in status.checks.iter().filter(|check| check.state == CheckState::Failed) {
            let key = (check.name.clone(), check.url.clone(), check.run_id);
            if self.last.as_ref().is_none_or(|old| {
                old.head != status.head_sha || !old.failed.contains(&key)
            }) {
                new_failures.push(check.clone());
            }
            failures.insert(key);
            failed.push(check.name.clone());
        }
        let mut review = status.review_decision.clone();
        let completed = pending == 0 && self.last.as_ref().is_none_or(|old| old.pending > 0);
        let event = if completed || !new_failures.is_empty() {
            if let Some(old) = &self.last {
                review = old.review.clone();
            }
            Some(WatchEvent::ChecksDone { passed, failed, new_failures })
        } else if self.last.as_ref().is_some_and(|old| old.review != review) {
            Some(WatchEvent::ReviewChanged(review.clone().unwrap_or_default()))
        } else {
            None
        };
        self.last = Some(Observation {
            pending,
            failed: failures,
            head: status.head_sha.clone(),
            review,
        });
        event
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::pr_open::{Check, CheckState};

    fn status(pending: usize, review: Option<&str>) -> PrStatus {
        let mut checks = vec![Check {
            name: "ok".into(),
            state: CheckState::Passed,
            url: None,
            run_id: None,
        }];
        checks.extend((0..pending).map(|_| Check {
            name: "wait".into(),
            state: CheckState::Pending,
            url: None,
            run_id: None,
        }));
        PrStatus {
            number: 1,
            title: String::new(),
            url: String::new(),
            state: "OPEN".into(),
            head_sha: String::new(),
            head_ref: String::new(),
            base_ref: String::new(),
            review_decision: review.map(str::to_string),
            checks,
        }
    }

    #[test]
    fn reports_first_completion_and_review_changes_once() {
        let mut watch = PrWatch::new(PathBuf::from("."), 1);
        assert_eq!(watch.step(&status(1, None)), None);
        assert_eq!(
            watch.step(&status(0, None)),
            Some(WatchEvent::ChecksDone {
                passed: 1,
                failed: vec![],
                new_failures: vec![],
            })
        );
        assert_eq!(
            watch.step(&status(0, Some("APPROVED"))),
            Some(WatchEvent::ReviewChanged("APPROVED".into()))
        );
        assert_eq!(watch.step(&status(0, Some("APPROVED"))), None);
    }

    #[test]
    fn failed_checks_between_polls_dispatch_only_the_new_failures() {
        use crate::automation::{PrDelivery, Trigger, pr_events};

        let mut watch = PrWatch::new(PathBuf::from("."), 1);
        let mut polled = status(0, None);
        let failure = |job| Check {
            name: "build".into(),
            state: CheckState::Failed,
            url: Some(format!("https://github.com/owner/repo/actions/runs/15/job/{job}")),
            run_id: Some(15),
        };
        watch.step(&polled).unwrap();
        for job in [42, 43] {
            polled.checks[0] = failure(job);
            let changed = watch.step(&polled).expect("newly failed check");
            let events = pr_events(&polled, &changed, 1);
            assert_eq!(events.iter().map(|(event, _)| event.trigger).collect::<Vec<_>>(),
                vec![Trigger::PrCheckFailed, Trigger::CiFailed]);
            let PrDelivery::Checks(checks) = &events[1].1 else { panic!("expected CI checks") };
            assert_eq!(checks[0].1["url"], failure(job).url.unwrap());
            assert!(watch.step(&polled).is_none());
        }

        let pending = status(1, None).checks.pop().unwrap();
        polled.checks.push(pending);
        polled.checks.push(failure(44));
        let changed = watch.step(&polled).unwrap();
        let events = pr_events(&polled, &changed, 2);
        let PrDelivery::Checks(checks) = &events[1].1 else { panic!("expected CI checks") };
        assert_eq!(checks.len(), 1);
        polled.checks.remove(1);
        let completed = watch.step(&polled).unwrap();
        assert!(pr_events(&polled, &completed, 3).is_empty());
    }

    #[test]
    fn reports_checks_already_done_on_first_observation() {
        let mut watch = PrWatch::new(PathBuf::from("."), 1);
        assert!(matches!(
            watch.step(&status(0, None)),
            Some(WatchEvent::ChecksDone { .. })
        ));
    }
}
