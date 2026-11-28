use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddonSlot {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub entry: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Addon {
    pub id: String,
    pub name: String,
    pub version: String,
    pub enabled: bool,
    pub dir: String,
    pub pages: Vec<AddonSlot>,
    pub widgets: Vec<AddonSlot>,
}

#[derive(Deserialize)]
struct Manifest {
    id: String,
    name: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    contributes: Contributes,
}

#[derive(Default, Deserialize)]
struct Contributes {
    #[serde(default)]
    pages: Vec<AddonSlot>,
    #[serde(default)]
    widgets: Vec<AddonSlot>,
}

pub fn list() -> Vec<Addon> {
    let off = off_ids();
    let mut out = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for root in roots() {
        let Ok(rd) = fs::read_dir(&root) else {
            continue;
        };
        let mut dirs: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
        dirs.sort();
        for dir in dirs {
            if !dir.is_dir() {
                continue;
            }
            let Some(a) = read_dir(&dir) else {
                continue;
            };
            if !seen.insert(a.id.clone()) {
                continue;
            }
            let mut a = a;
            a.enabled = !off.iter().any(|x| x == &a.id);
            out.push(a);
        }
    }
    out
}

pub fn set_enabled(id: &str, on: bool) -> Result<Vec<Addon>, String> {
    let home = crate::sys::home_dir();
    let mut cfg = crate::plugins::load_config(&home);
    cfg.addon_off.retain(|x| x != id);
    if !on {
        cfg.addon_off.push(id.to_string());
    }
    crate::plugins::save_config(&home, &cfg)?;
    Ok(list())
}

pub fn asset(id: &str, rel: &str) -> Result<String, String> {
    let addon = list()
        .into_iter()
        .find(|a| a.id == id)
        .ok_or_else(|| "プラグインがない".to_string())?;
    let rel = safe_rel(rel)?;
    let path = Path::new(&addon.dir).join(rel);
    fs::read_to_string(&path).map_err(|_| "ファイルがない".to_string())
}

pub fn rpc(method: &str, args: Value) -> Result<Value, String> {
    match method {
        "notion.token" => Ok(json!(crate::widgets::notion_token())),
        "notion.request" => notion_request(&args),
        "auth.notion" => {
            crate::widgets::notion_login()?;
            Ok(json!(crate::widgets::notion_token()))
        }
        "slack.token" => Ok(json!(crate::widgets::slack_token())),
        "slack.request" => slack_request(&args),
        "auth.slack" => {
            crate::widgets::slack_login()?;
            Ok(json!(crate::widgets::slack_token()))
        }
        "storage.get" => {
            let ns = args.get("ns").and_then(|x| x.as_str()).unwrap_or("");
            let key = args.get("key").and_then(|x| x.as_str()).unwrap_or("");
            Ok(storage_get(ns, key))
        }
        "storage.set" => {
            let ns = args.get("ns").and_then(|x| x.as_str()).unwrap_or("");
            let key = args.get("key").and_then(|x| x.as_str()).unwrap_or("");
            storage_set(ns, key, args.get("value").cloned().unwrap_or(Value::Null))?;
            Ok(json!(true))
        }
        "agents.list" => {
            let agents: Vec<Value> = crate::scan::last_list()
                .into_iter()
                .take(40)
                .map(|s| {
                    json!({
                        "id": s.id,
                        "name": s.name,
                        "status": s.status,
                        "runtime": s.runtime,
                        "task": s.task,
                    })
                })
                .collect();
            Ok(json!(agents))
        }
        "notify" => {
            let title = args.get("title").and_then(|x| x.as_str()).unwrap_or("HISYOCODE");
            let body = args.get("body").and_then(|x| x.as_str()).unwrap_or("");
            crate::extra::audit("addon", &format!("{title} {body}"));
            Ok(json!(true))
        }
        _ => Err(format!("rpc がない: {method}")),
    }
}

fn notion_request(args: &Value) -> Result<Value, String> {
    let token = crate::widgets::notion_token();
    if token.is_empty() {
        return Err("Notion にログインして".into());
    }
    let method = args
        .get("method")
        .and_then(|x| x.as_str())
        .unwrap_or("GET")
        .to_ascii_uppercase();
    if !matches!(method.as_str(), "GET" | "POST" | "PATCH" | "DELETE") {
        return Err("method".into());
    }
    let path = args.get("path").and_then(|x| x.as_str()).unwrap_or("");
    if !path.starts_with("/v1/") || path.contains("..") || path.contains(' ') {
        return Err("path は /v1/ から".into());
    }
    let url = format!("https://api.notion.com{path}");
    let body = args.get("body").cloned().unwrap_or(json!({}));
    let mut cmd = crate::sys::cmd("curl");
    cmd.args([
        "-fsSL",
        "--max-time",
        "12",
        "-X",
        &method,
        &url,
        "-H",
        &format!("Authorization: Bearer {token}"),
        "-H",
        "Notion-Version: 2022-06-28",
        "-H",
        "Content-Type: application/json",
    ]);
    if method != "GET" && method != "DELETE" {
        cmd.args(["-d", &body.to_string()]);
    }
    let out = cmd.output().map_err(|e| e.to_string())?;
    let raw = String::from_utf8_lossy(&out.stdout).to_string();
    if raw.is_empty() {
        return Err(String::from_utf8_lossy(&out.stderr).into());
    }
    serde_json::from_str(&raw).map_err(|e| e.to_string())
}

fn slack_request(args: &Value) -> Result<Value, String> {
    let token = crate::widgets::slack_token();
    if token.is_empty() {
        return Err("Slack にログインして".into());
    }
    let api = args.get("method").and_then(|x| x.as_str()).unwrap_or("");
    if api.is_empty()
        || api.contains('/')
        || api.contains(' ')
        || api.contains('?')
        || !api.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_')
    {
        return Err("method".into());
    }
    let query = args.get("query").and_then(|x| x.as_str()).unwrap_or("");
    let url = if query.is_empty() {
        format!("https://slack.com/api/{api}")
    } else {
        format!("https://slack.com/api/{api}?{query}")
    };
    let mut cmd = crate::sys::cmd("curl");
    cmd.args([
        "-fsSL",
        "--max-time",
        "12",
        &url,
        "-H",
        &format!("Authorization: Bearer {token}"),
    ]);
    if let Some(body) = args.get("body") {
        cmd.args(["-H", "Content-Type: application/json", "-d", &body.to_string()]);
    }
    let out = cmd.output().map_err(|e| e.to_string())?;
    let raw = String::from_utf8_lossy(&out.stdout).to_string();
    if raw.is_empty() {
        return Err(String::from_utf8_lossy(&out.stderr).into());
    }
    serde_json::from_str(&raw).map_err(|e| e.to_string())
}

fn roots() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(r) = crate::update::repo_dir() {
        out.push(r.join("hisyocode-plugins"));
    }
    { let home = crate::sys::home_dir();
        out.push(PathBuf::from(home).join(".hisyocode/plugins"));
    }
    out
}

