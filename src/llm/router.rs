use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use clap::ValueEnum;
use serde::Deserialize;

use super::{AgentRequest, LlmProvider, LlmResponse, PlanRequest, provider_client};
use crate::config::{self, FileConfig, ProviderKind};
use crate::plan::ExecutionPlan;
use crate::{FagentError, Result};

const MINUTE: Duration = Duration::from_secs(60);
const DAY: Duration = Duration::from_secs(86_400);
const SHORT_WAIT: Duration = Duration::from_secs(2);
const OUTPUT_ESTIMATE: u64 = 1024;

#[derive(Default, Deserialize)]
struct Catalog {
    #[serde(default)]
    providers: BTreeMap<String, CatalogProvider>,
    #[serde(default)]
    models: BTreeMap<String, Vec<CatalogModel>>,
    default_provider: Option<ProviderKind>,
    default_model: Option<String>,
}

#[derive(Default, Deserialize)]
struct CatalogProvider {
    #[serde(default)]
    api_keys: Vec<Option<String>>,
    base_url: Option<String>,
    #[serde(default)]
    tpm_basis: String,
    #[serde(default)]
    models: Vec<CatalogModel>,
}

#[derive(Deserialize)]
struct CatalogModel {
    model_id: String,
    #[serde(default)]
    category: String,
    rate_limits: Option<Limits>,
}

#[derive(Clone, Copy, Default, Deserialize)]
struct Limits {
    rpm: Option<u64>,
    rpd: Option<u64>,
    tpm: Option<u64>,
    tpd: Option<u64>,
    itpm: Option<u64>,
    otpm: Option<u64>,
}

type Candidate = (ProviderKind, String);

pub fn build_routed_provider(
    provider: Option<ProviderKind>,
    model: Option<String>,
    catalog_path: Option<&Path>,
    fallbacks: &[String],
) -> Result<(Box<dyn LlmProvider>, String, Option<std::path::PathBuf>)> {
    let executable = std::env::current_exe()?;
    let (mut catalog, active_path, mut file) = load_settings(catalog_path, &executable)?;
    for (provider, models) in std::mem::take(&mut catalog.models) {
        catalog
            .providers
            .entry(provider)
            .or_default()
            .models
            .extend(models);
    }
    file.default_provider = catalog.default_provider.take().or(file.default_provider);
    file.default_model = catalog.default_model.take().or(file.default_model);
    file.ollama_base_url = catalog
        .providers
        .get("ollama")
        .and_then(|settings| settings.base_url.clone())
        .or(file.ollama_base_url);
    let saved_provider = file
        .default_provider
        .as_ref()
        .unwrap_or(&ProviderKind::OpenAi);
    let model_selected = model.is_some()
        || (file.default_model.is_some()
            && provider.as_ref().is_none_or(|kind| kind == saved_provider));
    let provider_selected =
        provider.is_some() || file.default_provider.is_some() || model.is_some();
    let mut primary = config::resolve_provider_model(provider, model, &file);
    if !model_selected
        && let Some(model) = catalog
            .providers
            .get(provider_name(&primary.0))
            .and_then(|entry| entry.models.iter().find(|model| model.is_chat()))
    {
        primary.1.clone_from(&model.model_id);
    }
    let mut candidates = Vec::new();
    if provider_selected
        || catalog.providers.is_empty()
        || catalog.providers.contains_key(provider_name(&primary.0))
    {
        candidates.push(primary.clone());
    }
    for fallback in fallbacks {
        let (provider, model) = fallback
            .split_once(':')
            .ok_or_else(|| FagentError::Config("--fallback-model expects PROVIDER:MODEL".into()))?;
        let provider = ProviderKind::from_str(provider, true)
            .map_err(|_| FagentError::Config("unknown provider in --fallback-model".into()))?;
        if model.trim().is_empty() {
            return Err(FagentError::Config("fallback model cannot be empty".into()));
        }
        add_candidate(&mut candidates, (provider, model.to_owned()));
    }
    let mut catalog_providers = catalog
        .providers
        .iter()
        .filter_map(|(name, settings)| {
            let kind = ProviderKind::from_str(name, false).ok()?;
            (provider_name(&kind) == name).then_some((kind, settings))
        })
        .collect::<Vec<_>>();
    catalog_providers.sort_by_key(|(kind, _)| kind != &primary.0);
    for (provider, settings) in catalog_providers {
        if settings.models.is_empty() {
            add_candidate(
                &mut candidates,
                (provider.clone(), provider.default_model().into()),
            );
        }
        for model in &settings.models {
            if model.is_chat() {
                add_candidate(&mut candidates, (provider.clone(), model.model_id.clone()));
            }
        }
    }

    let ollama_base_url = file
        .ollama_base_url
        .or_else(|| std::env::var("OLLAMA_BASE_URL").ok())
        .unwrap_or_else(|| "http://127.0.0.1:11434".into());
    let mut clients: BTreeMap<&str, Option<Arc<dyn LlmProvider>>> = BTreeMap::new();
    let mut routes = Vec::new();
    for (provider, model) in candidates {
        let name = provider_name(&provider);
        if let std::collections::btree_map::Entry::Vacant(entry) = clients.entry(name) {
            let client =
                build_credential_pool(&provider, catalog.providers.get(name), &ollama_base_url)?;
            entry.insert(client);
        }
        let Some(client) = &clients[name] else {
            continue;
        };
        let config = catalog.providers.get(name);
        let limits = config
            .and_then(|provider| provider.models.iter().find(|item| item.model_id == model))
            .and_then(|item| item.rate_limits)
            .unwrap_or_default();
        routes.push(Route {
            name,
            model,
            client: Arc::clone(client),
            limits,
            input_only: config.map_or(name == "gemini", |p| {
                p.tpm_basis == "input" || (p.tpm_basis.is_empty() && name == "gemini")
            }),
        });
    }
    let model = routes.first().map(|route| route.model.clone()).ok_or_else(|| {
        FagentError::Config(
            "no eligible LLM models with credentials; fill in fagent.yaml, set a provider API key, or run fagent setup".into()
        )
    })?;
    Ok((Box::new(Router::new(routes)), model, active_path))
}

