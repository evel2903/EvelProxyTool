use super::*;

pub(crate) fn validate_thinking_alias_model_id(value: &str, label: &str) -> Result<String, String> {
    let value = value.trim();
    if value.is_empty() {
        return Err(format!("{label} cannot be empty"));
    }
    if value.len() > 240
        || value
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
    {
        return Err(format!("{label} format is invalid; it cannot contain whitespace"));
    }
    Ok(value.to_string())
}

pub(crate) fn validate_thinking_alias_effort(value: &str) -> Result<String, String> {
    let effort = value.trim().to_ascii_lowercase();
    if effort.is_empty() {
        return Err("Thinking effort cannot be empty".to_string());
    }
    if effort.chars().all(|character| character.is_ascii_digit()) {
        return Err(
            "Fixed thinking aliases do not support a purely numeric budget; enter a thinking level name instead"
                .to_string(),
        );
    }
    if effort.len() > 64
        || !effort.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
        })
    {
        return Err(
            "Thinking effort format is invalid; only letters, digits, hyphens, underscores, and dots are allowed"
                .to_string(),
        );
    }
    Ok(effort)
}

pub(crate) async fn fetch_management_config_yaml(config: &GuiConfigFile) -> Result<String, String> {
    let client = management_http_client()?;
    let response = client
        .get(management_endpoint(config, "config.yaml")?)
        .header("Authorization", management_authorization(config)?)
        .header(
            reqwest::header::ACCEPT,
            "application/yaml,text/yaml,text/plain",
        )
        .send()
        .await
        .map_err(|error| format!("Failed to read core YAML config: {error}"))?;
    read_management_text(response).await
}

pub(crate) async fn put_management_config_yaml(
    config: &GuiConfigFile,
    content: &str,
) -> Result<(), String> {
    let client = management_http_client()?;
    let response = client
        .put(management_endpoint(config, "config.yaml")?)
        .header("Authorization", management_authorization(config)?)
        .header(reqwest::header::CONTENT_TYPE, "application/yaml")
        .body(content.to_string())
        .send()
        .await
        .map_err(|error| format!("Failed to save core YAML config: {error}"))?;
    read_management_value(response).await.map(|_| ())
}

pub(crate) async fn put_management_oauth_model_aliases(
    config: &GuiConfigFile,
    aliases: &serde_json::Value,
) -> Result<(), String> {
    let client = management_http_client()?;
    let response = client
        .put(management_endpoint(config, "oauth-model-alias")?)
        .header("Authorization", management_authorization(config)?)
        .json(aliases)
        .send()
        .await
        .map_err(|error| format!("Failed to save OAuth model alias: {error}"))?;
    read_management_value(response).await.map(|_| ())
}

#[derive(Debug, PartialEq)]
pub(crate) struct ManagementAliasConfigChanges {
    pub(crate) oauth_model_aliases: Option<serde_json::Value>,
    pub(crate) update_config_yaml: bool,
}

pub(crate) fn management_alias_config_changes(
    current: &str,
    updated: &str,
) -> Result<ManagementAliasConfigChanges, String> {
    let split = |content: &str| {
        let mut document = serde_norway::from_str::<serde_norway::Value>(content)
            .map_err(|error| format!("Failed to parse core YAML config: {error}"))?;
        let root = document
            .as_mapping_mut()
            .ok_or_else(|| "Core config top level must be a YAML mapping".to_string())?;
        let oauth_aliases = root
            .remove(yaml_key("oauth-model-alias"))
            .unwrap_or_else(|| serde_norway::Value::Mapping(serde_norway::Mapping::new()));
        Ok::<_, String>((document, oauth_aliases))
    };
    let (current_without_oauth, current_oauth) = split(current)?;
    let (updated_without_oauth, updated_oauth) = split(updated)?;
    let oauth_model_aliases = if current_oauth == updated_oauth {
        None
    } else {
        Some(
            serde_json::to_value(updated_oauth)
                .map_err(|error| format!("Failed to serialize OAuth model alias: {error}"))?,
        )
    };
    Ok(ManagementAliasConfigChanges {
        oauth_model_aliases,
        update_config_yaml: current_without_oauth != updated_without_oauth,
    })
}

pub(crate) async fn put_management_alias_config_changes(
    config: &GuiConfigFile,
    current: &str,
    updated: &str,
) -> Result<(), String> {
    if updated == current {
        return Ok(());
    }
    let changes = management_alias_config_changes(current, updated)?;
    if let Some(oauth_model_aliases) = changes.oauth_model_aliases.as_ref() {
        // The dedicated endpoint refreshes CPA's OAuth model registry immediately.
        // Writing the same section only through config.yaml updates the file and
        // management snapshot, but can leave /v1/models and routing stale.
        put_management_oauth_model_aliases(config, oauth_model_aliases).await?;
    }
    if changes.update_config_yaml {
        put_management_config_yaml(config, updated).await?;
    }
    Ok(())
}

pub(crate) async fn ensure_claude_desktop_model_aliases(
    config: &GuiConfigFile,
    mappings: &ClaudeDesktopModelMappings,
    models: &[AgentModelOption],
) -> Result<(), String> {
    let content = fetch_management_config_yaml(config).await?;
    let updated = match ensure_claude_desktop_model_aliases_in_yaml(&content, mappings, models) {
        Ok(updated) => updated,
        Err(source_error) => {
            let definitions = fetch_codex_model_definitions(config)
                .await
                .map_err(|error| format!("{source_error}; {error}"))?;
            ensure_claude_desktop_model_aliases_with_codex_oauth_in_yaml(
                &content,
                mappings,
                models,
                &definitions,
            )?
        }
    };
    put_management_alias_config_changes(config, &content, &updated).await
}

pub(crate) async fn remove_managed_claude_model_aliases(
    config: &GuiConfigFile,
) -> Result<(), String> {
    let content = fetch_management_config_yaml(config).await?;
    let updated = remove_managed_claude_model_aliases_in_yaml(&content)?;
    put_management_alias_config_changes(config, &content, &updated).await
}

pub(crate) fn ensure_claude_desktop_model_aliases_in_yaml(
    content: &str,
    mappings: &ClaudeDesktopModelMappings,
    models: &[AgentModelOption],
) -> Result<String, String> {
    ensure_claude_desktop_model_aliases_with_codex_oauth_in_yaml(content, mappings, models, &[])
}

pub(crate) fn ensure_claude_desktop_model_aliases_with_codex_oauth_in_yaml(
    content: &str,
    mappings: &ClaudeDesktopModelMappings,
    models: &[AgentModelOption],
    codex_oauth_models: &[CodexModelDefinition],
) -> Result<String, String> {
    let mut document = yaml_serde_edit::YamlValue::parse(content)
        .map_err(|error| format!("Failed to parse core YAML config: {error}"))?;
    let mut updated = document.get().clone();
    let root = updated
        .as_mapping_mut()
        .ok_or_else(|| "Core config top level must be a YAML mapping".to_string())?;

    for (alias, source_model) in [
        (CLAUDE_DESKTOP_OPUS_MODEL_ID, mappings.opus.as_str()),
        (CLAUDE_DESKTOP_SONNET_MODEL_ID, mappings.sonnet.as_str()),
        (CLAUDE_DESKTOP_HAIKU_MODEL_ID, mappings.haiku.as_str()),
    ] {
        let direct_alias = models
            .iter()
            .any(|model| model.name.eq_ignore_ascii_case(source_model) && model.is_alias);
        if direct_alias {
            if !source_model.eq_ignore_ascii_case(alias) {
                remove_managed_claude_model_alias(root, alias)?;
            }
        } else {
            ensure_claude_desktop_model_alias(root, source_model, alias, codex_oauth_models)?;
        }
    }
    render_updated_core_yaml(&mut document, updated)
}

pub(crate) fn remove_managed_claude_model_aliases_in_yaml(content: &str) -> Result<String, String> {
    let mut document = yaml_serde_edit::YamlValue::parse(content)
        .map_err(|error| format!("Failed to parse core YAML config: {error}"))?;
    let mut updated = document.get().clone();
    let root = updated
        .as_mapping_mut()
        .ok_or_else(|| "Core config top level must be a YAML mapping".to_string())?;
    let mut changed = false;
    for alias in [
        CLAUDE_DESKTOP_OPUS_MODEL_ID,
        CLAUDE_DESKTOP_SONNET_MODEL_ID,
        CLAUDE_DESKTOP_HAIKU_MODEL_ID,
    ] {
        changed |= remove_managed_claude_model_alias(root, alias)?;
    }
    if !changed {
        return Ok(content.to_string());
    }
    render_updated_core_yaml(&mut document, updated)
}

pub(crate) fn remove_managed_claude_model_alias(
    root: &mut serde_norway::Mapping,
    alias: &str,
) -> Result<bool, String> {
    let mut changed = false;
    for section in MODEL_ALIAS_CONFIG_SECTIONS {
        let Some(providers) = yaml_mapping_value_mut(root, section) else {
            continue;
        };
        let providers = providers
            .as_sequence_mut()
            .ok_or_else(|| format!("{section} must be an array"))?;
        for provider in providers {
            let Some(provider) = provider.as_mapping_mut() else {
                continue;
            };
            let Some(models) = yaml_mapping_value_mut(provider, "models") else {
                continue;
            };
            let models = models
                .as_sequence_mut()
                .ok_or_else(|| format!("{section}.models must be an array"))?;
            let before = models.len();
            models.retain(|model| !is_managed_claude_model_alias(model, alias));
            changed |= models.len() != before;
        }
    }
    changed |= remove_oauth_claude_model_alias(root, alias, true)?;
    Ok(changed)
}

