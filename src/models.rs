//! Model selection: `provider/model-id` strings and the fallback chain.
//!
//! Strands resolves a bare string as a Bedrock id only, so the provider prefix is handled here
//! and turned into the matching Strands model type.

use std::sync::Arc;

use anyhow::{Context, Result, bail};
use strands::ModelSource;
use strands::models::Model;
use strands::models::routing::{ModelRouter, ModelRouterOptions, RoutingCandidate, RoutingCandidateOptions};

use crate::config::{Config, ModelsConfig, ProviderConfig, ProviderKind, secret};

/// `provider/model-id` split at the first slash, so ids may contain slashes themselves
/// (`openrouter/meta/llama-4`).
pub fn split_spec(spec: &str) -> Result<(&str, &str)> {
    match spec.split_once('/') {
        Some((provider, id)) if !provider.is_empty() && !id.is_empty() => Ok((provider, id)),
        _ => bail!("invalid model `{spec}`: use provider/model-id, e.g. anthropic/claude-sonnet-5-6"),
    }
}

fn builtin(name: &str) -> Option<ProviderConfig> {
    let kind = match name {
        "anthropic" => ProviderKind::Anthropic,
        "openai" => ProviderKind::Openai,
        "bedrock" => ProviderKind::Bedrock,
        "mantle" => ProviderKind::Mantle,
        _ => return None,
    };
    Some(ProviderConfig {
        kind,
        base_url: None,
        api_key_env: None,
        region: None,
    })
}

fn provider(config: &Config, name: &str) -> Result<ProviderConfig> {
    if let Some(custom) = config.providers.get(name) {
        return Ok(custom.clone());
    }
    builtin(name).with_context(|| {
        let mut known: Vec<&str> = vec!["anthropic", "openai", "bedrock", "mantle"];
        known.extend(config.providers.keys().map(String::as_str));
        format!("unknown provider `{name}` (available: {})", known.join(", "))
    })
}

/// Checks a spec without building a client: the syntax and that the provider exists and is
/// compiled in.
pub fn check(config: &Config, spec: &str) -> Result<()> {
    let (name, _) = split_spec(spec)?;
    ensure_compiled(provider(config, name)?.kind)
}

/// The agent's model: `main` alone, or a router that fails over along the fallback chain.
pub fn source(config: &Config, main: &str) -> Result<ModelSource> {
    let primary = build(config, main)?;
    let fallbacks: Vec<&String> = config
        .models
        .fallback
        .iter()
        .filter(|spec| spec.as_str() != main)
        .collect();
    if fallbacks.is_empty() {
        return Ok(ModelSource::Model(primary));
    }
    let mut candidates = vec![candidate(main, primary)];
    for spec in fallbacks {
        candidates.push(candidate(spec, build(config, spec)?));
    }
    let router = ModelRouter::new(candidates, ModelRouterOptions::default())
        .map_err(|error| anyhow::anyhow!("invalid fallback chain: {error}"))?;
    Ok(ModelSource::Router(router))
}

/// Builds the Strands model for `spec`.
pub fn build(config: &Config, spec: &str) -> Result<Arc<dyn Model>> {
    let (name, id) = split_spec(spec)?;
    let provider = provider(config, name)?;
    build_with(&config.models, name, &provider, id).with_context(|| format!("cannot create model `{spec}`"))
}

