//! Match a short spoken routing request against configured personality names.
//! Transcription may add words; names, direction and authorization stay exact.
use crate::config::Policy;
use regex::Regex;
use std::{collections::BTreeMap, sync::LazyLock};

fn words(text: &str) -> Vec<String> {
    static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\p{L}\p{M}\p{N}_-]+").unwrap());
    let normalized = text.to_lowercase().replace(['\'', '’'], "");
    WORD.find_iter(&normalized)
        .map(|m| m.as_str().into())
        .collect()
}

fn english_request(mut before: &[String], after: &[String]) -> bool {
    while before.first().is_some_and(|w| {
        matches!(
            w.as_str(),
            "and" | "ok" | "okay" | "hey" | "hello" | "hi" | "um" | "uh" | "well" | "please"
        )
    }) {
        before = &before[1..];
    }
    let polite = matches!(before,
        [modal, who, ..] if matches!(modal.as_str(), "can" | "could" | "would" | "will" | "may")
            && matches!(who.as_str(), "i" | "you"));
    if polite {
        before = &before[2..];
    }
    let action = |w: &str| {
        matches!(
            w,
            "switch"
                | "transfer"
                | "hand"
                | "handoff"
                | "connect"
                | "talk"
                | "speak"
                | "call"
                | "change"
        )
    };
    (polite || before.first().is_some_and(|w| action(w)))
        && (2..=10).contains(&before.len())
        && before
            .last()
            .is_some_and(|w| matches!(w.as_str(), "to" | "with"))
        && before.iter().any(|w| action(w))
        && after.iter().all(|w| {
            matches!(
                w.as_str(),
                "please" | "hello" | "hi" | "okay" | "ok" | "now" | "thanks" | "thank" | "you"
            )
        })
}

fn hindi_request(before: &[String], after: &[String]) -> bool {
    // Replace only an exact configured name/alias with @. Match the whole
    // request so a negative, quotation or story cannot embed a handoff command.
    // "Give the phone to <name>" selects a personality, never dials a number.
    static REQUEST: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?x)^
          (?:(?:कृपया|जरा|ज़रा|प्लीज|प्लीज़|अच्छा|हाँ|हां|अभी|अरे|हेलो|हैलो
            |ठीक\s+है|please|okay|ok|hello)\s+)*
          (?:
            @\s+को\s+(?:फोन|फ़ोन|फ़ोन|कॉल)\s+(?:देना|दे|दो|दे\s+दो|दीजिए|दे\s+दीजिए|दें)
            |(?:ये\s+|यह\s+)?(?:फोन|फ़ोन|फ़ोन|कॉल)\s+@\s+को\s+
              (?:देना|दे|दो|दे\s+दो|दीजिए|दे\s+दीजिए|दें
                |ट्रांसफर\s+(?:करो|कर\s+दो|कीजिए|कर\s+दीजिए))
            |(?:मुझे\s+)?@\s+से\s+बात\s+
              (?:करनी\s+है|करना\s+है|करवाओ|कराओ|कराइए|करवाइए
                |करवा\s+दो|करा\s+दो|करवा\s+दीजिए|करा\s+दीजिए)
            |@\s+(?:पर|पे)\s+स्विच\s+(?:करो|कर\s+दो|कीजिए|कर\s+दीजिए)
            |@\s+को\s+(?:बुलाओ|बुला\s+दो|बुलाइए|बुला\s+दीजिए)
            |@\s+ko\s+(?:phone|call)\s+(?:dena|do|de\s+do|dijiye|de\s+dijiye)
            |(?:phone|call)\s+@\s+ko\s+(?:dena|do|de\s+do|dijiye|de\s+dijiye)
            |(?:mujhe\s+)?@\s+se\s+baat\s+
              (?:karni\s+hai|karna\s+hai|karao|karwao|karwa\s+do|kara\s+do)
          )
          (?:\s+(?:कृपया|प्लीज|प्लीज़|अभी|हेलो|हैलो|जी|please|hello|now))*
          $",
        )
        .unwrap()
    });
    let request = before
        .iter()
        .map(String::as_str)
        .chain(std::iter::once("@"))
        .chain(after.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ");
    REQUEST.is_match(&request)
}

pub fn target(text: &str, policy: &Policy) -> Option<String> {
    // Apostrophes inside words ("don't") are not quotation marks.
    static QUOTED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"["“”‘`]|(?:^|[^\p{L}\p{M}\p{N}])['’]"#).unwrap());
    if QUOTED.is_match(text) {
        return None;
    }
    let request = words(text);
    // Refuse negative, reported and metalinguistic English requests rather
    // than finding a command embedded in them. Hindi grammar is fully anchored.
    if request.iter().any(|w| {
        matches!(
            w.as_str(),
            "not"
                | "dont"
                | "never"
                | "no"
                | "cant"
                | "cannot"
                | "stop"
                | "avoid"
                | "cancel"
                | "explain"
                | "describe"
                | "say"
                | "said"
                | "says"
                | "read"
                | "translate"
                | "write"
                | "quote"
                | "quoted"
                | "meaning"
                | "example"
                | "phrase"
                | "sentence"
                | "story"
                | "about"
                | "if"
                | "whether"
                | "why"
        )
    }) {
        return None;
    }
    let mut candidates = BTreeMap::new();
    for (id, personality) in &policy.personalities {
        for name in std::iter::once(id)
            .chain(std::iter::once(&personality.name))
            .chain(&personality.aliases)
        {
            let name_words = words(name);
            if name_words.is_empty() || name_words.len() > request.len() {
                continue;
            }
            for start in 0..=request.len() - name_words.len() {
                if request[start..start + name_words.len()] != name_words {
                    continue;
                }
                let before = &request[..start];
                let after = &request[start + name_words.len()..];
                if english_request(before, after) || hindi_request(before, after) {
                    candidates.insert(id, name.clone());
                }
            }
        }
    }
    if candidates.len() != 1 {
        return None;
    }
    candidates.into_values().next()
}
