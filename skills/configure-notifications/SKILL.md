---
name: configure-notifications
description: Set up Telegram, Discord, Slack or webhook notifications so a long run can be watched from away from the terminal
---

# Configure notifications

Point oh-my-harness at a channel so the user hears about a long run without
watching the terminal.

Nothing is sent until this is configured, and nothing is sent for an event that
was not asked for.

## Where the configuration lives

The `notify` block of `.omh/config.json` in the project:

```json
{
  "notify": {
    "events": ["failure-loop", "mode-complete"],
    "channels": [
      {
        "kind": "telegram",
        "bot_token": "env:HARNESS_TELEGRAM_TOKEN",
        "chat_id": "123456789",
        "parse_mode": "HTML"
      }
    ]
  }
}
```

Write it with the file tools, and **read the file first** so an existing
`notify` block or any other setting is preserved.

## Secrets

Any string field may be `env:NAME` instead of the value, and is read from that
environment variable when a message is sent.

**Default to `env:` for bot tokens and webhook URLs.** `.omh/config.json`
is a file in the project, and a literal token there is a token that gets
committed. Use a literal only when the user says the file is ignored and asks
for it.

Tell the user which variable to set and where (their shell profile, or the
`env` block of `~/.claude/settings.json`). Do not set it for them, and never
echo a token back into the transcript.

## The events

| Event | When |
|---|---|
| `failure-loop` | The same tool failed the same way three times running |
| `mode-complete` | A workflow mode finished and the session went idle |
| `session-start` | A session began |
| `stop` | The end of **every** turn |
| `manual` | Sent by hand; always allowed, and how a channel is tested |

Recommend `failure-loop` and `mode-complete`. Those are the two worth
interrupting someone for: one means the session is stuck and burning turns, the
other that a long run has finished.

`stop` fires at the end of every turn, so it means a message per reply. Offer it
only if the user asks for that explicitly, and say plainly how noisy it is.

## The channels

### Telegram

```json
{ "kind": "telegram", "bot_token": "env:HARNESS_TELEGRAM_TOKEN", "chat_id": "123", "parse_mode": "HTML" }
```

The user gets a token from [@BotFather](https://t.me/BotFather). For `chat_id`:
they message the bot once, then open
`https://api.telegram.org/bot<TOKEN>/getUpdates` and read `message.chat.id`. A
group chat id is negative - keep the minus sign.

`parse_mode` is `HTML` or `MarkdownV2`; omit it for plain text. Omitting it is
the safer default, because an unescaped character in a message body makes
Telegram reject the whole send.

### Discord

```json
{ "kind": "discord", "webhook_url": "env:HARNESS_DISCORD_WEBHOOK", "mention": "<@123>", "username": "harness" }
```

Channel Settings → Integrations → Webhooks → New Webhook → Copy URL.
`mention` is prefixed to the message: `<@USER_ID>` for a person, `<@&ROLE_ID>`
for a role.

### Slack

```json
{ "kind": "slack", "webhook_url": "env:HARNESS_SLACK_WEBHOOK", "mention": "<@U123>" }
```

An incoming webhook from a Slack app, at api.slack.com/apps.

### Anything else

```json
{ "kind": "webhook", "url": "env:HARNESS_WEBHOOK", "headers": { "X-Token": "env-free literal or a real value" } }
```

Receives a JSON POST with `event`, `title`, `text` and `project` as fields
rather than prose, because a webhook is read by a program.

## Steps

1. Ask which channel, if the user did not say.
2. Walk them through getting the token or webhook URL for that service.
3. Ask which events. Recommend `failure-loop` and `mode-complete`.
4. Read `.omh/config.json`, merge the `notify` block in, write it back.
5. Tell them to set the environment variable, and to restart Claude Code if
   they put it in `settings.json`.
6. **Test it**: call the `notify` MCP tool with a title such as
   "oh-my-harness test". The result names each channel and whether it accepted
   the message. Report what came back verbatim.

If a channel reports a failure, read the detail: an unresolved secret names the
variable that is unset, and an HTTP status comes from the service itself.

Do not run `omh notify` in a shell. The plugin's `bin/` is not on the Bash
tool's PATH and `CLAUDE_PLUGIN_ROOT` is unset there; the CLI exists for a person
at a terminal, and the MCP tool is how a skill sends.

Task: {{ARGUMENTS}}
