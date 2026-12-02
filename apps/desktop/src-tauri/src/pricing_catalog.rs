//! Public model metadata and price suggestions for the Desktop control plane.
//!
//! This module is deliberately outside the gateway and pricing kernel. It reads
//! a public catalog on demand. Remote model IDs remain advisory. Price commands
//! and offering synchronization validate candidates before writing a new version.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use token_station_cli::config::EgressConfig;
use token_station_cli::pricing::{ModelPrice, PriceTable};
use token_station_cli::secrets::SecretStore;
use token_station_cli::stats::{LocalModelPrice, LocalTokenRates};

const CATALOG_URL: &str = "https://models.dev/api.json";
const CACHE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(6);
const MAX_RESPONSE_BYTES: u64 = 8 * 1024 * 1024;
const FETCH_COALESCE_TTL: Duration = Duration::from_secs(2);
const REFERENCE_REFRESH_RETRY: Duration = Duration::from_secs(5 * 60);

static CACHE_WRITE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static CATALOG_FETCH_STATE: OnceLock<Mutex<Option<SharedCatalogFetch>>> = OnceLock::new();
static CATALOG_OBSERVATION_SEQUENCE: AtomicU64 = AtomicU64::new(0);
// Published text token rates from https://models.dev/api.json on 2026-12-02.
static BUNDLED_REFERENCE_CATALOG: OnceLock<BTreeMap<String, CatalogProvider>> = OnceLock::new();

// Each group contains one developer's direct API namespaces. Bare IDs prefer
// the international catalog where it exists. Multi-brand catalogs are filtered
// to the developer's own models by reference_model_is_owned.
const REFERENCE_DEVELOPERS: &[&[&str]] = &[
    &["openai"],
    &["anthropic"],
    &["google"],
    &["xai"],
    &["deepseek"],
    &["alibaba", "alibaba-cn"],
    &["moonshotai", "moonshotai-cn"],
    &["zai", "zhipuai"],
    &["minimax", "minimax-cn"],
    &["mistral"],
    &["meta"],
    &["cohere"],
    &["perplexity"],
    &["xiaomi"],
    &["stepfun"],
    &["byteplus", "volcengine"],
    &["tencent-tokenhub"],
    &["nova", "amazon-bedrock"],
    &["nvidia"],
    &["longcat"],
    &["bailing"],
    &["sensenova"],
    &["inception"],
    &["upstage"],
];

#[derive(Clone)]
struct CatalogFetch {
    body: String,
    observation_id: String,
}

struct SharedCatalogFetch {
    egress: token_station_cli::config::EgressConfig,
    completed_at: Instant,
    result: Result<CatalogFetch, String>,
}

