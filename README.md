# Hermes Wabot

Talk to Hermes through a WhatsApp call or send it a message. The Rust process owns the linked device, verifies the caller, selects the agent and clocks the call audio. Hermes Talk supplies subscription voice. Hermes Agent runs the work. A long edit, research task or deployment can keep running after a handover or hangup.

## Run it

Use an always-on macOS or Linux host with Docker, mise, the Hermes CLI and a WhatsApp account you can link. The Hermes gateway must support profile routing and the Runs API. The development setup used Hermes revision `a6d60ed` as its API reference. Cargo and uv lock the WhatsApp and voice dependencies.

1. Install the project tools and build the private worker image.

   ```sh
   mise trust
   mise install
   mise run setup
   mise run worker-image
   ```

2. Create the roster with your own international numbers. Replace the example numbers below. The optional second number gets Dumo as its only agent. The command creates a private roster and notification token.

   ```sh
   mise run init --owner +12025550100 --friend +12025550101
   mise run config-check
   mise run profiles --create
   ```

   New profiles get a Hermes home, persona, voice, execution backend and unique gateway key. Existing profiles keep their configuration. Supply their keys using the variables printed by `mise run profiles`. Private profiles get a read-only input mount and a writable output mount. A second person using Dumo gets their own private Dumo profile. Group profiles get separate homes, disabled user memory and an empty API toolset. Keep group profiles free of private plugins, skills with credentials and MCP servers.

3. Configure reasoning in the Hermes homes. Use `hermes -p <profile> setup` for each required profile, or set the common model options in the project environment before creating profiles. Provider credentials belong in the corresponding Hermes homes. Run `codex login` under the OS account that runs Wabot for Talk's subscription voice. The voice login and reasoning backend are configured independently.

4. Enable Hermes's API server on the gateway host. Set `API_SERVER_ENABLED=true` and a private `API_SERVER_KEY` in the **default Hermes home’s** environment. Enable `gateway.multiplex_profiles` in that home, then start its gateway or restart your existing gateway service to load the changes.

   ```sh
   hermes -p default config set gateway.multiplex_profiles true
   hermes -p default gateway run
   ```

   Wabot defaults to `http://127.0.0.1:8642/p/<profile>`. A dedicated gateway can use a per-profile URL instead. Use HTTPS for a remote endpoint and provide the corresponding workspace mounts on its worker host. Configuration examples are in [.env.example](.env.example).

5. In a second terminal, check profile connectivity and start WhatsApp. On the first run, scan the QR from **WhatsApp → Linked devices → Link a device**.

   ```sh
   mise run doctor
   mise run listen
   ```

   The default device database is `data/whatsapp.db`. A new installation has its own pairing. For unattended operation, supervise `mise run listen` with launchd or systemd, set the project as the working directory, and restart on exit. Configure the same service account and environment used for the voice login.

## What you can ask

| Request | How it runs |
| --- | --- |
| “Hand off to Adria”, “Give the phone to Adria”, or “Adria se baat karao.” | A short tone means the new voice is connected. Keep speaking on the same WhatsApp call. The caller’s grants still apply, and new calls start on the configured default. |
| “Create Hazel, a patient assistant with a warm voice.” | In a private owner conversation, Hermes chooses a supported voice and writes the persona. The bridge provisions the native private and group profiles. Use `.user grant <phone> hazel` to give access. Granting a friend access may need `mise run profiles --create` to create that person's private home. |
| “Trim the video I sent, use the audio from my last message, and send the clip here.” | Hermes receives scoped input paths and can run FFmpeg in its worker. The bridge uploads the output and returns a WhatsApp send ID. Replying to the original file distinguishes it from other recent files. A request for a forthcoming file can wait up to two minutes. |
| “Send me this YouTube clip while we talk.” | Hermes can use yt-dlp and FFmpeg to produce a playable MP4 and deliver it privately. The source must be accessible from the worker. The sample per-file limit is 50 MB. |
| “Read this task aloud and send me the voice note.” | Hermes can use its configured TTS provider or the worker's local synthesizer, then encode Ogg Opus. WhatsApp voice notes and live Talk voice have independent voice settings. |
| “Upload this photo to my backup server” or “Check whether FFmpeg is installed on preview.” | Configure a verified SSH host, account and credential for that private profile. Hermes uses its terminal for the transfer, inspection or installation. Provide Docker access on the intended deployment host for repository deployments. |
| “Message Alex Hello” or “Send Alex the edited clip.” | In an owner's DM or direct call, Wabot looks up Alex in the linked WhatsApp account’s saved contacts. If several people match, it asks which one. It checks the selected recipient again before sending. |
| “What did Alex last send?” or “Any new WhatsApp messages today?” | Ask in your private owner chat or call. Wabot looks up incoming DMs from the last seven days, including senders without agent access. Today uses the bot host's local calendar. |
| “Download the video from the YouTube link Alex sent and send it to me.” | Hermes looks up the link in Alex’s messages, uses the existing download tools and sends the result to you. You can keep talking during the download. |
| “Send this meme to Alex and tell me if he replies.” | After WhatsApp accepts the send, Wabot watches for Alex’s next incoming DM and gives you one update with the text or attachment type. If you asked during a call, you hear it there while that session is open. Later replies reach your private chat. |
| “Call me if photo-backup has been down ten minutes, but message me overnight.” | The private owner agent can update the same n8n Data Table an operator edits. An unanswered alert call falls back to a private message. |

