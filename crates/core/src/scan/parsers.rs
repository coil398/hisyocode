use std::path::Path;

pub fn parse_jsonl(path: &Path, runtime: &str, modified: u128, now: u128) -> Option<super::Agent> {
    super::parse_jsonl(path, runtime, modified, now, true)
}

pub fn scan_opencode_db(path: &Path, now: u128) -> Result<Vec<super::Agent>, rusqlite::Error> {
    super::scan_opencode_db(path, now, false)
}

pub fn opencode_detail(agent: &mut super::Agent) {
    super::opencode_detail(agent)
}

pub fn scan_devin_db(path: &Path, now: u128) -> Result<Vec<super::Agent>, rusqlite::Error> {
    super::scan_devin_db(path, now)
}

pub fn devin_detail(agent: &mut super::Agent) {
    super::devin_detail(agent)
}

pub fn parse_sai_run(path: &Path, modified: u128, now: u128) -> Option<super::Agent> {
    super::parse_sai_run(path, modified, now)
}

pub fn scan_cursor_store(
    path: &Path,
    runtime: &str,
    modified: u128,
    now: u128,
) -> Option<super::Agent> {
    super::scan_cursor_store(path, runtime, modified, now)
}
