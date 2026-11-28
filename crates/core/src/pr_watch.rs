use crate::pr_open::{CheckState, PrStatus};
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct PrWatch {
    pub cwd: PathBuf,
    pub number: u64,
    last: Option<(usize, usize, Option<String>)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WatchEvent {
    ChecksDone { passed: usize, failed: Vec<String> },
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
        let failed: Vec<_> = status
            .checks
            .iter()
            .filter(|c| c.state == CheckState::Failed)
            .map(|c| c.name.clone())
            .collect();
        let failed_count = failed.len();
        let event = match self.last.take() {
            None if pending == 0 => Some(WatchEvent::ChecksDone { passed, failed }),
            None => None,
            Some((old_pending, _, _)) if pending == 0 && old_pending > 0 => {
                Some(WatchEvent::ChecksDone { passed, failed })
            }
            Some((_, _, old_review)) if old_review != status.review_decision => Some(
                WatchEvent::ReviewChanged(status.review_decision.clone().unwrap_or_default()),
            ),
            Some(_) => None,
        };
        self.last = Some((pending, failed_count, status.review_decision.clone()));
        event
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pr_open::{Check, CheckState};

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
                failed: vec![]
            })
        );
        assert_eq!(
            watch.step(&status(0, Some("APPROVED"))),
            Some(WatchEvent::ReviewChanged("APPROVED".into()))
        );
        assert_eq!(watch.step(&status(0, Some("APPROVED"))), None);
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
