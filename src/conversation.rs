//! Deterministic routing. LLM output never grants access or edits policy.
mod spoken;
use crate::{
    config::{Config, Personality, Policy},
    storage::atomic_json,
};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tokio::sync::{Mutex as AsyncMutex, mpsc, watch};

#[derive(Default, Clone, Serialize, Deserialize)]
struct Saved {
    selected: BTreeMap<String, String>,
    seen: VecDeque<String>,
    #[serde(default)]
    languages: BTreeMap<String, String>,
}
struct Inner {
    policy: Policy,
    saved: Saved,
    active: BTreeMap<String, Active>,
    locks: BTreeMap<String, Arc<AsyncMutex<()>>>,
    next_call: u64,
}
#[derive(Clone)]
struct Active {
    id: u64,
    tx: mpsc::Sender<Value>,
    cancel: watch::Sender<bool>,
    route: Route,
}
pub struct Conversations {
    inner: Mutex<Inner>,
    policy_path: PathBuf,
    state_path: PathBuf,
}
#[derive(Clone)]
pub struct Route {
    pub number: String,
    pub id: String,
    pub personality: Personality,
    pub session_key: String,
    pub group: Option<String>,
}
impl Route {
    pub fn settings(&self) -> Value {
        json!({"sender":self.number,"agent":self.personality.agent,
          "voice":self.personality.voice,"language":self.personality.language,
          "instructions":self.personality.instructions,"session_key":self.session_key,
          "personality":self.id,"name":self.personality.name,"group_call":self.group.is_some()})
    }
}
fn voice_settings(policy: &Policy, route: &Route) -> Value {
    let mut settings = route.settings();
    settings["audience"] = json!(route.group);
    let names: Vec<_> = policy
        .users
        .get(&route.number)
        .into_iter()
        .flat_map(|u| &u.allowed)
        .filter_map(|id| policy.personalities.get(id).map(|p| &p.name))
        .collect();
    settings["available_personalities"] = json!(names);
    settings
}
pub struct CallLease {
    owner: Arc<Conversations>,
    number: String,
    pub id: u64,
    pub cancelled: watch::Receiver<bool>,
    pub route: Route,
}
impl Drop for CallLease {
    fn drop(&mut self) {
        let mut inner = self.owner.inner.lock().unwrap();
        if inner
            .active
            .get(&self.number)
            .is_some_and(|a| a.id == self.id)
        {
            inner.active.remove(&self.number);
        }
    }
}
pub fn session_key(number: &str, id: &str, agent: &str) -> String {
    let hash = Sha256::digest(format!("hermes-wabot:v1\0{number}\0{id}").as_bytes());
    format!(
        "agent:{agent}:wabot-{}",
        hash.iter().map(|b| format!("{b:02x}")).collect::<String>()
    )
}
fn scoped_key(number: &str, id: &str, agent: &str, group: Option<&str>) -> String {
    let Some(group) = group else {
        return session_key(number, id, agent);
    };
    let hash = Sha256::digest(format!("hermes-wabot:group:v1\0{number}\0{group}\0{id}").as_bytes());
    format!(
        "agent:{agent}:wabot-whatsapp:group:{}",
        hash.iter().map(|b| format!("{b:02x}")).collect::<String>()
    )
}
fn personality(inner: &Inner, number: &str, id: &str) -> Result<Personality> {
    let mut personality = inner.policy.authorize(number, id)?.clone();
    if let Some(language) = inner.saved.languages.get(number) {
        personality.language = language.clone();
    }
    Ok(personality)
}
impl Conversations {
    pub fn load(config: &Config) -> Result<Arc<Self>> {
        let policy = Policy::load(&config.policy_path)?;
        let state_path = config.data_dir.join("conversations.json");
        let saved = match std::fs::read(&state_path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .context("invalid conversation state; restore its backup")?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Saved::default(),
            Err(e) => return Err(e.into()),
        };
        Ok(Arc::new(Self {
            inner: Mutex::new(Inner {
                policy,
                saved,
                active: BTreeMap::new(),
                locks: BTreeMap::new(),
                next_call: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)?
                    .as_micros() as u64,
            }),
            policy_path: config.policy_path.clone(),
            state_path,
        }))
    }
    pub fn policy(&self) -> Policy {
        self.inner.lock().unwrap().policy.clone()
    }
    pub fn voice_settings(&self, route: &Route) -> Value {
        let inner = self.inner.lock().unwrap();
        voice_settings(&inner.policy, route)
    }
    pub fn call_route(&self, number: &str) -> Result<Route> {
        if let Some(active) = self.inner.lock().unwrap().active.get(number) {
            return Ok(active.route.clone());
        }
        self.resolve(number)
    }
    pub fn handoff(&self, number: &str, text: &str) -> Result<Option<Route>> {
        let target = spoken::target(text, &self.inner.lock().unwrap().policy)
            .or_else(|| handoff_target(text));
        target
            .map(|target| self.select(number, &target))
            .transpose()
    }
    pub fn resolve(&self, number: &str) -> Result<Route> {
        let inner = self.inner.lock().unwrap();
        let user = inner
            .policy
            .users
            .get(number)
            .context("This number has not been enabled by the owner.")?;
        let id = inner
            .saved
            .selected
            .get(number)
            .filter(|id| user.allowed.contains(*id))
            .unwrap_or(&user.default);
        let personality = personality(&inner, number, id)?;
        Ok(Route {
            number: number.into(),
            id: id.clone(),
            session_key: session_key(number, id, &personality.agent),
            personality,
            group: None,
        })
    }
    pub fn select(&self, number: &str, target: &str) -> Result<Route> {
        let mut inner = self.inner.lock().unwrap();
        let target = target
            .trim()
            .trim_end_matches(['.', '!', '?'])
            .to_lowercase();
        let id = inner
            .policy
            .personalities
            .iter()
            .find(|(id, p)| {
                **id == target
                    || p.name.to_lowercase() == target
                    || p.aliases.iter().any(|a| a.to_lowercase() == target)
            })
            .map(|(id, _)| id.clone())
            .context("Unknown personality. Use .bots to see your choices.")?;
        let personality = personality(&inner, number, &id)?;
        let group = inner.active.get(number).and_then(|a| a.route.group.clone());
        let mut saved = inner.saved.clone();
        saved.selected.insert(number.into(), id.clone());
        let route = Route {
            number: number.into(),
            session_key: scoped_key(number, &id, &personality.agent, group.as_deref()),
            id,
            personality,
            group,
        };
        if inner.saved.selected.get(number) == Some(&route.id)
            && inner
                .active
                .get(number)
                .is_none_or(|active| active.route.personality == route.personality)
        {
            return Ok(route);
        }
        let control = inner.active.get(number).map(|a| a.tx.clone());
        let permit = control
            .as_ref()
            .map(|tx| tx.try_reserve())
            .transpose()
            .context("Voice control is busy; please try the switch again.")?;
        atomic_json(&self.state_path, &saved)?;
        inner.saved = saved;
        if let Some(active) = inner.active.get_mut(number) {
            active.route = route.clone();
        }
        if let Some(permit) = permit {
            permit.send(json!({"type":"switch","settings":voice_settings(&inner.policy, &route,)}));
        }

        Ok(route)
    }
    pub fn update_policy(&self, f: impl FnOnce(&mut Policy) -> Result<()>) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        let mut next = inner.policy.clone();
        f(&mut next)?;
        next.validate()?;
        atomic_json(&self.policy_path, &next)?;
        inner.policy = next;
        // Revocation interrupts affected calls, even if their transport was already admitted.
        let affected: Vec<_> = inner
            .active
            .iter()
            .filter(|(n, _)| {
                let selected = inner
                    .saved
                    .selected
                    .get(*n)
                    .or_else(|| inner.policy.users.get(*n).map(|u| &u.default));
                selected.is_none_or(|s| inner.policy.authorize(n, s).is_err())
            })
            .map(|(_, a)| a.cancel.clone())
            .collect();
        for tx in affected {
            let _ = tx.send(true);
        }

        Ok(())
    }
    pub fn reload(&self) -> Result<()> {
        let next = Policy::load(&self.policy_path)?;
        self.update_policy(|p| {
            *p = next;
            Ok(())
        })
    }
    pub fn user_lock(&self, number: &str) -> Arc<AsyncMutex<()>> {
        self.inner
            .lock()
            .unwrap()
            .locks
            .entry(number.into())
            .or_default()
            .clone()
    }
    pub fn claim(&self, number: &str, message_id: &str) -> Result<bool> {
        let mut inner = self.inner.lock().unwrap();
        let key = format!("{number}:{message_id}");
        if inner.saved.seen.contains(&key) {
            return Ok(false);
        }
        let mut saved = inner.saved.clone();
        saved.seen.push_back(key);
        while saved.seen.len() > 4096 {
            saved.seen.pop_front();
        }
        atomic_json(&self.state_path, &saved)?;
        inner.saved = saved;
        Ok(true)
    }
    pub fn register(self: &Arc<Self>, number: &str, tx: mpsc::Sender<Value>) -> Result<CallLease> {
        self.register_scoped(number, None, tx)
    }
    pub fn register_scoped(
        self: &Arc<Self>,
        number: &str,
        group: Option<String>,
        tx: mpsc::Sender<Value>,
    ) -> Result<CallLease> {
        let mut inner = self.inner.lock().unwrap();
        let user = inner
            .policy
            .users
            .get(number)
            .context("This number has not been enabled by the owner.")?;
        let id = user.default.clone();
        let personality = personality(&inner, number, &id)?;
        let route = Route {
            number: number.into(),
            session_key: scoped_key(number, &id, &personality.agent, group.as_deref()),
            id,
            personality,
            group,
        };
        if inner.active.contains_key(number) {
            bail!("a call for this user is already active");
        }
        inner.next_call += 1;
        let id = inner.next_call;
        let mut saved = inner.saved.clone();
        saved.selected.insert(number.into(), route.id.clone());
        atomic_json(&self.state_path, &saved)?;
        inner.saved = saved;
        let (cancel, cancelled) = watch::channel(false);
        inner.active.insert(
            number.into(),
            Active {
                id,
                tx,
                cancel,
                route: route.clone(),
            },
        );
        Ok(CallLease {
            owner: self.clone(),
            number: number.into(),
            id,
            cancelled,
            route,
        })
    }
    pub fn active_id(&self, number: &str) -> Option<u64> {
        self.inner.lock().unwrap().active.get(number).map(|a| a.id)
    }
    pub fn promote_call(&self, number: &str, group: String) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        let active = inner
            .active
            .get(number)
            .context("No active call to promote.")?
            .clone();
        if active.route.group.is_some() {
            return Ok(());
        }
        let permit = active
            .tx
            .try_reserve()
            .context("Voice control is busy during group promotion.")?;
        let mut route = active.route;
        route.group = Some(group);
        route.session_key = scoped_key(
            number,
            &route.id,
            &route.personality.agent,
            route.group.as_deref(),
        );
        let settings = voice_settings(&inner.policy, &route);
        inner.active.get_mut(number).unwrap().route = route;
        permit.send(json!({"type":"switch","settings":settings}));

        Ok(())
    }
    pub fn set_language(&self, number: &str, value: &str) -> Result<String> {
        let language = crate::config::language(value)?;
        let mut inner = self.inner.lock().unwrap();
        inner
            .policy
            .users
            .get(number)
            .context("This number has not been enabled by the owner.")?;
        let control = inner.active.get(number).map(|a| a.tx.clone());
        let permit = control
            .as_ref()
            .map(|tx| tx.try_reserve())
            .transpose()
            .context("Voice control is busy; please try the language change again.")?;
        let mut saved = inner.saved.clone();
        if language == "auto" {
            saved.languages.remove(number);
        } else {
            saved.languages.insert(number.into(), language.clone());
        }
        atomic_json(&self.state_path, &saved)?;
        inner.saved = saved;
        if let Some(active) = inner.active.get(number) {
            let mut route = active.route.clone();
            route.personality = personality(&inner, number, &route.id)?;
            let settings = voice_settings(&inner.policy, &route);
            inner.active.get_mut(number).unwrap().route = route;
            if let Some(permit) = permit {
                permit.send(json!({"type":"preferences","settings":settings}));
            }
        }

        Ok(language)
    }
    pub fn notify(&self, route: &Route, call_id: Option<u64>, text: &str, speak: bool) -> bool {
        let inner = self.inner.lock().unwrap();
        let Some(active) = inner.active.get(&route.number) else {
            return false;
        };
        let selected = inner
            .saved
            .selected
            .get(&route.number)
            .or_else(|| inner.policy.users.get(&route.number).map(|u| &u.default));
        if Some(active.id) != call_id
            || selected != Some(&route.id)
            || active.route.session_key != route.session_key
            || active.route.personality.language != route.personality.language
            || inner.policy.authorize(&route.number, &route.id).is_err()
        {
            return false;
        }
        active
            .tx
            .try_send(
                json!({"type":"context","session_key":route.session_key,"text":text,"speak":speak}),
            )
            .is_ok()
    }
}

