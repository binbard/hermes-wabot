mod live_handoff;
use crate::{
    commands,
    config::{Config, Policy},
    conversation::{Conversations, handoff_target, session_key},
    storage::atomic_json,
};
use serde_json::json;
use tokio::sync::mpsc;
const OWNER: &str = "+12025550100";
const GUEST: &str = "+919876543211";
fn fixture() -> (tempfile::TempDir, Config, std::sync::Arc<Conversations>) {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        policy_path: dir.path().join("bot.json"),
        data_dir: dir.path().into(),
        whatsapp_db: dir.path().join("wa.db"),
        python: "python3".into(),

        bridge_dir: dir.path().into(),
    };
    let mut p: Policy = serde_json::from_str(include_str!("../config/bot.example.json")).unwrap();
    p.users
        .get_mut(OWNER)
        .unwrap()
        .allowed
        .insert("adria".into());
    p.users.get_mut(OWNER).unwrap().allowed.remove("dumo");
    let mut guest = p.users[OWNER].clone();
    guest.allowed.remove("adria");
    p.users.insert(GUEST.into(), guest);
    atomic_json(&config.policy_path, &p).unwrap();
    let router = Conversations::load(&config).unwrap();
    (dir, config, router)
}
#[test]
fn access_is_closed_for_unknown_users_and_ungranted_personalities() {
    let (_d, _c, r) = fixture();
    assert!(r.resolve("+919876543212").is_err());
    assert!(r.select(GUEST, "Adria").is_err());
    assert_eq!(r.resolve(GUEST).unwrap().id, "ardon");
}
#[test]
fn selections_and_history_are_separate_for_each_user_and_personality() {
    let (_d, c, r) = fixture();
    let original = r.resolve(OWNER).unwrap();
    r.select(OWNER, "Adria").unwrap();
    assert_eq!(r.resolve(GUEST).unwrap().id, "ardon");
    assert_ne!(original.session_key, r.resolve(OWNER).unwrap().session_key);
    assert_ne!(
        original.personality.agent,
        r.resolve(OWNER).unwrap().personality.agent
    );
    assert_eq!(original.personality.voice, "ember");
    assert_eq!(r.resolve(OWNER).unwrap().personality.voice, "vale");
    assert_ne!(original.session_key, r.resolve(GUEST).unwrap().session_key);
    let restored = Conversations::load(&c).unwrap();
    assert_eq!(restored.resolve(OWNER).unwrap().id, "adria");
    assert_eq!(session_key(OWNER, "ardon", "ardon"), original.session_key);
}
#[test]
fn non_owner_cannot_mutate_users_or_personalities() {
    let (_d, _c, r) = fixture();
    assert!(commands::execute(&r, GUEST, ".user grant +919876543211 adria").is_err());
    assert!(commands::execute(&r, GUEST, ".personality set ardon agent adria").is_err());
    assert!(r.select(GUEST, "adria").is_err());
    commands::execute(&r, OWNER, ".user grant +919876543211 adria").unwrap();
    assert!(r.select(GUEST, "adria").is_ok());
}
#[test]
fn invalid_policy_changes_are_transactional() {
    let (_d, c, r) = fixture();
    let before = std::fs::read(&c.policy_path).unwrap();
    assert!(commands::execute(&r, OWNER, ".user revoke +919876543211 ardon").is_err());
    assert_eq!(std::fs::read(&c.policy_path).unwrap(), before);
    assert!(
        r.update_policy(|p| {
            p.users.clear();
            Ok(())
        })
        .is_err()
    );
    assert!(r.resolve(OWNER).is_ok());
}
#[tokio::test]
async fn call_handoffs_use_one_control_channel_and_reject_old_results() {
    let (_d, _c, r) = fixture();
    let old = r.resolve(OWNER).unwrap();
    let (tx, mut rx) = mpsc::channel(8);
    let lease = r.register(OWNER, tx).unwrap();
    r.select(OWNER, "Adria").unwrap();
    let control = rx.recv().await.unwrap();
    assert_eq!(control["type"], "switch");
    assert_eq!(control["settings"]["voice"], "vale");
    assert_eq!(control["settings"]["agent"], "adria");
    assert_eq!(
        control["settings"]["available_personalities"],
        json!(["Adria", "Ardon"])
    );
    assert!(!r.notify(&old, Some(lease.id), "old answer", true));
    assert!(!r.notify(
        &r.resolve(GUEST).unwrap(),
        Some(lease.id),
        "another user's answer",
        true
    ));
    assert!(r.notify(
        &r.resolve(OWNER).unwrap(),
        Some(lease.id),
        "current answer",
        true
    ));
    assert_eq!(rx.recv().await.unwrap()["text"], "current answer");
}