#[derive(Deserialize, Serialize)]
struct PendingCatalogObservation {
    observation_id: String,
    body: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct ModelPriceSuggestionView {
    pub model_id: String,
    pub display_name: String,
    pub provider_id: String,
    pub provider_name: String,
    pub source: String,
    pub catalog_source: String,
    pub fetched_at_ms: u64,
    pub input_per_mtok: u64,
    pub output_per_mtok: u64,
    pub cache_read_per_mtok: u64,
    pub cache_write_per_mtok: u64,
    pub reasoning_per_mtok: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct PublicProviderModelsView {
    pub providers: BTreeMap<String, Vec<String>>,
    pub source: String,
    pub fetched_at_ms: u64,
    pub unavailable_provider_ids: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RequestedModelPriceSuggestion {
    pub requested_model_id: String,
    pub suggestion: ModelPriceSuggestionView,
}

#[derive(Deserialize)]
struct CatalogProvider {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    models: BTreeMap<String, CatalogModel>,
}

#[derive(Deserialize)]
struct CatalogModel {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    family: String,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    modalities: Option<CatalogModalities>,
    cost: Option<CatalogCost>,
}

#[derive(Deserialize)]
struct CatalogModalities {
    #[serde(default)]
    input: Vec<String>,
    #[serde(default)]
    output: Vec<String>,
}

#[derive(Deserialize)]
struct CatalogCost {
    input: Option<f64>,
    output: Option<f64>,
    cache_read: Option<f64>,
    cache_write: Option<f64>,
    reasoning: Option<f64>,
    tiers: Option<Vec<serde_json::Value>>,
}

#[derive(Deserialize)]
struct CatalogTier {
    tier: CatalogTierThreshold,
    #[serde(flatten)]
    cost: CatalogCost,
}

#[derive(Deserialize)]
struct CatalogTierThreshold {
    #[serde(rename = "type")]
    kind: String,
    size: u64,
}

impl CatalogCost {
    fn rates(&self, default_write_multiplier: f64) -> Result<Option<ModelPrice>, String> {
        let Some(cache_read) = self.cache_read else {
            return Ok(None);
        };
        self.base_rates(default_write_multiplier, cache_read)
    }

    fn base_rates(
        &self,
        default_write_multiplier: f64,
        cache_read: f64,
    ) -> Result<Option<ModelPrice>, String> {
        let (Some(input), Some(output)) = (self.input, self.output) else {
            return Ok(None);
        };
        // A missing write rate uses the standard input rate for that token
        // class. An explicit zero is still a catalog price.
        let cache_write = self.cache_write.unwrap_or(input * default_write_multiplier);
        Ok(Some(ModelPrice {
            input_per_mtok: usd_per_mtok_to_micros(input)?,
            output_per_mtok: usd_per_mtok_to_micros(output)?,
            cache_read_per_mtok: usd_per_mtok_to_micros(cache_read)?,
            cache_write_per_mtok: usd_per_mtok_to_micros(cache_write)?,
            reasoning_per_mtok: self.reasoning.map(usd_per_mtok_to_micros).transpose()?,
            ..ModelPrice::default()
        }))
    }

    fn reference_rates(
        &self,
        anthropic: bool,
        bundled_context: Option<&BTreeMap<u64, LocalTokenRates>>,
    ) -> Option<LocalModelPrice> {
        let base = reference_cache_rate(
            self.base_rates(
                if anthropic { 1.25 } else { 1.0 },
                self.cache_read.unwrap_or(0.0),
            )
            .ok()??,
            anthropic,
        )?;
        let mut context_tiers: BTreeMap<_, _> = self
            .tiers
            .iter()
            .flatten()
            .filter_map(|tier| {
                let tier: CatalogTier = serde_json::from_value(tier.clone()).ok()?;
                if tier.tier.kind != "context" || tier.tier.size == 0 {
                    return None;
                }
                let bundled = bundled_context.and_then(|rates| rates.get(&tier.tier.size));
                let reference = bundled.map_or(base, |rates| rates.price);
                let known_cache_read = bundled
                    .filter(|rates| !rates.missing_cache_read_rate)
                    .map(|rates| rates.price.cache_read_per_mtok)
                    .or_else(|| self.cache_read.map(|_| base.cache_read_per_mtok));
                let rate = |value: Option<f64>, default| {
                    value
                        .map(usd_per_mtok_to_micros)
                        .transpose()
                        .ok()
                        .map(|rate| rate.unwrap_or(default))
                };
                let price = ModelPrice {
                    input_per_mtok: rate(tier.cost.input, reference.input_per_mtok)?,
                    output_per_mtok: rate(tier.cost.output, reference.output_per_mtok)?,
                    cache_read_per_mtok: rate(
                        tier.cost.cache_read,
                        known_cache_read.unwrap_or_default(),
                    )?,
                    cache_write_per_mtok: rate(
                        tier.cost.cache_write,
                        reference.cache_write_per_mtok,
                    )?,
                    reasoning_per_mtok: tier
                        .cost
                        .reasoning
                        .map(usd_per_mtok_to_micros)
                        .transpose()
                        .ok()?
                        .or(reference.reasoning_per_mtok)
                        .or(base.reasoning_per_mtok),
                    ..base
                };
                Some((
                    tier.tier.size,
                    LocalTokenRates {
                        price: reference_cache_rate(price, anthropic)?,
                        missing_cache_read_rate: tier.cost.cache_read.is_none()
                            && known_cache_read.is_none(),
                    },
                ))
            })
            .collect();
        if let Some(bundled) = bundled_context {
            // A shared threshold identifies the same schedule. Restore all
            // missing stages in that schedule and keep distinct live schedules.
            if context_tiers.is_empty()
                || context_tiers
                    .keys()
                    .any(|threshold| bundled.contains_key(threshold))
            {
                for (&threshold, &rate) in bundled {
                    context_tiers.entry(threshold).or_insert(rate);
                }
            }
        }
        Some(LocalModelPrice {
            base: LocalTokenRates {
                price: base,
                missing_cache_read_rate: self.cache_read.is_none(),
            },
            context_tiers,
        })
    }
}

fn reference_cache_rate(mut price: ModelPrice, anthropic: bool) -> Option<ModelPrice> {
    if anthropic {
        // Anthropic charges 2x the base input rate for a 1h cache write.
        price.cache_write_1h_per_mtok = Some(price.input_per_mtok.checked_mul(2)?);
    }
    price.validate().ok()?;
    Some(price)
}

fn validate_unique_provider_namespaces(
    providers: &BTreeMap<String, CatalogProvider>,
) -> Result<(), String> {
    let mut owners = BTreeMap::<String, &str>::new();
    for (key, provider) in providers {
        // The catalog's explicit ID owns an entry when present; the raw key is
        // only its fallback identity. Regional aliases may normalize to the
        // same desktop channel, so validating normalized aliases here would
        // reject legitimate sibling entries such as `siliconflow` and
        // `siliconflow-cn`.
        let namespace = if provider.id.trim().is_empty() {
            key.trim()
        } else {
            provider.id.trim()
        }
        .to_ascii_lowercase();
        if let Some(existing) = owners.insert(namespace.clone(), key.as_str()) {
            if existing != key {
                return Err(format!(
                    "Public catalog Provider namespace `{namespace}` is ambiguous"
                ));
            }
        }
    }
    Ok(())
}

struct CachedCatalog {
    body: String,
    fetched_at_ms: u64,
    fresh: bool,
}

#[derive(Clone, Copy)]
enum CatalogCacheKind {
    Models,
    Prices,
}

pub(crate) fn list_public_provider_models_with_cache_egress(
    data_dir: &Path,
    provider_ids: &[String],
    egress: &token_station_cli::config::EgressConfig,
    secrets: &token_station_cli::secrets::SecretStore,
) -> Result<PublicProviderModelsView, String> {
    let cache = read_cache(data_dir, CatalogCacheKind::Models);
    if let Some(cached) = cache.as_ref().filter(|cache| cache.fresh) {
        if let Ok(result) = public_provider_models_from_json(
            &cached.body,
            provider_ids,
            cached.fetched_at_ms,
            "cache",
        ) {
            if result.unavailable_provider_ids.is_empty() {
                return Ok(result);
            }
        }
    }

    let live = fetch_catalog(egress, secrets).and_then(|fetch| {
        let fetched_at_ms = now_ms();
        let result =
            public_provider_models_from_json(&fetch.body, provider_ids, fetched_at_ms, "live")?;
        let _ = commit_cache_if_preserves(
            data_dir,
            CatalogCacheKind::Models,
            &fetch.body,
            &fetch.observation_id,
        );
        Ok(result)
    });
    match live {
        Ok(result) => Ok(result),
        Err(live_error) => {
            let Some(cached) = cache else {
                return Err(live_error);
            };
            public_provider_models_from_json(
                &cached.body,
                provider_ids,
                cached.fetched_at_ms,
                "stale_cache",
            )
            .map_err(|cache_error| {
                format!("{live_error}；本地公共模型目录也无法读取：{cache_error}")
            })
        }
    }
}

fn public_provider_models_from_json(
    body: &str,
    provider_ids: &[String],
    fetched_at_ms: u64,
    source: &str,
) -> Result<PublicProviderModelsView, String> {
    let providers: BTreeMap<String, CatalogProvider> =
        serde_json::from_str(body).map_err(|error| format!("公共模型目录格式无效：{error}"))?;
    validate_unique_provider_namespaces(&providers)?;
    if providers.is_empty() && !provider_ids.is_empty() {
        return Err("The public model catalog contains no Provider entries".to_owned());
    }
    let mut resolved = BTreeMap::new();
    let mut unavailable = Vec::new();

    for requested_id in provider_ids {
        let Some(wanted) = normalize_public_model_provider_id(requested_id) else {
            unavailable.push(requested_id.clone());
            continue;
        };
        let Some((_, provider)) = find_provider(&providers, &wanted) else {
            unavailable.push(requested_id.clone());
            continue;
        };
        let mut models = BTreeSet::new();
        let mut invalid_provider = false;
        for (model_key, model) in &provider.models {
            if model.status.as_deref().is_some_and(|status| {
                status.eq_ignore_ascii_case("deprecated") || status.eq_ignore_ascii_case("retired")
            }) {
                continue;
            }
            if !is_chat_compatible_model(model_key, model) {
                continue;
            }
            let model_id = if model.id.trim().is_empty() {
                model_key.trim()
            } else {
                model.id.trim()
            };
            if model_id.is_empty()
                || model_id.len() > 512
                || !model_id
                    .chars()
                    .all(|character| character.is_ascii_graphic())
            {
                continue;
            }
            models.insert(model_id.to_owned());
            if models.len() > 512 {
                invalid_provider = true;
                break;
            }
        }
        if invalid_provider || models.is_empty() {
            unavailable.push(requested_id.clone());
            continue;
        }
        resolved.insert(requested_id.clone(), models.into_iter().collect());
    }

    if !provider_ids.is_empty() && resolved.is_empty() {
        return Err(
            "The public model catalog contains no usable requested Provider entries".to_owned(),
        );
    }

    Ok(PublicProviderModelsView {
        providers: resolved,
        source: source.to_owned(),
        fetched_at_ms,
        unavailable_provider_ids: unavailable,
    })
}

fn normalize_public_model_provider_id(value: &str) -> Option<String> {
    match value.trim().to_ascii_lowercase().as_str() {
        // The public catalog has one generic Alibaba namespace. Token Station
        // uses region-specific endpoints whose model availability can differ.
        "qwen-singapore" | "qwen_singapore" | "qwen-us" | "qwen_us" => None,
        _ => Some(normalize_provider_id(value)),
    }
}

fn is_chat_compatible_model(model_key: &str, model: &CatalogModel) -> bool {
    if model.modalities.as_ref().is_some_and(|modalities| {
        !modalities
            .input
            .iter()
            .any(|value| value.eq_ignore_ascii_case("text"))
            || modalities.output.is_empty()
            || !modalities
                .output
                .iter()
                .all(|value| value.eq_ignore_ascii_case("text"))
    }) {
        return false;
    }

    let searchable = format!("{} {} {}", model_key, model.id, model.family).to_ascii_lowercase();
    ![
        "embed",
        "rerank",
        "retriever",
        "retrieval",
        "whisper",
        "transcri",
        "text-to-speech",
        "speech-to-text",
        "moderation",
        "-tts",
        "_tts",
    ]
    .iter()
    .any(|marker| searchable.contains(marker))
}

pub(crate) fn suggest_with_cache_egress(
    data_dir: &Path,
    provider_id: Option<&str>,
    model_id: &str,
    egress: &token_station_cli::config::EgressConfig,
    secrets: &token_station_cli::secrets::SecretStore,
) -> Result<Option<ModelPriceSuggestionView>, String> {
    let mut suggestions = suggest_many_with_cache_egress(
        data_dir,
        provider_id,
        &[model_id.to_owned()],
        egress,
        secrets,
    )?;
    Ok(suggestions.pop().map(|value| value.suggestion))
}

pub(crate) fn suggest_many_with_cache_egress(
    data_dir: &Path,
    provider_id: Option<&str>,
    model_ids: &[String],
    egress: &token_station_cli::config::EgressConfig,
    secrets: &token_station_cli::secrets::SecretStore,
) -> Result<Vec<RequestedModelPriceSuggestion>, String> {
    let cache = read_cache(data_dir, CatalogCacheKind::Prices);
    if let Some(cached) = cache.as_ref().filter(|cache| cache.fresh) {
        if let Ok(suggestions) =
            suggest_many_from_json(&cached.body, provider_id, model_ids, cached.fetched_at_ms)
        {
            if price_suggestions_cover_every_request(&suggestions, model_ids) {
                return Ok(with_catalog_sources(suggestions, "cache"));
            }
        }
    }

    let live = fetch_catalog(egress, secrets).and_then(|fetch| {
        let fetched_at_ms = now_ms();
        let suggestions =
            suggest_many_from_json(&fetch.body, provider_id, model_ids, fetched_at_ms)?;
        let _ = commit_cache_if_preserves(
            data_dir,
            CatalogCacheKind::Prices,
            &fetch.body,
            &fetch.observation_id,
        );
        Ok(with_catalog_sources(suggestions, "live"))
    });
    match live {
        Ok(suggestions) => Ok(suggestions),
        Err(live_error) => {
            let Some(cached) = cache else {
                return Err(live_error);
            };
            suggest_many_from_json(&cached.body, provider_id, model_ids, cached.fetched_at_ms)
                .map(|suggestions| with_catalog_sources(suggestions, "stale_cache"))
                .map_err(|cache_error| {
                    format!("{live_error}；本地价格目录也无法读取：{cache_error}")
                })
        }
    }
}

pub(crate) fn suggest_many_live_with_egress(
    data_dir: &Path,
    provider_id: Option<&str>,
    model_ids: &[String],
    egress: &token_station_cli::config::EgressConfig,
    secrets: &token_station_cli::secrets::SecretStore,
) -> Result<Vec<RequestedModelPriceSuggestion>, String> {
    let fetch = fetch_catalog(egress, secrets)?;
    let fetched_at_ms = now_ms();
    let suggestions = suggest_many_from_json(&fetch.body, provider_id, model_ids, fetched_at_ms)?;
    let _ = commit_cache_if_preserves(
        data_dir,
        CatalogCacheKind::Prices,
        &fetch.body,
        &fetch.observation_id,
    );
    Ok(with_catalog_sources(suggestions, "live"))
}

fn price_suggestions_cover_every_request(
    suggestions: &[RequestedModelPriceSuggestion],
    model_ids: &[String],
) -> bool {
    let covered = suggestions
        .iter()
        .map(|value| value.requested_model_id.as_str())
        .collect::<BTreeSet<_>>();
    model_ids
        .iter()
        .all(|model| covered.contains(model.as_str()))
}

fn with_catalog_sources(
    suggestions: Vec<RequestedModelPriceSuggestion>,
    catalog_source: &str,
) -> Vec<RequestedModelPriceSuggestion> {
    suggestions
        .into_iter()
        .map(|value| RequestedModelPriceSuggestion {
            requested_model_id: value.requested_model_id,
            suggestion: with_catalog_source(value.suggestion, catalog_source),
        })
        .collect()
}

fn with_catalog_source(
    mut suggestion: ModelPriceSuggestionView,
    catalog_source: &str,
) -> ModelPriceSuggestionView {
    suggestion.catalog_source = catalog_source.to_owned();
    suggestion
}

#[cfg(test)]
fn cache_candidate_preserves_semantics(
    candidate: &str,
    current: Option<&str>,
    kind: CatalogCacheKind,
) -> bool {
    let entries = |body: &str| match kind {
        CatalogCacheKind::Models => semantic_model_entries(body),
        CatalogCacheKind::Prices => semantic_price_entries(body),
    };
    let Some(candidate_entries) = entries(candidate) else {
        return false;
    };
    if candidate_entries.is_empty() {
        return false;
    }
    let Some(current_entries) = current.and_then(entries) else {
        return true;
    };
    current_entries.is_subset(&candidate_entries)
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum SemanticFacet {
    Entry,
    ExplicitCacheWrite,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct SemanticCatalogEntry {
    provider_id: String,
    model_id: String,
    facet: SemanticFacet,
}

fn semantic_entry(provider_id: &str, model_id: &str, facet: SemanticFacet) -> SemanticCatalogEntry {
    SemanticCatalogEntry {
        provider_id: provider_id.to_owned(),
        model_id: model_id.to_owned(),
        facet,
    }
}

fn semantic_model_entries(body: &str) -> Option<BTreeSet<SemanticCatalogEntry>> {
    let providers: BTreeMap<String, CatalogProvider> = serde_json::from_str(body).ok()?;
    validate_unique_provider_namespaces(&providers).ok()?;
    let mut entries = BTreeSet::new();
    for (provider_key, provider) in &providers {
        let provider_id = if provider.id.trim().is_empty() {
            normalize_provider_id(provider_key)
        } else {
            normalize_provider_id(&provider.id)
        };
        for (model_key, model) in &provider.models {
            if model.status.as_deref().is_some_and(|status| {
                status.eq_ignore_ascii_case("deprecated") || status.eq_ignore_ascii_case("retired")
            }) || !is_chat_compatible_model(model_key, model)
            {
                continue;
            }
            let model_id = if model.id.trim().is_empty() {
                model_key.trim()
            } else {
                model.id.trim()
            };
            if !model_id.is_empty()
                && model_id.len() <= 512
                && model_id
                    .chars()
                    .all(|character| character.is_ascii_graphic())
            {
                entries.insert(semantic_entry(&provider_id, model_id, SemanticFacet::Entry));
            }
        }
    }
    Some(entries)
}

fn semantic_price_entries(body: &str) -> Option<BTreeSet<SemanticCatalogEntry>> {
    let providers: BTreeMap<String, CatalogProvider> = serde_json::from_str(body).ok()?;
    validate_unique_provider_namespaces(&providers).ok()?;
    let mut entries = BTreeSet::new();
    for (provider_key, provider) in &providers {
        let provider_id = if provider.id.trim().is_empty() {
            normalize_provider_id(provider_key)
        } else {
            normalize_provider_id(&provider.id)
        };
        for (model_key, model) in &provider.models {
            let Some(cost) = model.cost.as_ref() else {
                continue;
            };
            let required_prices = [cost.input, cost.output, cost.cache_read]
                .into_iter()
                .all(|value| value.is_some_and(|value| usd_per_mtok_to_micros(value).is_ok()));
            let cache_write_is_valid = cost
                .cache_write
                .is_none_or(|value| usd_per_mtok_to_micros(value).is_ok());
            if !required_prices || !cache_write_is_valid {
                continue;
            }
            let model_id = if model.id.trim().is_empty() {
                model_key.trim()
            } else {
                model.id.trim()
            };
            if !model_id.is_empty() {
                entries.insert(semantic_entry(&provider_id, model_id, SemanticFacet::Entry));
                if cost.cache_write.is_some() {
                    entries.insert(semantic_entry(
                        &provider_id,
                        model_id,
                        SemanticFacet::ExplicitCacheWrite,
                    ));
                }
            }
        }
    }
    Some(entries)
}

#[cfg(test)]
fn suggest_from_json(
    body: &str,
    provider_id: Option<&str>,
    model_id: &str,
    fetched_at_ms: u64,
) -> Result<Option<ModelPriceSuggestionView>, String> {
    let providers: BTreeMap<String, CatalogProvider> =
        serde_json::from_str(body).map_err(|error| format!("公开价格目录格式无效：{error}"))?;
    validate_unique_provider_namespaces(&providers)?;
    if providers.is_empty() && !model_id.is_empty() {
        return Err("The public price catalog contains no Provider entries".to_owned());
    }
    suggest_from_providers(&providers, provider_id, model_id, fetched_at_ms)
}

fn suggest_many_from_json(
    body: &str,
    provider_id: Option<&str>,
    model_ids: &[String],
    fetched_at_ms: u64,
) -> Result<Vec<RequestedModelPriceSuggestion>, String> {
    let providers: BTreeMap<String, CatalogProvider> =
        serde_json::from_str(body).map_err(|error| format!("公开价格目录格式无效：{error}"))?;
    validate_unique_provider_namespaces(&providers)?;
    if providers.is_empty() && !model_ids.is_empty() {
        return Err("The public price catalog contains no Provider entries".to_owned());
    }
    let mut suggestions = Vec::new();
    for model_id in model_ids {
        if let Some(suggestion) =
            suggest_from_providers(&providers, provider_id, model_id, fetched_at_ms)?
        {
            suggestions.push(RequestedModelPriceSuggestion {
                requested_model_id: model_id.clone(),
                suggestion,
            });
        }
    }
    Ok(suggestions)
}

/// Resolve current standard reference prices without sending session metadata
/// to the catalog or using a gateway channel's account-specific rate.
pub(crate) fn local_reference_prices(
    data_dir: &Path,
    configured: &PriceTable,
    model_ids: BTreeSet<&str>,
    egress: Option<(&EgressConfig, &SecretStore)>,
) -> BTreeMap<String, LocalModelPrice> {
    let mut prices = BTreeMap::new();
    let mut remaining = Vec::new();
    let builtin = PriceTable::builtin();
    for model in model_ids {
        if let Some(price) = configured.models.get(model).filter(|price| {
            // Legacy drafts have no separate origin for an unchanged seed.
            // Explicit same-amount edits pin an equivalent cache rate.
            !model.contains('/')
                && builtin.models.get(model) != Some(*price)
                && price.validate().is_ok()
        }) {
            prices.insert(model.to_owned(), (*price).into());
            continue;
        }
        let (namespace, id) = model.split_once('/').map_or((None, model), |(prefix, id)| {
            (Some(reference_namespace(prefix)), id)
        });
        if namespace.as_ref().is_some_and(|namespace| {
            !REFERENCE_DEVELOPERS
                .iter()
                .any(|group| group.contains(&namespace.as_str()))
        }) {
            continue;
        }
        remaining.push((model, namespace, id));
    }
    if remaining.is_empty() {
        return prices;
    }
    let providers = reference_catalog(data_dir, || {
        let (egress, secrets) = egress?;
        fetch_catalog_reusing(egress, secrets, REFERENCE_REFRESH_RETRY).ok()
    });
    let bundled = BUNDLED_REFERENCE_CATALOG.get_or_init(|| {
        serde_json::from_str(include_str!("mainstream-model-prices.json")).unwrap_or_default()
    });
    for (model, namespace, id) in remaining {
        let exact_price = |namespace: &str| {
            let fallback = developer_reference_price(bundled, namespace, model, id, None);
            providers
                .as_ref()
                .and_then(|catalog| {
                    developer_reference_price(
                        catalog,
                        namespace,
                        model,
                        id,
                        fallback.as_ref().map(|price| &price.context_tiers),
                    )
                })
                .or(fallback)
        };
        let public = if let Some(namespace) = namespace.as_deref() {
            exact_price(namespace)
        } else {
            let mut matches = REFERENCE_DEVELOPERS
                .iter()
                .filter_map(|group| group.iter().find_map(|namespace| exact_price(namespace)));
            let first = matches.next();
            if matches.next().is_some() {
                continue;
            }
            first
        };
        if let Some(price) = public.or_else(|| {
            let maker = infer_official_provider(id);
            if namespace
                .as_deref()
                .is_some_and(|namespace| Some(namespace) != maker)
            {
                return None;
            }
            reference_cache_rate(*builtin.models.get(id)?, maker == Some("anthropic"))
                .map(Into::into)
        }) {
            prices.insert(model.to_owned(), price);
        }
    }
    prices
}

fn reference_namespace(prefix: &str) -> String {
    match prefix {
        "x-ai" => "xai".to_owned(),
        "tencent" => "tencent-tokenhub".to_owned(),
        _ => normalize_provider_id(prefix),
    }
}

fn developer_reference_price(
    catalog: &BTreeMap<String, CatalogProvider>,
    namespace: &str,
    raw_model: &str,
    id: &str,
    bundled_context: Option<&BTreeMap<u64, LocalTokenRates>>,
) -> Option<LocalModelPrice> {
    let models = &catalog.get(namespace)?.models;
    let (key, entry) = models
        .get_key_value(id)
        .or_else(|| models.get_key_value(raw_model))
        .or_else(|| {
            let mut matches = models.iter().filter(|(key, _)| {
                key.eq_ignore_ascii_case(id) || key.eq_ignore_ascii_case(raw_model)
            });
            let found = matches.next()?;
            matches.next().is_none().then_some(found)
        })?;
    if (!entry.id.is_empty() && !entry.id.eq_ignore_ascii_case(key))
        || !reference_model_is_owned(namespace, key)
        || entry.modalities.as_ref().is_some_and(|modalities| {
            !modalities.output.is_empty() && !modalities.output.iter().any(|kind| kind == "text")
        })
    {
        return None;
    }
    entry
        .cost
        .as_ref()?
        .reference_rates(namespace == "anthropic", bundled_context)
}

fn reference_model_is_owned(namespace: &str, id: &str) -> bool {
    let id = id.to_ascii_lowercase();
    let prefixes: &[&str] = match namespace {
        "alibaba" | "alibaba-cn" => &["qwen", "qwq", "qvq", "tongyi-"],
        "mistral" => &[
            "mistral-",
            "ministral-",
            "magistral-",
            "codestral-",
            "devstral-",
            "pixtral-",
            "voxtral-",
            "open-mistral-",
            "open-mixtral-",
        ],
        "byteplus" | "volcengine" => &["seed-", "doubao-", "dola-seed-"],
        "tencent-tokenhub" => &["hy3", "hy4", "hunyuan"],
        "amazon-bedrock" => {
            return id.starts_with("amazon.nova-")
                || id
                    .split_once('.')
                    .is_some_and(|(_, id)| id.starts_with("amazon.nova-"));
        }
        "nvidia" => &[
            "nvidia/nemotron-",
            "nvidia/llama-3.1-nemotron-",
            "nemotron-",
        ],
        "sensenova" => &["sensenova-"],
        _ => return true,
    };
    prefixes.iter().any(|prefix| id.starts_with(prefix))
}

fn reference_catalog(
    data_dir: &Path,
    fetch: impl FnOnce() -> Option<CatalogFetch>,
) -> Option<BTreeMap<String, CatalogProvider>> {
    let parse = |body: &str| {
        let providers: BTreeMap<String, CatalogProvider> = serde_json::from_str(body).ok()?;
        validate_unique_provider_namespaces(&providers).ok()?;
        (!providers.is_empty()).then_some(providers)
    };
    let mut previous = None;
    for kind in [CatalogCacheKind::Prices, CatalogCacheKind::Models] {
        if let Some(cached) = read_cache(data_dir, kind) {
            if let Some(providers) = parse(&cached.body) {
                if cached.fresh {
                    return Some(providers);
                }
                previous = previous.or(Some(providers));
            }
        }
    }
    if let Some(fresh) = fetch() {
        if let Some(providers) = parse(&fresh.body) {
            let accepted = commit_cache_if_preserves(
                data_dir,
                CatalogCacheKind::Prices,
                &fresh.body,
                &fresh.observation_id,
            );
            if accepted == Ok(true) || previous.is_none() {
                return Some(providers);
            }
        }
    }
    previous
}

fn suggest_from_providers(
    providers: &BTreeMap<String, CatalogProvider>,
    provider_id: Option<&str>,
    model_id: &str,
    fetched_at_ms: u64,
) -> Result<Option<ModelPriceSuggestionView>, String> {
    let raw_model = model_id.trim();
    if raw_model.is_empty() {
        return Ok(None);
    }

    let explicit_provider = provider_id
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(normalize_provider_id);
    let prefix = model_provider_prefix(raw_model)
        .as_deref()
        .map(normalize_provider_id);
    let selected_provider = explicit_provider
        .or(prefix.clone())
        .or_else(|| infer_official_provider(raw_model).map(str::to_owned));

    if let Some(provider) = selected_provider {
        let Some((provider_key, entry)) = find_provider(providers, &provider) else {
            // A caller-supplied namespace is an explicit boundary. Do not
            // silently price it as another provider's model.
            return Ok(None);
        };
        return find_in_provider(provider_key, entry, raw_model, fetched_at_ms);
    }

    let mut matches = Vec::new();
    for (provider_key, provider) in providers {
        if let Some(suggestion) =
            find_in_provider(provider_key, provider, raw_model, fetched_at_ms)?
        {
            matches.push(suggestion);
            if matches.len() > 1 {
                return Ok(None);
            }
        }
    }
    Ok(matches.pop())
}

fn find_provider<'a>(
    providers: &'a BTreeMap<String, CatalogProvider>,
    wanted: &str,
) -> Option<(&'a str, &'a CatalogProvider)> {
    let entry_id = |key: &'a str, provider: &'a CatalogProvider| {
        if provider.id.is_empty() {
            key
        } else {
            provider.id.as_str()
        }
    };
    // An exact raw key is the strongest catalog identity. Search it globally
    // before IDs so BTree ordering cannot let an alias entry shadow it.
    providers
        .iter()
        .find_map(|(key, provider)| {
            key.eq_ignore_ascii_case(wanted)
                .then_some((key.as_str(), provider))
        })
        .or_else(|| {
            providers.iter().find_map(|(key, provider)| {
                entry_id(key, provider)
                    .eq_ignore_ascii_case(wanted)
                    .then_some((key.as_str(), provider))
            })
        })
        .or_else(|| {
            providers.iter().find_map(|(key, provider)| {
                let id = entry_id(key, provider);
                (normalize_provider_id(key) == wanted || normalize_provider_id(id) == wanted)
                    .then_some((key.as_str(), provider))
            })
        })
}

fn find_in_provider(
    provider_key: &str,
    provider: &CatalogProvider,
    requested_model: &str,
    fetched_at_ms: u64,
) -> Result<Option<ModelPriceSuggestionView>, String> {
    let candidates = model_candidates(requested_model, provider_key);
    for candidate in candidates {
        let found = provider.models.iter().find(|(key, model)| {
            key.eq_ignore_ascii_case(&candidate)
                || (!model.id.is_empty() && model.id.eq_ignore_ascii_case(&candidate))
        });
        let Some((model_key, model)) = found else {
            continue;
        };
        let Some(cost) = model.cost.as_ref() else {
            return Ok(None);
        };
        let Some(price) = cost.rates(1.0)? else {
            return Ok(None);
        };
        return Ok(Some(ModelPriceSuggestionView {
            model_id: if model.id.is_empty() {
                model_key.clone()
            } else {
                model.id.clone()
            },
            display_name: if model.name.is_empty() {
                model_key.clone()
            } else {
                model.name.clone()
            },
            provider_id: if provider.id.is_empty() {
                provider_key.to_owned()
            } else {
                provider.id.clone()
            },
            provider_name: if provider.name.is_empty() {
                provider_key.to_owned()
            } else {
                provider.name.clone()
            },
            source: "models.dev".to_owned(),
            catalog_source: String::new(),
            fetched_at_ms,
            input_per_mtok: price.input_per_mtok,
            output_per_mtok: price.output_per_mtok,
            cache_read_per_mtok: price.cache_read_per_mtok,
            cache_write_per_mtok: price.cache_write_per_mtok,
            reasoning_per_mtok: price.reasoning_per_mtok,
        }));
    }
    Ok(None)
}

fn usd_per_mtok_to_micros(value: f64) -> Result<u64, String> {
    let micros = value * 1_000_000.0;
    if !value.is_finite() || value < 0.0 || micros > u64::MAX as f64 {
        return Err("公开价格目录包含越界金额".to_owned());
    }
    Ok(micros.round() as u64)
}

pub(crate) fn normalize_provider_id(value: &str) -> String {
    match value.trim().to_ascii_lowercase().as_str() {
        "google-ai" | "google-generative-ai" | "gemini" => "google".to_owned(),
        "zhipu" | "zhipu-ai" | "bigmodel" | "glm-cn" | "glm_cn" => "zhipuai".to_owned(),
        "glm" => "zai".to_owned(),
        "glm-coding" | "glm_coding" => "zai-coding-plan".to_owned(),
        "moonshot" | "kimi-global" | "kimi_global" => "moonshotai".to_owned(),
        "kimi" => "moonshotai-cn".to_owned(),
        "qwen" => "alibaba-cn".to_owned(),
        "qwen-singapore" | "qwen_singapore" | "qwen-us" | "qwen_us" => "alibaba".to_owned(),
        "minimax-cn" | "minimax_cn" => "minimax-cn".to_owned(),
        "minimax-global" | "minimax_global" => "minimax".to_owned(),
        "nvidia-nim" | "nvidia_nim" => "nvidia".to_owned(),
        "siliconflow" => "siliconflow-cn".to_owned(),
        "siliconflow-global" | "siliconflow_global" => "siliconflow".to_owned(),
        "together" => "togetherai".to_owned(),
        "fireworks" => "fireworks-ai".to_owned(),
        "stepfun-plan" | "stepfun_plan" => "stepfun-step-plan".to_owned(),
        "xiaomi-mimo" | "xiaomi_mimo" => "xiaomi".to_owned(),
        "novita" => "novita-ai".to_owned(),
        other => other.to_owned(),
    }
}

fn model_provider_prefix(model_id: &str) -> Option<String> {
    let (prefix, _) = model_id.trim().split_once('/')?;
    (!prefix.is_empty()).then(|| prefix.to_ascii_lowercase())
}

fn infer_official_provider(model_id: &str) -> Option<&'static str> {
    let model = model_id
        .trim()
        .split_once('/')
        .map_or(model_id.trim(), |(_, suffix)| suffix)
        .to_ascii_lowercase();
    if model.starts_with("gpt-")
        || model.starts_with("chatgpt-")
        || model.starts_with("o1")
        || model.starts_with("o3")
        || model.starts_with("o4")
    {
        Some("openai")
    } else if model.starts_with("claude-") {
        Some("anthropic")
    } else if model.starts_with("gemini-") {
        Some("google")
    } else if model.starts_with("deepseek-") {
        Some("deepseek")
    } else if model.starts_with("glm-") {
        Some("zhipuai")
    } else if model.starts_with("minimax-") {
        Some("minimax")
    } else if model.starts_with("kimi-") || model.starts_with("moonshot-") {
        Some("moonshotai")
    } else {
        None
    }
}

fn model_candidates(model_id: &str, provider_id: &str) -> Vec<String> {
    let mut value = model_id.trim().to_ascii_lowercase();
    if let Some((prefix, suffix)) = value.split_once('/') {
        if normalize_provider_id(prefix) == normalize_provider_id(provider_id) {
            value = suffix.to_owned();
        }
    }
    if let Some((base, _)) = value.split_once('@') {
        value = base.to_owned();
    }
    if let Some((base, _)) = value.split_once(':') {
        value = base.to_owned();
    }

    let mut candidates = vec![value.clone()];
    let dotted = value.replace('.', "-");
    if dotted != value {
        candidates.push(dotted.clone());
    }
    let hyphenated_date = strip_date_suffix(&value);
    if hyphenated_date != value && !candidates.contains(&hyphenated_date) {
        candidates.push(hyphenated_date);
    }
    let normalized_without_date = strip_date_suffix(&dotted);
    if normalized_without_date != dotted && !candidates.contains(&normalized_without_date) {
        candidates.push(normalized_without_date);
    }
    candidates
}

fn strip_date_suffix(value: &str) -> String {
    let bytes = value.as_bytes();
    if bytes.len() >= 11 {
        let suffix = value.get(value.len() - 11..);
        if suffix.is_some_and(|suffix| {
            suffix.starts_with('-')
                && suffix[1..].chars().enumerate().all(|(index, ch)| {
                    if index == 4 || index == 7 {
                        ch == '-'
                    } else {
                        ch.is_ascii_digit()
                    }
                })
        }) {
            return value[..value.len() - 11].to_owned();
        }
    }
    if bytes.len() >= 9 {
        let suffix = value.get(value.len() - 9..);
        if suffix.is_some_and(|suffix| {
            suffix.starts_with('-') && suffix[1..].chars().all(|ch| ch.is_ascii_digit())
        }) {
            return value[..value.len() - 9].to_owned();
        }
    }
    value.to_owned()
}

fn cache_path(data_dir: &Path, kind: CatalogCacheKind) -> PathBuf {
    let name = match kind {
        CatalogCacheKind::Models => "models-dev-models.json",
        CatalogCacheKind::Prices => "models-dev-prices.json",
    };
    data_dir.join("catalogs").join(name)
}

fn legacy_cache_path(data_dir: &Path) -> PathBuf {
    data_dir.join("catalogs").join("models-dev-api.json")
}

fn pending_cache_path(data_dir: &Path, kind: CatalogCacheKind) -> PathBuf {
    let name = match kind {
        CatalogCacheKind::Models => "models-dev-models.pending.json",
        CatalogCacheKind::Prices => "models-dev-prices.pending.json",
    };
    data_dir.join("catalogs").join(name)
}

fn read_cache(data_dir: &Path, kind: CatalogCacheKind) -> Option<CachedCatalog> {
    read_cache_path(&cache_path(data_dir, kind))
        .or_else(|| read_cache_path(&legacy_cache_path(data_dir)))
}

fn read_cache_path(path: &Path) -> Option<CachedCatalog> {
    let metadata = fs::metadata(path).ok()?;
    if metadata.len() > MAX_RESPONSE_BYTES {
        return None;
    }
    let modified = metadata.modified().ok()?;
    let fetched_at_ms = modified
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_millis()
        .try_into()
        .ok()?;
    let fresh = SystemTime::now()
        .duration_since(modified)
        .map(|age| age <= CACHE_TTL)
        .unwrap_or(false);
    Some(CachedCatalog {
        body: fs::read_to_string(path).ok()?,
        fetched_at_ms,
        fresh,
    })
}

fn write_cache(data_dir: &Path, kind: CatalogCacheKind, body: &[u8]) -> Result<(), String> {
    let path = cache_path(data_dir, kind);
    crate::agent_integration::safe_fs::write_atomic_private(&path, body)
        .map_err(|error| format!("保存价格目录缓存失败：{error}"))
}

fn write_pending_cache(
    data_dir: &Path,
    kind: CatalogCacheKind,
    observation: &PendingCatalogObservation,
) -> Result<(), String> {
    let path = pending_cache_path(data_dir, kind);
    let body = serde_json::to_vec(observation)
        .map_err(|error| format!("编码待确认公共目录缓存失败：{error}"))?;
    crate::agent_integration::safe_fs::write_atomic_private(&path, &body)
        .map_err(|error| format!("保存待确认公共目录缓存失败：{error}"))
}

fn remove_pending_cache(data_dir: &Path, kind: CatalogCacheKind) {
    let path = pending_cache_path(data_dir, kind);
    match fs::remove_file(&path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            eprintln!("failed to remove pending public catalog cache: {error}");
        }
        _ => {}
    }
}

fn commit_cache_if_preserves(
    data_dir: &Path,
    kind: CatalogCacheKind,
    body: &str,
    observation_id: &str,
) -> Result<bool, String> {
    let _guard = CACHE_WRITE_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .map_err(|_| "Public catalog cache write lock is poisoned".to_owned())?;
    let entries = |body: &str| match kind {
        CatalogCacheKind::Models => semantic_model_entries(body),
        CatalogCacheKind::Prices => semantic_price_entries(body),
    };
    let Some(candidate_entries) = entries(body).filter(|entries| !entries.is_empty()) else {
        return Ok(false);
    };
    let current = read_cache(data_dir, kind);
    let current_entries = current.as_ref().and_then(|value| entries(&value.body));
    // An omitted cache-write price is ambiguous: the public response may be
    // partial, while accepting it would silently replace a known provider
    // rate with our lower input-price fallback. Model retirement can be
    // confirmed by repetition; loss of an explicit monetary fact cannot.
    if matches!(kind, CatalogCacheKind::Prices)
        && current_entries.as_ref().is_some_and(|current| {
            current.iter().any(|entry| {
                entry.facet == SemanticFacet::ExplicitCacheWrite
                    && !candidate_entries.contains(entry)
            })
        })
    {
        remove_pending_cache(data_dir, kind);
        return Ok(false);
    }
    if current_entries
        .as_ref()
        .is_none_or(|current| current.is_subset(&candidate_entries))
    {
        write_cache(data_dir, kind, body.as_bytes())?;
        remove_pending_cache(data_dir, kind);
        return Ok(true);
    }

    // A single partial 200 response must not erase last-known-good entries,
    // but legitimate retirements cannot be blocked forever either. Require the
    // same semantic shrink twice within the normal cache TTL before committing
    // it as the new authoritative snapshot.
    let confirmed = read_cache_path(&pending_cache_path(data_dir, kind))
        .filter(|pending| pending.fresh)
        .and_then(|pending| serde_json::from_str::<PendingCatalogObservation>(&pending.body).ok())
        .filter(|pending| pending.observation_id != observation_id)
        .and_then(|pending| entries(&pending.body))
        .is_some_and(|pending| pending == candidate_entries);
    if confirmed {
        write_cache(data_dir, kind, body.as_bytes())?;
        remove_pending_cache(data_dir, kind);
        return Ok(true);
    }
    write_pending_cache(
        data_dir,
        kind,
        &PendingCatalogObservation {
            observation_id: observation_id.to_owned(),
            body: body.to_owned(),
        },
    )?;
    Ok(false)
}

fn fetch_catalog(egress: &EgressConfig, secrets: &SecretStore) -> Result<CatalogFetch, String> {
    fetch_catalog_reusing(egress, secrets, FETCH_COALESCE_TTL)
}

fn fetch_catalog_reusing(
    egress: &EgressConfig,
    secrets: &SecretStore,
    max_age: Duration,
) -> Result<CatalogFetch, String> {
    // Hold one short-lived shared state lock through the network request. A
    // concurrent caller waits in its spawn_blocking worker and then reuses the
    // same public body instead of either failing a normal UI race or launching
    // an unbounded duplicate fetch storm.
    let mut shared = CATALOG_FETCH_STATE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .map_err(|_| "Public catalog fetch state is poisoned".to_owned())?;
    if let Some(previous) = shared
        .as_ref()
        .filter(|previous| previous.egress == *egress && previous.completed_at.elapsed() <= max_age)
    {
        return previous.result.clone();
    }
    let result = fetch_catalog_uncached(egress, secrets).map(|body| CatalogFetch {
        body,
        observation_id: next_catalog_observation_id(),
    });
    *shared = Some(SharedCatalogFetch {
        egress: egress.clone(),
        completed_at: Instant::now(),
        result: result.clone(),
    });
    result
}

fn next_catalog_observation_id() -> String {
    let sequence = CATALOG_OBSERVATION_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{}-{nanos}-{sequence}", std::process::id())
}

fn fetch_catalog_uncached(
    egress: &token_station_cli::config::EgressConfig,
    secrets: &token_station_cli::secrets::SecretStore,
) -> Result<String, String> {
    let proxy = if let Some((scheme, host, port)) = egress.proxy_parts()? {
        let protocol = match scheme.as_str() {
            "http" => ureq::ProxyProtocol::Http,
            "https" => ureq::ProxyProtocol::Https,
            "socks5" => ureq::ProxyProtocol::Socks5,
            "socks5h" => ureq::ProxyProtocol::Socks5h,
            _ => return Err("不支持的出站代理协议".to_owned()),
        };
        let mut builder = ureq::Proxy::builder(protocol).host(&host).port(port);
        for entry in &egress.no_proxy {
            builder = builder.no_proxy(entry);
        }
        if let Some(auth) = &egress.auth {
            let password = secrets.resolve_egress(&auth.credential.slot)?;
            builder = builder.username(&auth.username).password(&password);
        }
        Some(builder.build().map_err(|_| "出站代理配置无效".to_owned())?)
    } else {
        None
    };
    let http = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .timeout_global(Some(REQUEST_TIMEOUT))
            .http_status_as_error(false)
            .max_redirects(0)
            .proxy(proxy)
            .build(),
    );
    let response = http
        .get(CATALOG_URL)
        .header("accept", "application/json")
        .header("user-agent", "token-station-desktop/price-catalog")
        .call()
        .map_err(|error| format!("公开价格目录请求失败：{error}"))?;
    let status = response.status().as_u16();
    if (300..400).contains(&status) {
        return Err(format!("公开价格目录拒绝重定向：HTTP {status}"));
    }
    if status >= 400 {
        return Err(format!("公开价格目录请求失败：HTTP {status}"));
    }
    let mut bytes = Vec::new();
    response
        .into_body()
        .into_with_config()
        .limit(MAX_RESPONSE_BYTES + 1)
        .reader()
        .read_to_end(&mut bytes)
        .map_err(|error| format!("读取公开价格目录失败：{error}"))?;
    if bytes.len() as u64 > MAX_RESPONSE_BYTES {
        return Err("公开价格目录响应超过 8 MiB 限制".to_owned());
    }
    String::from_utf8(bytes).map_err(|_| "公开价格目录不是 UTF-8 JSON".to_owned())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CATALOG: &str = r#"{
      "openai": {
        "id": "openai",
        "name": "OpenAI",
        "models": {
          "gpt-5": {
            "id": "gpt-5",
            "name": "GPT-5",
            "cost": {
              "input": 1.25, "output": 10, "cache_read": 0.125,
              "tiers": [
                {"tier":{"type":"context","size":100}, "input":2, "cache_read":0},
                {"tier":{"type":"batch","size":200}, "input":5}
              ]
            }
          }
        }
      },
      "anthropic": {
        "id": "anthropic",
        "name": "Anthropic",
        "models": {
          "claude-sonnet-4-6": {
            "id": "claude-sonnet-4-6",
            "name": "Claude Sonnet 4.6",
            "cost": {
              "input": 3,
              "output": 15,
              "cache_read": 0.3,
              "cache_write": 3.75
            }
          }
        }
      }
    }"#;