fn read_dir(dir: &Path) -> Option<Addon> {
    let raw = fs::read_to_string(dir.join("plugin.json")).ok()?;
    let m: Manifest = serde_json::from_str(&raw).ok()?;
    if m.id.is_empty() || m.id.chars().any(|c| !c.is_ascii_alphanumeric() && c != '-' && c != '_') {
        return None;
    }
    let pages = m
        .contributes
        .pages
        .into_iter()
        .filter(|s| !s.id.is_empty())
        .map(|mut s| {
            if s.entry.is_empty() {
                s.entry = "index.html".into();
            }
            if s.title.is_empty() {
                s.title = s.id.clone();
            }
            s
        })
        .collect();
    let widgets = m
        .contributes
        .widgets
        .into_iter()
        .filter(|s| !s.id.is_empty())
        .map(|mut s| {
            if s.entry.is_empty() {
                s.entry = "index.html".into();
            }
            if s.title.is_empty() {
                s.title = s.id.clone();
            }
            s
        })
        .collect();
    Some(Addon {
        id: m.id,
        name: if m.name.is_empty() {
            dir.file_name().unwrap_or_default().to_string_lossy().into()
        } else {
            m.name
        },
        version: if m.version.is_empty() {
            "0".into()
        } else {
            m.version
        },
        enabled: true,
        dir: dir.to_string_lossy().into(),
        pages,
        widgets,
    })
}

fn off_ids() -> Vec<String> {
    let home = crate::sys::home_dir();
    crate::plugins::load_config(&home).addon_off
}

fn safe_rel(rel: &str) -> Result<String, String> {
    let rel = rel.trim();
    if rel.is_empty() || rel.contains("..") || rel.starts_with('/') || Path::new(rel).is_absolute() {
        return Err("path".into());
    }
    Ok(rel.to_string())
}

fn storage_path(ns: &str) -> Result<PathBuf, String> {
    if ns.is_empty() || ns.chars().any(|c| !c.is_ascii_alphanumeric() && c != '-' && c != '_') {
        return Err("ns".into());
    }
    let home = crate::sys::home_dir();
    let dir = home.join(".hisyocode/addon-data");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir.join(format!("{ns}.json")))
}

fn storage_get(ns: &str, key: &str) -> Value {
    let Ok(path) = storage_path(ns) else {
        return Value::Null;
    };
    let raw = fs::read_to_string(path).unwrap_or_default();
    let v: Value = serde_json::from_str(&raw).unwrap_or(json!({}));
    if key.is_empty() {
        return v;
    }
    v.get(key).cloned().unwrap_or(Value::Null)
}

fn storage_set(ns: &str, key: &str, value: Value) -> Result<(), String> {
    if key.is_empty() {
        return Err("key".into());
    }
    let path = storage_path(ns)?;
    let raw = fs::read_to_string(&path).unwrap_or_default();
    let mut v: Value = serde_json::from_str(&raw).unwrap_or(json!({}));
    if !v.is_object() {
        v = json!({});
    }
    v.as_object_mut()
        .ok_or_else(|| "storage".to_string())?
        .insert(key.to_string(), value);
    fs::write(path, serde_json::to_string_pretty(&v).map_err(|e| e.to_string())?).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::safe_rel;

    #[test]
    fn rel_ok() {
        assert!(safe_rel("index.html").is_ok());
        assert!(safe_rel("../x").is_err());
        assert!(safe_rel("/etc/passwd").is_err());
    }
}
