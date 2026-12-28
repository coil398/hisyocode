use super::*;

#[test]
fn codex_uses_model_slug_not_catalog_id() {
    let data =
        serde_json::from_str(include_str!("../../../tests/fixtures/models/codex.json")).unwrap();
    let (models, cursor) = parse_codex_models(data).unwrap();
    assert_eq!(models.len(), 2);
    assert_eq!(models[0].id, "gpt-6.2-sol");
    assert_eq!(models[0].name, "GPT-6.2-Sol");
    assert!(models[0].is_default);
    assert!(!models[0].efforts.is_empty());
    assert_eq!(models[0].default_effort.as_deref(), Some("low"));
    assert_eq!(models[0].effort_or_default(Some("missing")), Some("low"));
    assert_eq!(cursor, None);
}

#[test]
fn claude_keeps_cli_routes_and_names_the_resolved_models() {
    let data: Value =
        serde_json::from_str(include_str!("../../../tests/fixtures/models/claude.json")).unwrap();
    let settings = json!({
        "effortLevel": "medium",
        "modelSettings": {"claude-fable-5-2": {"effortLevel": "max"}},
    });
    let models = parse_claude_models(data.clone(), &settings).unwrap();
    assert_eq!(models[0].default_effort.as_deref(), Some("medium"));
    assert_eq!(models[1].default_effort.as_deref(), Some("max"));
    let plain = parse_claude_models(data, &Value::Null).unwrap();
    assert_eq!(plain[0].default_effort.as_deref(), Some("high"));
    assert_eq!(models.len(), 3);
    assert_eq!(models[0].id, "opus");
    assert_eq!(models[0].name, "Opus 5.5");
    assert!(models[0].is_default);
    assert!(models[0].efforts.contains(&"xhigh".into()));
    assert_eq!(models[0].effort_or_default(Some("ultra")), Some("medium"));
    assert_eq!(models[1].id, "claude-fable-5-2[1m]");
    assert_eq!(models[1].name, "Fable 5.2 (1M)");
    assert!(!models[1].is_default);
    assert_eq!(models[2].name, "Sonnet 5.5");
}

#[test]
fn claude_display_names_include_known_versions_and_context_size() {
    assert_eq!(
        claude_display_name("Opus", "opus", Some("claude-opus-5-5")),
        "Opus 5.5"
    );
    assert_eq!(
        claude_display_name("Fable", "claude-fable-5-2[1m]", Some("claude-fable-5-2")),
        "Fable 5.2 (1M)"
    );
    assert_eq!(
        claude_display_name("Sonnet", "sonnet", Some("claude-sonnet-5-5")),
        "Sonnet 5.5"
    );
    assert_eq!(
        claude_display_name("Haiku", "haiku", Some("claude-haiku-5-5")),
        "Haiku 5.5"
    );
    assert_eq!(
        claude_display_name("Custom", "custom-model", Some("claude-custom")),
        "Custom"
    );
}

#[test]
fn cached_claude_names_are_normalized_without_changing_ids() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".hisyocode");
    fs::create_dir(&dir).unwrap();
    let catalog = vec![ModelList {
        provider: "Claude".into(),
        location: Location::Native,
        state: ModelState::Ready,
        failure: None,
        fetched_at_ms: Some(1),
        models: vec![Model {
            id: "opus".into(),
            name: "Opus".into(),
            resolved_id: Some("claude-opus-5-5".into()),
            ..Model::default()
        }],
    }];
    fs::write(dir.join(CACHE), serde_json::to_vec(&catalog).unwrap()).unwrap();

    let loaded = load_cache(home.path()).unwrap();
    assert_eq!(loaded[0].models[0].name, "Opus 5.5");
    assert_eq!(loaded[0].models[0].id, "opus");
}

#[test]
fn oversized_catalog_does_not_replace_the_existing_cache() {
    let home = tempfile::tempdir().unwrap();
    save_cache(home.path(), &[]).unwrap();
    let cache = home.path().join(".hisyocode").join(CACHE);
    let previous = fs::read(&cache).unwrap();
    let oversized = vec![ModelList {
        provider: "Claude".into(),
        location: Location::Native,
        state: ModelState::Ready,
        failure: None,
        fetched_at_ms: Some(1),
        models: vec![Model {
            id: "x".repeat(CACHE_MAX_BYTES + 1),
            ..Model::default()
        }],
    }];

    let error = save_cache(home.path(), &oversized).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(fs::read(cache).unwrap(), previous);
}