fn load_settings(
    explicit_path: Option<&Path>,
    executable: &Path,
) -> Result<(Catalog, Option<std::path::PathBuf>, FileConfig)> {
    let portable_path = executable.with_file_name("fagent.yaml");
    let path = explicit_path.unwrap_or(&portable_path);
    if let Some(catalog) = read_catalog(path, explicit_path.is_some())? {
        let legacy = if is_json(path) {
            config::load_file_config()?.0
        } else {
            FileConfig::default()
        };
        return Ok((catalog, Some(path.to_owned()), legacy));
    }
    let (legacy, config_path) = config::load_file_config()?;
    let path = config_path.with_file_name("llm.local.json");
    match read_catalog(&path, false)? {
        Some(catalog) => Ok((catalog, Some(path), legacy)),
        None => Ok((Catalog::default(), None, legacy)),
    }
}

fn is_json(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
}

fn read_catalog(path: &Path, required: bool) -> Result<Option<Catalog>> {
    let data = match std::fs::read_to_string(path) {
        Ok(data) => data,
        Err(error) if !required && error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(FagentError::Config(format!(
                "could not read LLM config {}: {error}",
                path.display()
            )));
        }
    };
    let data = data.trim_start_matches('\u{feff}');
    let parsed = if is_json(path) {
        serde_json::from_str(data).map_err(|error| Some((error.line(), error.column())))
    } else {
        serde_yaml_ng::from_str(data).map_err(|error| {
            error
                .location()
                .map(|location| (location.line(), location.column()))
        })
    };
    parsed.map(Some).map_err(|location| {
        let location = location.map_or_else(String::new, |(line, column)| {
            format!(" at line {line}, column {column}")
        });
        // Parser errors may include the text of a credential.
        FagentError::Config(format!("invalid LLM config {}{location}", path.display()))
    })
}