/// Explicit requests only: mentioning a personality in a story cannot switch it.
pub fn handoff_target(text: &str) -> Option<String> {
    static REQUEST: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?xi)^\s*
        (?:(?:and|ok|okay|hey|hello|hi|um|uh|well|please|i\s+mean)[\s,.…!?-]+|switch[,.…]+\s*)*
        (?:(?:can|could|may|would)\s+(?:i|you)\s+(?:please\s+)?|i\s+(?:want|would\s+like)\s+to\s+)?
        (?:switch\s+(?:(?:me|(?:(?:the|this)\s+)?call)\s+)?to
          |(?:talk|speak)\s+(?:with|to)
          |(?:transfer|hand[\s-]*(?:off|over))\s+(?:(?:the|this)\s+)?(?:(?:call|phone)\s+)?to
          |(?:give|pass|hand)\s+(?:(?:the|this)\s+)?(?:phone|call)\s+(?:over\s+)?to
          |hand\s+(?:(?:the|this)\s+)?call\s+(?:off|over)\s+to
          |connect\s+me\s+(?:with|to)|call\s+to)
        \s+([\p{L}\p{M}\p{N}_\x20-]{1,48}?)
        (?:[\s,.…!?]+(?:please|hello|hi|okay|ok))*[\s,.!?…।]*$",
        )
        .unwrap()
    });
    static HINDI: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
        r"^\s*(?:कृपया\s+)?(?:मुझे\s+)?([\p{L}\p{M}\p{N}_ -]{1,48}?)\s+से\s+बात\s+(?:करनी\s+है|करना\s+है|करवाओ|कराओ|कराइए|करवा\s+दो)[।.!?]*\s*$"
    ).unwrap()
    });
    static HINGLISH: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
        r"(?i)^\s*(?:please\s+)?(?:mujhe\s+)?([\p{L}\p{M}\p{N}_ -]{1,48}?)\s+se\s+baat\s+(?:karni\s+hai|karna\s+hai|karao|karwao|karwa\s+do)[.!?]*\s*$"
    ).unwrap()
    });
    REQUEST
        .captures(text)
        .or_else(|| HINDI.captures(text))
        .or_else(|| HINGLISH.captures(text))
        .map(|c| c[1].trim().to_owned())
}
