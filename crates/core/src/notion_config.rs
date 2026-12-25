//! `widgets.json` のうち Notion の接続に使う値。ほかの値は読んだまま書き戻す。

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NotionConfig {
    #[serde(default)]
    pub(crate) notion: String,
    #[serde(default)]
    pub(crate) notion_refresh: String,
    #[serde(flatten)]
    other: serde_json::Map<String, serde_json::Value>,
}

pub(crate) fn load(home: &Path) -> NotionConfig {
    let raw = fs::read_to_string(home.join(".hisyocode/widgets.json")).unwrap_or_default();
    serde_json::from_str(&raw).unwrap_or_default()
}

pub(crate) fn save(home: &Path, config: &NotionConfig) -> Result<(), String> {
    let dir = home.join(".hisyocode");
    fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    let body = serde_json::to_string_pretty(config).map_err(|error| error.to_string())?;
    fs::write(dir.join("widgets.json"), body).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saving_notion_keeps_the_other_services() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join(".hisyocode/widgets.json");
        save(home.path(), &load(home.path())).unwrap();
        let before = serde_json::json!({
            "order": ["mail", "slack"], "notion": "old", "notionRefresh": "old-refresh",
            "slack": "slack-token", "slackExp": 12, "googleRefresh": "google-refresh",
            "tickers": [{"symbol": "^N225", "name": "日経", "chart": false}], "wxLat": 35.5,
        });
        fs::write(&path, before.to_string()).unwrap();

        let mut config = load(home.path());
        assert_eq!(config.notion, "old");
        config.notion = "new".into();
        config.notion_refresh.clear();
        save(home.path(), &config).unwrap();

        let mut expected = before;
        expected["notion"] = "new".into();
        expected["notionRefresh"] = "".into();
        let after: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(after, expected);
    }
}