pub(crate) fn remove_existing_claude_model_alias(
    root: &mut serde_norway::Mapping,
    alias: &str,
) -> Result<bool, String> {
    let mut changed = false;
    for section in MODEL_ALIAS_CONFIG_SECTIONS {
        let Some(providers) = yaml_mapping_value_mut(root, section) else {
            continue;
        };
        let providers = providers
            .as_sequence_mut()
            .ok_or_else(|| format!("{section} must be an array"))?;
        for provider in providers {
            let Some(provider) = provider.as_mapping_mut() else {
                continue;
            };
            let Some(models) = yaml_mapping_value_mut(provider, "models") else {
                continue;
            };
            let models = models
                .as_sequence_mut()
                .ok_or_else(|| format!("{section}.models must be an array"))?;
            let before = models.len();
            models.retain(|model| {
                configured_model_identity(model)
                    .is_none_or(|(_, client_model, _)| !client_model.eq_ignore_ascii_case(alias))
            });
            changed |= models.len() != before;
        }
    }
    changed |= remove_oauth_claude_model_alias(root, alias, false)?;
    Ok(changed)
}

pub(crate) fn remove_oauth_claude_model_alias(
    root: &mut serde_norway::Mapping,
    alias: &str,
    managed_only: bool,
) -> Result<bool, String> {
    let Some(oauth_aliases) = yaml_mapping_value_mut(root, "oauth-model-alias") else {
        return Ok(false);
    };
    let oauth_aliases = oauth_aliases
        .as_mapping_mut()
        .ok_or_else(|| "oauth-model-alias must be a YAML mapping".to_string())?;
    let mut changed = false;
    let mut empty_channels = Vec::new();
    for (channel, entries) in oauth_aliases.iter_mut() {
        let channel_name = channel.as_str().unwrap_or("unknown");
        let entries = entries
            .as_sequence_mut()
            .ok_or_else(|| format!("oauth-model-alias.{channel_name} must be an array"))?;
        let before = entries.len();
        entries.retain(|entry| {
            if managed_only {
                !is_managed_claude_model_alias(entry, alias)
            } else {
                configured_model_identity(entry)
                    .is_none_or(|(_, client_model, _)| !client_model.eq_ignore_ascii_case(alias))
            }
        });
        if entries.len() != before {
            changed = true;
            if entries.is_empty() {
                empty_channels.push(channel.clone());
            }
        }
    }
    for channel in empty_channels {
        oauth_aliases.remove(&channel);
    }
    let remove_oauth_section = changed && oauth_aliases.is_empty();
    if remove_oauth_section {
        root.remove(yaml_key("oauth-model-alias"));
    }
    Ok(changed)
}

pub(crate) fn managed_claude_alias_display_name(alias: &str) -> Option<&'static str> {
    if alias.eq_ignore_ascii_case(CLAUDE_DESKTOP_OPUS_MODEL_ID) {
        Some(MANAGED_CLAUDE_OPUS_ALIAS_DISPLAY_NAME)
    } else if alias.eq_ignore_ascii_case(CLAUDE_DESKTOP_SONNET_MODEL_ID) {
        Some(MANAGED_CLAUDE_SONNET_ALIAS_DISPLAY_NAME)
    } else if alias.eq_ignore_ascii_case(CLAUDE_DESKTOP_HAIKU_MODEL_ID) {
        Some(MANAGED_CLAUDE_HAIKU_ALIAS_DISPLAY_NAME)
    } else {
        None
    }
}

pub(crate) fn is_managed_claude_model_alias(model: &serde_norway::Value, alias: &str) -> bool {
    let Some(expected_display_name) = managed_claude_alias_display_name(alias) else {
        return false;
    };
    let Some((_, client_model, display_name)) = configured_model_identity(model) else {
        return false;
    };
    client_model.eq_ignore_ascii_case(alias)
        && display_name
            .as_deref()
            .is_some_and(|value| value == expected_display_name)
}

pub(crate) fn configured_managed_claude_alias_exists(
    root: &serde_norway::Mapping,
    alias: &str,
) -> bool {
    let configured_provider_alias = MODEL_ALIAS_CONFIG_SECTIONS.iter().any(|section| {
        yaml_mapping_value(root, section)
            .and_then(serde_norway::Value::as_sequence)
            .into_iter()
            .flatten()
            .filter_map(serde_norway::Value::as_mapping)
            .filter_map(|provider| yaml_mapping_value(provider, "models"))
            .filter_map(serde_norway::Value::as_sequence)
            .flatten()
            .any(|model| is_managed_claude_model_alias(model, alias))
    });
    configured_provider_alias
        || yaml_mapping_value(root, "oauth-model-alias")
            .and_then(serde_norway::Value::as_mapping)
            .into_iter()
            .flat_map(|channels| channels.values())
            .filter_map(serde_norway::Value::as_sequence)
            .flatten()
            .any(|model| is_managed_claude_model_alias(model, alias))
}

pub(crate) fn ensure_claude_desktop_model_alias(
    root: &mut serde_norway::Mapping,
    source_model: &str,
    alias: &str,
    codex_oauth_models: &[CodexModelDefinition],
) -> Result<(), String> {
    if let Some((existing_source, _)) = configured_model_client_identity(root, alias) {
        if existing_source.eq_ignore_ascii_case(source_model)
            && configured_managed_claude_alias_exists(root, alias)
        {
            return Ok(());
        }
        remove_existing_claude_model_alias(root, alias)?;
    }
    if append_claude_desktop_model_alias(root, source_model, alias)? {
        return Ok(());
    }
    if codex_oauth_models
        .iter()
        .any(|model| model.id.eq_ignore_ascii_case(source_model))
    {
        append_managed_codex_oauth_model_alias(root, source_model, alias)?;
        return Ok(());
    }
    Err(format!(
        "Could not determine the CPA config source for model {source_model}; cannot create Claude Desktop alias {alias}"
    ))
}

pub(crate) fn configured_model_client_identity(
    root: &serde_norway::Mapping,
    client_model: &str,
) -> Option<(String, String)> {
    for section in MODEL_ALIAS_CONFIG_SECTIONS {
        let Some(providers) =
            yaml_mapping_value(root, section).and_then(serde_norway::Value::as_sequence)
        else {
            continue;
        };
        for provider in providers {
            let Some(provider) = provider.as_mapping() else {
                continue;
            };
            let Some(models) =
                yaml_mapping_value(provider, "models").and_then(serde_norway::Value::as_sequence)
            else {
                continue;
            };
            for model in models {
                let Some((source, configured_client_model, _)) = configured_model_identity(model)
                else {
                    continue;
                };
                if configured_client_model.eq_ignore_ascii_case(client_model) {
                    return Some((source, configured_client_model));
                }
            }
        }
    }
    if let Some(oauth_aliases) =
        yaml_mapping_value(root, "oauth-model-alias").and_then(serde_norway::Value::as_mapping)
    {
        for entries in oauth_aliases
            .values()
            .filter_map(serde_norway::Value::as_sequence)
        {
            for model in entries {
                let Some((source, configured_client_model, _)) = configured_model_identity(model)
                else {
                    continue;
                };
                if configured_client_model.eq_ignore_ascii_case(client_model) {
                    return Some((source, configured_client_model));
                }
            }
        }
    }
    None
}