#[test]
fn claude_alias_keeps_its_id_and_resolves_to_the_versioned_label() {
    let catalog = ModelCatalog {
        entries: vec![ModelList {
            provider: "Claude".into(),
            location: Location::Native,
            state: ModelState::Ready,
            failure: None,
            fetched_at_ms: Some(1),
            models: vec![Model {
                id: "opus".into(),
                name: claude_display_name("Opus", "opus", Some("claude-opus-5-5")),
                resolved_id: Some("claude-opus-5-5".into()),
                ..Model::default()
            }],
        }],
        ..ModelCatalog::default()
    };
    assert_eq!(
        catalog.display_name("Claude", &Location::Native, "opus"),
        "Opus 5.5"
    );
    assert_eq!(catalog.entries[0].models[0].id, "opus");
}

#[cfg(unix)]
#[test]
#[ignore = "requires installed ACP providers"]
fn installed_acp_catalogs() {
    for provider in [ProviderLogin::Agy, ProviderLogin::Cursor, ProviderLogin::Devin,
        ProviderLogin::Grok, ProviderLogin::OpenCode] {
        let start = Instant::now();
        match fetch(provider, &Location::Native) {
            Ok(models) => {
                let with_effort = models.iter().filter(|model| !model.efforts.is_empty()).count();
                println!("{provider:?} models={} with_effort={with_effort} elapsed_ms={}",
                    models.len(), start.elapsed().as_millis());
                for model in models.iter().filter(|model| model.is_default)
                    .chain(models.iter().filter(|model| !model.is_default)).take(4) {
                    let efforts: Vec<_> = model.efforts.iter()
                        .map(|id| (id.as_str(), model.effort_label(id))).collect();
                    println!("  {} {efforts:?} default_effort={:?}", model.id, model.default_effort);
                }
            }
            Err(reason) => println!("{provider:?} result={reason} elapsed_ms={}", start.elapsed().as_millis()),
        }
    }
}

#[test]
fn existing_cli_cache_is_reused_for_claude_and_codex() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".hisyocode");
    fs::create_dir(&dir).unwrap();
    let former: Vec<_> = ["Claude", "Codex", "Antigravity", "Cursor", "Devin", "Grok", "OpenCode"]
        .into_iter()
        .map(|provider| ModelList {
            provider: provider.into(),
            location: Location::Native,
            state: ModelState::Ready,
            failure: None,
            fetched_at_ms: Some(123),
            models: vec![Model { id: "cli-model".into(), ..Model::default() }],
        })
        .collect();
    fs::write(dir.join(CLI_CACHE), serde_json::to_vec(&former).unwrap()).unwrap();
    assert_eq!(load_cache(home.path()).unwrap(), former[..2]);

    let acp = ModelList {
        models: vec![Model { id: "acp-model".into(), ..Model::default() }],
        ..former[2].clone()
    };
    save_cache(home.path(), std::slice::from_ref(&acp)).unwrap();
    assert_eq!(load_cache(home.path()).unwrap(), [acp]);
}

#[test]
fn failed_location_query_keeps_wsl_models_until_a_successful_refresh() {
    let home = tempfile::tempdir().unwrap();
    let wsl = ModelList {
        provider: "Codex".into(),
        location: Location::Wsl { distro: "Ubuntu".into() },
        models: vec![Model { id: "cached-model".into(), ..Model::default() }],
        state: ModelState::Unavailable,
        failure: Some("timeout".into()),
        fetched_at_ms: Some(123),
    };
    let mut catalog = ModelCatalog { entries: vec![wsl.clone()], ..Default::default() };
    let (jobs, _) = prepare_refresh(&mut catalog, Err(location::LocationError::Unsupported), &[], RefreshMode::Normal, 123);
    assert!(!jobs.is_empty());
    assert!(jobs.iter().all(|(index, _, location)| *location == Location::Native
        && catalog.entries[*index].location == Location::Native));
    assert_eq!(catalog.get("Codex", &wsl.location), Some(&wsl));
    save_cache(home.path(), &catalog.entries).unwrap();
    let cached = ModelList { state: ModelState::Ready, failure: None, ..wsl.clone() };
    assert_eq!(load_cache(home.path()).unwrap(), [cached]);
    prepare_refresh(&mut catalog, Ok(vec![Location::Native]), &[], RefreshMode::Normal, 123);
    assert!(catalog.get("Codex", &wsl.location).is_none());
}

#[test]
fn deepseek_refresh_uses_settings_on_native_and_wsl() {
    let home = tempfile::tempdir().unwrap();
    let mut config = crate::providers::deepseek_config::DeepSeekConfig::default();
    config.active_backend = "opencode-go".into();
    crate::providers::deepseek_config::save(home.path(), &config).unwrap();
    let locations = vec![Location::Native, Location::Wsl { distro: "Ubuntu".into() }];
    let mut catalog = ModelCatalog::default();
    let (jobs, _) = prepare_refresh(&mut catalog, Ok(locations.clone()), &[], RefreshMode::Normal, 123);
    let deepseek_locations: Vec<_> = jobs.into_iter().filter_map(|(index, target, location)| {
        matches!(target, Target::DeepSeek).then(|| {
            assert_eq!(catalog.entries[index].provider, "deepseek");
            location
        })
    }).collect();
    assert_eq!(deepseek_locations, locations);
    assert_eq!(deepseek_models(home.path()).unwrap().into_iter().map(|model| model.id).collect::<Vec<_>>(),
        ["deepseek-v4-pro", "deepseek-v4.1-flash"]);
}

