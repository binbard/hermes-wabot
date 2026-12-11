//! A private mirror of the linked account's saved contacts. The event handler is
//! synchronous: every snapshot mutation has reached this map when resync returns.
use crate::storage::atomic_json;
use anyhow::Result;
use serde::Serialize;
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{Notify, watch};
use whatsapp_rust::{
    WAPatchName,
    prelude::*,
    wacore::types::events::{EventInterest, EventKind},
};

#[derive(Clone, Serialize)]
pub struct Contact {
    name: String,
    first_name: String,
    jid: String,
}

#[derive(Default)]
struct State {
    rows: BTreeMap<String, Contact>,
    ready: bool,
}

#[derive(Default)]
pub struct ContactBook {
    state: Mutex<State>,
    reset: watch::Sender<u64>,
    changed: Notify,
}

impl ContactBook {
    // None means sync is pending. An empty successful snapshot means no saved names.
    pub fn snapshot(&self) -> Option<Vec<Contact>> {
        let state = self.state.lock().unwrap();
        state.ready.then(|| state.rows.values().cloned().collect())
    }

    fn invalidate(&self) {
        let mut state = self.state.lock().unwrap();
        state.ready = false;
        state.rows.clear();
        self.reset.send_modify(|n| *n = n.wrapping_add(1));
    }

    async fn publish(&self, path: PathBuf) -> Result<()> {
        let snapshot = self.snapshot();
        tokio::task::spawn_blocking(move || atomic_json(&path, &snapshot)).await?
    }

    pub async fn sync(&self, client: Arc<Client>, path: PathBuf) -> Result<()> {
        let mut reset = self.reset.subscribe();
        let mut backoff = 5;
        loop {
            let generation = *reset.borrow_and_update();
            {
                let mut state = self.state.lock().unwrap();
                *state = State::default();
            }
            self.publish(path.clone()).await?;
            if !client.is_logged_in() || !client.is_connected() {
                tokio::select! {
                    _ = reset.changed() => {},
                    _ = tokio::time::sleep(Duration::from_secs(5)) => {},
                }
                continue;
            }
            let collection = WAPatchName::CriticalUnblockLow;
            let result = client.resync_app_state_collection(collection).await;
            if *reset.borrow() != generation {
                continue;
            }
            if !result.is_ok_and(|report| report.synced.contains(&collection)) {
                log::warn!("WhatsApp saved-contact snapshot unavailable; retrying in {backoff}s");
                tokio::select! {
                    _ = reset.changed() => {},
                    _ = tokio::time::sleep(Duration::from_secs(backoff)) => {},
                }
                backoff = (backoff * 2).min(300);
                continue;
            }
            {
                let mut state = self.state.lock().unwrap();
                if *reset.borrow() != generation {
                    continue;
                }
                state.ready = true;
                log::info!(
                    "WhatsApp saved-contact snapshot ready ({} records)",
                    state.rows.len()
                );
            }
            backoff = 5;
            loop {
                self.publish(path.clone()).await?;
                tokio::select! {
                    _ = reset.changed() => break,
                    _ = self.changed.notified() => {},
                }
            }
        }
    }
}

impl EventHandler for ContactBook {
    fn interest(&self) -> EventInterest {
        EventInterest::of(&[
            EventKind::Connected,
            EventKind::Disconnected,
            EventKind::LoggedOut,
            EventKind::ContactUpdate,
            EventKind::ContactRemoved,
            EventKind::ContactNumberChanged,
            EventKind::ContactSyncRequested,
        ])
    }

    fn handle_event(&self, event: Arc<Event>) {
        let (jid, action) = match &*event {
            Event::ContactUpdate(e) => (&e.jid, Some(&e.action)),
            Event::ContactRemoved(e) => (&e.jid, None),
            Event::Connected(_)
            | Event::Disconnected(_)
            | Event::LoggedOut(_)
            | Event::ContactNumberChanged(_)
            | Event::ContactSyncRequested(_) => {
                self.invalidate();
                return;
            }
            _ => return,
        };
        if !(jid.is_pn() || jid.is_lid()) {
            return;
        }
        let key = jid.to_non_ad().to_string();
        let mut state = self.state.lock().unwrap();
        if let Some(action) = action {
            let name = action.full_name.as_deref().unwrap_or("").trim();
            let first_name = action.first_name.as_deref().unwrap_or("").trim();
            if !name.is_empty() || !first_name.is_empty() {
                let target = action
                    .pn_jid
                    .as_deref()
                    .and_then(|s| s.parse::<Jid>().ok())
                    .filter(Jid::is_pn)
                    .unwrap_or_else(|| jid.clone())
                    .to_non_ad();
                state.rows.insert(
                    key,
                    Contact {
                        name: if name.is_empty() { first_name } else { name }.into(),
                        first_name: first_name.into(),
                        jid: target.to_string(),
                    },
                );
            } else {
                state.rows.remove(&key);
            }
        } else {
            state.rows.remove(&key);
        }
        if state.ready {
            self.changed.notify_one();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use whatsapp_rust::wacore::types::events::{ContactRemoved, ContactUpdate};

    #[test]
    fn saved_names_follow_renames_and_removals_and_preserve_lid_addresses() {
        let book = ContactBook::default();
        let jid: Jid = "99112@lid".parse().unwrap();
        let update = |name: &str, pn: Option<&str>| {
            Event::ContactUpdate(
                ContactUpdate::builder()
                    .jid(jid.clone())
                    .timestamp(std::time::SystemTime::now().into())
                    .from_full_sync(false)
                    .action(Box::new(wa::sync_action_value::ContactAction {
                        full_name: Some(name.into()),
                        pn_jid: pn.map(str::to_owned),
                        ..Default::default()
                    }))
                    .build(),
            )
        };
        book.handle_event(Arc::new(update("Alex", None)));
        assert!(book.snapshot().is_none());
        book.state.lock().unwrap().ready = true;
        assert_eq!(book.snapshot().unwrap()[0].jid, "99112@lid");
        book.handle_event(Arc::new(update(
            "Alex Work",
            Some("12025550102@s.whatsapp.net"),
        )));
        let rows = book.snapshot().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "Alex Work");
        assert_eq!(rows[0].jid, "12025550102@s.whatsapp.net");
        book.handle_event(Arc::new(Event::ContactRemoved(
            ContactRemoved::builder()
                .jid(jid)
                .timestamp(std::time::SystemTime::now().into())
                .from_full_sync(false)
                .build(),
        )));
        assert!(book.snapshot().unwrap().is_empty());
        book.invalidate();
        assert!(book.snapshot().is_none());
    }
}