#[allow(
    unused_variables,
    reason = "which arguments are used depends on the enabled providers"
)]
fn build_with(cfg: &ModelsConfig, provider_name: &str, provider: &ProviderConfig, id: &str) -> Result<Arc<dyn Model>> {
    ensure_compiled(provider.kind)?;
    match provider.kind {
        #[cfg(feature = "anthropic")]
        ProviderKind::Anthropic => {
            use strands::models::anthropic::{AnthropicClientConfig, AnthropicModel, AnthropicModelOptions};
            let options = AnthropicModelOptions {
                model_id: Some(id.to_owned()),
                max_tokens: cfg.max_tokens,
                temperature: cfg.temperature,
                context_window_limit: cfg.context_window,
                api_key: api_key(provider, provider_name)?,
                client_config: provider.base_url.clone().map(|base_url| AnthropicClientConfig {
                    base_url: Some(base_url),
                    ..AnthropicClientConfig::default()
                }),
                ..AnthropicModelOptions::default()
            };
            Ok(Arc::new(AnthropicModel::new(options).map_err(strands_error)?))
        }
        #[cfg(feature = "openai")]
        ProviderKind::Openai | ProviderKind::OpenaiChat => {
            use strands::models::openai::{OpenAIApi, OpenAIClientConfig, OpenAIModel, OpenAIModelOptions};
            let chat = provider.kind == ProviderKind::OpenaiChat;
            let mut key = api_key(provider, provider_name)?;
            // Local servers usually take any key, but the client insists on having one.
            if key.is_none() && provider.api_key_env.is_none() && provider.base_url.is_some() {
                key = Some("not-needed".to_owned());
            }
            let options = OpenAIModelOptions {
                api: if chat { OpenAIApi::Chat } else { OpenAIApi::Responses },
                model_id: Some(id.to_owned()),
                max_tokens: cfg.max_tokens,
                temperature: cfg.temperature,
                context_window_limit: cfg.context_window,
                api_key: key.map(Into::into),
                client_config: provider.base_url.clone().map(|base_url| OpenAIClientConfig {
                    base_url: Some(base_url),
                    ..OpenAIClientConfig::default()
                }),
                ..OpenAIModelOptions::default()
            };
            Ok(Arc::new(OpenAIModel::new(options).map_err(strands_error)?))
        }
        #[cfg(feature = "bedrock")]
        ProviderKind::Bedrock => {
            use strands::models::bedrock::BedrockModel;
            let model = BedrockModel::builder()
                .model_id(id)
                .maybe_region(provider.region.clone())
                .maybe_max_tokens(cfg.max_tokens)
                .maybe_temperature(cfg.temperature)
                .build();
            Ok(Arc::new(model))
        }
        #[cfg(feature = "mantle")]
        ProviderKind::Mantle => {
            use strands::models::openai::{BedrockMantleConfig, OpenAIModel, OpenAIModelOptions};
            let options = OpenAIModelOptions {
                model_id: Some(id.to_owned()),
                max_tokens: cfg.max_tokens,
                temperature: cfg.temperature,
                context_window_limit: cfg.context_window,
                ..OpenAIModelOptions::default()
            };
            let mantle = match &provider.region {
                Some(region) => BedrockMantleConfig::builder().region(region.as_str()).build(),
                None => BedrockMantleConfig::builder().build(),
            };
            Ok(Arc::new(
                OpenAIModel::bedrock_mantle(options, mantle).map_err(strands_error)?,
            ))
        }
        #[allow(unreachable_patterns, reason = "reached only when a provider is compiled out")]
        other => bail!("provider {other:?} is not compiled into this binary"),
    }
}

fn candidate(name: &str, model: Arc<dyn Model>) -> RoutingCandidate {
    RoutingCandidate::new(RoutingCandidateOptions::new(model).with_name(name))
}

/// Strands errors are not `Sync`, so they cannot become `anyhow` errors by `?` alone.
pub(crate) fn strands_error(error: strands::Error) -> anyhow::Error {
    anyhow::anyhow!("{error}")
}

#[allow(dead_code, reason = "unused when every keyed provider is compiled out")]
fn api_key(provider: &ProviderConfig, provider_name: &str) -> Result<Option<String>> {
    // Without a configured variable the SDK reads its standard one (ANTHROPIC_API_KEY,
    // OPENAI_API_KEY).
    provider
        .api_key_env
        .as_deref()
        .map(|var| secret(var, &format!("key for provider `{provider_name}`")))
        .transpose()
}