Hermes supplies its own tools, approval policy, model and skills. The worker image includes FFmpeg, espeak-ng, yt-dlp, Git and an SSH client. Give each operator profile the credentials, destination and permissions needed for its tasks. A non-owner's profile has its own workspace and credentials.

Contact sync follows additions, renames and removals on the account paired with Wabot. When the bot uses a separate number, save the contact on that account to make the name available to the owner. For a private nickname or another caller’s recipients, copy `config/contacts.example.json` to `config/contacts.json` and add aliases under that caller's number. A caller's exact alias takes precedence. Group calls have no access to private recipients.

The owner inbox starts collecting when this release connects. It records text, captions and attachment types from other people’s direct messages to the linked account. A view-once or disappearing message contributes only its type. Reply watches survive restarts and finish after the first matching reply.

## Calls and job control

One linked account handles one live call at a time. A group offer uses the authenticated inviter’s grants. When your friend invites the bot, the room hears Dumo. Group calls use shared audio and a group-specific session. Private files, contact sends and owner actions go through a DM or direct call. Video offers are answered with audio. A direct call promoted to a group discards private playback and opens a group voice session.

The audio reader, playback clock and Hermes job worker run independently. Callers can interrupt, hand over, or finish while a task runs. A farewell drains through the playback clock before hangup. In a group, one participant saying goodbye does not close the room. During a call the agent speaks its answers. An explicit request such as “text me the link” or “send Priya the clip” delivers that item in WhatsApp. If a private background result is still waiting when the caller hangs up or hands over, it goes to the originating contact by DM. The durable outbox records the send ID returned by WhatsApp. After a process crash an interrupted delivery is marked `unknown` to avoid sending it twice.

| Command | Purpose |
| --- | --- |
| `.bots`, `.who`, `.as adria`, `.default dumo` | Show allowed agents, inspect the current agent, switch, or set the default within the caller's grants. |
| `.jobs`, `.job status <id>` | Show recent private jobs and inspect a run, including pending Hermes controls. |
| `.job steer <id> <message>`, `.job stop <id>` | Correct or stop a run. A spoken correction can target the same Hermes run. |
| `.job approve <id> <request-id> <generation> once` | Respond to a specific pending approval. Use `deny` to decline. For a clarification use `.job clarify <id> <request-id> <generation> <answer>`. |
| `.user grant <phone> <agent>`, `.user revoke <phone> <agent>`, `.reload` | Owner controls for grants and roster reload. Change a user's default before revoking that agent. |

## n8n and Gatus

1. In n8n, import [rules.csv](integrations/n8n/rules.csv) as a Data Table. Set `delay_minutes` to Number and the other columns to String. Keep one row per Gatus endpoint name, with a timezone and 24-hour call window. The day, night and recovery values each accept `call`, `message` or `off`.
2. Import the [incident workflow](integrations/n8n/incidents.json) and [rule editor](integrations/n8n/edit-rule.json). Select the same table in **Read rules** and **Save rule**.
3. Set Header Auth credentials named `Authorization` with values of the form `Bearer <secret>`. Use separate secrets for the Gatus inbound webhook, the owner rule-editor webhook and n8n’s requests to the bridge. The bridge credential must match `WABOT_NOTIFY_TOKEN`. Bind the credentials to their respective nodes and publish both workflows.
4. Set `WABOT_N8N_RULE_URL` to the published `/webhook/wabot-rule` URL and `WABOT_N8N_RULE_TOKEN` to its secret. Set the HTTP Request nodes to the bridge address reachable from n8n. The template targets Docker Desktop’s `host.docker.internal:8791`. For separate hosts or containers, use a private reachable address, bind `WABOT_BIND` to that interface and secure the connection.
5. Load the [Gatus configuration](integrations/gatus/config.yaml) with `WABOT_N8N_WEBHOOK` set to the published `/webhook/wabot-gatus` URL, plus `GATUS_N8N_TOKEN`, `BACKUP_HEALTH_URL` and `WABOT_READY_URL`. Configure a second Gatus notification provider for the bridge’s own outage if you want to be reachable while WhatsApp is offline.

