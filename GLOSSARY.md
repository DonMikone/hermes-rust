# hermes-rs

A Rust port of Hermes Agent that shares the same on-disk home with the Python original and follows its behaviour at a fixed upstream commit.

## Home and identity

**Hermes Home**:
The directory holding all state of one agent installation: configuration, secrets, memory, skills, cron jobs and the session store.
_Avoid_: data dir, workspace

**Profile**:
A named, isolated **Hermes Home** living under the default home's `profiles/` directory; exactly one is active per invocation.
_Avoid_: account, environment

**SOUL**:
The user-editable persona text that opens the system prompt of every **Session** in a **Profile**.
_Avoid_: persona file, system prompt

## Ownership

**Owner**:
The single process that holds a **Profile**'s gateway lock and is the only writer of its session store, cron state and **Delivery Ledger**.
_Avoid_: master, server, daemon

**Client**:
Any process (CLI, TUI, dashboard) that attaches to an **Owner** to run turns instead of writing state itself.
_Avoid_: slave, viewer

**Pause**:
The engaged state of a **Hermes Home**, marked by its `ESTOP` file, in which new turns and **Cron Job** dispatch are held while work in flight finishes.
_Avoid_: estop, emergency stop, freeze

## Conversations

**Session**:
One persisted conversation with its messages, title and token accounting.
_Avoid_: chat, thread, conversation

**Lineage**:
The chain of **Sessions** created when compression continues a conversation in a new **Session**; the newest member is its tip.
_Avoid_: history, ancestry

## Capabilities

**Tool**:
A named function the model may call, with a JSON schema and an availability check.
_Avoid_: function, action

**Toolset**:
A named group of **Tools** enabled or disabled together per platform.
_Avoid_: tool group, plugin

**Skill**:
A directory with a `SKILL.md` describing a reusable procedure the agent can load on demand.
_Avoid_: recipe, playbook

**Search Cascade**:
The fixed order of free web search services that are asked in turn until one has results.
_Avoid_: keyless ring, fallback chain

## Memory

**Memory**:
Durable notes the agent keeps about its environment and work across **Sessions**.
_Avoid_: knowledge base, notes

**User Profile (USER)**:
Durable facts the agent keeps about the user, stored separately from **Memory**.
_Avoid_: user memory, persona

**Memory Backend**:
The storage form for **Memory** and **User Profile**: the upstream flat files, an OKF bundle, or a SQLite database.
_Avoid_: memory provider

**Article**:
One titled, described entry of **Memory** or **User Profile** in a non-flat **Memory Backend**.
_Avoid_: entry, note, record

**Memory Index**:
The one-line-per-**Article** listing of **Memory** that is placed in the system prompt instead of full **Article** bodies.
_Avoid_: table of contents, summary

## Messaging

**Gateway**:
The long-running **Owner** mode that serves messaging platforms, cron and the API.
_Avoid_: bot, server

**Platform Adapter**:
The connection of the **Gateway** to one messaging service (Telegram, Discord, Mattermost, Slack, Email, Webhook).
_Avoid_: channel, integration, connector

**Home Channel**:
The chat of a **Platform Adapter** where the **Owner** delivers messages that have no explicit target, such as **Cron Job** output.
_Avoid_: default channel, main channel

**Pairing**:
The approval step that admits an unknown chat user to talk to the agent through a **Platform Adapter**.
_Avoid_: registration, onboarding

**Delivery Ledger**:
The durable record of outbound messages owed to platforms, so each is sent exactly once across restarts.
_Avoid_: outbox, queue

**Cron Job**:
A scheduled prompt the **Owner** runs on its own and whose output it delivers to a target.
_Avoid_: task, timer

**Inbox Mode**:
The behaviour of the email **Platform Adapter** in which mail from any sender is processed and never answered; results go to a **Home Channel** of another adapter or nowhere.
_Avoid_: catch-all, intake

## Porting

**Upstream Pin**:
The exact Hermes Agent commit whose behaviour and formats this port follows.
_Avoid_: upstream version, base

**Parity Row**:
One feature line of the parity matrix with its status relative to the **Upstream Pin**.
_Avoid_: feature flag, ticket
