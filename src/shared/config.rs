use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Serialize, Deserialize)]
pub struct IndexConfig {
    #[serde(default = "IndexConfig::default_auto_index")]
    pub auto_index_on_startup: bool,
    #[serde(default = "IndexConfig::default_writer_heap_mb")]
    pub writer_heap_mb: u32,
    #[serde(default = "IndexConfig::default_enable_tagging")]
    pub enable_tagging: bool,
    pub cache_dir: Option<PathBuf>,
    pub claude_dir: Option<PathBuf>,
    /// Whether the MCP server tells the user that the index service is not running.
    #[serde(default = "IndexConfig::default_service_notice")]
    pub service_notice: bool,
}

impl IndexConfig {
    fn default_auto_index() -> bool {
        true
    }

    fn default_service_notice() -> bool {
        true
    }

    fn default_writer_heap_mb() -> u32 {
        512
    }

    fn default_enable_tagging() -> bool {
        true
    }
}

impl Default for IndexConfig {
    fn default() -> Self {
        Self {
            auto_index_on_startup: true,
            writer_heap_mb: Self::default_writer_heap_mb(),
            enable_tagging: true,
            cache_dir: None,
            claude_dir: None,
            service_notice: Self::default_service_notice(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct LockingConfig {
    #[serde(default = "LockingConfig::default_enabled")]
    pub enabled: bool,
    pub lock_file: Option<PathBuf>,
}

impl LockingConfig {
    fn default_enabled() -> bool {
        true
    }
}

impl Default for LockingConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            lock_file: None,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct LimitsConfig {
    #[serde(default = "LimitsConfig::default_tool_result_max_chars")]
    pub tool_result_max_chars: usize,
    #[serde(default = "LimitsConfig::default_tool_input_max_chars")]
    pub tool_input_max_chars: usize,
}

impl LimitsConfig {
    fn default_tool_result_max_chars() -> usize {
        2000
    }
    fn default_tool_input_max_chars() -> usize {
        200
    }
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            tool_result_max_chars: 2000,
            tool_input_max_chars: 200,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Default)]
pub struct SearchConfig {
    #[serde(default)]
    pub exclude_patterns: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize, Default)]
pub struct Config {
    #[serde(default)]
    pub index: IndexConfig,
    #[serde(default)]
    pub locking: LockingConfig,
    #[serde(default)]
    pub limits: LimitsConfig,
    #[serde(default)]
    pub search: SearchConfig,
}

impl Config {
    pub fn load() -> Result<Self> {
        let config_dir = dirs::config_dir()
            .ok_or_else(|| anyhow!("Could not determine config directory"))?
            .join("claude-conversation-search-mcp");

        let config_path = config_dir.join("config.yaml");

        let config = if config_path.exists() {
            let config_content = fs::read_to_string(&config_path)
                .with_context(|| format!("reading {}", config_path.display()))?;
            serde_yaml::from_str(&config_content)
                .with_context(|| format!("parsing {}", config_path.display()))?
        } else {
            fs::create_dir_all(&config_dir)
                .with_context(|| format!("creating {}", config_dir.display()))?;
            let default_config = Self::default();
            let config_content = serde_yaml::to_string(&default_config)?;
            fs::write(&config_path, config_content)
                .with_context(|| format!("writing {}", config_path.display()))?;
            default_config
        };

        Ok(config)
    }

    pub fn get_cache_dir(&self) -> Result<PathBuf> {
        if let Some(cache_dir) = &self
            .index
            .cache_dir
        {
            return Ok(cache_dir.clone());
        }

        let cache = dirs::cache_dir().ok_or_else(|| anyhow!("Could not find cache directory"))?;
        Ok(cache.join("claude-conversation-search"))
    }

    pub fn get_claude_dir(&self) -> Result<PathBuf> {
        if let Some(claude_dir) = &self
            .index
            .claude_dir
        {
            return Ok(claude_dir.clone());
        }

        let home = dirs::home_dir().ok_or_else(|| anyhow!("Could not find home directory"))?;

        let claude_dir = home.join(".claude");
        if claude_dir.exists() {
            return Ok(claude_dir);
        }

        let config_claude_dir = home
            .join(".config")
            .join("claude");
        if config_claude_dir.exists() {
            return Ok(config_claude_dir);
        }

        Ok(claude_dir) // Return default even if it doesn't exist
    }

    pub fn get_writer_heap_size(&self) -> usize {
        (self
            .index
            .writer_heap_mb as usize)
            * 1024
            * 1024
    }
}

use once_cell::sync::OnceCell;
static CONFIG: OnceCell<Config> = OnceCell::new();

/// Load the config file, failing the process on a malformed one. Every entry
/// point calls this before anything reads the config.
pub fn init_config() -> Result<()> {
    let config = Config::load()?;
    if CONFIG
        .set(config)
        .is_err()
    {
        bail!("config was already read before it was loaded from disk");
    }
    Ok(())
}

/// Defaults stand in only for callers reached without `init_config`, which is
/// the unit tests.
pub fn get_config() -> &'static Config {
    CONFIG.get_or_init(Config::default)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_service_notice_is_on_unless_the_config_turns_it_off() {
        let absent: Config = serde_yaml::from_str("index: {}").unwrap();
        assert!(
            absent
                .index
                .service_notice
        );
        let off: Config = serde_yaml::from_str("index:\n  service_notice: false\n").unwrap();
        assert!(
            !off.index
                .service_notice
        );
    }
}