fn build_credential_pool(
    provider: &ProviderKind,
    settings: Option<&CatalogProvider>,
    ollama_base_url: &str,
) -> Result<Option<Arc<dyn LlmProvider>>> {
    if *provider == ProviderKind::Ollama {
        return provider_client(provider, None, ollama_base_url)
            .map(|client| Some(Arc::from(client)));
    }
    let mut keys = Vec::new();
    if let Some(key) = provider.env_var().and_then(|name| std::env::var(name).ok()) {
        add_key(&mut keys, &key);
    }
    if let Some(settings) = settings {
        for key in settings.api_keys.iter().flatten() {
            add_key(&mut keys, key);
        }
    }
    if keys.is_empty() {
        match config::read_api_key(provider) {
            Ok(Some(key)) => add_key(&mut keys, &key),
            Err(_) => tracing::debug!(
                provider = provider_name(provider),
                "could not read provider credential"
            ),
            Ok(None) => {}
        }
    }
    if keys.is_empty() {
        return Ok(None);
    }
    let clients = keys
        .into_iter()
        .map(|key| provider_client(provider, Some(key), ollama_base_url))
        .collect::<Result<Vec<_>>>()?;
    Ok(Some(Arc::new(CredentialPool {
        name: provider_name(provider),
        clients,
        current: AtomicUsize::new(0),
    })))
}

fn add_key(keys: &mut Vec<String>, key: &str) {
    let key = key.trim();
    if !key.is_empty()
        && !key.starts_with("REPLACE_WITH_")
        && !keys.iter().any(|value| value == key)
    {
        keys.push(key.into());
    }
}

struct CredentialPool {
    name: &'static str,
    clients: Vec<Box<dyn LlmProvider>>,
    current: AtomicUsize,
}

impl CredentialPool {
    async fn request<'a, T>(
        &'a self,
        send: impl Fn(&'a dyn LlmProvider) -> Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>
        + Send,
    ) -> Result<T> {
        loop {
            let index = self.current.load(Ordering::Relaxed);
            let Some(client) = self.clients.get(index) else {
                return Err(FagentError::ProviderCredentials(self.name.into()));
            };
            match send(client.as_ref()).await {
                Err(error) if error.credentials_rejected() => {
                    self.current.fetch_max(index + 1, Ordering::Relaxed);
                    if index + 1 < self.clients.len() {
                        tracing::warn!(
                            provider = self.name,
                            "API credential rejected; trying the next configured key"
                        );
                    }
                }
                result => return result,
            }
        }
    }
}

#[async_trait]
impl LlmProvider for CredentialPool {
    async fn plan(&self, request: &PlanRequest) -> Result<ExecutionPlan> {
        self.request(|client| Box::pin(client.plan(request))).await
    }

    async fn call(&self, request: &AgentRequest) -> Result<LlmResponse> {
        self.request(|client| Box::pin(client.call(request))).await
    }
}

impl CatalogModel {
    fn is_chat(&self) -> bool {
        matches!(self.category.as_str(), "" | "chat") && !self.model_id.trim().is_empty()
    }
}

fn provider_name(provider: &ProviderKind) -> &'static str {
    match provider {
        ProviderKind::OpenAi => "openai",
        ProviderKind::Groq => "groq",
        ProviderKind::Anthropic => "anthropic",
        ProviderKind::Gemini => "gemini",
        ProviderKind::Ollama => "ollama",
    }
}

fn add_candidate(candidates: &mut Vec<Candidate>, candidate: Candidate) {
    if !candidates.contains(&candidate) {
        candidates.push(candidate);
    }
}

struct Route {
    name: &'static str,
    model: String,
    client: Arc<dyn LlmProvider>,
    limits: Limits,
    input_only: bool,
}

#[derive(Default)]
struct Usage {
    attempts: VecDeque<(Instant, u64)>,
    cooldown: Option<Instant>,
    disabled: bool,
}

struct Router {
    routes: Vec<Route>,
    state: Mutex<RouterState>,
}

struct RouterState {
    preferred: usize,
    usage: Vec<Usage>,
}

impl Router {
    fn new(routes: Vec<Route>) -> Self {
        let usage = (0..routes.len()).map(|_| Usage::default()).collect();
        Self {
            routes,
            state: Mutex::new(RouterState {
                preferred: 0,
                usage,
            }),
        }
    }

