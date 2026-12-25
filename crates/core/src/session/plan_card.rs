//! 計画カード用の短い表示。

use crate::session::{PlanStep, PlanStepStatus};

pub fn format(steps: &[PlanStep]) -> String {
    let mut pending = 0u32;
    let mut running = 0u32;
    let mut done = 0u32;
    let mut lines = vec!["計画".to_string()];
    for step in steps {
        let mark = match step.status {
            PlanStepStatus::Pending => {
                pending += 1;
                "未着手"
            }
            PlanStepStatus::InProgress => {
                running += 1;
                "進行中"
            }
            PlanStepStatus::Completed => {
                done += 1;
                "完了"
            }
        };
        lines.push(format!("- [{mark}] {}", step.text));
    }
    lines.push(format!("未着手 {pending} / 進行中 {running} / 完了 {done}"));
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_steps() {
        let steps = [
            PlanStep {
                text: "調査".into(),
                status: PlanStepStatus::Completed,
            },
            PlanStep {
                text: "実装".into(),
                status: PlanStepStatus::InProgress,
            },
            PlanStep {
                text: "確認".into(),
                status: PlanStepStatus::Pending,
            },
        ];
        let text = format(&steps);
        assert!(text.contains("計画"));
        assert!(text.contains("[進行中] 実装"));
        assert!(text.contains("未着手 1 / 進行中 1 / 完了 1"));
    }
}
