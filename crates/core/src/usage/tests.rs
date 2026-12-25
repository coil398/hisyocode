use super::*;

#[test]
fn formats_usage_tokens_at_three_significant_digits() {
    for (value, expected) in [
        (0, "0"),
        (999, "999"),
        (1_234, "1.23k"),
        (23_141, "23.1k"),
        (147_633, "148k"),
        (999_499, "999k"),
        (999_500, "1M"),
        (7_595_788, "7.6M"),
        (u64::MAX, "18.4E"),
    ] {
        assert_eq!(format_usage_tokens(value), expected);
    }
}

#[test]
fn formats_tokens_and_context_like_t3() {
    assert_eq!(format_tokens(999), "999");
    assert_eq!(format_tokens(1_000), "1.0k");
    assert_eq!(format_tokens(34_923), "34.9k");
    assert_eq!(format_tokens(999_949), "999.9k");
    assert_eq!(format_tokens(999_950), "1.0M");
    assert_eq!(format_tokens(7_703_719), "7.7M");
    assert_eq!(format_exact_tokens(0), "0");
    assert_eq!(format_exact_tokens(7_703_719), "7,703,719");
    assert_eq!(format_context_tokens(Some(9_500)), "9.5k");
    assert_eq!(format_context_tokens(Some(999_500)), "1M");
}

#[test]
fn formats_usage_usd_with_cents_and_subcent_amounts() {
    assert_eq!(format_usage_usd(0.), "$0.00");
    assert_eq!(format_usage_usd(0.0001), "<$0.01");
    assert_eq!(format_usage_usd(0.0099), "<$0.01");
    assert_eq!(format_usage_usd(0.01), "$0.01");
    assert_eq!(format_usage_usd(2.7205506), "$2.72");
    assert_eq!(format_usage_usd(1.236), "$1.24");
}

#[test]
fn formats_percent_and_caps_context() {
    assert_eq!(format_percent(0.0001, 1), "<0.1%");
    assert_eq!(used_percentage(110, Some(100)), Some(100.0));
    assert_eq!(used_percentage(1, Some(0)), None);
}

#[test]
fn maps_context_and_limits() {
    assert_eq!(context_window_max("claude-sonnet-4-6"), Some(200_000));
    assert_eq!(context_window_max("claude-sonnet-4-6[1m]"), Some(1_000_000));
    assert_eq!(context_window_max("claude-haiku-4-5"), Some(200_000));
    assert_eq!(context_window_max("gpt-6.1-codex"), None);
    assert_eq!(kind_for_duration(Some(300)), "session");
    assert_eq!(kind_for_duration(Some(10_080)), "weekly");
    assert_eq!(kind_for_duration(Some(43_200)), "monthly");
    let window = RateWindow { label: "5h".into(), used_percent: 40.4, window_minutes: Some(300), resets_at_ms: None };
    assert_eq!(window_summary(&window, 0), "5 時間 40.4% 使用");
    let weekly = RateWindow { label: "Weekly".into(), used_percent: 6.0, window_minutes: Some(10_080), resets_at_ms: Some(5 * 86_400_000 + 14 * 3_600_000) };
    assert_eq!(window_summary(&weekly, 0), "週間 6.0% 使用（リセット あと 5 日 14 時間）");
    assert_eq!(plan_label("promax"), Some("Pro Max"));
    assert_eq!(plan_label("self_serve_unknown"), None);
    assert_eq!(crate::session::remaining_time(90_000, 0), "あと 2 分");
    assert_eq!(crate::session::remaining_time(3_600_000, 0), "あと 1 時間");
    assert_eq!(crate::session::remaining_time(30_000, 0), "あと 1 分未満");
    let mut weekly = weekly;
    weekly.resets_at_ms = Some(5 * 86_400_000);
    weekly.used_percent = 60.;
    // 2 日経過で 60%: あと 1.33 日で 100%、リセットまで 3 日。
    assert!(matches!(forecast(&weekly, 0), Some(Forecast::Exhausts(ms)) if ms.abs_diff(115_200_000) < 1000));
    weekly.used_percent = 10.;
    assert_eq!(forecast(&weekly, 0), Some(Forecast::Enough));
    assert_eq!(forecast(&weekly, 6 * 86_400_000), None);
}

#[test]
fn claude_compaction_threshold_reserves_tokens_and_only_draws_inside_the_window() {
    use serde_json::json;

    for (model, window, threshold, tick) in [
        ("claude-sonnet-4-6", None, None, None),
        ("claude-sonnet-4-6", Some(150_000), Some(117_000), Some(0.585)),
        ("claude-sonnet-4-6", Some(200_000), None, None),
        ("claude-sonnet-4-6", Some(650_000), None, None),
        ("uncatalogued-model", Some(650_000), Some(617_000), None),
    ] {
        let max = context_window_max(model);
        let settings = [json!({"autoCompactWindow": window})];
        let resolved = resolve_claude_auto_compact_window(&settings, |_| None, model).and_then(|window| claude_threshold(window, max));
        assert_eq!(resolved, threshold, "{model} {window:?}");
        assert_eq!(auto_compact_tick(resolved, max), tick, "{model} {window:?}");
    }
    for threshold in [None, Some(0), Some(200_000), Some(250_000)] {
        assert_eq!(auto_compact_tick(threshold, Some(200_000)), None);
    }
    assert_eq!(auto_compact_tick(Some(117_000), Some(0)), None);
}