    async fn request<T: Send>(
        &self,
        input_tokens: u64,
        send: impl for<'a> Fn(&'a Route) -> Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>> + Send,
    ) -> Result<T> {
        let mut attempted = vec![false; self.routes.len()];
        let mut failures = Vec::new();
        let mut waited = false;
        loop {
            let (selected, next) = self.reserve(input_tokens, &attempted);
            let Some(index) = selected else {
                if let Some(delay) = next.filter(|delay| *delay <= SHORT_WAIT && !waited) {
                    tokio::time::sleep(delay).await;
                    attempted.fill(false);
                    waited = true;
                    continue;
                }
                let detail = if failures.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", failures.join("; "))
                };
                return Err(FagentError::Provider(format!(
                    "no eligible LLM model within the retry window{detail}"
                )));
            };
            attempted[index] = true;
            let route = &self.routes[index];
            tracing::debug!(provider = route.name, model = %route.model, "sending LLM request");
            match send(route).await {
                Ok(value) => {
                    self.state.lock().expect("router state").preferred = index;
                    return Ok(value);
                }
                Err(error) => {
                    if !self.record_failure(index, &error) {
                        return Err(error);
                    }
                    tracing::warn!(provider = route.name, model = %route.model, %error, "LLM route unavailable");
                    failures.push(format!("{}/{}: {error}", route.name, route.model));
                }
            }
        }
    }

    fn reserve(&self, tokens: u64, attempted: &[bool]) -> (Option<usize>, Option<Duration>) {
        let mut state = self.state.lock().expect("router state");
        let now = Instant::now();
        let order = std::iter::once(state.preferred)
            .chain((0..self.routes.len()).filter(|&index| index != state.preferred));
        let order = order.collect::<Vec<_>>();
        let mut next = None;
        for index in order {
            let route = &self.routes[index];
            let usage = &mut state.usage[index];
            if usage.disabled {
                continue;
            }
            let delay = usage.delay(route, now, tokens);
            if delay.is_zero() && !attempted[index] {
                usage.attempts.push_back((now, tokens));
                return (Some(index), next);
            }
            if !delay.is_zero() {
                next = Some(next.map_or(delay, |current: Duration| current.min(delay)));
            }
        }
        (None, next)
    }

    fn record_failure(&self, index: usize, error: &FagentError) -> bool {
        let mut state = self.state.lock().expect("router state");
        let route = &self.routes[index];
        let fallback_delay = match error {
            error if error.credentials_rejected() => {
                for (other, usage) in self.routes.iter().zip(&mut state.usage) {
                    if other.name == route.name {
                        usage.disabled = true;
                    }
                }
                return true;
            }
            FagentError::ProviderStatus {
                status: 403 | 404, ..
            } => {
                state.usage[index].disabled = true;
                return true;
            }
            FagentError::ProviderStatus {
                status,
                retry_after,
                ..
            } if matches!(*status, 408 | 429 | 498) || (500..=599).contains(status) => {
                retry_after.unwrap_or(if *status == 429 { MINUTE } else { SHORT_WAIT })
            }
            FagentError::ProviderTransport(_) => SHORT_WAIT,
            _ => return false,
        };
        state.usage[index].cooldown =
            Instant::now().checked_add(fallback_delay.max(Duration::from_millis(100)));
        if state.usage[index].cooldown.is_none() {
            state.usage[index].disabled = true;
        }
        true
    }
}

impl Usage {
    fn delay(&mut self, route: &Route, now: Instant, input_tokens: u64) -> Duration {
        while self
            .attempts
            .front()
            .is_some_and(|(time, _)| now.duration_since(*time) >= DAY)
        {
            self.attempts.pop_front();
        }
        let mut delay = self
            .cooldown
            .map_or(Duration::ZERO, |until| until.saturating_duration_since(now));
        let limits = route.limits;
        let combined = if route.input_only { 0 } else { OUTPUT_ESTIMATE };
        for (limit, window, measure) in [
            (limits.rpm, MINUTE, Measure::Requests),
            (limits.rpd, DAY, Measure::Requests),
            (limits.tpm, MINUTE, Measure::Tokens(combined)),
            (limits.tpd, DAY, Measure::Tokens(combined)),
            (limits.itpm, MINUTE, Measure::Tokens(0)),
            (limits.otpm, MINUTE, Measure::Output),
        ] {
            let Some(limit) = limit else { continue };
            let cost = measure.cost(input_tokens);
            if cost > limit {
                return DAY;
            }
            let in_window = || {
                self.attempts
                    .iter()
                    .rev()
                    .take_while(|(time, _)| now.duration_since(*time) < window)
            };
            let mut total = in_window()
                .map(|(_, tokens)| measure.cost(*tokens))
                .sum::<u64>();
            for (time, tokens) in in_window().collect::<Vec<_>>().into_iter().rev() {
                if total <= limit - cost {
                    break;
                }
                total -= measure.cost(*tokens);
                delay = delay.max(window - now.duration_since(*time));
            }
        }
        delay
    }
}