    #[test]
    fn local_reference_prices_use_one_hour_rates_for_seeded_desktop_prices() {
        let data_dir = std::env::temp_dir().join(format!(
            "ts-reference-seeded-prices-{:016x}",
            getrandom::u64().unwrap()
        ));
        let draft = crate::config_draft::template(&data_dir, &data_dir.join("plugins"));
        let configured: PriceTable = serde_json::from_value(draft["pricing"].clone()).unwrap();
        let model = "claude-opus-4-8";
        let rates = local_reference_prices(&data_dir, &configured, BTreeSet::from([model]), None);
        let usage = token_station_protocol::Usage {
            input_tokens: 10_000,
            cache_write_tokens: 10_000,
            cache_write_1h_tokens: 10_000,
            ..Default::default()
        };
        assert_eq!(rates[model].cost_micros(&usage), Some(100_000));

        let explicit_zero = configured
            .next_with_model(model, ModelPrice::default())
            .unwrap();
        let rates =
            local_reference_prices(&data_dir, &explicit_zero, BTreeSet::from([model]), None);
        assert_eq!(rates[model].cost_micros(&usage), Some(0));
    }

    #[test]
    fn local_reference_prices_keep_bundled_context_when_the_live_cost_has_no_tiers() {
        let data_dir = std::env::temp_dir().join(format!(
            "ts-reference-missing-tiers-{:016x}",
            getrandom::u64().unwrap()
        ));
        let fixture = br#"{
            "openai": {"models": {
                "gpt-6.2-astra": {"cost":{"input":10,"output":41,"cache_read":0.5}},
                "gpt-6.2-sol": {"cost":{"input":2,"output":10,"cache_read":0.1}},
                "gpt-6.1-sol": {"cost":{"input":2,"output":10,"cache_read":0.1,
                    "tiers":[{"tier":{"type":"context","size":300000},"input":5}]}}
            }}
        }"#;
        write_cache(&data_dir, CatalogCacheKind::Prices, fixture).unwrap();
        let rates = local_reference_prices(
            &data_dir,
            &PriceTable::default(),
            BTreeSet::from(["gpt-6.2-astra", "openai/gpt-6.2-sol", "gpt-6.1-sol"]),
            None,
        );
        fs::remove_dir_all(data_dir).unwrap();
        let mut usage = token_station_protocol::Usage {
            input_tokens: 272_000,
            output_tokens: 1_000,
            cache_read_tokens: 200_000,
            ..Default::default()
        };
        assert_eq!(rates["gpt-6.2-astra"].cost_micros(&usage), Some(861_000));
        usage.input_tokens += 1;
        assert_eq!(rates["gpt-6.2-astra"].cost_micros(&usage), Some(1_372_016));
        assert_eq!(
            rates["openai/gpt-6.2-sol"].cost_micros(&usage),
            Some(343_004)
        );
        assert_eq!(
            rates["gpt-6.1-sol"]
                .context_tiers
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            [300_000]
        );
    }

    #[test]
    fn local_reference_prices_fill_only_missing_live_context_rates() {
        let data_dir = std::env::temp_dir().join(format!(
            "ts-reference-incomplete-tier-{:016x}",
            getrandom::u64().unwrap()
        ));
        let fixture = br#"{
            "openai": {"models": {
                "gpt-6.2-astra": {"cost":{"input":8,"output":40,"cache_read":0.4,
                    "tiers":[{"tier":{"type":"context","size":272000},"output":60}]}},
                "gpt-6.2-sol": {"cost":{"input":2,"output":10,"cache_read":0.1,
                    "tiers":[{"tier":{"type":"context","size":272000},"input":0,"output":11}]}}
            }}
        }"#;
        write_cache(&data_dir, CatalogCacheKind::Prices, fixture).unwrap();
        let prices = local_reference_prices(
            &data_dir,
            &PriceTable::default(),
            BTreeSet::from(["gpt-6.2-astra", "gpt-6.2-sol"]),
            None,
        );
        fs::remove_dir_all(data_dir).unwrap();
        let usage = token_station_protocol::Usage {
            input_tokens: 300_000,
            output_tokens: 100_000,
            ..Default::default()
        };
        assert_eq!(
            prices["gpt-6.2-astra"].cost_micros(&usage),
            Some(10_800_000)
        );
        assert_eq!(prices["gpt-6.2-sol"].cost_micros(&usage), Some(1_100_000));
        assert_eq!(
            prices["gpt-6.2-sol"].context_tiers[&272_000]
                .price
                .cache_read_per_mtok,
            200_000
        );
    }

    #[test]
    fn local_reference_prices_restore_missing_later_context_tiers() {
        let data_dir = std::env::temp_dir().join(format!(
            "ts-reference-missing-late-tiers-{:016x}",
            getrandom::u64().unwrap()
        ));
        let fixture = br#"{
            "alibaba": {"models": {
                "qwen3-coder-flash": {"cost":{"input":0.3,"output":1.5,"cache_read":0.06,
                    "tiers":[{"tier":{"type":"context","size":32000},"input":0.5,"output":2.5,"cache_read":0}]}}
            }},
            "alibaba-cn": {"models": {
                "qwen3-coder-flash": {"cost":{"input":0.144,"output":0.574,"cache_read":0.0288,
                    "tiers":[
                        {"tier":{"type":"context","size":32000},"input":0.216,"output":0.861},
                        {"tier":{"type":"context","size":256000},"input":0.75,"output":4}
                    ]}}
            }}
        }"#;
        write_cache(&data_dir, CatalogCacheKind::Prices, fixture).unwrap();
        let model = "alibaba/qwen3-coder-flash";
        let regional_model = "alibaba-cn/qwen3-coder-flash";
        let prices = local_reference_prices(
            &data_dir,
            &PriceTable::default(),
            BTreeSet::from([model, regional_model]),
            None,
        );
        fs::remove_dir_all(data_dir).unwrap();
        let price = &prices[model];
        assert_eq!(price.context_tiers[&32_000].price.cache_read_per_mtok, 0);
        let mut usage = token_station_protocol::Usage {
            input_tokens: 300_000,
            output_tokens: 100_000,
            ..Default::default()
        };
        assert_eq!(price.cost_micros(&usage), Some(1_440_000));
        assert_eq!(prices[regional_model].cost_micros(&usage), Some(625_000));
        usage.input_tokens = 200_000;
        assert_eq!(price.cost_micros(&usage), Some(560_000));
        assert_eq!(prices[regional_model].cost_micros(&usage), Some(215_200));
    }

    #[test]
    fn local_reference_prices_restore_earlier_context_tiers_from_a_shared_schedule() {
        let data_dir = std::env::temp_dir().join(format!(
            "ts-reference-missing-early-tiers-{:016x}",
            getrandom::u64().unwrap()
        ));
        let fixture = br#"{
            "alibaba": {"models": {
                "qwen3-coder-flash": {"cost":{"input":0.3,"output":1.5,"cache_read":0.06,
                    "tiers":[{"tier":{"type":"context","size":256000},"input":1.7,"output":9.6}]}}
            }}
        }"#;
        write_cache(&data_dir, CatalogCacheKind::Prices, fixture).unwrap();
        let model = "alibaba/qwen3-coder-flash";
        let prices = local_reference_prices(
            &data_dir,
            &PriceTable::default(),
            BTreeSet::from([model]),
            None,
        );
        fs::remove_dir_all(data_dir).unwrap();
        let price = &prices[model];
        let mut usage = token_station_protocol::Usage {
            input_tokens: 100_000,
            output_tokens: 100_000,
            ..Default::default()
        };
        assert_eq!(price.cost_micros(&usage), Some(300_000));
        usage.input_tokens = 300_000;
        assert_eq!(price.cost_micros(&usage), Some(1_470_000));
    }

    #[test]
    fn local_reference_prices_require_exact_ids_and_prefer_explicit_generic_rates() {
        let nonce = getrandom::u64().unwrap();
        let data_dir = std::env::temp_dir().join(format!("ts-local-reference-prices-{nonce:016x}"));
        write_cache(&data_dir, CatalogCacheKind::Prices, CATALOG.as_bytes()).unwrap();
        let configured = PriceTable {
            models: BTreeMap::from([
                ("gpt-6.1-sol".into(), ModelPrice::default()),
                ("relay/gpt-6.2-sol".into(), ModelPrice::default()),
            ]),
            ..Default::default()
        };
        let prices = local_reference_prices(
            &data_dir,
            &configured,
            BTreeSet::from([
                "gpt-6.1-sol",
                "gpt-6.2-sol",
                "gpt-6.2-astra",
                "codex-auto-review",
                "gpt-6.2-sol-fast",
                "relay/gpt-6.2-sol",
                "gpt-5",
                "gpt-5-2099-01-01",
                "claude-sonnet-4-6",
            ]),
            None,
        );
        assert_eq!(prices["gpt-6.1-sol"].base.price, ModelPrice::default());
        assert!(prices["gpt-6.1-sol"].context_tiers.is_empty());
        assert_eq!(
            prices["gpt-6.2-sol"].base.price.cache_read_per_mtok,
            100_000
        );
        assert_eq!(prices["gpt-5"].base.price.output_per_mtok, 10_000_000);
        let context_tiers = &prices["gpt-5"].context_tiers;
        assert_eq!(context_tiers.len(), 1);
        assert_eq!(context_tiers[&100].price.input_per_mtok, 2_000_000);
        assert_eq!(context_tiers[&100].price.output_per_mtok, 10_000_000);
        assert_eq!(context_tiers[&100].price.cache_read_per_mtok, 0);
        assert!(!context_tiers[&100].missing_cache_read_rate);
        let astra = &prices["gpt-6.2-astra"];
        assert_eq!(astra.base.price.input_per_mtok, 8_000_000);
        let mut usage = token_station_protocol::Usage {
            input_tokens: 272_000,
            output_tokens: 1_000,
            cache_read_tokens: 200_000,
            ..Default::default()
        };
        assert_eq!(astra.cost_micros(&usage), Some(696_000));
        usage.input_tokens += 1;
        assert_eq!(astra.cost_micros(&usage), Some(1_372_016));
        assert_eq!(
            prices["claude-sonnet-4-6"]
                .base
                .price
                .cache_write_1h_per_mtok,
            Some(6_000_000)
        );
        assert!(!prices.contains_key("gpt-6.2-sol-fast"));
        assert!(!prices.contains_key("codex-auto-review"));
        assert!(!prices.contains_key("gpt-5-2099-01-01"));
        assert!(!prices.contains_key("relay/gpt-6.2-sol"));
        fs::remove_dir_all(data_dir).unwrap();
    }

    #[test]
    fn mainstream_text_model_prices_are_available_without_network_or_cache() {
        let models = BTreeSet::from([
            "gpt-6.2-astra",
            "claude-sonnet-5-5",
            "gemini-4-neon",
            "grok-4.7",
            "deepseek-v4-pro",
            "qwen4-max",
            "kimi-k3.1-pro",
            "glm-5.4",
            "minimax-m3.1-flash",
            "mistral-large-4",
            "muse-spark-1.3",
            "command-a-reasoning-08-2025",
            "sonar-pro",
            "mimo-v2.6-pro",
            "step-5",
            "doubao-seed-2-1-pro-260915",
            "hy4",
            "nova-2-pro-v1",
            "LongCat-2.5",
        ]);
        let empty = std::env::temp_dir().join(format!(
            "ts-offline-prices-{:016x}",
            getrandom::u64().unwrap()
        ));
        let prices = local_reference_prices(&empty, &PriceTable::default(), models.clone(), None);
        for model in models {
            assert!(
                prices.contains_key(model),
                "missing offline price for {model}"
            );
        }
        let cohere = &prices["command-a-reasoning-08-2025"];
        let mut usage = token_station_protocol::Usage {
            input_tokens: 1_000_000,
            output_tokens: 1_000_000,
            ..Default::default()
        };
        assert_eq!(cohere.cost_micros(&usage), Some(12_500_000));
        usage.cache_read_tokens = 1;
        assert_eq!(cohere.cost_micros(&usage), None);
    }

    #[test]
    fn mainstream_prices_prefer_live_developer_rates_and_respect_regional_scope() {
        let nonce = getrandom::u64().unwrap();
        let dir = std::env::temp_dir().join(format!("ts-reference-model-scope-{nonce:016x}"));
        let fixture = br#"{
            "alibaba":{"models":{
                "qwen4-max":{"cost":{"input":3.25,"output":7}},
                "kimi-k3.1-pro":{"cost":{"input":99,"output":99}}
            }},
            "alibaba-cn":{"models":{"qwen4-max":{"cost":{"input":4,"output":8}}}},
            "openai":{"models":{"shared-test":{"cost":{"input":1,"output":1}}}},
            "google":{"models":{"shared-test":{"cost":{"input":1,"output":1}}}},
            "relay":{"models":{"relay-only":{"cost":{"input":1,"output":1}}}}
        }"#;
        write_cache(&dir, CatalogCacheKind::Prices, fixture).unwrap();
        let prices = local_reference_prices(
            &dir,
            &PriceTable::default(),
            BTreeSet::from([
                "qwen4-max",
                "alibaba-cn/qwen4-max",
                "alibaba/kimi-k3.1-pro",
                "kimi-k3.1-pro",
                "shared-test",
                "relay-only",
            ]),
            None,
        );
        assert_eq!(prices["qwen4-max"].base.price.input_per_mtok, 3_250_000);
        assert_eq!(
            prices["alibaba-cn/qwen4-max"].base.price.input_per_mtok,
            4_000_000
        );
        assert!(prices.contains_key("kimi-k3.1-pro"));
        assert!(!prices.contains_key("alibaba/kimi-k3.1-pro"));
        assert!(!prices.contains_key("shared-test"));
        assert!(!prices.contains_key("relay-only"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reference_catalog_populates_the_shared_cache_only_when_needed() {
        let nonce = getrandom::u64().unwrap();
        let data_dir = std::env::temp_dir().join(format!("ts-reference-catalog-{nonce:016x}"));
        let when_missing = reference_catalog(&data_dir, || {
            Some(CatalogFetch {
                body: CATALOG.to_owned(),
                observation_id: "fixture".to_owned(),
            })
        })
        .unwrap();
        assert!(when_missing["openai"].models.contains_key("gpt-5"));
        let from_cache =
            reference_catalog(&data_dir, || panic!("a fresh catalog needs no refresh")).unwrap();
        assert!(from_cache["openai"].models.contains_key("gpt-5"));
        fs::File::open(cache_path(&data_dir, CatalogCacheKind::Prices))
            .unwrap()
            .set_modified(UNIX_EPOCH)
            .unwrap();
        let stale_offline = reference_catalog(&data_dir, || None).unwrap();
        assert!(stale_offline["openai"].models.contains_key("gpt-5"));
        fs::remove_dir_all(data_dir).unwrap();
    }

    #[test]
    fn maps_desktop_regional_presets_to_current_catalog_namespaces() {
        assert_eq!(normalize_provider_id("glm_cn"), "zhipuai");
        assert_eq!(normalize_provider_id("glm"), "zai");
        assert_eq!(normalize_provider_id("glm_coding"), "zai-coding-plan");
        assert_eq!(normalize_provider_id("kimi"), "moonshotai-cn");
        assert_eq!(normalize_provider_id("qwen"), "alibaba-cn");
        assert_eq!(normalize_provider_id("qwen_singapore"), "alibaba");
    }

    #[test]
    fn missing_cache_write_price_falls_back_to_standard_input_price() {
        let suggestion = suggest_from_json(CATALOG, Some("openai"), "gpt-5", 42)
            .unwrap()
            .expect("price suggestion");

        assert_eq!(suggestion.input_per_mtok, 1_250_000);
        assert_eq!(suggestion.cache_write_per_mtok, 1_250_000);
    }

    #[test]
    fn missing_cache_read_price_remains_unpriced() {
        let incomplete = r#"{
          "openai": {
            "id": "openai",
            "models": {
              "gpt-5": {
                "id": "gpt-5",
                "cost": {"input": 1.25, "output": 10}
              }
            }
          }
        }"#;

        assert!(suggest_from_json(incomplete, Some("openai"), "gpt-5", 42)
            .unwrap()
            .is_none());
    }

    #[test]
    fn resolves_several_requested_models_from_one_catalog_parse() {
        let suggestions = suggest_many_from_json(
            CATALOG,
            Some("anthropic"),
            &["claude-sonnet-4.6@high".to_owned(), "missing".to_owned()],
            42,
        )
        .unwrap();

        assert_eq!(suggestions.len(), 1);
        assert_eq!(suggestions[0].requested_model_id, "claude-sonnet-4.6@high");
        assert_eq!(suggestions[0].suggestion.model_id, "claude-sonnet-4-6");
        assert_eq!(suggestions[0].suggestion.cache_write_per_mtok, 3_750_000);
        assert!(!price_suggestions_cover_every_request(
            &suggestions,
            &["claude-sonnet-4.6@high".to_owned(), "missing".to_owned()],
        ));
        assert!(price_suggestions_cover_every_request(
            &suggestions,
            &["claude-sonnet-4.6@high".to_owned()],
        ));
    }

    #[test]
    fn infers_the_official_provider_and_normalizes_safe_aliases() {
        let suggestion = suggest_from_json(CATALOG, None, "anthropic/claude-sonnet-4.6@high", 42)
            .unwrap()
            .unwrap();
        assert_eq!(suggestion.provider_id, "anthropic");
        assert_eq!(suggestion.model_id, "claude-sonnet-4-6");
        assert_eq!(suggestion.cache_write_per_mtok, 3_750_000);
    }

    #[test]
    fn normalizes_a_dot_variant_with_a_date_snapshot_suffix() {
        let suggestion = suggest_from_json(
            CATALOG,
            None,
            "anthropic/claude-sonnet-4.6-20260101@high",
            42,
        )
        .unwrap()
        .unwrap();
        assert_eq!(suggestion.model_id, "claude-sonnet-4-6");
    }

    #[test]
    fn non_ascii_model_ids_never_panic_during_date_suffix_detection() {
        assert_eq!(strip_date_suffix("模型abcdefghi"), "模型abcdefghi");
    }

    #[test]
    fn does_not_guess_when_a_model_is_ambiguous_across_providers() {
        let duplicated = CATALOG.replace(
            r#""claude-sonnet-4-6": {"#,
            r#""gpt-5": {
              "id": "gpt-5",
              "name": "GPT-5 mirror",
              "cost": {"input": 2, "output": 12}
            },
            "claude-sonnet-4-6": {"#,
        );
        assert!(suggest_from_json(&duplicated, None, "unknown/gpt-5", 42)
            .unwrap()
            .is_none());
    }

    #[test]
    fn writes_and_reads_only_the_public_catalog_cache() {
        let data_dir = std::env::temp_dir().join(format!(
            "token-station-pricing-catalog-{}-{}",
            std::process::id(),
            now_ms()
        ));
        write_cache(&data_dir, CatalogCacheKind::Models, CATALOG.as_bytes()).unwrap();
        write_cache(&data_dir, CatalogCacheKind::Prices, CATALOG.as_bytes()).unwrap();
        for kind in [CatalogCacheKind::Models, CatalogCacheKind::Prices] {
            let cached = read_cache(&data_dir, kind).unwrap();
            assert_eq!(cached.body, CATALOG);
            assert!(cached.fresh);
        }
        std::fs::remove_dir_all(data_dir).unwrap();
    }

    #[test]
    fn fresh_kind_specific_caches_serve_models_and_advisory_prices_without_network() {
        let data_dir = std::env::temp_dir().join(format!(
            "token-station-pricing-fresh-cache-{}-{}",
            std::process::id(),
            now_ms()
        ));
        write_cache(&data_dir, CatalogCacheKind::Models, CATALOG.as_bytes()).unwrap();
        write_cache(&data_dir, CatalogCacheKind::Prices, CATALOG.as_bytes()).unwrap();
        let egress = token_station_cli::config::EgressConfig::default();
        let secrets = token_station_cli::secrets::SecretStore::default();

        let models = list_public_provider_models_with_cache_egress(
            &data_dir,
            &["anthropic".to_owned()],
            &egress,
            &secrets,
        )
        .unwrap();
        assert_eq!(models.source, "cache");
        assert_eq!(
            models.providers.get("anthropic").unwrap(),
            &["claude-sonnet-4-6"]
        );

        let prices = suggest_many_with_cache_egress(
            &data_dir,
            Some("anthropic"),
            &["claude-sonnet-4-6".to_owned()],
            &egress,
            &secrets,
        )
        .unwrap();
        assert_eq!(prices.len(), 1);
        assert_eq!(prices[0].suggestion.catalog_source, "cache");
        assert!(suggest_with_cache_egress(
            &data_dir,
            Some("anthropic"),
            "claude-sonnet-4-6",
            &egress,
            &secrets,
        )
        .unwrap()
        .is_some());
        std::fs::remove_dir_all(data_dir).unwrap();
    }

    #[test]
    fn rejects_semantically_empty_catalog_results() {
        assert!(
            public_provider_models_from_json("{}", &["openai".to_owned()], 42, "live",).is_err()
        );
        assert!(suggest_many_from_json("{}", Some("openai"), &["gpt-5".to_owned()], 42,).is_err());

        let ambiguous = r#"{
          "0": {"id": "openai", "models": {"gpt-x": {"id": "gpt-x"}}},
          "openai": {"id": "openai", "models": {"gpt-5": {"id": "gpt-5"}}}
        }"#;
        assert!(
            public_provider_models_from_json(ambiguous, &["openai".to_owned()], 42, "live",)
                .unwrap_err()
                .contains("ambiguous")
        );
        assert!(!cache_candidate_preserves_semantics(
            ambiguous,
            None,
            CatalogCacheKind::Models,
        ));
    }

    #[test]
    fn cache_replacement_preserves_semantic_identity_and_complete_prices() {
        let partial = r#"{
          "openai": {
            "id": "openai",
            "models": {"gpt-5": {"id": "gpt-5"}}
          }
        }"#;
        let unrelated = r#"{
          "unrelated": {
            "id": "unrelated",
            "models": {"other": {"id": "other"}}
          }
        }"#;
        let incomplete_price =
            CATALOG.replace("\"cache_read\": 0.3", "\"cache_read_omitted\": 0.3");
        let downgraded_cache_write =
            CATALOG.replace("\"cache_write\": 3.75", "\"cache_write_omitted\": 3.75");

        assert!(!cache_candidate_preserves_semantics(
            partial,
            Some(CATALOG),
            CatalogCacheKind::Models,
        ));
        assert!(!cache_candidate_preserves_semantics(
            unrelated,
            Some(partial),
            CatalogCacheKind::Models,
        ));
        assert!(cache_candidate_preserves_semantics(
            CATALOG,
            Some(partial),
            CatalogCacheKind::Models,
        ));
        assert!(!cache_candidate_preserves_semantics(
            &incomplete_price,
            Some(CATALOG),
            CatalogCacheKind::Prices,
        ));
        assert!(!cache_candidate_preserves_semantics(
            &downgraded_cache_write,
            Some(CATALOG),
            CatalogCacheKind::Prices,
        ));
        assert!(!cache_candidate_preserves_semantics(
            "{}",
            Some(CATALOG),
            CatalogCacheKind::Prices,
        ));
    }

    #[test]
    fn cache_requires_two_matching_observations_before_committing_a_shrink() {
        let data_dir = std::env::temp_dir().join(format!(
            "token-station-pricing-shrink-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let full = r#"{
          "openai": {"id": "openai", "models": {
            "gpt-a": {"id": "gpt-a"},
            "gpt-b": {"id": "gpt-b"}
          }}
        }"#;
        let retired = r#"{
          "openai": {"id": "openai", "models": {
            "gpt-b": {"id": "gpt-b"}
          }}
        }"#;
        write_cache(&data_dir, CatalogCacheKind::Models, full.as_bytes()).unwrap();

        assert!(!commit_cache_if_preserves(
            &data_dir,
            CatalogCacheKind::Models,
            retired,
            "observation-1",
        )
        .unwrap());
        assert_eq!(
            read_cache(&data_dir, CatalogCacheKind::Models)
                .unwrap()
                .body,
            full
        );
        assert!(!commit_cache_if_preserves(
            &data_dir,
            CatalogCacheKind::Models,
            retired,
            "observation-1",
        )
        .unwrap());
        assert!(commit_cache_if_preserves(
            &data_dir,
            CatalogCacheKind::Models,
            retired,
            "observation-2",
        )
        .unwrap());
        assert_eq!(
            read_cache(&data_dir, CatalogCacheKind::Models)
                .unwrap()
                .body,
            retired
        );
        assert!(!pending_cache_path(&data_dir, CatalogCacheKind::Models).exists());
        std::fs::remove_dir_all(data_dir).unwrap();
    }

    #[test]
    fn repeated_omission_never_erases_an_explicit_cache_write_price() {
        let data_dir = std::env::temp_dir().join(format!(
            "token-station-pricing-explicit-cache-write-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let omitted = CATALOG.replace("\"cache_write\": 3.75", "\"cache_write_omitted\": 3.75");
        write_cache(&data_dir, CatalogCacheKind::Prices, CATALOG.as_bytes()).unwrap();

        for observation in ["observation-1", "observation-2", "observation-3"] {
            assert!(!commit_cache_if_preserves(
                &data_dir,
                CatalogCacheKind::Prices,
                &omitted,
                observation,
            )
            .unwrap());
        }
        assert_eq!(
            read_cache(&data_dir, CatalogCacheKind::Prices)
                .unwrap()
                .body,
            CATALOG
        );
        assert!(!pending_cache_path(&data_dir, CatalogCacheKind::Prices).exists());
        std::fs::remove_dir_all(data_dir).unwrap();
    }

    #[test]
    fn lists_only_current_text_models_for_requested_provider_channels() {
        let catalog = r#"{
          "alibaba-cn": {
            "id": "alibaba-cn",
            "name": "Alibaba (China)",
            "models": {
              "glm-5.2": {
                "id": "glm-5.2",
                "name": "GLM-5.2",
                "modalities": {"input": ["text"], "output": ["text"]}
              },
              "old-model": {
                "id": "old-model",
                "name": "Old",
                "status": "deprecated",
                "modalities": {"input": ["text"], "output": ["text"]}
              },
              "image-only": {
                "id": "image-only",
                "name": "Image",
                "modalities": {"input": ["text"], "output": ["image"]}
              },
              "text-embedding-3-small": {
                "id": "text-embedding-3-small",
                "name": "Embedding",
                "family": "text-embedding",
                "modalities": {"input": ["text"], "output": ["text"]}
              },
              "whisper-large-v3": {
                "id": "whisper-large-v3",
                "name": "Whisper",
                "family": "whisper",
                "modalities": {"input": ["audio"], "output": ["text"]}
              },
              "bad-id": {
                "id": "bad\u0000id",
                "name": "Bad",
                "modalities": {"input": ["text"], "output": ["text"]}
              }
            }
          },
          "empty": {
            "id": "empty",
            "name": "Empty after filtering",
            "models": {
              "image-only": {
                "id": "image-only",
                "name": "Image",
                "modalities": {"input": ["text"], "output": ["image"]}
              }
            }
          }
        }"#;

        let result = public_provider_models_from_json(
            catalog,
            &[
                "qwen".to_owned(),
                "empty".to_owned(),
                "volcengine_ark".to_owned(),
            ],
            42,
            "live",
        )
        .unwrap();

        assert_eq!(
            result.providers.get("qwen"),
            Some(&vec!["glm-5.2".to_owned()])
        );
        assert_eq!(
            result.unavailable_provider_ids,
            vec!["empty", "volcengine_ark"]
        );
        assert_eq!(result.source, "live");
        assert_eq!(result.fetched_at_ms, 42);
    }

    #[test]
    fn maps_all_supported_desktop_channel_aliases() {
        let expected = [
            ("gemini", "google"),
            ("nvidia_nim", "nvidia"),
            ("siliconflow", "siliconflow-cn"),
            ("siliconflow_global", "siliconflow"),
            ("together", "togetherai"),
            ("fireworks", "fireworks-ai"),
            ("stepfun", "stepfun"),
            ("stepfun_plan", "stepfun-step-plan"),
            ("xiaomi_mimo", "xiaomi"),
            ("novita", "novita-ai"),
        ];

        for (desktop, public) in expected {
            assert_eq!(normalize_provider_id(desktop), public);
        }

        assert_eq!(normalize_public_model_provider_id("qwen_singapore"), None);
        assert_eq!(normalize_public_model_provider_id("qwen_us"), None);
    }

    #[test]
    fn exact_provider_ids_win_before_regional_alias_normalization() {
        let catalog = r#"{
          "siliconflow": {
            "id": "siliconflow",
            "models": {"global-model": {"id": "global-model"}}
          },
          "siliconflow-cn": {
            "id": "siliconflow-cn",
            "models": {"china-model": {"id": "china-model"}}
          }
        }"#;

        let result = public_provider_models_from_json(
            catalog,
            &["siliconflow".to_owned(), "siliconflow_global".to_owned()],
            42,
            "live",
        )
        .unwrap();

        assert_eq!(result.providers["siliconflow"], vec!["china-model"]);
        assert_eq!(result.providers["siliconflow_global"], vec!["global-model"]);
    }
}