pub(crate) fn append_claude_desktop_model_alias(
    root: &mut serde_norway::Mapping,
    source_model: &str,
    alias: &str,
) -> Result<bool, String> {
    for section in MODEL_ALIAS_CONFIG_SECTIONS {
        let Some(providers) = yaml_mapping_value_mut(root, section) else {
            continue;
        };
        let providers = providers
            .as_sequence_mut()
            .ok_or_else(|| format!("{section} must be an array"))?;
        for provider in providers {
            let Some(provider) = provider.as_mapping_mut() else {
                continue;
            };
            let Some(models) = yaml_mapping_value_mut(provider, "models") else {
                continue;
            };
            let models = models
                .as_sequence_mut()
                .ok_or_else(|| format!("{section}.models must be an array"))?;
            let Some(source) = models.iter().find_map(|model| {
                let (upstream_model, client_model, _) = configured_model_identity(model)?;
                client_model
                    .eq_ignore_ascii_case(source_model)
                    .then(|| (model.clone(), upstream_model))
            }) else {
                continue;
            };
            let (source, upstream_model) = source;
            let mut alias_model = source.as_mapping().cloned().unwrap_or_else(|| {
                let mut mapping = serde_norway::Mapping::new();
                mapping.insert(
                    yaml_key("name"),
                    serde_norway::Value::String(upstream_model.clone()),
                );
                mapping
            });
            alias_model.insert(
                yaml_key("name"),
                serde_norway::Value::String(upstream_model),
            );
            alias_model.insert(
                yaml_key("alias"),
                serde_norway::Value::String(alias.to_string()),
            );
            let display_name = managed_claude_alias_display_name(alias)
                .ok_or_else(|| format!("Unsupported managed Claude alias: {alias}"))?;
            alias_model.insert(
                yaml_key("display-name"),
                serde_norway::Value::String(display_name.to_string()),
            );
            models.push(serde_norway::Value::Mapping(alias_model));
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) fn append_managed_codex_oauth_model_alias(
    root: &mut serde_norway::Mapping,
    source_model: &str,
    alias: &str,
) -> Result<(), String> {
    let oauth_aliases = root
        .entry(yaml_key("oauth-model-alias"))
        .or_insert_with(|| serde_norway::Value::Mapping(serde_norway::Mapping::new()))
        .as_mapping_mut()
        .ok_or_else(|| "oauth-model-alias must be a YAML mapping".to_string())?;
    let codex_aliases = oauth_aliases
        .entry(yaml_key("codex"))
        .or_insert_with(|| serde_norway::Value::Sequence(Vec::new()))
        .as_sequence_mut()
        .ok_or_else(|| "oauth-model-alias.codex must be an array".to_string())?;
    let display_name = managed_claude_alias_display_name(alias)
        .ok_or_else(|| format!("Unsupported managed Claude alias: {alias}"))?;
    let mut alias_mapping = serde_norway::Mapping::new();
    alias_mapping.insert(
        yaml_key("name"),
        serde_norway::Value::String(source_model.to_string()),
    );
    alias_mapping.insert(
        yaml_key("alias"),
        serde_norway::Value::String(alias.to_string()),
    );
    alias_mapping.insert(yaml_key("fork"), serde_norway::Value::Bool(true));
    alias_mapping.insert(
        yaml_key("display-name"),
        serde_norway::Value::String(display_name.to_string()),
    );
    codex_aliases.push(serde_norway::Value::Mapping(alias_mapping));
    Ok(())
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct OauthChannelMeta {
    pub(crate) channel: &'static str,
    pub(crate) kind: &'static str,
    pub(crate) provider: &'static str,
    pub(crate) protocol: &'static str,
    pub(crate) api_section: Option<&'static str>,
    pub(crate) supports_fast: bool,
}

pub(crate) const OAUTH_ALIAS_CHANNELS: &[OauthChannelMeta] = &[
    OauthChannelMeta {
        channel: "codex",
        kind: "codex-oauth",
        provider: "Codex OAuth",
        protocol: "codex",
        api_section: Some("codex-api-key"),
        supports_fast: true,
    },
    OauthChannelMeta {
        channel: "claude",
        kind: "claude-oauth",
        provider: "Claude OAuth",
        protocol: "claude",
        api_section: Some("claude-api-key"),
        supports_fast: false,
    },
    OauthChannelMeta {
        channel: "antigravity",
        kind: "antigravity-oauth",
        provider: "Antigravity OAuth",
        protocol: "antigravity",
        api_section: None,
        supports_fast: false,
    },
    OauthChannelMeta {
        channel: "aistudio",
        kind: "aistudio-oauth",
        provider: "AI Studio OAuth",
        protocol: "gemini",
        api_section: Some("gemini-api-key"),
        supports_fast: false,
    },
    OauthChannelMeta {
        channel: "vertex",
        kind: "vertex-oauth",
        provider: "Vertex OAuth",
        protocol: "gemini",
        api_section: None,
        supports_fast: false,
    },
    OauthChannelMeta {
        channel: "xai",
        kind: "xai-oauth",
        provider: "xAI OAuth",
        protocol: "xai",
        api_section: None,
        supports_fast: false,
    },
    OauthChannelMeta {
        channel: "kimi",
        kind: "kimi-oauth",
        provider: "Kimi OAuth",
        protocol: "kimi",
        api_section: None,
        supports_fast: false,
    },
    OauthChannelMeta {
        channel: "meta",
        kind: "meta-oauth",
        provider: "Muse (Meta) OAuth",
        protocol: "meta",
        api_section: Some("meta-api-key"),
        supports_fast: false,
    },
];

pub(crate) const CONFIG_ALIAS_SECTIONS: &[(&str, &str, &str, &str, bool)] = &[
    ("codex-api-key", "Codex API", "codex-api", "codex", true),
    (
        "openai-compatibility",
        "OpenAI-compatible",
        "openai-compatible",
        "openai",
        true,
    ),
    ("claude-api-key", "Claude API", "claude-api", "claude", false),
    ("gemini-api-key", "Gemini API", "gemini-api", "gemini", false),
    ("meta-api-key", "Muse (Meta) API", "meta-api", "meta", false),
];

pub(crate) const ALL_ALIAS_PROTOCOLS: &[&str] = &[
    "codex",
    "openai",
    "claude",
    "gemini",
    "antigravity",
    "xai",
    "kimi",
    "meta",
];

pub(crate) fn oauth_channel_meta(channel: &str) -> Option<OauthChannelMeta> {
    OAUTH_ALIAS_CHANNELS
        .iter()
        .copied()
        .find(|meta| meta.channel.eq_ignore_ascii_case(channel))
}

pub(crate) async fn fetch_oauth_model_definitions(
    config: &GuiConfigFile,
    channel: &str,
) -> Result<Vec<CodexModelDefinition>, String> {
    let client = management_http_client()?;
    let response = client
        .get(management_endpoint(
            config,
            &format!("model-definitions/{channel}"),
        )?)
        .header("Authorization", management_authorization(config)?)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(|error| format!("Failed to read {channel} OAuth model definitions: {error}"))?;
    let payload = read_management_value(response).await?;
    parse_codex_model_definitions(&payload)
}

pub(crate) async fn fetch_codex_model_definitions(
    config: &GuiConfigFile,
) -> Result<Vec<CodexModelDefinition>, String> {
    fetch_oauth_model_definitions(config, "codex").await
}

pub(crate) async fn fetch_all_oauth_model_definitions(
    config: &GuiConfigFile,
) -> Vec<(&'static str, Vec<CodexModelDefinition>)> {
    let futures = OAUTH_ALIAS_CHANNELS.iter().map(|meta| async move {
        let defs = fetch_oauth_model_definitions(config, meta.channel)
            .await
            .unwrap_or_default();
        (meta.channel, defs)
    });
    futures_util::future::join_all(futures)
        .await
        .into_iter()
        .filter(|(_, defs)| !defs.is_empty())
        .collect()
}

pub(crate) fn resolved_thinking_alias_sources(
    content: &str,
    definitions: &[CodexModelDefinition],
    available_models: &[AgentModelOption],
) -> Result<Vec<ResolvedThinkingAliasSource>, String> {
    let channels = [("codex", definitions.to_vec())];
    resolved_alias_sources_for_channels(content, &channels, available_models, true, false)
}

pub(crate) fn resolved_speed_alias_sources(
    content: &str,
    definitions: &[CodexModelDefinition],
    available_models: &[AgentModelOption],
) -> Result<Vec<ResolvedThinkingAliasSource>, String> {
    let channels = [("codex", definitions.to_vec())];
    resolved_alias_sources_for_channels(content, &channels, available_models, false, true)
}

pub(crate) fn resolved_alias_sources(
    content: &str,
    definitions: &[CodexModelDefinition],
    available_models: &[AgentModelOption],
    require_reasoning_levels: bool,
) -> Result<Vec<ResolvedThinkingAliasSource>, String> {
    let channels = [("codex", definitions.to_vec())];
    resolved_alias_sources_for_channels(
        content,
        &channels,
        available_models,
        require_reasoning_levels,
        false,
    )
}

pub(crate) fn resolved_thinking_alias_sources_for_channels(
    content: &str,
    oauth_definitions: &[(&str, Vec<CodexModelDefinition>)],
    available_models: &[AgentModelOption],
) -> Result<Vec<ResolvedThinkingAliasSource>, String> {
    resolved_alias_sources_for_channels(content, oauth_definitions, available_models, true, false)
}

pub(crate) fn resolved_speed_alias_sources_for_channels(
    content: &str,
    oauth_definitions: &[(&str, Vec<CodexModelDefinition>)],
    available_models: &[AgentModelOption],
) -> Result<Vec<ResolvedThinkingAliasSource>, String> {
    resolved_alias_sources_for_channels(content, oauth_definitions, available_models, false, true)
}

pub(crate) fn resolved_alias_sources_for_channels(
    content: &str,
    oauth_definitions: &[(&str, Vec<CodexModelDefinition>)],
    available_models: &[AgentModelOption],
    require_reasoning_levels: bool,
    speed_only: bool,
) -> Result<Vec<ResolvedThinkingAliasSource>, String> {
    let document = serde_norway::from_str::<serde_norway::Value>(content)
        .map_err(|error| format!("Failed to parse core YAML config: {error}"))?;
    let root = document
        .as_mapping()
        .ok_or_else(|| "Core config top level must be a YAML mapping".to_string())?;
    // A configured API-key model must win over a catalog entry with the same
    // name. `model-definitions/<channel>` describes the OAuth channel's capabilities;
    // it is not evidence that a model returned by /v1/models is using OAuth.
    // Otherwise an API-key alias would be written to oauth-model-alias, which
    // CPA deliberately does not apply to API-key credentials.
    let mut sources = Vec::new();
    for &(section, fallback_provider, kind, protocol, supports_fast) in CONFIG_ALIAS_SECTIONS {
        if speed_only && !supports_fast {
            continue;
        }
        collect_config_thinking_alias_sources(
            root,
            section,
            fallback_provider,
            kind,
            protocol,
            available_models,
            &mut sources,
        )?;
    }
    let mut configured_by_section: std::collections::HashMap<
        &'static str,
        std::collections::HashSet<String>,
    > = std::collections::HashMap::new();
    for source in &sources {
        if let ThinkingAliasSourceLocation::ConfigModel { section, .. } = source.location {
            configured_by_section
                .entry(section)
                .or_default()
                .insert(source.source.model.to_ascii_lowercase());
        }
    }

    for (channel_name, definitions) in oauth_definitions {
        let Some(meta) = oauth_channel_meta(channel_name) else {
            continue;
        };
        if speed_only && !meta.supports_fast {
            continue;
        }
        let configured_api_models = meta
            .api_section
            .and_then(|section| configured_by_section.get(section));
        for definition in definitions {
            if !thinking_alias_model_is_available(available_models, &definition.id)
                || configured_api_models
                    .is_some_and(|set| set.contains(&definition.id.to_ascii_lowercase()))
            {
                continue;
            }
            let supported_efforts = if meta.channel == "codex" {
                if definition.reasoning_levels.is_empty() {
                    Vec::new()
                } else {
                    codex_catalog::resolve_platform_reasoning_levels(
                        &definition.id,
                        definition.display_name.as_deref(),
                        Some(meta.channel),
                        Some(&definition.reasoning_levels),
                    )
                }
            } else {
                codex_catalog::resolve_platform_reasoning_levels(
                    &definition.id,
                    definition.display_name.as_deref(),
                    Some(meta.channel),
                    (!definition.reasoning_levels.is_empty())
                        .then_some(definition.reasoning_levels.as_slice()),
                )
            };
            if require_reasoning_levels && supported_efforts.is_empty() {
                continue;
            }
            sources.push(ResolvedThinkingAliasSource {
                source: ThinkingAliasSource {
                    id: format!("{}:{}", meta.kind, definition.id),
                    model: definition.id.clone(),
                    display_name: definition.display_name.clone(),
                    provider: meta.provider.to_string(),
                    kind: meta.kind.to_string(),
                    protocol: meta.protocol.to_string(),
                    supported_efforts,
                },
                location: ThinkingAliasSourceLocation::OauthChannel {
                    channel: meta.channel.to_string(),
                },
            });
        }
    }
    Ok(sources)
}

pub(crate) fn thinking_alias_model_is_available(
    available_models: &[AgentModelOption],
    model: &str,
) -> bool {
    available_models
        .iter()
        .any(|available| available.name.eq_ignore_ascii_case(model))
}

pub(crate) fn collect_config_thinking_alias_sources(
    root: &serde_norway::Mapping,
    section: &'static str,
    fallback_provider: &str,
    kind: &str,
    protocol: &str,
    available_models: &[AgentModelOption],
    sources: &mut Vec<ResolvedThinkingAliasSource>,
) -> Result<(), String> {
    let Some(providers) = yaml_mapping_value(root, section) else {
        return Ok(());
    };
    let providers = providers
        .as_sequence()
        .ok_or_else(|| format!("{section} must be an array"))?;
    for (provider_index, provider) in providers.iter().enumerate() {
        let Some(provider) = provider.as_mapping() else {
            continue;
        };
        if matches!(
            yaml_mapping_value(provider, "disabled"),
            Some(serde_norway::Value::Bool(true))
        ) {
            continue;
        }
        let provider_name =
            thinking_alias_provider_name(provider, fallback_provider, provider_index);
        let Some(models) = yaml_mapping_value(provider, "models") else {
            continue;
        };
        let models = models
            .as_sequence()
            .ok_or_else(|| format!("{section}.models must be an array"))?;
        for (model_index, model) in models.iter().enumerate() {
            let Some((upstream_model, client_model, display_name)) =
                configured_model_identity(model)
            else {
                continue;
            };
            if !thinking_alias_model_is_available(available_models, &client_model) {
                continue;
            }
            if client_model != upstream_model
                && find_thinking_alias_effort(root, &client_model, protocol).is_some()
            {
                continue;
            }
            let configured_levels = configured_model_thinking_levels(model);
            let supported_efforts = codex_catalog::resolve_platform_reasoning_levels(
                &upstream_model,
                display_name.as_deref(),
                Some(protocol),
                (!configured_levels.is_empty()).then_some(configured_levels.as_slice()),
            );
            sources.push(ResolvedThinkingAliasSource {
                source: ThinkingAliasSource {
                    id: format!("{section}:{provider_index}:{model_index}"),
                    model: client_model,
                    display_name,
                    provider: provider_name.clone(),
                    kind: kind.to_string(),
                    protocol: protocol.to_string(),
                    supported_efforts,
                },
                location: ThinkingAliasSourceLocation::ConfigModel {
                    section,
                    provider_index,
                    model_index,
                },
            });
        }
    }
    Ok(())
}

pub(crate) fn thinking_alias_provider_name(
    provider: &serde_norway::Mapping,
    fallback: &str,
    index: usize,
) -> String {
    yaml_mapping_value(provider, "name")
        .or_else(|| yaml_mapping_value(provider, "base-url"))
        .and_then(serde_norway::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("{fallback} {}", index + 1))
}

pub(crate) fn configured_model_identity(
    model: &serde_norway::Value,
) -> Option<(String, String, Option<String>)> {
    if let Some(name) = model
        .as_str()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        return Some((name.to_string(), name.to_string(), None));
    }
    let model = model.as_mapping()?;
    let name = yaml_mapping_value(model, "name")
        .and_then(serde_norway::Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())?;
    let alias = yaml_mapping_value(model, "alias")
        .and_then(serde_norway::Value::as_str)
        .map(str::trim)
        .filter(|alias| !alias.is_empty());
    let display_name = yaml_mapping_value(model, "display-name")
        .or_else(|| yaml_mapping_value(model, "display_name"))
        .and_then(serde_norway::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    Some((
        name.to_string(),
        alias.unwrap_or(name).to_string(),
        display_name,
    ))
}

pub(crate) fn configured_model_thinking_levels(model: &serde_norway::Value) -> Vec<String> {
    let Some(mapping) = model.as_mapping() else {
        return Vec::new();
    };
    yaml_mapping_value(mapping, "thinking")
        .and_then(serde_norway::Value::as_mapping)
        .and_then(|thinking| yaml_mapping_value(thinking, "levels"))
        .and_then(serde_norway::Value::as_sequence)
        .map(|levels| {
            levels
                .iter()
                .filter_map(serde_norway::Value::as_str)
                .map(str::trim)
                .map(str::to_ascii_lowercase)
                .filter(|level| !level.is_empty())
                .fold(Vec::new(), |mut acc, level| {
                    if !acc.contains(&level) {
                        acc.push(level);
                    }
                    acc
                })
        })
        .unwrap_or_default()
}

pub(crate) fn thinking_aliases_from_yaml(content: &str) -> Result<Vec<ThinkingAliasEntry>, String> {
    let document = serde_norway::from_str::<serde_norway::Value>(content)
        .map_err(|error| format!("Failed to parse core YAML config: {error}"))?;
    thinking_aliases_from_value(&document)
}

pub(crate) fn thinking_aliases_from_value(
    document: &serde_norway::Value,
) -> Result<Vec<ThinkingAliasEntry>, String> {
    let root = document
        .as_mapping()
        .ok_or_else(|| "Core config top level must be a YAML mapping".to_string())?;
    let mut entries = Vec::new();
    if let Some(oauth_aliases) = yaml_mapping_value(root, "oauth-model-alias") {
        let oauth_aliases = oauth_aliases
            .as_mapping()
            .ok_or_else(|| "oauth-model-alias must be a YAML mapping".to_string())?;
        for (channel_key, channel_entries) in oauth_aliases {
            let Some(channel_name) = channel_key.as_str() else {
                continue;
            };
            let channel_entries = channel_entries
                .as_sequence()
                .ok_or_else(|| format!("oauth-model-alias.{channel_name} must be an array"))?;
            let meta = oauth_channel_meta(channel_name);
            let protocol = meta.map(|m| m.protocol).unwrap_or(channel_name);
            let provider = meta
                .map(|m| m.provider.to_string())
                .unwrap_or_else(|| format!("{channel_name} OAuth"));
            let kind = meta
                .map(|m| m.kind.to_string())
                .unwrap_or_else(|| format!("{channel_name}-oauth"));
            for entry in channel_entries {
                let Some(mapping) = entry.as_mapping() else {
                    continue;
                };
                if !matches!(
                    yaml_mapping_value(mapping, "fork"),
                    Some(serde_norway::Value::Bool(true))
                ) {
                    continue;
                }
                let Some(source_model) = yaml_mapping_value(mapping, "name")
                    .and_then(serde_norway::Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                else {
                    continue;
                };
                let Some(alias) = yaml_mapping_value(mapping, "alias")
                    .and_then(serde_norway::Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                else {
                    continue;
                };
                if is_managed_claude_model_alias(entry, alias) {
                    continue;
                }
                let effort = find_thinking_alias_effort(root, alias, protocol);
                if effort.is_none()
                    && find_speed_alias_service_tier(root, alias, protocol).is_some()
                {
                    continue;
                }
                entries.push(ThinkingAliasEntry {
                    source_model: source_model.to_string(),
                    alias: alias.to_string(),
                    effort,
                    provider: provider.clone(),
                    kind: kind.clone(),
                });
            }
        }
    }
    for &(section, fallback_provider, kind, protocol, _) in CONFIG_ALIAS_SECTIONS {
        collect_config_thinking_alias_entries(
            root,
            section,
            fallback_provider,
            kind,
            protocol,
            &mut entries,
        )?;
    }
    entries.sort_by(|left, right| {
        left.provider
            .to_ascii_lowercase()
            .cmp(&right.provider.to_ascii_lowercase())
            .then_with(|| {
                left.alias
                    .to_ascii_lowercase()
                    .cmp(&right.alias.to_ascii_lowercase())
            })
    });
    Ok(entries)
}

pub(crate) fn speed_aliases_from_yaml(content: &str) -> Result<Vec<SpeedAliasEntry>, String> {
    let document = serde_norway::from_str::<serde_norway::Value>(content)
        .map_err(|error| format!("Failed to parse core YAML config: {error}"))?;
    speed_aliases_from_value(&document)
}

pub(crate) fn speed_aliases_from_value(
    document: &serde_norway::Value,
) -> Result<Vec<SpeedAliasEntry>, String> {
    let root = document
        .as_mapping()
        .ok_or_else(|| "Core config top level must be a YAML mapping".to_string())?;
    let mut entries = Vec::new();
    if let Some(oauth_aliases) = yaml_mapping_value(root, "oauth-model-alias") {
        let oauth_aliases = oauth_aliases
            .as_mapping()
            .ok_or_else(|| "oauth-model-alias must be a YAML mapping".to_string())?;
        if let Some(codex_aliases) = yaml_mapping_value(oauth_aliases, "codex") {
            let codex_aliases = codex_aliases
                .as_sequence()
                .ok_or_else(|| "oauth-model-alias.codex must be an array".to_string())?;
            for entry in codex_aliases {
                let Some(mapping) = entry.as_mapping() else {
                    continue;
                };
                if !matches!(
                    yaml_mapping_value(mapping, "fork"),
                    Some(serde_norway::Value::Bool(true))
                ) {
                    continue;
                }
                let Some(source_model) = yaml_mapping_value(mapping, "name")
                    .and_then(serde_norway::Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                else {
                    continue;
                };
                let Some(alias) = yaml_mapping_value(mapping, "alias")
                    .and_then(serde_norway::Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                else {
                    continue;
                };
                let Some(service_tier) = find_speed_alias_service_tier(root, alias, "codex") else {
                    continue;
                };
                entries.push(SpeedAliasEntry {
                    source_model: source_model.to_string(),
                    alias: alias.to_string(),
                    service_tier,
                    provider: "Codex OAuth".to_string(),
                    kind: "codex-oauth".to_string(),
                });
            }
        }
    }
    collect_config_speed_alias_entries(
        root,
        "codex-api-key",
        "Codex API",
        "codex-api",
        "codex",
        &mut entries,
    )?;
    collect_config_speed_alias_entries(
        root,
        "openai-compatibility",
        "OpenAI-compatible",
        "openai-compatible",
        "openai",
        &mut entries,
    )?;
    entries.sort_by(|left, right| {
        left.provider
            .to_ascii_lowercase()
            .cmp(&right.provider.to_ascii_lowercase())
            .then_with(|| {
                left.alias
                    .to_ascii_lowercase()
                    .cmp(&right.alias.to_ascii_lowercase())
            })
    });
    Ok(entries)
}

pub(crate) fn collect_config_thinking_alias_entries(
    root: &serde_norway::Mapping,
    section: &str,
    fallback_provider: &str,
    kind: &str,
    protocol: &str,
    entries: &mut Vec<ThinkingAliasEntry>,
) -> Result<(), String> {
    let Some(providers) = yaml_mapping_value(root, section) else {
        return Ok(());
    };
    let providers = providers
        .as_sequence()
        .ok_or_else(|| format!("{section} must be an array"))?;
    for (provider_index, provider) in providers.iter().enumerate() {
        let Some(provider) = provider.as_mapping() else {
            continue;
        };
        let provider_name =
            thinking_alias_provider_name(provider, fallback_provider, provider_index);
        let Some(models) = yaml_mapping_value(provider, "models") else {
            continue;
        };
        let models = models
            .as_sequence()
            .ok_or_else(|| format!("{section}.models must be an array"))?;
        for model in models {
            let Some((source_model, alias, _)) = configured_model_identity(model) else {
                continue;
            };
            if source_model == alias {
                continue;
            }
            let effort = find_thinking_alias_effort(root, &alias, protocol);
            if effort.is_none() && find_speed_alias_service_tier(root, &alias, protocol).is_some() {
                continue;
            }
            entries.push(ThinkingAliasEntry {
                source_model,
                alias,
                effort,
                provider: provider_name.clone(),
                kind: kind.to_string(),
            });
        }
    }
    Ok(())
}

pub(crate) fn collect_config_speed_alias_entries(
    root: &serde_norway::Mapping,
    section: &str,
    fallback_provider: &str,
    kind: &str,
    protocol: &str,
    entries: &mut Vec<SpeedAliasEntry>,
) -> Result<(), String> {
    let Some(providers) = yaml_mapping_value(root, section) else {
        return Ok(());
    };
    let providers = providers
        .as_sequence()
        .ok_or_else(|| format!("{section} must be an array"))?;
    for (provider_index, provider) in providers.iter().enumerate() {
        let Some(provider) = provider.as_mapping() else {
            continue;
        };
        let provider_name =
            thinking_alias_provider_name(provider, fallback_provider, provider_index);
        let Some(models) = yaml_mapping_value(provider, "models") else {
            continue;
        };
        let models = models
            .as_sequence()
            .ok_or_else(|| format!("{section}.models must be an array"))?;
        for model in models {
            let Some((source_model, alias, _)) = configured_model_identity(model) else {
                continue;
            };
            if source_model == alias {
                continue;
            }
            let Some(service_tier) = find_speed_alias_service_tier(root, &alias, protocol) else {
                continue;
            };
            entries.push(SpeedAliasEntry {
                source_model,
                alias,
                service_tier,
                provider: provider_name.clone(),
                kind: kind.to_string(),
            });
        }
    }
    Ok(())
}

pub(crate) fn extract_effort_from_payload_params(
    params: &serde_norway::Mapping,
    protocol: &str,
) -> Option<String> {
    let string_param = |key: &str| {
        yaml_mapping_value(params, key)
            .and_then(serde_norway::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_ascii_lowercase)
    };
    let budget_effort = |key: &str| match yaml_mapping_value(params, key)
        .and_then(serde_norway::Value::as_i64)
    {
        Some(0) => Some("none".to_string()),
        Some(-1) => Some("auto".to_string()),
        _ => None,
    };

    if protocol.eq_ignore_ascii_case("openai") {
        string_param("reasoning_effort").or_else(|| string_param("reasoning.effort"))
    } else if protocol.eq_ignore_ascii_case("claude") {
        string_param("output_config.effort")
            .or_else(|| string_param("reasoning.effort"))
            .or_else(|| {
                (string_param("thinking.type").as_deref() == Some("disabled"))
                    .then(|| "none".to_string())
            })
    } else if protocol.eq_ignore_ascii_case("gemini") {
        string_param("generationConfig.thinkingConfig.thinkingLevel")
            .or_else(|| budget_effort("generationConfig.thinkingConfig.thinkingBudget"))
            .or_else(|| string_param("reasoning.effort"))
    } else if protocol.eq_ignore_ascii_case("antigravity") {
        string_param("request.generationConfig.thinkingConfig.thinkingLevel")
            .or_else(|| budget_effort("request.generationConfig.thinkingConfig.thinkingBudget"))
            .or_else(|| string_param("generationConfig.thinkingConfig.thinkingLevel"))
            .or_else(|| budget_effort("generationConfig.thinkingConfig.thinkingBudget"))
            .or_else(|| string_param("reasoning.effort"))
    } else {
        string_param("reasoning.effort")
            .or_else(|| string_param("reasoning_effort"))
            .or_else(|| string_param("output_config.effort"))
    }
}

pub(crate) fn payload_params_have_thinking_override(params: &serde_norway::Mapping) -> bool {
    [
        "reasoning.effort",
        "reasoning_effort",
        "output_config.effort",
        "thinking.type",
        "generationConfig.thinkingConfig.thinkingLevel",
        "generationConfig.thinkingConfig.thinkingBudget",
        "request.generationConfig.thinkingConfig.thinkingLevel",
        "request.generationConfig.thinkingConfig.thinkingBudget",
    ]
    .into_iter()
    .any(|key| yaml_mapping_value(params, key).is_some())
}

pub(crate) fn insert_effort_payload_params(
    params_mapping: &mut serde_norway::Mapping,
    protocol: &str,
    source_model: &str,
    effort: &str,
) {
    if effort.is_empty() {
        return;
    }
    if protocol.eq_ignore_ascii_case("openai") {
        params_mapping.insert(
            yaml_key("reasoning_effort"),
            serde_norway::Value::String(effort.to_string()),
        );
        if source_model.to_ascii_lowercase().starts_with("deepseek") {
            params_mapping.insert(
                yaml_key("thinking.type"),
                serde_norway::Value::String(
                    if effort == "none" {
                        "disabled"
                    } else {
                        "enabled"
                    }
                    .to_string(),
                ),
            );
        }
    } else if protocol.eq_ignore_ascii_case("claude") {
        if effort == "none" {
            params_mapping.insert(
                yaml_key("thinking.type"),
                serde_norway::Value::String("disabled".to_string()),
            );
        } else {
            params_mapping.insert(
                yaml_key("output_config.effort"),
                serde_norway::Value::String(effort.to_string()),
            );
        }
    } else if protocol.eq_ignore_ascii_case("gemini") {
        match effort {
            "none" => {
                params_mapping.insert(
                    yaml_key("generationConfig.thinkingConfig.thinkingBudget"),
                    serde_norway::Value::Number(0.into()),
                );
            }
            "auto" => {
                params_mapping.insert(
                    yaml_key("generationConfig.thinkingConfig.thinkingBudget"),
                    serde_norway::Value::Number((-1).into()),
                );
            }
            _ => {
                params_mapping.insert(
                    yaml_key("generationConfig.thinkingConfig.thinkingLevel"),
                    serde_norway::Value::String(effort.to_string()),
                );
            }
        }
    } else if protocol.eq_ignore_ascii_case("antigravity") {
        match effort {
            "none" => {
                params_mapping.insert(
                    yaml_key("request.generationConfig.thinkingConfig.thinkingBudget"),
                    serde_norway::Value::Number(0.into()),
                );
            }
            "auto" => {
                params_mapping.insert(
                    yaml_key("request.generationConfig.thinkingConfig.thinkingBudget"),
                    serde_norway::Value::Number((-1).into()),
                );
            }
            _ => {
                params_mapping.insert(
                    yaml_key("request.generationConfig.thinkingConfig.thinkingLevel"),
                    serde_norway::Value::String(effort.to_string()),
                );
            }
        }
    } else {
        params_mapping.insert(
            yaml_key("reasoning.effort"),
            serde_norway::Value::String(effort.to_string()),
        );
    }
}

pub(crate) fn find_thinking_alias_effort(
    root: &serde_norway::Mapping,
    alias: &str,
    protocol: &str,
) -> Option<String> {
    let rules = nested_yaml_value(root, &["payload", "override"])?.as_sequence()?;
    for rule in rules {
        let Some(rule) = rule.as_mapping() else {
            continue;
        };
        let effort = yaml_mapping_value(rule, "params")
            .and_then(serde_norway::Value::as_mapping)
            .and_then(|params| extract_effort_from_payload_params(params, protocol));
        let Some(effort) = effort else {
            continue;
        };
        let Some(models) =
            yaml_mapping_value(rule, "models").and_then(serde_norway::Value::as_sequence)
        else {
            continue;
        };
        if models
            .iter()
            .any(|model| thinking_payload_model_matches(model, alias, protocol))
        {
            return Some(effort);
        }
    }
    None
}

pub(crate) fn find_speed_alias_service_tier(
    root: &serde_norway::Mapping,
    alias: &str,
    protocol: &str,
) -> Option<String> {
    let rules = nested_yaml_value(root, &["payload", "override"])?.as_sequence()?;
    for rule in rules {
        let Some(rule) = rule.as_mapping() else {
            continue;
        };
        let service_tier = yaml_mapping_value(rule, "params")
            .and_then(serde_norway::Value::as_mapping)
            .and_then(|params| yaml_mapping_value(params, "service_tier"))
            .and_then(serde_norway::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let Some(service_tier) = service_tier else {
            continue;
        };
        let Some(models) =
            yaml_mapping_value(rule, "models").and_then(serde_norway::Value::as_sequence)
        else {
            continue;
        };
        if models
            .iter()
            .any(|model| thinking_payload_model_matches(model, alias, protocol))
        {
            return Some(service_tier.to_ascii_lowercase());
        }
    }
    None
}

pub(crate) fn thinking_payload_model_matches(
    model: &serde_norway::Value,
    alias: &str,
    protocol: &str,
) -> bool {
    let Some(model) = model.as_mapping() else {
        return false;
    };
    let name_matches = yaml_mapping_value(model, "name")
        .and_then(serde_norway::Value::as_str)
        .is_some_and(|name| name.trim().eq_ignore_ascii_case(alias));
    let protocol_matches = yaml_mapping_value(model, "protocol")
        .and_then(serde_norway::Value::as_str)
        .is_some_and(|value| value.trim().eq_ignore_ascii_case(protocol));
    name_matches && protocol_matches
}

pub(crate) fn add_model_alias_to_yaml(
    content: &str,
    source: &ResolvedThinkingAliasSource,
    alias: &str,
    effort: &str,
    fast: bool,
) -> Result<String, String> {
    let mut document = yaml_serde_edit::YamlValue::parse(content)
        .map_err(|error| format!("Failed to parse core YAML config: {error}"))?;
    let mut updated = document.get().clone();
    let root = updated
        .as_mapping_mut()
        .ok_or_else(|| "Core config top level must be a YAML mapping".to_string())?;

    if configured_model_alias_exists(root, alias) {
        return Err(format!("Alias model {alias} already exists"));
    }

    match &source.location {
        ThinkingAliasSourceLocation::OauthChannel { channel } => {
            append_oauth_channel_model_alias(root, channel, &source.source.model, alias)?;
        }
        ThinkingAliasSourceLocation::ConfigModel {
            section,
            provider_index,
            model_index,
        } => append_config_thinking_alias(
            root,
            section,
            *provider_index,
            *model_index,
            &source.source.model,
            alias,
            effort,
        )?,
    }

    remove_thinking_payload_model(root, alias)?;
    if effort.is_empty() && !fast {
        return render_updated_core_yaml(&mut document, updated);
    }
    let shared_with_openai = alias_shared_with_openai_compatibility(root, alias);
    let payload = root
        .entry(yaml_key("payload"))
        .or_insert_with(|| serde_norway::Value::Mapping(serde_norway::Mapping::new()))
        .as_mapping_mut()
        .ok_or_else(|| "payload must be a YAML mapping".to_string())?;
    let override_rules = payload
        .entry(yaml_key("override"))
        .or_insert_with(|| serde_norway::Value::Sequence(Vec::new()))
        .as_sequence_mut()
        .ok_or_else(|| "payload.override must be an array".to_string())?;

    let mut model_mapping = serde_norway::Mapping::new();
    model_mapping.insert(
        yaml_key("name"),
        serde_norway::Value::String(alias.to_string()),
    );
    model_mapping.insert(
        yaml_key("protocol"),
        serde_norway::Value::String(source.source.protocol.clone()),
    );
    let mut params_mapping = serde_norway::Mapping::new();
    insert_effort_payload_params(
        &mut params_mapping,
        &source.source.protocol,
        &source.source.model,
        effort,
    );
    if fast {
        params_mapping.insert(
            yaml_key("service_tier"),
            serde_norway::Value::String("priority".to_string()),
        );
    }
    let mut models_seq = vec![serde_norway::Value::Mapping(model_mapping)];
    if fast
        && matches!(&source.location, ThinkingAliasSourceLocation::OauthChannel { channel } if channel == "codex")
        && !shared_with_openai
    {
        models_seq.push(codex_compact_payload_model(alias));
    }
    let mut rule_mapping = serde_norway::Mapping::new();
    rule_mapping.insert(
        yaml_key("models"),
        serde_norway::Value::Sequence(models_seq),
    );
    rule_mapping.insert(
        yaml_key("params"),
        serde_norway::Value::Mapping(params_mapping),
    );
    override_rules.push(serde_norway::Value::Mapping(rule_mapping));

    render_updated_core_yaml(&mut document, updated)
}

pub(crate) fn add_speed_alias_to_yaml(
    content: &str,
    source: &ResolvedThinkingAliasSource,
    alias: &str,
) -> Result<String, String> {
    let mut document = yaml_serde_edit::YamlValue::parse(content)
        .map_err(|error| format!("Failed to parse core YAML config: {error}"))?;
    let mut updated = document.get().clone();
    let root = updated
        .as_mapping_mut()
        .ok_or_else(|| "Core config top level must be a YAML mapping".to_string())?;

    if configured_model_alias_exists(root, alias) {
        return Err(format!("Alias model {alias} already exists"));
    }

    match &source.location {
        ThinkingAliasSourceLocation::OauthChannel { channel } => {
            append_oauth_channel_model_alias(root, channel, &source.source.model, alias)?;
        }
        ThinkingAliasSourceLocation::ConfigModel {
            section,
            provider_index,
            model_index,
        } => append_config_speed_alias(
            root,
            section,
            *provider_index,
            *model_index,
            &source.source.model,
            alias,
        )?,
    }

    remove_speed_payload_model(root, alias)?;
    let shared_with_openai = alias_shared_with_openai_compatibility(root, alias);
    let payload = root
        .entry(yaml_key("payload"))
        .or_insert_with(|| serde_norway::Value::Mapping(serde_norway::Mapping::new()))
        .as_mapping_mut()
        .ok_or_else(|| "payload must be a YAML mapping".to_string())?;
    let override_rules = payload
        .entry(yaml_key("override"))
        .or_insert_with(|| serde_norway::Value::Sequence(Vec::new()))
        .as_sequence_mut()
        .ok_or_else(|| "payload.override must be an array".to_string())?;

    let mut model_mapping = serde_norway::Mapping::new();
    model_mapping.insert(
        yaml_key("name"),
        serde_norway::Value::String(alias.to_string()),
    );
    model_mapping.insert(
        yaml_key("protocol"),
        serde_norway::Value::String(source.source.protocol.clone()),
    );
    let mut params_mapping = serde_norway::Mapping::new();
    params_mapping.insert(
        yaml_key("service_tier"),
        serde_norway::Value::String("priority".to_string()),
    );
    let mut models_seq = vec![serde_norway::Value::Mapping(model_mapping)];
    if matches!(&source.location, ThinkingAliasSourceLocation::OauthChannel { channel } if channel == "codex")
        && !shared_with_openai
    {
        models_seq.push(codex_compact_payload_model(alias));
    }
    let mut rule_mapping = serde_norway::Mapping::new();
    rule_mapping.insert(
        yaml_key("models"),
        serde_norway::Value::Sequence(models_seq),
    );
    rule_mapping.insert(
        yaml_key("params"),
        serde_norway::Value::Mapping(params_mapping),
    );
    override_rules.push(serde_norway::Value::Mapping(rule_mapping));

    render_updated_core_yaml(&mut document, updated)
}

fn codex_compact_payload_model(alias: &str) -> serde_norway::Value {
    let mut compact = serde_norway::Mapping::new();
    compact.insert(
        yaml_key("name"),
        serde_norway::Value::String(alias.to_string()),
    );
    compact.insert(
        yaml_key("protocol"),
        serde_norway::Value::String("openai-response".to_string()),
    );
    compact.insert(
        yaml_key("from-protocol"),
        serde_norway::Value::String("responses".to_string()),
    );
    serde_norway::Value::Mapping(compact)
}

fn alias_shared_with_openai_compatibility(root: &serde_norway::Mapping, alias: &str) -> bool {
    yaml_mapping_value(root, "openai-compatibility")
        .and_then(serde_norway::Value::as_sequence)
        .into_iter()
        .flatten()
        .filter_map(serde_norway::Value::as_mapping)
        .filter_map(|provider| yaml_mapping_value(provider, "models"))
        .filter_map(serde_norway::Value::as_sequence)
        .flatten()
        .filter_map(configured_model_identity)
        .any(|(_, name, _)| name.eq_ignore_ascii_case(alias))
}

pub(crate) fn append_oauth_channel_model_alias(
    root: &mut serde_norway::Mapping,
    channel: &str,
    source_model: &str,
    alias: &str,
) -> Result<(), String> {
    let oauth_aliases = root
        .entry(yaml_key("oauth-model-alias"))
        .or_insert_with(|| serde_norway::Value::Mapping(serde_norway::Mapping::new()))
        .as_mapping_mut()
        .ok_or_else(|| "oauth-model-alias must be a YAML mapping".to_string())?;
    let channel_aliases = oauth_aliases
        .entry(yaml_key(channel))
        .or_insert_with(|| serde_norway::Value::Sequence(Vec::new()))
        .as_sequence_mut()
        .ok_or_else(|| format!("oauth-model-alias.{channel} must be an array"))?;
    let mut alias_mapping = serde_norway::Mapping::new();
    alias_mapping.insert(
        yaml_key("name"),
        serde_norway::Value::String(source_model.to_string()),
    );
    alias_mapping.insert(
        yaml_key("alias"),
        serde_norway::Value::String(alias.to_string()),
    );
    alias_mapping.insert(yaml_key("fork"), serde_norway::Value::Bool(true));
    channel_aliases.push(serde_norway::Value::Mapping(alias_mapping));
    Ok(())
}

pub(crate) fn append_config_thinking_alias(
    root: &mut serde_norway::Mapping,
    section: &str,
    provider_index: usize,
    model_index: usize,
    expected_model: &str,
    alias: &str,
    effort: &str,
) -> Result<(), String> {
    let providers = yaml_mapping_value_mut(root, section)
        .and_then(serde_norway::Value::as_sequence_mut)
        .ok_or_else(|| format!("{section} must be an array"))?;
    let provider = providers
        .get_mut(provider_index)
        .and_then(serde_norway::Value::as_mapping_mut)
        .ok_or_else(|| "Model provider has changed; refresh and try again".to_string())?;
    let models = yaml_mapping_value_mut(provider, "models")
        .and_then(serde_norway::Value::as_sequence_mut)
        .ok_or_else(|| format!("{section}.models must be an array"))?;
    let source = models
        .get(model_index)
        .cloned()
        .ok_or_else(|| "Source model has changed; refresh and try again".to_string())?;
    let (_, current_model, _) =
        configured_model_identity(&source).ok_or_else(|| "Source model config format is invalid".to_string())?;
    if !current_model.eq_ignore_ascii_case(expected_model) {
        return Err("Source model has changed; refresh and try again".to_string());
    }
    let mut alias_model = source.as_mapping().cloned().unwrap_or_else(|| {
        let mut mapping = serde_norway::Mapping::new();
        if let Some(name) = source.as_str() {
            mapping.insert(
                yaml_key("name"),
                serde_norway::Value::String(name.to_string()),
            );
        }
        mapping
    });
    alias_model.insert(
        yaml_key("alias"),
        serde_norway::Value::String(alias.to_string()),
    );
    if !effort.is_empty() {
        if let Some(display_name) = yaml_mapping_value(&alias_model, "display-name")
            .and_then(serde_norway::Value::as_str)
            .map(str::to_string)
        {
            alias_model.insert(
                yaml_key("display-name"),
                serde_norway::Value::String(format!("{display_name} ({effort})")),
            );
        }
        let thinking = alias_model
            .entry(yaml_key("thinking"))
            .or_insert_with(|| serde_norway::Value::Mapping(serde_norway::Mapping::new()))
            .as_mapping_mut()
            .ok_or_else(|| "Model thinking field must be a mapping".to_string())?;
        thinking.insert(
            yaml_key("levels"),
            serde_norway::Value::Sequence(vec![serde_norway::Value::String(effort.to_string())]),
        );
    }
    models.push(serde_norway::Value::Mapping(alias_model));
    Ok(())
}

pub(crate) fn append_config_speed_alias(
    root: &mut serde_norway::Mapping,
    section: &str,
    provider_index: usize,
    model_index: usize,
    expected_model: &str,
    alias: &str,
) -> Result<(), String> {
    let providers = yaml_mapping_value_mut(root, section)
        .and_then(serde_norway::Value::as_sequence_mut)
        .ok_or_else(|| format!("{section} must be an array"))?;
    let provider = providers
        .get_mut(provider_index)
        .and_then(serde_norway::Value::as_mapping_mut)
        .ok_or_else(|| "Model provider has changed; refresh and try again".to_string())?;
    let models = yaml_mapping_value_mut(provider, "models")
        .and_then(serde_norway::Value::as_sequence_mut)
        .ok_or_else(|| format!("{section}.models must be an array"))?;
    let source = models
        .get(model_index)
        .cloned()
        .ok_or_else(|| "Source model has changed; refresh and try again".to_string())?;
    let (_, current_model, _) =
        configured_model_identity(&source).ok_or_else(|| "Source model config format is invalid".to_string())?;
    if !current_model.eq_ignore_ascii_case(expected_model) {
        return Err("Source model has changed; refresh and try again".to_string());
    }
    let mut alias_model = source.as_mapping().cloned().unwrap_or_else(|| {
        let mut mapping = serde_norway::Mapping::new();
        if let Some(name) = source.as_str() {
            mapping.insert(
                yaml_key("name"),
                serde_norway::Value::String(name.to_string()),
            );
        }
        mapping
    });
    alias_model.insert(
        yaml_key("alias"),
        serde_norway::Value::String(alias.to_string()),
    );
    if let Some(display_name) = yaml_mapping_value(&alias_model, "display-name")
        .and_then(serde_norway::Value::as_str)
        .map(str::to_string)
    {
        alias_model.insert(
            yaml_key("display-name"),
            serde_norway::Value::String(format!("{display_name} (Fast)")),
        );
    }
    models.push(serde_norway::Value::Mapping(alias_model));
    Ok(())
}

pub(crate) fn remove_thinking_alias_from_yaml(
    content: &str,
    alias: &str,
) -> Result<String, String> {
    let mut document = yaml_serde_edit::YamlValue::parse(content)
        .map_err(|error| format!("Failed to parse core YAML config: {error}"))?;
    let mut updated = document.get().clone();
    let root = updated
        .as_mapping_mut()
        .ok_or_else(|| "Core config top level must be a YAML mapping".to_string())?;
    let mut removed = false;
    let mut remove_oauth_section = false;
    if let Some(oauth_aliases) = yaml_mapping_value_mut(root, "oauth-model-alias") {
        let oauth_aliases = oauth_aliases
            .as_mapping_mut()
            .ok_or_else(|| "oauth-model-alias must be a YAML mapping".to_string())?;
        let mut empty_channels = Vec::new();
        for (channel_key, entries) in oauth_aliases.iter_mut() {
            let channel_name = channel_key.as_str().unwrap_or("unknown");
            let entries = entries
                .as_sequence_mut()
                .ok_or_else(|| format!("oauth-model-alias.{channel_name} must be an array"))?;
            let before = entries.len();
            entries.retain(|entry| {
                let matches = entry
                    .as_mapping()
                    .and_then(|mapping| yaml_mapping_value(mapping, "alias"))
                    .and_then(serde_norway::Value::as_str)
                    .is_some_and(|value| value.trim().eq_ignore_ascii_case(alias));
                if matches {
                    removed = true;
                }
                !matches
            });
            if entries.len() != before && entries.is_empty() {
                empty_channels.push(channel_key.clone());
            }
        }
        for channel_key in empty_channels {
            oauth_aliases.remove(&channel_key);
        }
        remove_oauth_section = oauth_aliases.is_empty();
    }
    for &(section, _, _, protocol, _) in CONFIG_ALIAS_SECTIONS {
        removed |= remove_config_thinking_alias(root, section, protocol, alias)?;
    }
    if !removed {
        return Err(format!("Alias model {alias} does not exist; refresh and try again"));
    }
    if remove_oauth_section {
        root.remove(yaml_key("oauth-model-alias"));
    }
    remove_thinking_payload_model(root, alias)?;
    remove_speed_payload_model(root, alias)?;
    render_updated_core_yaml(&mut document, updated)
}

pub(crate) fn remove_speed_alias_from_yaml(content: &str, alias: &str) -> Result<String, String> {
    let mut document = yaml_serde_edit::YamlValue::parse(content)
        .map_err(|error| format!("Failed to parse core YAML config: {error}"))?;
    let mut updated = document.get().clone();
    let root = updated
        .as_mapping_mut()
        .ok_or_else(|| "Core config top level must be a YAML mapping".to_string())?;
    let mut removed = false;
    let mut remove_oauth_section = false;
    if let Some(oauth_aliases) = yaml_mapping_value_mut(root, "oauth-model-alias") {
        let oauth_aliases = oauth_aliases
            .as_mapping_mut()
            .ok_or_else(|| "oauth-model-alias must be a YAML mapping".to_string())?;
        if let Some(codex_aliases) = yaml_mapping_value_mut(oauth_aliases, "codex") {
            let codex_aliases = codex_aliases
                .as_sequence_mut()
                .ok_or_else(|| "oauth-model-alias.codex must be an array".to_string())?;
            codex_aliases.retain(|entry| {
                let matches = entry
                    .as_mapping()
                    .and_then(|mapping| yaml_mapping_value(mapping, "alias"))
                    .and_then(serde_norway::Value::as_str)
                    .is_some_and(|value| value.trim().eq_ignore_ascii_case(alias));
                if matches {
                    removed = true;
                }
                !matches
            });
            if codex_aliases.is_empty() {
                oauth_aliases.remove(yaml_key("codex"));
            }
        }
        remove_oauth_section = oauth_aliases.is_empty();
    }
    removed |= remove_config_speed_alias(root, "codex-api-key", "codex", alias)?;
    removed |= remove_config_speed_alias(root, "openai-compatibility", "openai", alias)?;
    if !removed {
        return Err(format!("Alias model {alias} does not exist; refresh and try again"));
    }
    if remove_oauth_section {
        root.remove(yaml_key("oauth-model-alias"));
    }
    remove_speed_payload_model(root, alias)?;
    render_updated_core_yaml(&mut document, updated)
}

pub(crate) fn configured_model_alias_exists(root: &serde_norway::Mapping, alias: &str) -> bool {
    let oauth_exists = yaml_mapping_value(root, "oauth-model-alias")
        .and_then(serde_norway::Value::as_mapping)
        .is_some_and(|channels| {
            channels.values().any(|entries| {
                entries.as_sequence().is_some_and(|entries| {
                    entries.iter().any(|entry| {
                        entry
                            .as_mapping()
                            .and_then(|mapping| yaml_mapping_value(mapping, "alias"))
                            .and_then(serde_norway::Value::as_str)
                            .is_some_and(|value| value.trim().eq_ignore_ascii_case(alias))
                    })
                })
            })
        });
    oauth_exists
        || MODEL_ALIAS_CONFIG_SECTIONS
            .iter()
            .copied()
            .filter_map(|section| yaml_mapping_value(root, section))
            .filter_map(serde_norway::Value::as_sequence)
            .flatten()
            .filter_map(serde_norway::Value::as_mapping)
            .filter_map(|provider| yaml_mapping_value(provider, "models"))
            .filter_map(serde_norway::Value::as_sequence)
            .flatten()
            .filter_map(|model| configured_model_identity(model).map(|(_, alias, _)| alias))
            .any(|value| value.eq_ignore_ascii_case(alias))
}

pub(crate) fn remove_config_thinking_alias(
    root: &mut serde_norway::Mapping,
    section: &str,
    protocol: &str,
    alias: &str,
) -> Result<bool, String> {
    if find_thinking_alias_effort(root, alias, protocol).is_none()
        && find_speed_alias_service_tier(root, alias, protocol).is_some()
    {
        return Ok(false);
    }
    let Some(providers) = yaml_mapping_value_mut(root, section) else {
        return Ok(false);
    };
    let providers = providers
        .as_sequence_mut()
        .ok_or_else(|| format!("{section} must be an array"))?;
    let mut removed = false;
    for provider in providers {
        let Some(provider) = provider.as_mapping_mut() else {
            continue;
        };
        let Some(models) = yaml_mapping_value_mut(provider, "models") else {
            continue;
        };
        let models = models
            .as_sequence_mut()
            .ok_or_else(|| format!("{section}.models must be an array"))?;
        models.retain(|model| {
            let matches = configured_model_identity(model)
                .map(|(source, model_alias, _)| {
                    source != model_alias && model_alias.eq_ignore_ascii_case(alias)
                })
                .unwrap_or(false);
            removed |= matches;
            !matches
        });
    }
    Ok(removed)
}

pub(crate) fn remove_config_speed_alias(
    root: &mut serde_norway::Mapping,
    section: &str,
    protocol: &str,
    alias: &str,
) -> Result<bool, String> {
    if find_speed_alias_service_tier(root, alias, protocol).is_none() {
        return Ok(false);
    }
    let Some(providers) = yaml_mapping_value_mut(root, section) else {
        return Ok(false);
    };
    let providers = providers
        .as_sequence_mut()
        .ok_or_else(|| format!("{section} must be an array"))?;
    let mut removed = false;
    for provider in providers {
        let Some(provider) = provider.as_mapping_mut() else {
            continue;
        };
        let Some(models) = yaml_mapping_value_mut(provider, "models") else {
            continue;
        };
        let models = models
            .as_sequence_mut()
            .ok_or_else(|| format!("{section}.models must be an array"))?;
        models.retain(|model| {
            let matches = configured_model_identity(model)
                .map(|(source, model_alias, _)| {
                    source != model_alias && model_alias.eq_ignore_ascii_case(alias)
                })
                .unwrap_or(false);
            removed |= matches;
            !matches
        });
    }
    Ok(removed)
}

pub(crate) fn remove_thinking_payload_model(
    root: &mut serde_norway::Mapping,
    alias: &str,
) -> Result<(), String> {
    let mut remove_payload_section = false;
    if let Some(payload) = yaml_mapping_value_mut(root, "payload") {
        let payload = payload
            .as_mapping_mut()
            .ok_or_else(|| "payload must be a YAML mapping".to_string())?;
        if let Some(override_rules) = yaml_mapping_value_mut(payload, "override") {
            let override_rules = override_rules
                .as_sequence_mut()
                .ok_or_else(|| "payload.override must be an array".to_string())?;
            let mut next_rules = Vec::with_capacity(override_rules.len());
            for mut rule in std::mem::take(override_rules) {
                let mut removed_from_rule = false;
                let mut models_empty = false;
                if let Some(rule_mapping) = rule.as_mapping_mut() {
                    let has_effort = yaml_mapping_value(rule_mapping, "params")
                        .and_then(serde_norway::Value::as_mapping)
                        .is_some_and(payload_params_have_thinking_override);
                    if has_effort {
                        if let Some(models) = yaml_mapping_value_mut(rule_mapping, "models") {
                            let models = models
                                .as_sequence_mut()
                                .ok_or_else(|| "payload.override.models must be an array".to_string())?;
                            let before = models.len();
                            models.retain(|model| {
                                !ALL_ALIAS_PROTOCOLS
                                    .iter()
                                    .any(|protocol| thinking_payload_model_matches(model, alias, protocol))
                                    && !thinking_payload_model_matches(model, alias, "openai-response")
                            });
                            removed_from_rule = models.len() != before;
                            models_empty = models.is_empty();
                        }
                    }
                }
                if !(removed_from_rule && models_empty) {
                    next_rules.push(rule);
                }
            }
            *override_rules = next_rules;
            if override_rules.is_empty() {
                payload.remove(yaml_key("override"));
            }
        }
        remove_payload_section = payload.is_empty();
    }
    if remove_payload_section {
        root.remove(yaml_key("payload"));
    }
    Ok(())
}

pub(crate) fn remove_speed_payload_model(
    root: &mut serde_norway::Mapping,
    alias: &str,
) -> Result<(), String> {
    let mut remove_payload_section = false;
    if let Some(payload) = yaml_mapping_value_mut(root, "payload") {
        let payload = payload
            .as_mapping_mut()
            .ok_or_else(|| "payload must be a YAML mapping".to_string())?;
        if let Some(override_rules) = yaml_mapping_value_mut(payload, "override") {
            let override_rules = override_rules
                .as_sequence_mut()
                .ok_or_else(|| "payload.override must be an array".to_string())?;
            let mut next_rules = Vec::with_capacity(override_rules.len());
            for mut rule in std::mem::take(override_rules) {
                let mut removed_from_rule = false;
                let mut models_empty = false;
                if let Some(rule_mapping) = rule.as_mapping_mut() {
                    let has_speed = yaml_mapping_value(rule_mapping, "params")
                        .and_then(serde_norway::Value::as_mapping)
                        .is_some_and(|params| yaml_mapping_value(params, "service_tier").is_some());
                    if has_speed {
                        if let Some(models) = yaml_mapping_value_mut(rule_mapping, "models") {
                            let models = models
                                .as_sequence_mut()
                                .ok_or_else(|| "payload.override.models must be an array".to_string())?;
                            let before = models.len();
                            models.retain(|model| {
                                !thinking_payload_model_matches(model, alias, "codex")
                                    && !thinking_payload_model_matches(model, alias, "openai")
                                    && !thinking_payload_model_matches(model, alias, "openai-response")
                            });
                            removed_from_rule = models.len() != before;
                            models_empty = models.is_empty();
                        }
                    }
                }
                if !(removed_from_rule && models_empty) {
                    next_rules.push(rule);
                }
            }
            *override_rules = next_rules;
            if override_rules.is_empty() {
                payload.remove(yaml_key("override"));
            }
        }
        remove_payload_section = payload.is_empty();
    }
    if remove_payload_section {
        root.remove(yaml_key("payload"));
    }
    Ok(())
}

pub(crate) fn render_updated_core_yaml(
    document: &mut yaml_serde_edit::YamlValue,
    updated: serde_norway::Value,
) -> Result<String, String> {
    document.set(updated);
    let rendered = expand_top_level_flow_style_collections(&document.get_string(), document.get())?;
    let rendered = indent_indentationless_yaml_sequences(&rendered);
    serde_norway::from_str::<serde_norway::Value>(&rendered)
        .map_err(|error| format!("Failed to validate updated core config: {error}"))?;
    Ok(rendered)
}

pub(crate) fn expand_top_level_flow_style_collections(
    content: &str,
    document: &serde_norway::Value,
) -> Result<String, String> {
    let root = document
        .as_mapping()
        .ok_or_else(|| "Core config top level must be a YAML mapping".to_string())?;
    let mut rendered = content.to_string();
    for (key, value) in root {
        let Some(key) = key.as_str() else {
            continue;
        };
        let is_non_empty_collection = match value {
            serde_norway::Value::Mapping(mapping) => !mapping.is_empty(),
            serde_norway::Value::Sequence(sequence) => !sequence.is_empty(),
            _ => false,
        };
        if !is_non_empty_collection || !top_level_yaml_entry_uses_flow_style(&rendered, key) {
            continue;
        }
        let mut wrapper = serde_norway::Mapping::new();
        wrapper.insert(yaml_key(key), value.clone());
        let block = serde_norway::to_string(&serde_norway::Value::Mapping(wrapper))
            .map_err(|error| format!("Failed to format core YAML config: {error}"))?;
        rendered = replace_top_level_yaml_block(&rendered, key, &block);
    }
    Ok(rendered)
}

pub(crate) fn top_level_yaml_entry_uses_flow_style(content: &str, key: &str) -> bool {
    let prefix = format!("{key}:");
    yaml_line_ranges(content).into_iter().any(|range| {
        let line = yaml_line_content(content, range);
        if line.chars().next().is_some_and(char::is_whitespace) {
            return false;
        }
        line.strip_prefix(&prefix)
            .map(str::trim_start)
            .is_some_and(|value| value.starts_with('[') || value.starts_with('{'))
    })
}

pub(crate) fn indent_indentationless_yaml_sequences(content: &str) -> String {
    let mut lines = content
        .split_inclusive('\n')
        .map(str::to_string)
        .collect::<Vec<_>>();
    if !content.is_empty() && !content.ends_with('\n') && lines.is_empty() {
        lines.push(content.to_string());
    }

    loop {
        let mut range_to_indent = None;
        for key_index in 0..lines.len() {
            let key_line = lines[key_index].trim_end_matches(['\r', '\n']);
            let key_trimmed = key_line.trim_start_matches(' ');
            if key_trimmed.is_empty()
                || key_trimmed.starts_with('#')
                || key_trimmed.starts_with('-')
                || !key_trimmed.ends_with(':')
            {
                continue;
            }
            let parent_indent = key_line.len() - key_trimmed.len();
            let Some(first_item) = ((key_index + 1)..lines.len()).find(|index| {
                let line = lines[*index].trim_end_matches(['\r', '\n']).trim();
                !line.is_empty() && !line.starts_with('#')
            }) else {
                continue;
            };
            let first_line = lines[first_item].trim_end_matches(['\r', '\n']);
            let first_trimmed = first_line.trim_start_matches(' ');
            let first_indent = first_line.len() - first_trimmed.len();
            if first_indent != parent_indent
                || !is_indentationless_yaml_sequence_item(first_trimmed)
            {
                continue;
            }

            let mut end = first_item;
            while end < lines.len() {
                let line = lines[end].trim_end_matches(['\r', '\n']);
                let trimmed = line.trim_start_matches(' ');
                if !trimmed.is_empty() {
                    let indent = line.len() - trimmed.len();
                    if indent < parent_indent
                        || (indent == parent_indent
                            && !is_indentationless_yaml_sequence_item(trimmed))
                    {
                        break;
                    }
                }
                end += 1;
            }
            range_to_indent = Some((first_item, end));
            break;
        }

        let Some((start, end)) = range_to_indent else {
            break;
        };
        for line in &mut lines[start..end] {
            if !line.trim().is_empty() {
                line.insert_str(0, "  ");
            }
        }
    }
    lines.concat()
}

pub(crate) fn truncate_for_error(value: &str) -> String {
    const LIMIT: usize = 240;
    let trimmed = value.trim();
    if trimmed.chars().count() <= LIMIT {
        return trimmed.to_string();
    }
    let shortened: String = trimmed.chars().take(LIMIT).collect();
    format!("{shortened}…")
}

pub(crate) fn open_external_url_inner(app: &tauri::AppHandle, url: &str) -> Result<(), String> {
    let url = url.trim();
    if url.is_empty() {
        return Err("Link is empty".to_string());
    }
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err("Only http/https links can be opened".to_string());
    }

    app.opener()
        .open_url(url, None::<&str>)
        .map_err(|err| format!("Failed to open browser: {err}"))
}
