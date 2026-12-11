//! Runtime paths and owner-managed policy. No model credentials live here.
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Personality {
    pub name: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    pub agent: String,
    pub voice: String,
    #[serde(default = "default_language")]
    pub language: String,
    #[serde(default)]
    pub instructions: String,
    #[serde(default)]
    pub description: String,
}
pub fn default_language() -> String {
    "hinglish".into()
}
pub fn language(value: &str) -> Result<String> {
    match value.to_lowercase().as_str() {
        "english" | "en" => Ok("en".into()),
        "hinglish" => Ok("hinglish".into()),
        "hindi" | "hi" => Ok("hi".into()),
        "auto" => Ok("auto".into()),
        _ => bail!("Use .language english, hinglish, hindi, or auto."),
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct User {
    pub name: String,
    pub default: String,
    pub allowed: BTreeSet<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    #[serde(default, rename = "owner_dm_alerts", skip_serializing)]
    _retired_alert_setting: Option<bool>,
    pub owner: String,
    pub device_name: String,
    pub accept_video_calls: bool,
    pub media_max_mb: u64,
    pub personalities: BTreeMap<String, Personality>,
    pub users: BTreeMap<String, User>,
}

pub fn phone(value: &str) -> Result<String> {
    let value = value
        .strip_suffix("@s.whatsapp.net")
        .unwrap_or(value)
        .trim();
    let digits = value.strip_prefix('+').unwrap_or(value);
    if !(7..=15).contains(&digits.len())
        || !digits.bytes().all(|b| b.is_ascii_digit())
        || digits.starts_with('0')
    {
        bail!("use a full international phone number, e.g. +919876543210");
    }
    Ok(format!("+{digits}"))
}
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 48
        && id
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_' || c == b'-')
}
impl Policy {
    pub fn load(path: &Path) -> Result<Self> {
        let policy: Self = serde_json::from_slice(&std::fs::read(path).context(
            "read bot configuration; copy config/bot.example.json to config/bot.json and edit it",
        )?)
        .context("invalid bot configuration JSON")?;
        policy.validate()?;
        Ok(policy)
    }
    pub fn validate(&self) -> Result<()> {
        if phone(&self.owner)? != self.owner || !self.users.contains_key(&self.owner) {
            bail!("owner must be a configured user with a canonical +countrycode number");
        }
        if self.device_name.trim().is_empty() || !(1..=100).contains(&self.media_max_mb) {
            bail!("set a device name and media_max_mb between 1 and 100");
        }
        let mut agents = BTreeSet::new();
        for (id, p) in &self.personalities {
            // Derived group and per-contact profile names occupy their own namespace.
            let canonical = p.agent.replace('_', "-");
            let reserved = canonical.ends_with("-group")
                || canonical.rsplit_once('-').is_some_and(|(_, s)| {
                    s.len() == 10 && s.bytes().all(|b| b.is_ascii_hexdigit())
                });
            if canonical == "default" || reserved || !agents.insert(canonical) {
                bail!("Choose a distinct base Hermes profile name for {id}");
            }
            if !valid_id(id)
                || !valid_id(&p.agent)
                || !p.agent.as_bytes()[0].is_ascii_alphanumeric()
                || p.name.trim().is_empty()
                || !valid_id(&p.voice)
                || p.instructions.len() > 32768
            {
                bail!(
                    "invalid personality {id}; use lowercase IDs, an agent, a voice and at most 32 KB of instructions"
                );
            }
            if !matches!(p.language.as_str(), "auto" | "hinglish")
                && (p.language.len() != 2 || !p.language.bytes().all(|c| c.is_ascii_lowercase()))
            {
                bail!("personality {id}: language must be hinglish, auto or a two-letter code");
            }
        }
        let mut names = BTreeSet::new();
        for (id, p) in &self.personalities {
            let name = p.name.to_lowercase();
            if !names.insert(name.clone())
                || (name != *id && self.personalities.contains_key(&name))
            {
                bail!(
                    "personality names must be unique and must not match another personality's ID"
                );
            }
        }
        let mut aliases = BTreeMap::new();
        for (id, p) in &self.personalities {
            for name in std::iter::once(id)
                .chain(std::iter::once(&p.name))
                .chain(p.aliases.iter())
            {
                let name = name.trim().to_lowercase();
                if name.is_empty() || name.len() > 128 {
                    bail!("personality aliases must have 1–128 bytes");
                }
                if aliases
                    .insert(name, id)
                    .is_some_and(|previous| previous != id)
                {
                    bail!("personality names and aliases must be unambiguous");
                }
            }
        }
        for (number, user) in &self.users {
            if phone(number)? != *number {
                bail!("user numbers must use +countrycode format");
            }
            if !user.allowed.contains(&user.default)
                || user
                    .allowed
                    .iter()
                    .any(|p| !self.personalities.contains_key(p))
            {
                bail!("each user needs an allowed default and valid personality IDs");
            }
        }
        Ok(())
    }
    pub fn authorize(&self, number: &str, personality: &str) -> Result<&Personality> {
        let user = self
            .users
            .get(number)
            .context("This number has not been enabled by the owner.")?;
        if !user.allowed.contains(personality) {
            bail!("That personality is not enabled for you.");
        }
        self.personalities
            .get(personality)
            .context("Personality is unavailable.")
    }
}

#[derive(Clone)]
pub struct Config {
    pub policy_path: PathBuf,
    pub data_dir: PathBuf,
    pub whatsapp_db: PathBuf,
    pub python: String,

    pub bridge_dir: PathBuf,
}
impl Config {
    pub fn from_env() -> Result<Self> {
        match dotenvy::dotenv() {
            Ok(_) => {}
            Err(dotenvy::Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => bail!("cannot load .env; check syntax without sharing its contents"),
        }
        let get = |key, fallback: &str| std::env::var(key).unwrap_or_else(|_| fallback.into());
        let data_dir = PathBuf::from(get("WABOT_DATA_DIR", "data"));
        Ok(Self {
            policy_path: get("WABOT_CONFIG", "config/bot.json").into(),
            whatsapp_db: std::env::var_os("WHATSAPP_DB")
                .map(PathBuf::from)
                .unwrap_or_else(|| data_dir.join("whatsapp.db")),
            data_dir,
            python: get("HERMES_PYTHON", ".venv/bin/python"),

            bridge_dir: get(
                "WABOT_BRIDGE_DIR",
                concat!(env!("CARGO_MANIFEST_DIR"), "/python"),
            )
            .into(),
        })
    }
}