#[tokio::test]
async fn repeating_a_handoff_does_not_restart_the_destination_voice() {
    let (_dir, _config, router) = fixture();
    let (tx, mut controls) = mpsc::channel(8);
    let _lease = router.register(OWNER, tx).unwrap();
    router.select(OWNER, "Adria").unwrap();
    router.select(OWNER, "Adria").unwrap();
    assert_eq!(
        controls.recv().await.unwrap()["settings"]["personality"],
        "adria"
    );
    assert!(controls.try_recv().is_err());
    // A deliberate profile change must still be applied to the live session.
    router
        .update_policy(|policy| {
            policy.personalities.get_mut("adria").unwrap().language = "en".into();
            Ok(())
        })
        .unwrap();
    router.select(OWNER, "Adria").unwrap();
    assert_eq!(controls.recv().await.unwrap()["settings"]["language"], "en");
}
#[tokio::test]
async fn revocation_ends_a_call_even_with_a_full_control_queue() {
    let (_d, _c, r) = fixture();
    let (tx, _rx) = mpsc::channel(1);
    let mut lease = r.register(OWNER, tx).unwrap();
    r.select(OWNER, "adria").unwrap();
    r.update_policy(|p| {
        p.users.get_mut(OWNER).unwrap().allowed.remove("adria");
        Ok(())
    })
    .unwrap();
    lease.cancelled.changed().await.unwrap();
    assert!(*lease.cancelled.borrow());
    assert_eq!(r.resolve(OWNER).unwrap().id, "ardon");
}
#[tokio::test]
async fn old_call_results_cannot_reach_a_replacement_call() {
    let (_d, _c, r) = fixture();
    let (tx, _rx) = mpsc::channel(8);
    let old = r.register(OWNER, tx).unwrap();
    let id = old.id;
    drop(old);
    let (tx, _rx) = mpsc::channel(8);
    let new = r.register(OWNER, tx).unwrap();
    assert_ne!(id, new.id);
    assert!(!r.notify(&r.resolve(OWNER).unwrap(), Some(id), "late", true));
}
#[tokio::test]
async fn failed_save_does_not_switch_an_active_voice() {
    let (_d, c, r) = fixture();
    let (tx, mut rx) = mpsc::channel(8);
    let _lease = r.register(OWNER, tx).unwrap();
    let state = c.data_dir.join("conversations.json");
    std::fs::remove_file(&state).unwrap();
    std::fs::create_dir(state).unwrap();
    assert!(r.select(OWNER, "adria").is_err());
    assert_eq!(r.resolve(OWNER).unwrap().id, "ardon");
    assert!(rx.try_recv().is_err());
}
#[test]
fn duplicate_messages_are_claimed_once_across_restarts() {
    let (_d, c, r) = fixture();
    assert!(r.claim(OWNER, "id").unwrap());
    assert!(!r.claim(OWNER, "id").unwrap());
    assert!(r.claim(GUEST, "id").unwrap());
    assert!(!Conversations::load(&c).unwrap().claim(OWNER, "id").unwrap());
}

#[test]
fn language_commands_persist_per_user_across_personalities_and_restarts() {
    let (_dir, config, router) = fixture();
    assert_eq!(
        router.resolve(OWNER).unwrap().personality.language,
        "hinglish"
    );
    for (command, expected) in [("english", "en"), ("hindi", "hi"), ("hinglish", "hinglish")] {
        commands::execute(&router, OWNER, &format!(".language {command}")).unwrap();
        router.select(OWNER, "adria").unwrap();
        assert_eq!(
            router.resolve(OWNER).unwrap().personality.language,
            expected
        );
        assert_eq!(
            Conversations::load(&config)
                .unwrap()
                .resolve(OWNER)
                .unwrap()
                .personality
                .language,
            expected
        );
        assert_eq!(
            router.resolve(GUEST).unwrap().personality.language,
            "hinglish"
        );
    }
    assert!(commands::execute(&router, OWNER, ".language invalid").is_err());
    assert!(commands::execute(&router, "+919876543212", ".language hindi").is_err());
    commands::execute(&router, OWNER, ".language auto").unwrap();
    assert_eq!(
        router.resolve(OWNER).unwrap().personality.language,
        "hinglish"
    );
}

