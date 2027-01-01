use config::{Config, ConfigError, Environment, File};
use serde::{Deserialize, Serialize};
use std::env;

/// Application configuration structure
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct AppConfig {
    /// List of RSS/Atom URLs to load
    pub urls: Vec<String>,
    /// Number of pages to fetch (specifically for Upwork feeds)
    pub upwork_pages: usize,
    /// Theme configuration
    pub theme: ThemeConfig,
}

/// Theme configuration structure
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ThemeConfig {
    /// Color for highlighting (e.g., search results, active input)
    pub highlight_color: String,
    /// Color for widget borders
    pub border_color: String,
    /// Color for titles
    pub title_color: String,
    /// Color for selected items in lists
    pub selected_color: String,
    /// Whether to use high contrast mode
    pub high_contrast: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            urls: Vec::new(),
            upwork_pages: 1,
            theme: ThemeConfig::default(),
        }
    }
}

impl Default for ThemeConfig {
    fn default() -> Self {
        Self {
            highlight_color: "yellow".to_string(),
            border_color: "cyan".to_string(),
            title_color: "cyan".to_string(),
            selected_color: "blue".to_string(),
            high_contrast: false,
        }
    }
}

impl AppConfig {
    /// Loads configuration from files and environment variables.
    ///
    /// Values from `custom_path` win over `config/*` files in the working directory.
    /// Environment variables win over all files.
    pub fn new(custom_path: Option<&str>) -> Result<Self, ConfigError> {
        let app_name = "storyship";
        let config_name = "config";

        let run_mode = env::var("RUN_MODE").unwrap_or_else(|_| "development".into());

        let mut builder = Config::builder()
            // Start with default values
            .set_default("upwork_pages", 1)?
            .set_default("theme.highlight_color", "yellow")?
            .set_default("theme.border_color", "cyan")?
            .set_default("theme.title_color", "cyan")?
            .set_default("theme.selected_color", "blue")?
            .set_default("theme.high_contrast", false)?;

        if custom_path.is_none() {
            // Use confy to get the config path and ensure it exists
            if let Ok(path) = confy::get_configuration_file_path(app_name, Some(config_name)) {
                if !path.exists() {
                    let default_config = AppConfig::default();
                    let _ = confy::store(app_name, Some(config_name), default_config);
                }
                builder = builder.add_source(File::from(path));
            }
        }

        builder = builder
            // Add configuration from file
            .add_source(File::with_name("config/default").required(false))
            .add_source(File::with_name(&format!("config/{}", run_mode)).required(false))
            // Add local overrides
            .add_source(File::with_name("config/local").required(false));

        // Later sources win, so an explicit file must follow the working directory files
        if let Some(path) = custom_path {
            builder = builder.add_source(File::with_name(path));
        }

        let s = builder
            // Add environment variables (prefixed with STORYSHIP_)
            .add_source(Environment::with_prefix("STORYSHIP").separator("__"))
            .build()?;

        s.try_deserialize()
    }
}