#[test]
fn auto_refresh_skips_only_fresh_provider_entries() {
    let location = Location::Wsl { distro: "Ubuntu".into() };
    let now = 2 * AUTO_REFRESH_TTL_MS;
    let cached = ModelList {
        provider: "Codex".into(),
        location: location.clone(),
        models: vec![Model { id: "cached-model".into(), ..Model::default() }],
        state: ModelState::Ready,
        failure: None,
        fetched_at_ms: Some(now - 1),
    };
    for (force, fetched_at_ms, skip) in [
        (false, now - 1, true),
        (true, now - 1, false),
        (false, now - AUTO_REFRESH_TTL_MS, false),
        (false, now + 1, false),
    ] {
        let entry = ModelList { fetched_at_ms: Some(fetched_at_ms), ..cached.clone() };
        let mut catalog = ModelCatalog { entries: vec![entry.clone()], ..Default::default() };
        let mode = if force { RefreshMode::Force } else { RefreshMode::Normal };
        let (jobs, skipped) = prepare_refresh(&mut catalog, Ok(vec![location.clone()]), &[], mode, now);
        assert_eq!(skipped, usize::from(skip));
        assert_eq!(jobs.len() + skipped, provider_status::providers().count() + 1);
        assert!(catalog.get("sakana", &location).unwrap().models.is_empty());
        let actual = catalog.get("Codex", &location).unwrap();
        assert_eq!(actual.state, if skip { ModelState::Ready } else { ModelState::Loading });
        assert_eq!(actual.models, entry.models);
    }
}

#[test]
fn manual_refresh_during_auto_refresh_requeries_fresh_providers() {
    let location = Location::Native;
    let now = 2 * AUTO_REFRESH_TTL_MS;
    let fresh = ModelList {
        provider: "Codex".into(),
        location: location.clone(),
        models: vec![Model { id: "cached-model".into(), ..Model::default() }],
        state: ModelState::Ready,
        failure: None,
        fetched_at_ms: Some(now - 1),
    };
    let state = Mutex::new(Discovery {
        started: false,
        pending_force: false,
        locations_failed: false,
        catalog: ModelCatalog { entries: vec![fresh], ..Default::default() },
    });
    let first = state.lock().unwrap().request(false).unwrap();
    let mut passes = Vec::new();
    Discovery::run_refreshes(&state, first, false, |first, force| {
        let mut state = state.lock().unwrap();
        assert!(state.catalog.refreshing);
        if first {
            assert_eq!(state.request(true), None);
            assert_eq!(state.request(true), None);
        }
        let mode = if force { RefreshMode::Force } else { RefreshMode::Normal };
        let (jobs, _) = prepare_refresh(&mut state.catalog, Ok(vec![location.clone()]), &[], mode, now);
        let queries_codex = jobs.iter().any(|(_, target, _)| {
            matches!(target, Target::Provider(ProviderLogin::Codex))
        });
        passes.push((first, force, queries_codex));
    });
    assert_eq!(passes, [(true, false, false), (false, true, true)]);
    assert!(!state.lock().unwrap().catalog.refreshing);
}

#[test]
fn transient_catalog_failure_is_retried_until_recovery_without_requerying_other_providers() {
    let mut catalog = ModelCatalog::default();
    prepare_refresh(&mut catalog, Ok(vec![Location::Native]), &[], RefreshMode::Normal, 1);
    for entry in &mut catalog.entries {
        entry.state = ModelState::Ready;
        if entry.provider.eq_ignore_ascii_case("cursor") {
            entry.state = ModelState::Unavailable;
            entry.failure = Some("auth_required".into());
        }
    }
    let codex = catalog.entries.iter().position(|entry| entry.provider.eq_ignore_ascii_case("codex")).unwrap();
    catalog.entries[codex].models = vec![Model { id: "sol".into(), name: "GPT-6.2-Sol".into(), ..Default::default() }];
    catalog.entries[codex].state = ModelState::Unavailable;
    catalog.entries[codex].failure = Some("timeout".into());
    let state = Mutex::new(Discovery { started: true, pending_force: false, locations_failed: false, catalog });
    for recovered in [false, false, true] {
        assert!(state.lock().unwrap().request_retry());
        assert!(!state.lock().unwrap().request_retry());
        Discovery::run_refreshes(&state, false, false, |_, _| {
            let mut state = state.lock().unwrap();
            let (jobs, _) = prepare_refresh(&mut state.catalog, Ok(vec![Location::Native]), &[], RefreshMode::Retry, 2);
            assert!(matches!(jobs.as_slice(), [(index, Target::Provider(ProviderLogin::Codex), Location::Native)] if *index == codex));
            let entry = &mut state.catalog.entries[codex];
            assert_eq!(entry.models[0].display_name(), "GPT-6.2-Sol");
            entry.state = if recovered { ModelState::Ready } else { ModelState::Unavailable };
            if recovered {
                entry.failure = None;
            }
        });
    }
    assert!(!state.lock().unwrap().request_retry());
}