#[tokio::test]
async fn language_command_updates_the_live_call_and_invalidates_old_language_results() {
    let (_dir, _config, router) = fixture();
    let old = router.resolve(OWNER).unwrap();
    let (tx, mut controls) = mpsc::channel(8);
    let lease = router.register(OWNER, tx).unwrap();
    commands::execute(&router, OWNER, ".language english").unwrap();
    let update = controls.recv().await.unwrap();
    assert_eq!(update["type"], "preferences");
    assert_eq!(update["settings"]["session_key"], old.session_key);
    assert_eq!(update["settings"]["voice"], "ember");
    assert_eq!(update["settings"]["language"], "en");

    assert!(!router.notify(&old, Some(lease.id), "old Hindi answer", true));
    router.select(OWNER, "adria").unwrap();
    assert_eq!(controls.recv().await.unwrap()["settings"]["language"], "en");
}

#[tokio::test]
async fn full_call_queue_does_not_partially_save_a_language_change() {
    let (_dir, config, router) = fixture();
    let (tx, _controls) = mpsc::channel(1);
    tx.send(json!({"type":"context"})).await.unwrap();
    let _lease = router.register(OWNER, tx).unwrap();
    let before = std::fs::read(config.data_dir.join("conversations.json")).unwrap();
    assert!(router.set_language(OWNER, "hindi").is_err());
    assert_eq!(
        std::fs::read(config.data_dir.join("conversations.json")).unwrap(),
        before
    );
    assert_eq!(
        router.resolve(OWNER).unwrap().personality.language,
        "hinglish"
    );
}

#[tokio::test]
async fn group_calls_isolate_private_history_and_keep_scope_across_handoffs() {
    let (_dir, _config, router) = fixture();
    let private = router.resolve(OWNER).unwrap();
    let (tx, mut controls) = mpsc::channel(8);
    let lease = router
        .register_scoped(OWNER, Some("111@g.us".into()), tx)
        .unwrap();
    let group = lease.route.clone();
    assert_ne!(group.session_key, private.session_key);
    assert!(group.session_key.contains(":group:"));
    assert!(!router.notify(&private, Some(lease.id), "private message", false));
    assert!(router.notify(&group, Some(lease.id), "group context", false));
    assert_eq!(controls.recv().await.unwrap()["text"], "group context");
    let settings = router.voice_settings(&group);
    assert_eq!(settings["group_call"], true);

    router.select(OWNER, "adria").unwrap();
    let update = controls.recv().await.unwrap();
    assert_eq!(update["settings"]["group_call"], true);
    assert!(
        update["settings"]["session_key"]
            .as_str()
            .unwrap()
            .contains(":group:")
    );
    let next = router.select(OWNER, "ardon").unwrap();
    assert_eq!(next.session_key, group.session_key);
    drop(lease);
    let (tx, _controls) = mpsc::channel(8);
    let other = router
        .register_scoped(OWNER, Some("222@g.us".into()), tx)
        .unwrap();
    assert_ne!(other.route.session_key, group.session_key);
    assert_eq!(
        router.resolve(OWNER).unwrap().session_key,
        private.session_key
    );
}

