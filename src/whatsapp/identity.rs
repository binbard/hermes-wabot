//! Resolve only WhatsApp-provided PN/LID mappings, never names or message text.
use crate::config::phone;
use whatsapp_rust::prelude::*;
pub async fn number(client: &Client, jid: &Jid, alternative: Option<&Jid>) -> Option<String> {
    for candidate in [Some(jid), alternative].into_iter().flatten() {
        if candidate.is_pn() {
            return phone(&candidate.to_non_ad().to_string()).ok();
        }
    }
    if jid.is_lid() {
        let mapping = client.get_lid_pn_entry(jid).await.ok()??;
        return phone(mapping.phone_number.as_ref()).ok();
    }
    None
}