#[test]
fn claude_compaction_reads_model_settings_and_environment_in_precedence_order() {
    use serde_json::json;

    let user = json!({"autoCompactWindow": 500_000});
    let cases = [
        (vec![user.clone()], None, Some(467_000)),
        (vec![json!({"autoCompactWindow": 400_000}), user.clone()], None, Some(367_000)),
        (vec![json!({"modelSettings":{"claude-opus-5-5":{"autoCompactWindow":450_000}}}), user.clone()], None, Some(417_000)),
        (vec![json!({"modelSettings":{"claude-opus-5-5":{"autoCompactWindow":"auto"}}}), user.clone()], None, None),
        (vec![json!({"autoCompactWindow":"auto"}), user.clone()], None, Some(467_000)),
        (vec![json!({"autoCompactWindow":50_000}), user.clone()], None, Some(467_000)),
        (vec![json!({"autoCompactWindow":"invalid"})], None, None),
        (vec![json!({"autoCompactWindow":500_000,"modelSettings":null})], None, Some(467_000)),
        (vec![json!({"autoCompactWindow":400_000,"autoCompactEnabled":false})], None, None),
        (vec![user.clone()], Some(("DISABLE_AUTO_COMPACT", "1")), None),
        (vec![user.clone()], Some(("DISABLE_COMPACT", " Yes ")), None),
        (vec![user.clone()], Some(("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "300000")), Some(267_000)),
        (vec![json!({"env":{"CLAUDE_CODE_AUTO_COMPACT_WINDOW":"300000"}}), user], Some(("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "400000")), Some(267_000)),
    ];
    for (settings, environment, expected) in cases {
        let get_env = |name: &str| environment.filter(|(key, _)| *key == name).map(|(_, value)| value.to_owned());
        let threshold = resolve_claude_auto_compact_window(
            &settings, get_env, "claude-opus-5-5[1m]",
        ).and_then(|window| claude_threshold(window, Some(1_000_000)));
        assert_eq!(threshold, expected, "{settings:?} {environment:?}");
    }
}

#[test]
fn claude_compaction_env_accepts_comments_and_trailing_commas() {
    let local = parse_claude_compact_settings(br#"{
            // startup env
            "env": {
                "URL": "https://example.test/\"/*kept*/",
                "CLAUDE_CODE_AUTO_COMPACT_WINDOW": /* next window */ "350000",
            },
            "autoCompactEnabled": false,
        }"#);
    assert_eq!(local["env"]["URL"], "https://example.test/\"/*kept*/");
    assert!(local.get("autoCompactEnabled").is_none());
    let user = serde_json::json!({"env": {"CLAUDE_CODE_AUTO_COMPACT_WINDOW":"450000"}});
    assert_eq!(
        resolve_claude_auto_compact_window(&[local, user], |_| Some("500000".into()), "model"),
        Some(350_000),
    );
    assert_eq!(parse_claude_compact_settings(b"{/* unclosed"), Value::Null);
}

#[test]
fn custom_prices_override_public_rates_and_ignore_speed_and_context_tiers() {
    let prefs: ModelPrefs = serde_json::from_value(serde_json::json!({"prices": {
        "example-model": {"input":"2", "output":"8", "cacheRead":"0.5", "cacheWrite":"3"}
    }})).unwrap();
    let table: Rates = serde_json::from_value(serde_json::json!({"example-model": {
        "input_cost_per_token": 1e-6,
        "output_cost_per_token": 5e-6,
        "input_cost_per_token_above_100k_tokens": 2e-6,
        "input_cost_per_token_ultrafast": 4e-6,
        "provider_specific_entry": {"fast": 2.0}
    }})).unwrap();
    let usage = TokenUsage {
        input: 1_000_000, cached_input: 1_000_000, cache_write: 1_000_000,
        output: 1_000_000, reasoning: 500_000,
    };
    for tier in [None, Some("fast"), Some("priority"), Some("ultrafast")] {
        assert_eq!(price_usage(Some(&table), "example-model", &usage, tier, &prefs, None), Some(13.5));
        assert_eq!(price_usage(Some(&table), "example-model", &usage, tier, &prefs, Some(42.0)), Some(13.5));
    }
    let defaults = ModelPrefs::default();
    assert_eq!(price_usage(Some(&table), "example-model", &usage, None, &defaults, Some(42.0)), Some(42.0));
    assert_eq!(price_usage(None, "unknown-model", &usage, None, &defaults, Some(0.0)), Some(0.0));
}

#[test]
fn custom_prices_work_offline_and_default_cache_rates_to_input() {
    let prefs: ModelPrefs = serde_json::from_value(serde_json::json!({"prices": {
        "example-model": {"input":"2", "output":"8"}
    }})).unwrap();
    let usage = TokenUsage {
        input: 1_000_000, cached_input: 1_000_000, cache_write: 1_000_000,
        output: 1_000_000, reasoning: 500_000,
    };
    assert_eq!(price_usage(None, "example-model", &usage, None, &prefs, None), Some(14.0));
}

#[test]
fn custom_prices_preserve_zero_and_match_exact_trimmed_model_ids() {
    let prefs: ModelPrefs = serde_json::from_value(serde_json::json!({"prices": {
        "vendor/example-model[1m]": {"input":"0", "output":"0"}
    }})).unwrap();
    let usage = TokenUsage { input: 1, cached_input: 2, cache_write: 3, output: 4, reasoning: 0 };
    assert_eq!(price_usage(None, " vendor/example-model[1m] ", &usage, None, &prefs, None), Some(0.0));
    for model in ["example-model[1m]", "vendor/example-model", "vendor/Example-model[1m]", "other/example-model[1m]"] {
        assert_eq!(price_usage(None, model, &usage, None, &prefs, None), None, "{model}");
    }
}

#[test]
fn prices_litellm_rates_and_leaves_unknown_models_unpriced() {
    let table: Rates = serde_json::from_value(serde_json::json!({
        "anthropic/claude-sonnet": {
            "input_cost_per_token": 0.000003,
            "output_cost_per_token": 0.000015,
            "cache_read_input_token_cost": 0.0000003,
            "cache_creation_input_token_cost": 0.00000375
        }
    })).unwrap();
    let usage = crate::session::TokenUsage { input: 100, cached_input: 50, cache_write: 10, output: 20, reasoning: 5 };
    assert!((price_litellm(&table, "claude-sonnet", &usage).unwrap() - 0.0006525).abs() < 1e-9);
    assert_eq!(price_litellm(&table, "unknown-model", &usage), None);
}

#[test]
fn prices_prompt_with_litellm_context_tier() {
    let table: Rates = serde_json::from_value(serde_json::json!({
        "openai/gpt-example": {
            "input_cost_per_token": 0.000001,
            "output_cost_per_token": 0.000002,
            "input_cost_per_token_above_100k_tokens": 0.000003,
            "output_cost_per_token_above_100k_tokens": 0.000006
        }
    })).unwrap();
    let usage = crate::session::TokenUsage { input: 100_001, cached_input: 0, cache_write: 0, output: 0, reasoning: 0 };
    assert!((price_litellm(&table, "gpt-example", &usage).unwrap() - 0.300003).abs() < 1e-9);
}

#[test]
fn prices_priority_and_ultrafast_rates() {
    let table: Rates = serde_json::from_value(serde_json::json!({"anthropic/claude-fast": {
        "input_cost_per_token": 1e-6,
        "output_cost_per_token": 2e-6,
        "provider_specific_entry": {"fast": 2.0},
        "input_cost_per_token_ultrafast": 4e-6,
        "output_cost_per_token_ultrafast": 8e-6
    }})).unwrap();
    let usage = crate::session::TokenUsage { input: 10, cached_input: 0, cache_write: 0, output: 10, reasoning: 0 };
    assert!((price_litellm_tier(&table, "claude-fast", &usage, Some("priority")).unwrap() - 0.00006).abs() < 1e-12);
    assert!((price_litellm_tier(&table, "claude-fast", &usage, Some("ultrafast")).unwrap() - 0.00012).abs() < 1e-12);
    assert!((price_litellm_tier(&table, "claude-fast", &usage, Some("standard")).unwrap() - 0.00003).abs() < 1e-12);
    let standard_only: Rates = serde_json::from_value(serde_json::json!({"claude-fast": {
        "input_cost_per_token": 1e-6, "output_cost_per_token": 2e-6,
    }})).unwrap();
    assert_eq!(price_litellm_tier(&standard_only, "claude-fast", &usage, Some("fast")), None);
}

#[test]
fn prices_priority_when_base_cache_read_field_is_absent() {
    let table: Rates = serde_json::from_value(serde_json::json!({"anthropic/claude-priority": {
        "input_cost_per_token": 1e-6,
        "output_cost_per_token": 2e-6,
        "input_cost_per_token_priority": 3e-6,
        "output_cost_per_token_priority": 4e-6,
        "cache_read_input_token_cost_priority": 0.5e-6
    }})).unwrap();
    let usage = TokenUsage { input: 10, cached_input: 10, cache_write: 0, output: 10, reasoning: 0 };
    assert!((price_litellm_tier(&table, "claude-priority", &usage, Some("priority")).unwrap() - 75e-6).abs() < 1e-12);
}