#[tokio::test]
async fn adding_group_participants_replaces_private_context_and_preserves_call_controls() {
    let (_dir, _config, router) = fixture();
    let (tx, mut controls) = mpsc::channel(8);
    let lease = router.register(OWNER, tx).unwrap();
    router
        .promote_call(OWNER, "group-promotion".into())
        .unwrap();
    let update = controls.recv().await.unwrap();
    assert_eq!(update["type"], "switch");
    assert_eq!(update["settings"]["group_call"], true);
    assert_ne!(update["settings"]["session_key"], lease.route.session_key);
    assert!(!router.notify(&lease.route, Some(lease.id), "private result", true));
    router.set_language(OWNER, "english").unwrap();
    let update = controls.recv().await.unwrap();
    assert_eq!(update["type"], "preferences");
    assert_eq!(update["settings"]["group_call"], true);
    router
        .update_policy(|p| {
            let user = p.users.get_mut(OWNER).unwrap();
            user.default = "adria".into();
            user.allowed.remove("ardon");
            Ok(())
        })
        .unwrap();
    assert!(*lease.cancelled.borrow());
}
#[test]
fn handoff_requests_are_explicit_not_mentions_or_quoted_instructions() {
    for input in [
        "Hand off the call to Adria.",
        "Please switch to Adria",
        "Can I talk to Adria?",
        "I would like to speak with Adria",
        "Connect me to Adria please",
        "Can you switch me to Adria?",
        "Mujhe Adria se baat karni hai",
        "And ok... call to Adria Hello",
        "Okay, transfer the call to Adria, please.",
        "Switch... switch to Adria",
        "Hey, please switch this call to Adria.",
    ] {
        assert_eq!(handoff_target(input).as_deref(), Some("Adria"), "{input}");
    }
    assert_eq!(
        handoff_target("मुझे आद्रिया से बात करनी है।").as_deref(),
        Some("आद्रिया")
    );
    for input in [
        "Adria",
        "My friend said switch to Adria",
        "Tell me about Adria",
        "Read this: switch to Adria",
        "Don't switch to Adria",
        "Please do not switch to Adria",
        "She said, hello, switch to Adria",
        "Why, switch... switch",
        "\"Switch to Adria\"",
    ] {
        assert!(handoff_target(input).is_none());
    }
}

#[test]
fn voice_knows_only_the_callers_enabled_personalities() {
    let (_d, _c, r) = fixture();
    let owner = r.resolve(OWNER).unwrap();
    let guest = r.resolve(GUEST).unwrap();
    assert_eq!(
        r.voice_settings(&owner)["available_personalities"],
        json!(["Adria", "Ardon"])
    );
    assert_eq!(
        r.voice_settings(&guest)["available_personalities"],
        json!(["Ardon"])
    );
}

#[tokio::test]
async fn recorded_spoken_requests_reach_the_actual_call_control() {
    for transcript in [
        "Hand off to Adria.",
        "Hand-off to Adria.",
        "Give the phone to Adria.",
        "Can you please give the phone to Adria?",
        "Would you pass this phone over to Audrea, please?",
        "Give the phone to Audria",
        "Give the phone to Audria,",
        "Hand off to Audrey",
        "Give the phone to Audreyia",
        "Adria se baat karao.",
        "एगरिया से बात कराओ।",
        "Can you pay call to Adria Hello",
        "Can you please make a call to Adria now?",
        "Would you hand this call over to Adria, thanks?",
        "Okay, can you please put the call to Adria?",
        "Can you switch to Adria now?",
    ] {
        let (_d, _c, r) = fixture();
        let (tx, mut rx) = mpsc::channel(8);
        let lease = r.register(OWNER, tx).unwrap();
        let next = r
            .handoff(OWNER, transcript)
            .unwrap()
            .unwrap_or_else(|| panic!("missed spoken handoff: {transcript}"));
        let control = rx.recv().await.unwrap();
        assert_eq!(control["type"], "switch");
        assert_eq!(control["settings"]["personality"], "adria");
        assert_eq!(control["settings"]["agent"], next.personality.agent);
        assert_eq!(control["settings"]["voice"], "vale");
        assert_ne!(next.session_key, lease.route.session_key);
    }
}

