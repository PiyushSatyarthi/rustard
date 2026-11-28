use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// A provider preset. `kind` is "openai" (any OpenAI-compatible API) or "anthropic".
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProviderPreset {
    #[serde(rename = "type")]
    pub kind: String,
    pub base_url: String,
    #[serde(default)]
    pub key_env: Option<String>,
    pub model: String,
    /// Ask the API to include token usage in the stream (`stream_options.include_usage`).
    #[serde(default)]
    pub usage: bool,
    /// Send `reasoning_content` back for assistant messages of the current turn (DeepSeek thinking + tools).
    #[serde(default)]
    pub echo_reasoning: bool,
}

fn preset(kind: &str, base_url: &str, key_env: Option<&str>, model: &str, usage: bool, echo: bool) -> ProviderPreset {
    ProviderPreset {
        kind: kind.into(),
        base_url: base_url.into(),
        key_env: key_env.map(Into::into),
        model: model.into(),
        usage,
        echo_reasoning: echo,
    }
}

/// Built-in providers, in auto-detection order.
pub fn presets() -> Vec<(&'static str, ProviderPreset)> {
    vec![
        ("groq", preset("openai", "https://api.groq.com/openai/v1", Some("GROQ_API_KEY"), "openai/gpt-oss-120b", false, false)),
        ("deepseek", preset("openai", "https://api.deepseek.com/v1", Some("DEEPSEEK_API_KEY"), "deepseek-chat", true, true)),
        ("openai", preset("openai", "https://api.openai.com/v1", Some("OPENAI_API_KEY"), "gpt-4.1-mini", true, false)),
        ("anthropic", preset("anthropic", "https://api.anthropic.com/v1", Some("ANTHROPIC_API_KEY"), "claude-sonnet-5-5", false, false)),
        (
            "gemini",
            preset(
                "openai",
                "https://generativelanguage.googleapis.com/v1beta/openai",
                Some("GEMINI_API_KEY"),
                "gemini-2.5-flash",
                false,
                false,
            ),
        ),
        ("openrouter", preset("openai", "https://openrouter.ai/api/v1", Some("OPENROUTER_API_KEY"), "openrouter/auto", true, false)),
        ("mistral", preset("openai", "https://api.mistral.ai/v1", Some("MISTRAL_API_KEY"), "mistral-large-latest", false, false)),
        ("xai", preset("openai", "https://api.x.ai/v1", Some("XAI_API_KEY"), "grok-3", false, false)),
        (
            "together",
            preset(
                "openai",
                "https://api.together.xyz/v1",
                Some("TOGETHER_API_KEY"),
                "meta-llama/Llama-3.3-70B-Instruct-Turbo",
                false,
                false,
            ),
        ),
        ("cerebras", preset("openai", "https://api.cerebras.ai/v1", Some("CEREBRAS_API_KEY"), "llama-3.3-70b", false, false)),
        ("ollama", preset("openai", "http://localhost:11434/v1", None, "qwen2.5-coder:7b", false, false)),
        ("lmstudio", preset("openai", "http://localhost:1234/v1", None, "local-model", false, false)),
    ]
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub provider: String,
    pub models: BTreeMap<String, String>,
    pub keys: BTreeMap<String, String>,
    pub custom_providers: BTreeMap<String, ProviderPreset>,
    /// Runtime toggle (/auto, --auto); never written back so it can't stick by accident.
    #[serde(skip_serializing)]
    pub auto_approve: bool,
    pub show_thinking: bool,
    pub show_code: bool,
    /// Anthropic extended thinking.
    pub thinking: bool,
    pub thinking_budget: u32,
    pub max_tokens: u32,
    pub max_steps: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            provider: String::new(),
            models: BTreeMap::new(),
            keys: BTreeMap::new(),
            custom_providers: BTreeMap::new(),
            auto_approve: false,
            show_thinking: true,
            show_code: true,
            thinking: false,
            thinking_budget: 8000,
            max_tokens: 16000,
            max_steps: 60,
        }
    }
}

/// A fully resolved provider, ready to call.
#[derive(Clone, Debug)]
pub struct Provider {
    pub name: String,
    pub kind: String,
    pub base_url: String,
    pub model: String,
    pub api_key: String,
    pub key_env: Option<String>,
    pub usage: bool,
    pub echo_reasoning: bool,
}

pub fn home() -> PathBuf {
    if let Some(h) = std::env::var_os("RUSTARD_HOME") {
        return PathBuf::from(h);
    }
    dirs::home_dir().unwrap_or_default().join(".rustard")
}

pub fn config_path() -> PathBuf {
    home().join("config.toml")
}

impl Config {
    pub fn load() -> Self {
        let mut cfg: Config = std::fs::read_to_string(config_path()).ok().and_then(|s| toml::from_str(&s).ok()).unwrap_or_default();
        if cfg.provider.is_empty() {
            cfg.provider = presets()
                .into_iter()
                .find(|(_, p)| p.key_env.as_ref().is_some_and(|k| std::env::var(k).is_ok_and(|v| !v.is_empty())))
                .map(|(n, _)| n.to_string())
                .unwrap_or_else(|| "groq".into());
        }
        cfg
    }

    pub fn save(&self) -> Result<()> {
        std::fs::create_dir_all(home())?;
        std::fs::write(config_path(), toml::to_string_pretty(self)?)?;
        Ok(())
    }

    pub fn all_providers(&self) -> BTreeMap<String, ProviderPreset> {
        let mut m: BTreeMap<String, ProviderPreset> = presets().into_iter().map(|(n, p)| (n.to_string(), p)).collect();
        m.extend(self.custom_providers.clone());
        m
    }

    pub fn resolve(&self, name: Option<&str>) -> Result<Provider> {
        let name = name.unwrap_or(&self.provider);
        let Some(p) = self.all_providers().remove(name) else {
            bail!("unknown provider \"{name}\" (see /providers)");
        };
        let api_key = self
            .keys
            .get(name)
            .cloned()
            .filter(|k| !k.is_empty())
            .or_else(|| p.key_env.as_ref().and_then(|k| std::env::var(k).ok()))
            .unwrap_or_default();
        Ok(Provider {
            name: name.to_string(),
            kind: p.kind,
            base_url: p.base_url,
            model: self.models.get(name).cloned().unwrap_or(p.model),
            api_key,
            key_env: p.key_env,
            usage: p.usage,
            echo_reasoning: p.echo_reasoning,
        })
    }
}
