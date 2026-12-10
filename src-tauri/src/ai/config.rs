//! User-configured model endpoints.
//!
//! Endpoints live under the `ai` key of the policy file. API keys are encrypted
//! with a key derived from the master key, so reading or changing them needs an
//! unlocked session. The frontend never receives the `ai` policy key directly;
//! it reads [`AiSettingsView`] instead, which only says whether a key is set.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::credential_manager::{
    self, decrypt_with_master_key, encrypt_with_master_key, CredentialManagerState,
};
use crate::storage::StorageState;

/// Policy key that holds [`AiSettings`]. Hidden from the generic policy commands.
pub const POLICY_KEY: &str = "ai";

const KEY_PREFIX: &str = "v2:";
const LEGACY_KEY_PREFIX: &str = "v1:";
const MAX_NAME_CHARS: usize = 64;
const MAX_FIELD_CHARS: usize = 512;

pub const DEFAULT_CONTEXT_TOKENS: u32 = 128_000;
pub const LOCAL_CONTEXT_TOKENS: u32 = 32_768;
pub const MIN_CONTEXT_TOKENS: u32 = 8_192;
pub const MAX_CONTEXT_TOKENS: u32 = 2_000_000;

pub fn fallback_context_tokens(base_url: &str) -> u32 {
    if is_local_url(base_url) {
        LOCAL_CONTEXT_TOKENS
    } else {
        DEFAULT_CONTEXT_TOKENS
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    /// The Chat Completions protocol served by OpenAI and most compatible hosts.
    #[default]
    OpenaiCompatible,
    /// The Anthropic Messages protocol.
    Anthropic,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ApiKeyBinding(String);

impl ApiKeyBinding {
    fn provider(kind: ProviderKind, base_url: &str) -> Result<Self, String> {
        let chat = completion_endpoint(kind, base_url)?;
        let models = models_endpoint(kind, base_url)?;
        let protocol = match kind {
            ProviderKind::OpenaiCompatible => "openai_compatible",
            ProviderKind::Anthropic => "anthropic",
        };
        Ok(Self::new([protocol, chat.as_str(), models.as_str()]))
    }

    pub(crate) fn screening(endpoint: &reqwest::Url) -> Self {
        Self::new(["typesafe", endpoint.as_str()])
    }

    fn new<const N: usize>(parts: [&str; N]) -> Self {
        let mut digest = Sha256::new();
        for part in parts {
            digest.update(part.as_bytes());
            digest.update([0]);
        }
        Self(hex::encode(digest.finalize()))
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundApiKey {
    binding: ApiKeyBinding,
    secret: String,
}

impl BoundApiKey {
    #[cfg(test)]
    pub(crate) fn for_provider(
        kind: ProviderKind,
        base_url: &str,
        secret: String,
    ) -> Result<Self, String> {
        Ok(Self {
            binding: ApiKeyBinding::provider(kind, base_url)?,
            secret,
        })
    }

    fn check(&self, binding: &ApiKeyBinding) -> Result<&str, String> {
        if self.binding != *binding {
            return Err("AI_PROVIDER_KEY_UNREADABLE".into());
        }
        Ok(&self.secret)
    }
}

/// Whether the endpoint's model can call tools, as last measured by a test.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ToolCalling {
    #[default]
    Unknown,
    Supported,
    Unsupported,
}

/// Image input is independent of permission to send screenshot pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ImageInput {
    #[default]
    Unknown,
    Supported,
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ImageInputOverride {
    #[default]
    Auto,
    Supported,
    Unsupported,
}

impl ImageInputOverride {
    pub fn resolve(self, discovered: ImageInput) -> ImageInput {
        match self {
            Self::Auto => discovered,
            Self::Supported => ImageInput::Supported,
            Self::Unsupported => ImageInput::Unsupported,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredProvider {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub kind: ProviderKind,
    pub base_url: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_encrypted: Option<String>,
    #[serde(default)]
    pub tool_calling: ToolCalling,
    /// None uses model metadata; legacy numeric settings remain manual limits.
    #[serde(default)]
    pub context_tokens: Option<u32>,
    #[serde(default)]
    pub allow_images: bool,
    #[serde(default)]
    pub image_input_override: ImageInputOverride,
    #[serde(default)]
    pub image_input: ImageInput,
    #[serde(default)]
    pub image_input_checked_at_ms: Option<i64>,
}

impl StoredProvider {
    fn binding(&self) -> Result<ApiKeyBinding, String> {
        ApiKeyBinding::provider(self.kind, &self.base_url)
    }

    fn resolve_key(
        &self,
        credentials: &CredentialManagerState,
    ) -> Result<Option<BoundApiKey>, String> {
        self.api_key_encrypted
            .as_deref()
            .map(|stored| {
                let binding = self.binding()?;
                let key = decrypt_key(credentials, stored, &binding)?;
                key.check(&binding)?;
                Ok(key)
            })
            .transpose()
    }

    fn effective_image_input(&self) -> ImageInput {
        let fresh = self.image_input_checked_at_ms.is_some_and(|checked| {
            let age = chrono::Utc::now()
                .timestamp_millis()
                .saturating_sub(checked);
            (0..=30 * 24 * 60 * 60 * 1000).contains(&age)
        });
        self.image_input_override.resolve(if fresh {
            self.image_input
        } else {
            ImageInput::Unknown
        })
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AiSettings {
    #[serde(default)]
    pub providers: Vec<StoredProvider>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_provider_id: Option<String>,
    /// The user agreed that screenshot text may be sent to endpoints that are
    /// not on this computer.
    #[serde(default)]
    pub remote_consent: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProviderView {
    pub id: String,
    pub name: String,
    pub kind: ProviderKind,
    pub base_url: String,
    pub model: String,
    pub has_api_key: bool,
    pub tool_calling: ToolCalling,
    pub is_local: bool,
    pub context_tokens: u32,
    pub context_tokens_auto: bool,
    pub allow_images: bool,
    pub image_input_override: ImageInputOverride,
    pub image_input: ImageInput,
}

#[derive(Debug, Clone, Serialize)]
pub struct AiSettingsView {
    pub providers: Vec<ProviderView>,
    pub default_provider_id: Option<String>,
    pub remote_consent: bool,
}

/// An omitted key is retained only for the same protocol and endpoints.
/// An empty key explicitly clears the stored one.
#[derive(Debug, Clone, Deserialize)]
pub struct ProviderInput {
    #[serde(default)]
    pub id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub kind: ProviderKind,
    pub base_url: String,
    pub model: String,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub context_tokens: Option<u32>,
    #[serde(default)]
    pub allow_images: bool,
    #[serde(default)]
    pub image_input_override: ImageInputOverride,
}

/// Model discovery works before a model has been selected.
#[derive(Debug, Clone, Deserialize)]
pub struct ConnectionInput {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub kind: ProviderKind,
    pub base_url: String,
    #[serde(default)]
    pub api_key: Option<String>,
}

/// Everything needed to send a request, with the key already decrypted.
#[derive(Clone, Serialize, Deserialize)]
pub struct ResolvedProvider {
    #[serde(default)]
    pub id: Option<String>,
    pub kind: ProviderKind,
    pub base_url: String,
    pub model: String,
    pub api_key: Option<BoundApiKey>,
    pub tool_calling: ToolCalling,
    pub context_tokens: u32,
    #[serde(default)]
    pub allow_images: bool,
    #[serde(default)]
    pub image_input: ImageInput,
}

impl ResolvedProvider {
    pub(crate) fn checked_api_key(&self) -> Result<Option<&str>, String> {
        self.api_key
            .as_ref()
            .map(|key| key.check(&ApiKeyBinding::provider(self.kind, &self.base_url)?))
            .transpose()
    }
}

/// Protected recap payloads written before endpoint binding stored a string key
/// alongside the saved provider and are authenticated as a single record.
pub(crate) fn deserialize_staged_provider<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<ResolvedProvider, D::Error> {
    use serde::de::Error;
    let mut raw = serde_json::Value::deserialize(deserializer)?;
    if raw["api_key"].is_string() {
        let kind = serde_json::from_value(raw["kind"].take()).map_err(D::Error::custom)?;
        let base = raw["base_url"]
            .as_str()
            .ok_or_else(|| D::Error::custom("Missing provider endpoint"))?;
        let binding = ApiKeyBinding::provider(kind, base).map_err(D::Error::custom)?;
        raw["kind"] = serde_json::to_value(kind).map_err(D::Error::custom)?;
        let serde_json::Value::String(secret) = raw["api_key"].take() else {
            unreachable!()
        };
        raw["api_key"] =
            serde_json::to_value(BoundApiKey { binding, secret }).map_err(D::Error::custom)?;
    }
    serde_json::from_value(raw).map_err(D::Error::custom)
}

impl Default for ResolvedProvider {
    fn default() -> Self {
        Self {
            id: None,
            kind: ProviderKind::default(),
            base_url: String::new(),
            model: String::new(),
            api_key: None,
            tool_calling: ToolCalling::Unknown,
            context_tokens: DEFAULT_CONTEXT_TOKENS,
            allow_images: false,
            image_input: ImageInput::Unknown,
        }
    }
}

impl std::fmt::Debug for ResolvedProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolvedProvider")
            .field("kind", &self.kind)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("has_api_key", &self.api_key.is_some())
            .finish()
    }
}

impl AiSettings {
    pub fn load(storage: &StorageState) -> Result<Self, String> {
        let policy = storage.load_policy()?;
        Ok(policy
            .get(POLICY_KEY)
            .cloned()
            .and_then(|value| serde_json::from_value(value).ok())
            .unwrap_or_default())
    }

    pub fn save(&self, storage: &StorageState) -> Result<(), String> {
        let mut policy = storage.load_policy()?;
        let obj = policy
            .as_object_mut()
            .ok_or_else(|| "Existing policy is not a valid JSON object".to_string())?;
        obj.insert(
            POLICY_KEY.into(),
            serde_json::to_value(self).map_err(|e| e.to_string())?,
        );
        storage.save_policy(&policy)
    }

    pub fn view(&self) -> AiSettingsView {
        AiSettingsView {
            providers: self
                .providers
                .iter()
                .map(|p| ProviderView {
                    id: p.id.clone(),
                    name: p.name.clone(),
                    kind: p.kind,
                    base_url: p.base_url.clone(),
                    model: p.model.clone(),
                    has_api_key: p.api_key_encrypted.is_some(),
                    tool_calling: p.tool_calling,
                    is_local: is_local_url(&p.base_url),
                    context_tokens: p
                        .context_tokens
                        .unwrap_or_else(|| fallback_context_tokens(&p.base_url))
                        .clamp(MIN_CONTEXT_TOKENS, MAX_CONTEXT_TOKENS),
                    context_tokens_auto: p.context_tokens.is_none(),
                    allow_images: p.allow_images,
                    image_input_override: p.image_input_override,
                    image_input: p.effective_image_input(),
                })
                .collect(),
            default_provider_id: self.effective_default_id().map(str::to_string),
            remote_consent: self.remote_consent,
        }
    }

    pub fn find(&self, id: &str) -> Option<&StoredProvider> {
        self.providers.iter().find(|p| p.id == id)
    }

    fn find_mut(&mut self, id: &str) -> Option<&mut StoredProvider> {
        self.providers.iter_mut().find(|p| p.id == id)
    }

    /// The configured default, or the first provider when none is chosen.
    pub fn effective_default_id(&self) -> Option<&str> {
        self.default_provider_id
            .as_deref()
            .filter(|id| self.find(id).is_some())
            .or_else(|| self.providers.first().map(|p| p.id.as_str()))
    }

    /// Creates or updates a provider and returns its id.
    pub fn upsert(
        &mut self,
        credential_state: &CredentialManagerState,
        input: ProviderInput,
    ) -> Result<String, String> {
        let input = validate(input)?;
        let binding = ApiKeyBinding::provider(input.kind, &input.base_url)?;
        let api_key_encrypted = match input.api_key.as_deref() {
            None => None,
            Some("") => Some(None),
            Some(key) => Some(Some(encrypt_key(
                credential_state,
                &BoundApiKey {
                    binding: binding.clone(),
                    secret: key.to_owned(),
                },
            )?)),
        };

        if let Some(id) = input.id.as_deref() {
            let existing = self
                .find_mut(id)
                .ok_or_else(|| "AI_PROVIDER_NOT_FOUND".to_string())?;
            let receiver_changed = existing.binding().ok().as_ref() != Some(&binding);
            let endpoint_changed = receiver_changed || existing.model != input.model;
            let next_key = match api_key_encrypted {
                Some(key) => Some(key),
                None if receiver_changed => Some(None),
                None if existing
                    .api_key_encrypted
                    .as_deref()
                    .is_some_and(|key| key.starts_with(LEGACY_KEY_PREFIX)) =>
                {
                    existing
                        .resolve_key(credential_state)?
                        .map(|key| encrypt_key(credential_state, &key))
                        .transpose()?
                        .map(Some)
                }
                None => None,
            };
            existing.name = input.name;
            existing.kind = input.kind;
            existing.base_url = input.base_url;
            existing.model = input.model;
            existing.context_tokens = input.context_tokens;
            existing.allow_images = input.allow_images;
            existing.image_input_override = input.image_input_override;
            if let Some(encrypted) = next_key {
                existing.api_key_encrypted = encrypted;
            }
            if endpoint_changed || input.api_key.is_some() {
                existing.tool_calling = ToolCalling::Unknown;
                existing.image_input = ImageInput::Unknown;
                existing.image_input_checked_at_ms = None;
            }
            return Ok(id.to_string());
        }

        let id = new_id();
        self.providers.push(StoredProvider {
            id: id.clone(),
            name: input.name,
            kind: input.kind,
            base_url: input.base_url,
            model: input.model,
            api_key_encrypted: api_key_encrypted.flatten(),
            tool_calling: ToolCalling::Unknown,
            context_tokens: input.context_tokens,
            allow_images: input.allow_images,
            image_input_override: input.image_input_override,
            image_input: ImageInput::Unknown,
            image_input_checked_at_ms: None,
        });
        if self.default_provider_id.is_none() {
            self.default_provider_id = Some(id.clone());
        }
        Ok(id)
    }

    pub fn remove(&mut self, id: &str) -> Result<(), String> {
        let before = self.providers.len();
        self.providers.retain(|p| p.id != id);
        if self.providers.len() == before {
            return Err("AI_PROVIDER_NOT_FOUND".into());
        }
        if self.default_provider_id.as_deref() == Some(id) {
            self.default_provider_id = self.providers.first().map(|p| p.id.clone());
        }
        Ok(())
    }

    pub fn set_default(&mut self, id: &str) -> Result<(), String> {
        if self.find(id).is_none() {
            return Err("AI_PROVIDER_NOT_FOUND".into());
        }
        self.default_provider_id = Some(id.to_string());
        Ok(())
    }

    pub fn set_tool_calling(&mut self, id: &str, value: ToolCalling) {
        if let Some(p) = self.find_mut(id) {
            p.tool_calling = value;
        }
    }

    pub fn set_image_input(&mut self, id: &str, value: ImageInput) {
        if let Some(p) = self.find_mut(id) {
            p.image_input = value;
            p.image_input_checked_at_ms = Some(chrono::Utc::now().timestamp_millis());
        }
    }

    pub fn resolve(
        &self,
        storage: &StorageState,
        credential_state: &CredentialManagerState,
        id: &str,
    ) -> Result<ResolvedProvider, String> {
        let p = self
            .find(id)
            .ok_or_else(|| "AI_PROVIDER_NOT_FOUND".to_string())?;
        let mut resolved = ResolvedProvider {
            id: Some(p.id.clone()),
            kind: p.kind,
            base_url: p.base_url.clone(),
            model: p.model.clone(),
            api_key: p.resolve_key(credential_state)?,
            tool_calling: p.tool_calling,
            context_tokens: p
                .context_tokens
                .unwrap_or_else(|| fallback_context_tokens(&p.base_url))
                .clamp(MIN_CONTEXT_TOKENS, MAX_CONTEXT_TOKENS),
            allow_images: p.allow_images,
            image_input: p.effective_image_input(),
        };
        if p.context_tokens.is_none() {
            resolved.context_tokens = super::catalog::resolve_context_tokens(storage, &resolved);
        }
        Ok(resolved)
    }

    /// Resolves an unsaved input for a connection test, scoping any reused
    /// key to the saved connection.
    pub fn resolve_input(
        &self,
        storage: &StorageState,
        credential_state: &CredentialManagerState,
        input: ProviderInput,
    ) -> Result<ResolvedProvider, String> {
        let input = validate(input)?;
        let binding = ApiKeyBinding::provider(input.kind, &input.base_url)?;
        let api_key = match input.api_key {
            Some(key) if key.is_empty() => None,
            Some(secret) => Some(BoundApiKey { binding, secret }),
            None => match input
                .id
                .as_deref()
                .and_then(|id| self.find(id))
                .filter(|p| p.binding().ok().as_ref() == Some(&binding))
            {
                Some(p) => p.resolve_key(credential_state)?,
                None => None,
            },
        };
        let context_tokens = input
            .context_tokens
            .unwrap_or_else(|| fallback_context_tokens(&input.base_url));
        let automatic = input.context_tokens.is_none();
        let mut resolved = ResolvedProvider {
            id: input.id,
            kind: input.kind,
            base_url: input.base_url,
            model: input.model,
            api_key,
            tool_calling: ToolCalling::Unknown,
            context_tokens,
            allow_images: input.allow_images,
            image_input: input.image_input_override.resolve(ImageInput::Unknown),
        };
        if automatic {
            resolved.context_tokens = super::catalog::resolve_context_tokens(storage, &resolved);
        }
        Ok(resolved)
    }

    pub fn resolve_connection(
        &self,
        storage: &StorageState,
        credential_state: &CredentialManagerState,
        input: ConnectionInput,
    ) -> Result<ResolvedProvider, String> {
        self.resolve_input(
            storage,
            credential_state,
            ProviderInput {
                id: input.id,
                name: String::new(),
                kind: input.kind,
                base_url: input.base_url,
                model: "model-discovery".into(),
                api_key: input.api_key,
                context_tokens: None,
                allow_images: false,
                image_input_override: ImageInputOverride::Auto,
            },
        )
    }
}

fn http_endpoint(base_url: &str) -> Result<reqwest::Url, String> {
    let mut url =
        reqwest::Url::parse(base_url.trim()).map_err(|_| "AI_PROVIDER_INVALID_URL".to_string())?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.host_str().is_none()
    {
        return Err("AI_PROVIDER_INVALID_URL".into());
    }
    url.set_fragment(None);
    Ok(url)
}

pub(crate) fn trim_endpoint_input(input: &str) -> String {
    let input = input.trim();
    let (base, suffix) = input.split_at(input.find(['?', '#']).unwrap_or(input.len()));
    format!("{}{suffix}", base.trim_end_matches('/'))
}

pub(super) fn completion_endpoint(
    kind: ProviderKind,
    base_url: &str,
) -> Result<reqwest::Url, String> {
    let mut url = http_endpoint(base_url)?;
    let base = url.path().trim_end_matches('/');
    let path = match kind {
        ProviderKind::OpenaiCompatible if base.ends_with("/chat/completions") => base.to_owned(),
        ProviderKind::OpenaiCompatible => format!("{base}/chat/completions"),
        ProviderKind::Anthropic if base.ends_with("/messages") => base.to_owned(),
        ProviderKind::Anthropic if base.ends_with("/v1") => format!("{base}/messages"),
        ProviderKind::Anthropic => format!("{base}/v1/messages"),
    };
    url.set_path(&path);
    Ok(url)
}

pub(crate) fn screening_endpoint(base_url: &str) -> Result<reqwest::Url, String> {
    let mut url = http_endpoint(base_url).map_err(|_| "RECAP_INVALID_SETTINGS")?;
    let base = url.path().trim_end_matches('/');
    let path = format!("{base}/systemone");
    url.set_path(&path);
    Ok(url)
}

/// Canonical discovery URL also scopes metadata caches.
pub fn models_endpoint(kind: ProviderKind, base_url: &str) -> Result<reqwest::Url, String> {
    let mut url = http_endpoint(base_url)?;
    let path = url.path().trim_end_matches('/');
    let base = path
        .strip_suffix("/chat/completions")
        .or_else(|| path.strip_suffix("/messages"))
        .or_else(|| path.strip_suffix("/models"))
        .unwrap_or(path);
    let base = if kind == ProviderKind::Anthropic && !base.ends_with("/v1") {
        format!("{base}/v1")
    } else {
        base.to_string()
    };
    url.set_path(&format!("{base}/models"));
    Ok(url)
}

fn validate(mut input: ProviderInput) -> Result<ProviderInput, String> {
    if input
        .context_tokens
        .is_some_and(|tokens| !(MIN_CONTEXT_TOKENS..=MAX_CONTEXT_TOKENS).contains(&tokens))
    {
        return Err("AI_INVALID_CONTEXT_BUDGET".into());
    }
    input.name = input.name.trim().to_string();
    input.base_url = trim_endpoint_input(&input.base_url);
    input.model = input.model.trim().to_string();
    if let Some(key) = input.api_key.as_mut() {
        *key = key.trim().to_string();
    }
    if input.base_url.is_empty() || input.model.is_empty() {
        return Err("AI_PROVIDER_INCOMPLETE".into());
    }
    if !(input.base_url.starts_with("https://") || input.base_url.starts_with("http://")) {
        return Err("AI_PROVIDER_INVALID_URL".into());
    }
    models_endpoint(input.kind, &input.base_url)?;
    if input.name.is_empty() {
        input.name = input.model.clone();
    }
    if input.name.chars().count() > MAX_NAME_CHARS
        || input.base_url.len() > MAX_FIELD_CHARS
        || input.model.len() > MAX_FIELD_CHARS
        || input
            .api_key
            .as_ref()
            .is_some_and(|k| k.len() > MAX_FIELD_CHARS * 4)
    {
        return Err("AI_PROVIDER_FIELD_TOO_LONG".into());
    }
    Ok(input)
}

/// Endpoints on this machine. Sending screenshot text to them does not leave
/// the computer, so the privacy notice is skipped for them.
pub fn is_local_url(base_url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(base_url) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    host.eq_ignore_ascii_case("localhost")
        || host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn new_id() -> String {
    let bytes: [u8; 8] = rand::random();
    hex::encode(bytes)
}

fn derive_key(credential_state: &CredentialManagerState) -> Result<[u8; 32], String> {
    let master_key = credential_manager::get_cached_master_key(credential_state)
        .ok_or_else(|| "AUTH_REQUIRED".to_string())?;
    let mut hasher = Sha256::new();
    hasher.update(&master_key);
    hasher.update(b"CarbonPaper-AI-Provider-Key-v1");
    Ok(hasher.finalize().into())
}

fn encrypt_key(
    credential_state: &CredentialManagerState,
    api_key: &BoundApiKey,
) -> Result<String, String> {
    let key = derive_key(credential_state)?;
    let plaintext =
        zeroize::Zeroizing::new(serde_json::to_vec(api_key).map_err(|e| e.to_string())?);
    let encrypted = encrypt_with_master_key(&key, &plaintext)
        .map_err(|e| format!("API key encryption failed: {}", e))?;
    let encoded = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, encrypted);
    Ok(format!("{KEY_PREFIX}{encoded}"))
}

fn decrypt_key(
    credential_state: &CredentialManagerState,
    stored: &str,
    saved_binding: &ApiKeyBinding,
) -> Result<BoundApiKey, String> {
    let legacy = stored.starts_with(LEGACY_KEY_PREFIX);
    let encoded = stored
        .strip_prefix(if legacy {
            LEGACY_KEY_PREFIX
        } else {
            KEY_PREFIX
        })
        .ok_or_else(|| "AI_PROVIDER_KEY_UNREADABLE".to_string())?;
    let key = derive_key(credential_state)?;
    let encrypted = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, encoded)
        .map_err(|_| "AI_PROVIDER_KEY_UNREADABLE".to_string())?;
    let plaintext = decrypt_with_master_key(&key, &encrypted)
        .map_err(|_| "AI_PROVIDER_KEY_UNREADABLE".to_string())?;
    if legacy {
        // Existing records only carry the saved recipient in their metadata.
        return Ok(BoundApiKey {
            binding: saved_binding.clone(),
            secret: String::from_utf8(plaintext).map_err(|_| "AI_PROVIDER_KEY_UNREADABLE")?,
        });
    }
    let plaintext = zeroize::Zeroizing::new(plaintext);
    serde_json::from_slice(&plaintext).map_err(|_| "AI_PROVIDER_KEY_UNREADABLE".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(base_url: &str) -> ProviderInput {
        ProviderInput {
            id: None,
            name: " ".into(),
            kind: ProviderKind::OpenaiCompatible,
            base_url: base_url.into(),
            model: " qwen3 ".into(),
            api_key: None,
            context_tokens: None,
            allow_images: false,
            image_input_override: ImageInputOverride::Auto,
        }
    }

    #[test]
    fn validation_trims_fields_and_defaults_the_name_to_the_model() {
        let v = validate(input(" https://api.example.com/v1/ ")).unwrap();
        assert_eq!(v.base_url, "https://api.example.com/v1");
        assert_eq!(v.name, "qwen3");
        assert_eq!(v.model, "qwen3");
    }

    #[test]
    fn provider_keys_follow_canonical_receivers_on_save_and_dispatch() {
        let directory = tempfile::tempdir().unwrap();
        let credentials = CredentialManagerState::new(directory.path().into());
        credentials.cache_master_key_for_tests(vec![42; 32]);
        let mut settings = AiSettings::default();
        let mut original = input("https://API.example.com:443/v1/");
        original.api_key = Some("saved-key".into());
        let id = settings.upsert(&credentials, original).unwrap();

        let mut edit = input("https://api.example.com/v1/chat/completions");
        edit.id = Some(id.clone());
        edit.model = "another-model".into();
        settings.upsert(&credentials, edit.clone()).unwrap();
        let saved = settings.find(&id).unwrap();
        let key = saved.resolve_key(&credentials).unwrap();
        let mut resolved = ResolvedProvider {
            kind: saved.kind,
            base_url: saved.base_url.clone(),
            api_key: key,
            ..Default::default()
        };
        assert_eq!(resolved.checked_api_key().unwrap(), Some("saved-key"));
        for different in [
            "http://api.example.com/v1",
            "https://api.example.com:8080/v1",
            "https://api.example.com/team",
            "https://api.example.com/v1?tenant=other",
            "https://new.example.com/v1",
        ] {
            resolved.base_url = different.into();
            assert!(resolved.checked_api_key().is_err());
        }
        resolved.base_url = saved.base_url.clone();
        resolved.kind = ProviderKind::Anthropic;
        assert!(resolved.checked_api_key().is_err());

        edit.base_url = "https://new.example.com/v1".into();
        settings.upsert(&credentials, edit.clone()).unwrap();
        assert!(settings.find(&id).unwrap().api_key_encrypted.is_none());
        edit.api_key = Some("replacement".into());
        settings.upsert(&credentials, edit).unwrap();
        let saved = settings.find_mut(&id).unwrap();
        assert!(saved.resolve_key(&credentials).unwrap().is_some());
        saved.base_url = "https://another.example.com/v1".into();
        assert!(saved.resolve_key(&credentials).is_err());
    }

    #[test]
    fn legacy_provider_keys_are_upgraded_only_at_the_saved_receiver() {
        let directory = tempfile::tempdir().unwrap();
        let credentials = CredentialManagerState::new(directory.path().into());
        credentials.cache_master_key_for_tests(vec![42; 32]);
        let mut settings = AiSettings::default();
        let mut edit = input("https://api.example.com/v1");
        let id = settings.upsert(&credentials, edit.clone()).unwrap();
        edit.id = Some(id.clone());
        let encrypted =
            encrypt_with_master_key(&derive_key(&credentials).unwrap(), b"legacy-key").unwrap();
        settings.find_mut(&id).unwrap().api_key_encrypted = Some(format!(
            "{LEGACY_KEY_PREFIX}{}",
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, encrypted),
        ));

        settings.upsert(&credentials, edit).unwrap();
        let saved = settings.find(&id).unwrap();
        assert!(saved
            .api_key_encrypted
            .as_deref()
            .unwrap()
            .starts_with(KEY_PREFIX));
        let key = saved.resolve_key(&credentials).unwrap().unwrap();
        assert_eq!(key.check(&saved.binding().unwrap()).unwrap(), "legacy-key");
    }

    #[test]
    fn validation_rejects_missing_or_non_http_urls() {
        assert_eq!(validate(input("")).unwrap_err(), "AI_PROVIDER_INCOMPLETE");
        assert_eq!(
            validate(input("ftp://example.com")).unwrap_err(),
            "AI_PROVIDER_INVALID_URL"
        );
    }

    #[test]
    fn context_budget_defaults_for_old_configs_and_validates_edits() {
        let raw = serde_json::json!({
            "id": "old", "name": "Old", "base_url": "http://localhost", "model": "m"
        });
        let stored: StoredProvider = serde_json::from_value(raw.clone()).unwrap();
        assert_eq!(stored.context_tokens, None);
        assert!(!stored.allow_images);
        assert_eq!(stored.image_input_override, ImageInputOverride::Auto);
        let mut edited: ProviderInput = serde_json::from_value(raw).unwrap();
        assert_eq!(edited.context_tokens, None);
        for budget in [0, MIN_CONTEXT_TOKENS - 1, MAX_CONTEXT_TOKENS + 1] {
            edited.context_tokens = Some(budget);
            assert_eq!(
                validate(edited.clone()).unwrap_err(),
                "AI_INVALID_CONTEXT_BUDGET"
            );
        }
        for budget in [MIN_CONTEXT_TOKENS, 128_000, MAX_CONTEXT_TOKENS] {
            edited.context_tokens = Some(budget);
            assert_eq!(
                validate(edited.clone()).unwrap().context_tokens,
                Some(budget)
            );
        }
        let temp = tempfile::tempdir().unwrap();
        let credentials =
            std::sync::Arc::new(CredentialManagerState::new(temp.path().to_path_buf()));
        let storage = StorageState::new(temp.path().join("data"), credentials.clone());
        let mut settings = AiSettings::default();
        edited.id = None;
        edited.context_tokens = Some(64_000);
        let id = settings.upsert(&credentials, edited.clone()).unwrap();
        edited.id = Some(id.clone());
        edited.context_tokens = Some(128_000);
        settings.upsert(&credentials, edited).unwrap();
        let reloaded: AiSettings =
            serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
        assert_eq!(reloaded.view().providers[0].context_tokens, 128_000);
        assert_eq!(
            reloaded
                .resolve(&storage, &credentials, &id)
                .unwrap()
                .context_tokens,
            128_000
        );
    }

    #[test]
    fn local_urls_cover_loopback_hosts_only() {
        assert!(is_local_url("http://localhost:11434/v1"));
        assert!(is_local_url("http://127.0.0.1:1234/v1"));
        assert!(is_local_url("http://[::1]:8080"));
        assert!(!is_local_url("https://api.deepseek.com"));
        assert!(!is_local_url("http://localhost.evil.com/v1"));
        assert!(!is_local_url("http://127.example.com/v1"));
        assert!(!is_local_url("http://localhost@remote.example/v1"));
    }

    #[test]
    fn removing_the_default_promotes_the_next_provider() {
        let stored = |id: &str| StoredProvider {
            id: id.into(),
            name: id.into(),
            kind: ProviderKind::OpenaiCompatible,
            base_url: "http://localhost".into(),
            model: "m".into(),
            api_key_encrypted: None,
            tool_calling: ToolCalling::Unknown,
            context_tokens: None,
            allow_images: false,
            image_input_override: ImageInputOverride::Auto,
            image_input: ImageInput::Unknown,
            image_input_checked_at_ms: None,
        };
        let mut settings = AiSettings {
            providers: vec![stored("a"), stored("b")],
            default_provider_id: Some("a".into()),
            remote_consent: false,
        };
        settings.remove("a").unwrap();
        assert_eq!(settings.effective_default_id(), Some("b"));
        assert!(settings.remove("a").is_err());
    }

    #[test]
    fn the_view_never_contains_the_encrypted_key() {
        let settings = AiSettings {
            providers: vec![StoredProvider {
                id: "a".into(),
                name: "A".into(),
                kind: ProviderKind::OpenaiCompatible,
                base_url: "https://api.example.com".into(),
                model: "m".into(),
                api_key_encrypted: Some("v1:secret".into()),
                tool_calling: ToolCalling::Supported,
                context_tokens: None,
                allow_images: false,
                image_input_override: ImageInputOverride::Auto,
                image_input: ImageInput::Unknown,
                image_input_checked_at_ms: None,
            }],
            default_provider_id: None,
            remote_consent: false,
        };
        let json = serde_json::to_string(&settings.view()).unwrap();
        assert!(!json.contains("secret"));
        assert!(json.contains("\"has_api_key\":true"));
    }
}