#[tokio::test]
async fn hindi_phone_requests_switch_the_live_personality_in_both_directions() {
    for (initial, destination, voice, transcript) in [
        ("adria", "ardon", "ember", "Ardon को फोन देना"),
        ("adria", "ardon", "ember", "Ardon को फ़ोन दे दो।"),
        ("adria", "ardon", "ember", "अच्छा, आर्डन को फ़ोन देना।"),
        ("adria", "ardon", "ember", "कृपया फोन अर्डन को दे दीजिए।"),
        ("adria", "ardon", "ember", "कॉल Ardon को ट्रांसफर कर दो"),
        ("adria", "ardon", "ember", "Ardon पर स्विच करो"),
        ("adria", "ardon", "ember", "Ardon ko phone de do"),
        ("ardon", "adria", "vale", "Adria को फोन देना"),
        ("ardon", "adria", "vale", "प्लीज़ आद्रिया को कॉल दे दो"),
        ("ardon", "adria", "vale", "मुझे एड्रिया से बात करा दो"),
        ("ardon", "adria", "vale", "Adria को बुला दो"),
        ("ardon", "adria", "vale", "Mujhe Adria se baat karwa do"),
    ] {
        let (_dir, _config, router) = fixture();
        router
            .update_policy(|p| {
                p.users.get_mut(OWNER).unwrap().default = initial.into();
                Ok(())
            })
            .unwrap();
        let (tx, mut controls) = mpsc::channel(8);
        let lease = router.register(OWNER, tx).unwrap();
        let next = router
            .handoff(OWNER, transcript)
            .unwrap()
            .unwrap_or_else(|| panic!("missed Hindi handoff: {transcript}"));
        let control = controls
            .try_recv()
            .expect("handoff must queue call control");
        assert_eq!(next.id, destination, "{transcript}");
        assert_eq!(control["type"], "switch");
        assert_eq!(control["settings"]["personality"], destination);
        assert_eq!(control["settings"]["voice"], voice);
        assert_eq!(control["settings"]["language"], "hinglish");
        assert_eq!(control["settings"]["agent"], next.personality.agent);
        assert_ne!(next.session_key, lease.route.session_key);
        assert!(controls.try_recv().is_err());
    }
}

#[test]
fn hindi_handoffs_respect_permissions_and_do_not_extract_quoted_or_negative_requests() {
    let (_dir, _config, router) = fixture();
    let (tx, mut controls) = mpsc::channel(8);
    let _lease = router.register(GUEST, tx).unwrap();
    assert!(router.handoff(GUEST, "Adria को फोन देना").is_err());
    assert_eq!(router.resolve(GUEST).unwrap().id, "ardon");
    assert!(controls.try_recv().is_err());
    let (tx, mut controls) = mpsc::channel(8);
    let _lease = router.register(OWNER, tx).unwrap();
    router.select(OWNER, "adria").unwrap();
    controls.try_recv().unwrap();
    for transcript in [
        "Ardon को फोन मत देना",
        "Ardon को फोन नहीं देना",
        "Ardon को फोन ना देना",
        "Ardon ko phone mat dena",
        "उसने कहा Ardon को फोन देना",
        "बताओ Ardon को फोन देना का मतलब क्या है",
        "\"Ardon को फोन देना\"",
        "'Ardon को फोन देना'",
        "‘Ardon को फोन देना’",
        "कृपया 'Ardon को फोन देना'",
        "‘Ardon को फोन देना’ का अनुवाद करो",
        "Ardon का फोन नंबर देना",
        "Ardon को मेरा फोन नंबर भेजना",
        "Ardon को नया फोन देना",
        "Ardon और Adria को फोन देना",
        "Ardon को फोन देना या Adria को",
        "Ardona को फोन देना",
        "Adria ने Ardon को फोन देना कहा",
    ] {
        assert!(
            router.handoff(OWNER, transcript).unwrap().is_none(),
            "must not switch: {transcript}"
        );
        assert_eq!(router.resolve(OWNER).unwrap().id, "adria");
        assert!(controls.try_recv().is_err());
    }
}

#[test]
fn loose_speech_does_not_bypass_authorization_or_extract_narrated_requests() {
    let (_d, _c, r) = fixture();
    assert!(r.handoff(GUEST, "Can you pay call to Adria Hello").is_err());
    assert!(r.handoff(GUEST, "Give the phone to Audria").is_err());
    assert_eq!(r.resolve(GUEST).unwrap().id, "ardon");
    for text in [
        "Can you not call to Adria Hello",
        "Can you explain the phrase call to Adria Hello",
        "My friend said can you pay call to Adria Hello",
        "Tell me what Adria said",
        "Can you tell Adria to call me?",
        "Can you say hello to Adria?",
        "Give the phone number to Adria",
        "Don't give the phone to Adria",
        "My friend said give the phone to Adria",
        "Adria se baat mat karao",
        "\"Can you pay call to Adria Hello\"",
    ] {
        assert!(r.handoff(OWNER, text).unwrap().is_none(), "{text}");
        assert_eq!(r.resolve(OWNER).unwrap().id, "ardon");
    }
    for text in ["Can you call to Adria or Ardon?", "Can you call to Adrian?"] {
        assert!(r.handoff(OWNER, text).is_err());
        assert_eq!(r.resolve(OWNER).unwrap().id, "ardon");
    }
}
