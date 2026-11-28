//! 所有アダプタの probe 結果を間隔を置いて保持する。他ツールの認証は読まない。

use crate::agent::{Availability, ProviderId};
use crate::plugins::Config;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Health {
    pub id: ProviderId,
    pub availability: Availability,
    pub checked_at: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HealthCache {
    pub items: Vec<Health>,
}

impl HealthCache {
    /// `min_interval_ms` 以内の結果は使い、期限切れだけ `probe` し直す。
    pub fn observe(
        &mut self,
        id: ProviderId,
        now: u64,
        min_interval_ms: u64,
        probe: impl FnOnce() -> Availability,
    ) -> Health {
        if let Some(existing) = self.items.iter().find(|item| item.id == id) {
            if now.saturating_sub(existing.checked_at) < min_interval_ms {
                return existing.clone();
            }
        }
        let row = Health {
            id: id.clone(),
            availability: probe(),
            checked_at: now,
        };
        if let Some(existing) = self.items.iter_mut().find(|item| item.id == id) {
            *existing = row.clone();
        } else {
            self.items.push(row.clone());
        }
        row
    }
}

/// 設定に書かれたモデル名だけ。プロバイダへ問い合わせない。
pub fn manifest_from_config(config: &Config) -> Vec<(String, Vec<String>)> {
    let mut out = Vec::new();
    for (name, plugin) in &config.plugins {
        let mut models = Vec::new();
        if let Some(model) = plugin.model.as_ref() {
            let trimmed = model.trim();
            if !trimmed.is_empty() {
                models.push(trimmed.to_string());
            }
        }
        out.push((name.clone(), models));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::PluginSettings;
        use std::sync::atomic::{AtomicU32, Ordering};

    #[test]
    fn caches_probe_until_interval_passes() {
        let hits = AtomicU32::new(0);
        let mut cache = HealthCache::default();
        let id = ProviderId("fake".into());
        let first = cache.observe(id.clone(), 1000, 500, || {
            hits.fetch_add(1, Ordering::SeqCst);
            Availability::Ready {
                version: "1".into(),
            }
        });
        let second = cache.observe(id.clone(), 1400, 500, || {
            hits.fetch_add(1, Ordering::SeqCst);
            Availability::Missing
        });
        assert_eq!(first, second);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let third = cache.observe(id, 1500, 500, || {
            hits.fetch_add(1, Ordering::SeqCst);
            Availability::Missing
        });
        assert_eq!(third.availability, Availability::Missing);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn manifest_lists_configured_models_only() {
        let mut config = Config::default();
        config.plugins.insert(
            "codex".into(),
            PluginSettings {
                model: Some("gpt-test".into()),
                ..PluginSettings::default()
            },
        );
        config.plugins.insert(
            "claude".into(),
            PluginSettings {
                model: Some("  ".into()),
                ..PluginSettings::default()
            },
        );
        let got = manifest_from_config(&config);
        assert_eq!(got, vec![
            ("claude".into(), Vec::new()),
            ("codex".into(), vec!["gpt-test".into()]),
        ]);
    }
}