#[derive(Clone, Copy)]
enum Measure {
    Requests,
    Tokens(u64),
    Output,
}

impl Measure {
    fn cost(self, input: u64) -> u64 {
        match self {
            Self::Requests => 1,
            Self::Tokens(output) => input + output,
            Self::Output => OUTPUT_ESTIMATE,
        }
    }
}

#[async_trait]
impl LlmProvider for Router {
    async fn plan(&self, request: &PlanRequest) -> Result<ExecutionPlan> {
        let bytes = super::compose_user_prompt(request).len() + super::system_prompt().len();
        self.request(bytes.div_ceil(4) as u64, |route| {
            let mut request = request.clone();
            request.model.clone_from(&route.model);
            Box::pin(async move { route.client.plan(&request).await })
        })
        .await
    }

    async fn call(&self, request: &AgentRequest) -> Result<LlmResponse> {
        let bytes = request
            .messages
            .iter()
            .map(|m| m.content.len() + 32)
            .sum::<usize>()
            + serde_json::to_vec(&request.tools)?.len();
        self.request(bytes.div_ceil(4) as u64, |route| {
            let mut request = request.clone();
            request.model.clone_from(&route.model);
            Box::pin(async move { route.client.call(&request).await })
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn finds_yaml_beside_the_executable_and_allows_an_explicit_override() {
        let directory = tempfile::tempdir().unwrap();
        let executable = directory.path().join("fagent.exe");
        let config_path = executable.with_file_name("fagent.yaml");
        std::fs::write(&config_path, include_str!("../../fagent.example.yaml")).unwrap();

        let (catalog, loaded_path, _) = load_settings(None, &executable).unwrap();
        assert_eq!(loaded_path.as_deref(), Some(config_path.as_path()));
        assert_eq!(catalog.default_provider, Some(ProviderKind::Gemini));
        assert_eq!(catalog.models["gemini"][0].model_id, "gemini-4-hydrogen");
        assert_eq!(catalog.models["groq"].len(), 2);

        let mut keys = Vec::new();
        for key in catalog.providers["gemini"].api_keys.iter().flatten() {
            add_key(&mut keys, key);
        }
        assert!(keys.is_empty());

        let override_path = directory.path().join("override.yml");
        std::fs::write(&override_path, "default_provider: groq\n").unwrap();
        let (catalog, loaded_path, _) = load_settings(Some(&override_path), &executable).unwrap();
        assert_eq!(loaded_path.as_deref(), Some(override_path.as_path()));
        assert_eq!(catalog.default_provider, Some(ProviderKind::Groq));
    }

    #[test]
    fn malformed_yaml_errors_keep_credential_contents_private() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("fagent.yaml");
        std::fs::write(&path, "providers:\n  groq:\n    api_keys: example-secret").unwrap();
        let Err(error) = read_catalog(&path, true) else {
            panic!("expected a config error")
        };
        assert!(!error.to_string().contains("example-secret"));
    }

    struct Scripted {
        calls: AtomicUsize,
        status: Option<u16>,
    }

    #[async_trait]
    impl LlmProvider for Scripted {
        async fn plan(&self, request: &PlanRequest) -> Result<ExecutionPlan> {
            self.call(&AgentRequest {
                model: request.model.clone(),
                messages: vec![],
                tools: vec![],
            })
            .await?;
            Ok(ExecutionPlan {
                workspace_root: Some(request.model.clone()),
                warnings: vec![],
                actions: vec![],
            })
        }

        async fn call(&self, request: &AgentRequest) -> Result<LlmResponse> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            match self.status {
                Some(status) => Err(FagentError::ProviderStatus {
                    stage: "test".into(),
                    status,
                    retry_after: Some(Duration::from_secs(120)),
                }),
                None => Ok(LlmResponse::Message(request.model.clone())),
            }
        }
    }

    #[tokio::test]
    async fn rotates_keys_only_for_credential_errors() {
        let make_pool = |status| CredentialPool {
            name: "test",
            clients: vec![
                Box::new(Scripted {
                    calls: AtomicUsize::new(0),
                    status: Some(status),
                }),
                Box::new(Scripted {
                    calls: AtomicUsize::new(0),
                    status: None,
                }),
            ],
            current: AtomicUsize::new(0),
        };
        let request = AgentRequest {
            model: "test".into(),
            messages: vec![],
            tools: vec![],
        };
        let rejected = make_pool(401);
        assert!(rejected.call(&request).await.is_ok());
        assert_eq!(rejected.current.load(Ordering::Relaxed), 1);
        for status in [429, 503] {
            let throttled = make_pool(status);
            assert!(
                matches!(throttled.call(&request).await, Err(FagentError::ProviderStatus { status: actual, .. }) if actual == status)
            );
            assert_eq!(throttled.current.load(Ordering::Relaxed), 0);
        }
    }

    fn route(
        name: &'static str,
        model: &str,
        status: Option<u16>,
        limits: Limits,
    ) -> (Route, Arc<Scripted>) {
        let provider = Arc::new(Scripted {
            calls: AtomicUsize::new(0),
            status,
        });
        (
            Route {
                name,
                model: model.into(),
                client: provider.clone(),
                limits,
                input_only: false,
            },
            provider,
        )
    }

    #[tokio::test]
    async fn rate_limit_and_overload_rotate_and_keep_the_working_model() {
        let (first, gemini) = route("gemini", "limited", Some(429), Limits::default());
        let (second, overloaded) = route("gemini", "overloaded", Some(503), Limits::default());
        let (third, groq) = route("groq", "working", None, Limits::default());
        let router = Router::new(vec![first, second, third]);
        let request = AgentRequest {
            model: "limited".into(),
            messages: vec![],
            tools: vec![],
        };
        for _ in 0..2 {
            assert!(
                matches!(router.call(&request).await.unwrap(), LlmResponse::Message(model) if model == "working")
            );
        }
        assert_eq!(gemini.calls.load(Ordering::SeqCst), 1);
        assert_eq!(overloaded.calls.load(Ordering::SeqCst), 1);
        assert_eq!(groq.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn known_quota_skips_request_in_planning_mode() {
        let (first, preferred) = route(
            "groq",
            "limited",
            None,
            Limits {
                rpd: Some(1),
                ..Limits::default()
            },
        );
        let (second, backup) = route("groq", "backup", None, Limits::default());
        let router = Router::new(vec![first, second]);
        let request = PlanRequest::new(
            "task".into(),
            "limited".into(),
            ".".into(),
            1,
            "{}".into(),
            false,
            false,
        );
        assert_eq!(
            router
                .plan(&request)
                .await
                .unwrap()
                .workspace_root
                .as_deref(),
            Some("limited")
        );
        assert_eq!(
            router
                .plan(&request)
                .await
                .unwrap()
                .workspace_root
                .as_deref(),
            Some("backup")
        );
        assert_eq!(preferred.calls.load(Ordering::SeqCst), 1);
        assert_eq!(backup.calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn reads_catalog_with_null_quotas_and_skips_non_chat_models() {
        let catalog: Catalog = serde_json::from_value(serde_json::json!({
            "providers": {"gemini": {"tpm_basis": "input", "models": [
                {"model_id": "one", "category": "chat", "rate_limits": {"rpm": 5, "rpd": null}},
                {"model_id": "two", "category": "audio", "rate_limits": {"ash": 30}}
            ]}}
        }))
        .unwrap();
        let models = &catalog.providers["gemini"].models;
        assert!(models[0].is_chat());
        let limits = models[0].rate_limits.unwrap();
        assert_eq!(limits.rpm, Some(5));
        assert_eq!(limits.rpd, None);
        assert!(!models[1].is_chat());
    }
}
