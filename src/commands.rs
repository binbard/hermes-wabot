//! Dot commands are handled locally, before any agent sees their text.
use crate::{
    config::{Personality, User, phone},
    conversation::Conversations,
};
use anyhow::{Context, Result, bail};
use std::collections::BTreeSet;

pub const HELP: &str = ".bots — your personalities\n.as <personality> — switch in chat and the current call\n.who — current personality\n.language [english|hinglish|hindi|auto] — your chat and call language (alias: .lang)\n.default <personality> — your default for new conversations\n.jobs — recent private jobs and IDs\n.job status|steer|stop|approve <job ID> — manage a Hermes run\n.help — commands\nOwner: .user add/remove/grant/revoke/default/name/list; .personality add/set/list; .reload";

pub fn execute(router: &Conversations, number: &str, text: &str) -> Result<Option<String>> {
    if !text.starts_with('.') {
        return Ok(None);
    }
    router.resolve(number)?;
    let args: Vec<&str> = text.split_whitespace().collect();
    let policy = router.policy();
    let reply = match args.as_slice() {
        [".help"] => HELP.into(),
        [".bots"] => policy.users[number]
            .allowed
            .iter()
            .map(|id| format!("{id}: {}", policy.personalities[id].description))
            .collect::<Vec<_>>()
            .join("\n"),
        [".who"] => format!(
            "You are talking to {}.",
            router.resolve(number)?.personality.name
        ),
        [".as", target] => format!(
            "Switched to {}.",
            router.select(number, target)?.personality.name
        ),
        [".language" | ".lang"] => format!(
            "Your reply and call language is {}.",
            router.resolve(number)?.personality.language
        ),
        [".language" | ".lang", language] => {
            let language = router.set_language(number, language)?;
            format!("Your reply and call language is now {language}.")
        }
        [".default", id] => {
            router.update_policy(|p| {
                p.authorize(number, id)?;
                p.users.get_mut(number).unwrap().default = (*id).into();
                Ok(())
            })?;
            format!("Your default is now {id}. Use .as {id} to switch the current conversation.")
        }
        _ => {
            if number != policy.owner {
                bail!("Unknown or owner-only command. Use .help.");
            }
            owner_command(router, &args)?
        }
    };
    Ok(Some(reply))
}
fn owner_command(router: &Conversations, args: &[&str]) -> Result<String> {
    match args {
        [".reload"] => {
            router.reload()?;
            Ok("Configuration reloaded.".into())
        }
        [".user", "list"] => Ok(router
            .policy()
            .users
            .iter()
            .map(|(n, u)| {
                format!(
                    "{n} {}: default={}, allowed={}",
                    u.name,
                    u.default,
                    u.allowed.iter().cloned().collect::<Vec<_>>().join(",")
                )
            })
            .collect::<Vec<_>>()
            .join("\n")),
        [".user", "add", number, default, allowed @ ..] if allowed.len() <= 1 => {
            let number = phone(number)?;
            let allowed: BTreeSet<String> = allowed
                .first()
                .copied()
                .unwrap_or(default)
                .split(',')
                .map(str::to_owned)
                .collect();
            router.update_policy(|p| {
                if p.users.contains_key(&number) {
                    bail!("User already exists; use grant, revoke or default.");
                }
                p.users.insert(
                    number,
                    User {
                        name: "User".into(),
                        default: (*default).into(),
                        allowed,
                    },
                );
                Ok(())
            })?;
            Ok("User added.".into())
        }
        [".user", "remove", number] => {
            let number = phone(number)?;
            router.update_policy(|p| {
                if number == p.owner {
                    bail!("The owner cannot be removed.");
                }
                p.users.remove(&number).context("User not found.")?;
                Ok(())
            })?;
            Ok("User removed; an active call for this user will end.".into())
        }
        [
            ".user",
            action @ ("grant" | "revoke" | "default"),
            number,
            id,
        ] => {
            let number = phone(number)?;
            router.update_policy(|p| {
                if !p.personalities.contains_key(*id) {
                    bail!("Unknown personality.");
                }
                let user = p.users.get_mut(&number).context("User not found.")?;
                match *action {
                    "grant" => {
                        user.allowed.insert((*id).into());
                    }
                    "revoke" => {
                        if user.default == *id {
                            bail!("Change this user's default before revoking it.");
                        }
                        user.allowed.remove(*id);
                    }
                    _ => {
                        if !user.allowed.contains(*id) {
                            bail!("Grant this personality first.");
                        }
                        user.default = (*id).into();
                    }
                }
                Ok(())
            })?;
            Ok("User permissions updated.".into())
        }
        [".user", "name", number, name @ ..] if !name.is_empty() => {
            let number = phone(number)?;
            router.update_policy(|p| {
                p.users.get_mut(&number).context("User not found.")?.name = name.join(" ");
                Ok(())
            })?;
            Ok("User name updated.".into())
        }
        [".personality", "list"] => Ok(router
            .policy()
            .personalities
            .iter()
            .map(|(id, p)| {
                format!(
                    "{id}: agent={}, voice={} — {}",
                    p.agent, p.voice, p.description
                )
            })
            .collect::<Vec<_>>()
            .join("\n")),
        [".personality", "add", id, agent, voice] => {
            router.update_policy(|p| {
                if p.personalities.contains_key(*id) {
                    bail!("Personality already exists.");
                }
                p.personalities.insert(
                    (*id).into(),
                    Personality {
                        name: (*id).into(),
                        aliases: Vec::new(),
                        agent: (*agent).into(),
                        voice: (*voice).into(),
                        language: crate::config::default_language(),
                        instructions: String::new(),
                        description: String::new(),
                    },
                );
                Ok(())
            })?;
            Ok("Personality added. Grant access, then run mise run profiles --create and mise run doctor.".into())
        }
        [".personality", "set", id, field, value @ ..] if !value.is_empty() => {
            router.update_policy(|p| {
                let p = p
                    .personalities
                    .get_mut(*id)
                    .context("Unknown personality.")?;
                let value = value.join(" ");
                match *field {
                    "name" => p.name = value,
                    "aliases" => {
                        p.aliases = value.split(',').map(|s| s.trim().to_owned()).collect()
                    }
                    "agent" => p.agent = value,
                    "voice" => p.voice = value,
                    "language" => p.language = value,
                    "instructions" => p.instructions = value,
                    "description" => p.description = value,
                    _ => bail!(
                        "Fields: name, aliases, agent, voice, language, instructions, description."
                    ),
                };
                Ok(())
            })?;
            Ok("Personality updated. New turns and newly connected voice sessions use these settings.".into())
        }
        _ => {
            bail!("Unknown command. Use .help. Example: .user add +12025550100 ardon ardon,adria")
        }
    }
}