fn ensure_compiled(kind: ProviderKind) -> Result<()> {
    let (enabled, feature) = match kind {
        ProviderKind::Anthropic => (cfg!(feature = "anthropic"), "anthropic"),
        ProviderKind::Openai | ProviderKind::OpenaiChat => (cfg!(feature = "openai"), "openai"),
        ProviderKind::Bedrock => (cfg!(feature = "bedrock"), "bedrock"),
        ProviderKind::Mantle => (cfg!(feature = "mantle"), "mantle"),
    };
    if !enabled {
        bail!("this provider needs the `{feature}` feature: rebuild with `cargo build --release --features {feature}`");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(toml_text: &str) -> Config {
        toml::from_str(toml_text).unwrap()
    }

    #[test]
    fn splits_at_the_first_slash() {
        assert_eq!(split_spec("anthropic/claude-x").unwrap(), ("anthropic", "claude-x"));
        assert_eq!(split_spec("router/meta/llama").unwrap(), ("router", "meta/llama"));
        assert!(split_spec("claude-x").is_err());
        assert!(split_spec("/x").is_err());
        assert!(split_spec("x/").is_err());
    }

    #[test]
    fn roles_fall_back_to_the_main_model() {
        let c = config("[models]\ndefault = \"anthropic/big\"\n[models.profiles]\nsubagent = \"anthropic/small\"\n");
        assert_eq!(c.models.subagent(), "anthropic/small");
        assert_eq!(c.models.compact(), "anthropic/big");
    }

    #[test]
    fn unknown_provider_is_reported_with_the_known_ones() {
        let c = config("[providers.ollama]\nkind = \"openai-chat\"\nbase_url = \"http://localhost:11434/v1\"\n");
        let error = check(&c, "nope/x").unwrap_err().to_string();
        assert!(error.contains("ollama"), "{error}");
        assert!(check(&c, "ollama/qwen").is_ok());
    }

    #[cfg(all(feature = "anthropic", feature = "openai"))]
    #[test]
    fn builds_models_and_a_fallback_router_without_network() {
        let c = config(
            "[models]\ndefault = \"anthropic/claude-sonnet-5-6\"\nfallback = [\"local/qwen\"]\n\
             [providers.anthropic]\nkind = \"anthropic\"\napi_key_env = \"TRAMA_TEST_KEY\"\n\
             [providers.local]\nkind = \"openai-chat\"\nbase_url = \"http://localhost:11434/v1\"\n",
        );
        // SAFETY: tests in this module do not read this variable concurrently.
        unsafe { std::env::set_var("TRAMA_TEST_KEY", "sk-test") };
        let model = build(&c, "anthropic/claude-sonnet-5-6").unwrap();
        assert_eq!(model.model_id().as_deref(), Some("claude-sonnet-5-6"));
        assert!(matches!(source(&c, &c.models.default).unwrap(), ModelSource::Router(_)));
        // Switching to a model that is itself the only fallback leaves nothing to fail over to.
        assert!(matches!(source(&c, "local/qwen").unwrap(), ModelSource::Model(_)));
    }

    #[cfg(feature = "bedrock")]
    #[test]
    fn bedrock_models_build_without_credentials() {
        let c = config("[providers.bedrock]\nkind = \"bedrock\"\nregion = \"eu-south-1\"\n");
        let model = build(&c, "bedrock/global.anthropic.claude-sonnet-4-6").unwrap();
        assert_eq!(model.model_id().as_deref(), Some("global.anthropic.claude-sonnet-4-6"));
    }

    #[cfg(not(feature = "bedrock"))]
    #[test]
    fn compiled_out_provider_names_its_feature() {
        let error = check(&config(""), "bedrock/some.model").unwrap_err().to_string();
        assert!(error.contains("--features bedrock"), "{error}");
    }
}
