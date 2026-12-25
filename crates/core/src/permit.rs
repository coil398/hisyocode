use serde::{Deserialize, Serialize};

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DecideReq {
    pub runtime: String,
    pub session_id: String,
    pub cwd: String,
    pub action: String,
    #[serde(default)]
    pub call_id: String,
}

pub fn decide(req: DecideReq) -> Result<String, String> {
    if req.call_id.trim().is_empty() {
        return Err("承認の対象が特定できません".into());
    }
    Err("外の端末には承認を送れません".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decide_reports_that_an_external_approval_cannot_be_delivered() {
        let err = decide(DecideReq {
            runtime: "claude".into(),
            session_id: "external".into(),
            cwd: String::new(),
            action: "allow".into(),
            call_id: "call-1".into(),
        })
        .unwrap_err();
        assert_eq!(err, "外の端末には承認を送れません");
    }

    #[test]
    fn decide_refuses_empty_call_id() {
        let err = decide(DecideReq {
            runtime: "claude".into(),
            session_id: "s".into(),
            cwd: "/tmp/example".into(),
            action: "allow".into(),
            call_id: String::new(),
        })
        .unwrap_err();
        assert_eq!(err, "承認の対象が特定できません");
    }
}