For general workflow authoring, connect n8n’s workflow-management MCP server to the owner’s private Hermes profile. The bundled voice integration writes notification rules directly.

Gatus records outages and recoveries. n8n evaluates active incidents every minute, applies the rule, and queues an expiring owner notification. Repeated transitions for an active incident reuse its episode. A recovery supersedes queued outage notifications. Other n8n workflows can submit a notification with `POST /v1/notifications` using `id`, `channel`, `text` and Unix `expires`. Inspect `GET /v1/notifications/<id>` for its dispatch outcome. `GET /health` reports worker liveness and `GET /ready` checks for a recent linked-device heartbeat.

## Development and verification

```sh
mise run check
mise run test
mise run build
```

Rust owns [call and message transport](src/whatsapp), [routing](src/conversation.rs) and [playback](src/voice). The Python adapter owns [subscription voice](python/wabot/voice.py), [Hermes Runs](python/wabot/runs.py) and the [SQLite job and delivery ledger](python/wabot/store.py). It communicates with the transport over local process pipes. The [architecture proposal](PROPOSAL.md) includes the rationale and the phone acceptance scenarios.

Integration checks used a native Hermes gateway with a local model fixture to trim a mounted video through the terminal tool and verify the MP4 in the WhatsApp outbox. n8n 2.50.9 ran the published rule and incident workflows against a test receiver. Gatus sent both outage and recovery transitions.

The local tests exercise caller permissions, handovers, promotion to a group, interrupted playback, late attachments, jobs during live audio, delivery receipts and incident recovery. Keep phone acceptance separate. On a test number, verify direct and group audio in both directions, add a participant mid-call, play a delivered clip and voice note, then let an alert call go unanswered. These checks require a real linked device and a subscription-enabled voice session.

To test a spoken handoff with the subscription provider, set `WABOT_HANDOFF_PCM` to a 16 kHz mono PCM16 little-endian recording asking for Adria. Put a second recording named `followup.pcm` beside it, then run `mise exec -- cargo test spoken_request_changes_voice_on_one_call -- --ignored --nocapture`. The test keeps one call session open and checks that Adria hears and answers the follow-up using Vale. If your recognizer consistently spells a name differently, add the observed spelling to that personality’s `aliases` in the private roster and use `.reload`.

## Let Ardon maintain the bot

On a macOS host, the owner's private Ardon profile can use its native Hermes file, terminal and skills tools to change Wabot. For example, message Ardon or ask during a private call, “Add a command that shows my current voice, test it, commit it, and deploy it.” Each other caller gets a separately scoped profile, including callers whose default agent is also Ardon.

From the checkout containing the private roster and linked device, run the following once. Stop any manually started listener when its call ends before installation. The install needs a local-terminal Ardon profile on the same Mac, and a signed-in macOS user session for launchd.

```sh
mise run deploy-install HEAD
mise run deploy-status
```

The installer builds and tests the chosen baseline, starts it under launchd, verifies WhatsApp readiness, and installs the maintenance skill in the owner's Ardon profile. Keep this checkout in place for its runtime configuration and databases. The agent edits a separate Git worktree. To deploy a later commit from any local branch, use the original checkout.

```sh
mise run deploy <commit>
mise run deploy-status
```

Every candidate gets its own source snapshot, binary and Python environment. The host runs the locked mise checks, tests and release build before touching the listener. An active call can finish while the build runs. At cutover the host holds the call lock, asks launchd to restart the listener, and gives the candidate 90 seconds to report a connected WhatsApp worker. If startup fails, it restores and checks the previous release. Pairing, pending jobs and attachments stay in the shared runtime directory. Changes to persistent data must remain readable by the previous release for rollback to work.

Inspect `phase`, `active`, `requested` and `whatsapp_ready` with `mise run deploy-status`. The private host directory `~/Library/Application Support/hermes-wabot/` contains the release snapshots, installed controller, `work.log` and `listen.log`. The launchd jobs are `local.hermes-wabot.listener` and `local.hermes-wabot.deploy`. The controller and private profile skill are installed host files. Routine bot releases change the running Rust and Python application.

When migrating a running installation, `mise run deploy-install <candidate> --fallback <known-good-commit>` prepares both releases and can restore the previous one on the first managed startup. To refresh the installed controller and owner skill after a change to either, run `mise run deploy-install <active-commit>` from a checkout of that commit.