#[test]
fn cache_keeps_each_location_and_the_last_successful_fetch_time() {
    let home = std::env::temp_dir().join("model-catalog-cache");
    let model = Model {
        id: "opus".into(),
        name: "Opus 5.5".into(),
        is_default: true,
        resolved_id: Some("claude-opus-5-5".into()),
        efforts: vec!["high".into()],
        default_effort: Some("high".into()),
        ..Model::default()
    };
    let native = ModelList {
        provider: "Claude".into(),
        location: Location::Native,
        state: ModelState::Ready,
        failure: None,
        fetched_at_ms: Some(123),
        models: vec![model],
    };
    let wsl = ModelList {
        location: Location::Wsl {
            distro: "Ubuntu".into(),
        },
        state: ModelState::Unavailable,
        failure: None,
        fetched_at_ms: Some(45),
        ..native.clone()
    };
    let unavailable = ModelList {
        provider: "Grok".into(),
        state: ModelState::Unavailable,
        failure: None,
        fetched_at_ms: None,
        models: Vec::new(),
        ..native.clone()
    };
    save_cache(&home, &[native.clone()]).unwrap();
    save_cache(&home, &[native.clone(), wsl.clone(), unavailable]).unwrap();
    let catalog = ModelCatalog {
        entries: load_cache(&home).unwrap(),
        ..ModelCatalog::default()
    };
    assert_eq!(catalog.entries.len(), 2);
    assert_eq!(catalog.get("claude", &Location::Native), Some(&native));
    assert_eq!(
        catalog.get("claude", &wsl.location),
        Some(&ModelList {
            state: ModelState::Ready,
            ..wsl
        })
    );
}

#[test]
fn model_options_are_read_from_and_written_to_the_model_id() {
    assert_eq!(split_model_options("grok-4.7[context=256k,fast=true]"),
        ("grok-4.7", vec![("context", "256k"), ("fast", "true")]));
    assert_eq!(split_model_options("default[]"), ("default", vec![]));
    assert_eq!(split_model_options("claude-opus-5[1m]"), ("claude-opus-5[1m]", vec![]));

    let choice = |value: &str| ModelChoice { value: value.into(), name: value.into() };
    let model = Model {
        id: "grok-4.7".into(),
        options: vec![
            ModelOption { id: "context".into(), name: "Context".into(), choices: vec![choice("256k"), choice("500k")], default: Some("256k".into()) },
            ModelOption { id: "fast".into(), name: "Fast".into(), choices: vec![choice("false"), choice("true")], default: Some("true".into()) },
        ],
        ..Model::default()
    };
    let saved = "grok-4.7[context=500k,reasoning_effort=high,fast=true]";
    assert!(model.matches_id(saved) && model.matches_id("grok-4.7"));
    assert!(!model.matches_id("grok-4.6[fast=true]"));
    assert_eq!(model.option_value(&model.options[0], Some(saved)), Some("500k"));
    assert_eq!(model.option_value(&model.options[0], Some("grok-4.6[context=500k]")), Some("256k"));
    assert_eq!(model.option_value(&model.options[0], Some("grok-4.7[context=9k]")), Some("256k"));
    assert_eq!(model.id_with_options(Some(saved), Some(("fast", "false"))), "grok-4.7[context=500k,fast=false]");
    assert_eq!(model.id_with_options(None, None), "grok-4.7[context=256k,fast=true]");
    let one_million = Model { id: "opus[1m]".into(), ..Model::default() };
    assert!(!one_million.matches_id("opus"));
}

#[test]
fn cached_lists_with_parameterized_ids_are_probed_again() {
    let home = tempfile::tempdir().unwrap();
    let entry = |provider: &str, id: &str| ModelList {
        provider: provider.into(), location: Location::Native, state: ModelState::Ready, failure: None,
        fetched_at_ms: Some(1_000), models: vec![Model { id: id.into(), ..Model::default() }],
    };
    save_cache(home.path(), &[entry("cursor", "grok-4.7[fast=true]"), entry("claude", "opus[1m]")]).unwrap();
    let loaded = load_cache(home.path()).unwrap();
    assert!(RefreshMode::Normal.should_probe(&loaded[0], 1_001));
    assert!(!RefreshMode::Normal.should_probe(&loaded[1], 1_001));
}
