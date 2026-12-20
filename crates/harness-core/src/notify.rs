//! Outbound notifications: where to send them and what to send.
//!
//! Sending itself lives in the CLI, which owns the HTTP client. What lives
//! here is everything that can be decided without a network: which events are
//! enabled, where a secret comes from, and the exact request each service
//! wants. That split is what makes the request shapes testable - a misplaced
//! field in a Slack payload otherwise shows up as a silent 400 hours later.
//!
//! # Secrets
//!
//! A bot token in `.omh/config.json` is a token in a file that people
//! commit. Any string field may instead say `env:NAME`, and the value is read
//! from the environment at send time. [`Secret::resolve`] is the only way to
//! get at one, so a caller cannot accidentally log the literal.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::{Value, json};

/// A value that may be held directly or named in the environment.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    /// The value, reading the environment when the config named a variable.
    ///
    /// `None` means the config pointed at a variable that is not set - a
    /// misconfiguration worth reporting, and deliberately not the same as an
    /// empty string.
    pub fn resolve(&self) -> Option<String> {
        match self.0.trim().strip_prefix("env:") {
            Some(name) => {
                let name = name.trim();
                if name.is_empty() {
                    return None;
                }
                std::env::var(name)
                    .ok()
                    .map(|value| value.trim().to_string())
                    .filter(|value| !value.is_empty())
            }
            None => {
                let trimmed = self.0.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_string())
            }
        }
    }

    /// How this secret is configured, for diagnostics that must not leak it.
    pub fn describe(&self) -> String {
        match self.0.trim().strip_prefix("env:") {
            Some(name) => format!("env:{}", name.trim()),
            None => "(literal)".to_string(),
        }
    }
}

/// The moments worth telling someone about.
///
/// A deliberately short list. Notifying on every tool call trains people to
/// ignore the channel, which costs more than sending nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Event {
    /// A session began.
    SessionStart,
    /// A session finished and is waiting for the user.
    Stop,
    /// The same tool failed the same way several times over.
    FailureLoop,
    /// A workflow mode reached its end.
    ModeComplete,
    /// Sent by hand, or to test the configuration.
    Manual,
}

impl Event {
    /// Kebab-case wire identifier matching `.omh/config.json` (`"session-start"`, `"stop"`, ...).
    pub fn as_str(self) -> &'static str {
        match self {
            Event::SessionStart => "session-start",
            Event::Stop => "stop",
            Event::FailureLoop => "failure-loop",
            Event::ModeComplete => "mode-complete",
            Event::Manual => "manual",
        }
    }

    /// Parse a kebab-case wire identifier into an [`Event`].
    pub fn parse(raw: &str) -> Option<Self> {
        Some(match raw {
            "session-start" => Event::SessionStart,
            "stop" => Event::Stop,
            "failure-loop" => Event::FailureLoop,
            "mode-complete" => Event::ModeComplete,
            "manual" => Event::Manual,
            _ => return None,
        })
    }
}

/// One destination.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Channel {
    /// Telegram Bot API `sendMessage` endpoint.
    Telegram {
        /// Bot token (literal or `env:NAME`).
        bot_token: Secret,
        /// Target chat or channel ID (literal or `env:NAME`).
        chat_id: Secret,
        /// `MarkdownV2`, `HTML`, or absent for plain text.
        parse_mode: Option<String>,
    },
    /// Discord incoming webhook.
    Discord {
        /// Discord webhook URL (literal or `env:NAME`).
        webhook_url: Secret,
        /// Prefixed to the text, e.g. `<@1234>` or `<@&5678>`.
        mention: Option<String>,
        /// Optional display name override for the webhook sender.
        username: Option<String>,
    },
    /// Slack incoming webhook.
    Slack {
        /// Slack incoming webhook URL (literal or `env:NAME`).
        webhook_url: Secret,
        /// Optional user or group mention prefixed to the message body.
        mention: Option<String>,
    },
    /// Anything else that accepts a JSON POST.
    Webhook {
        /// Target HTTPS endpoint URL (literal or `env:NAME`).
        url: Secret,
        /// Extra HTTP headers attached to the POST request.
        #[serde(default)]
        headers: BTreeMap<String, String>,
    },
}

impl Channel {
    /// Lowercase channel discriminator (`"telegram"`, `"discord"`, `"slack"`, `"webhook"`).
    pub fn kind(&self) -> &'static str {
        match self {
            Channel::Telegram { .. } => "telegram",
            Channel::Discord { .. } => "discord",
            Channel::Slack { .. } => "slack",
            Channel::Webhook { .. } => "webhook",
        }
    }

    /// Build the request for `message`, or say what is missing.
    ///
    /// Pure: no environment beyond secret resolution, no clock, no network. The
    /// payload shapes are the part worth testing, because a service answers a
    /// malformed one with a 400 that nobody is watching for.
    pub fn request(&self, message: &Message) -> Result<Request, String> {
        match self {
            Channel::Telegram {
                bot_token,
                chat_id,
                parse_mode,
            } => {
                let token = bot_token.resolve().ok_or_else(|| {
                    format!("telegram bot_token is unset ({})", bot_token.describe())
                })?;
                let chat = chat_id
                    .resolve()
                    .ok_or_else(|| format!("telegram chat_id is unset ({})", chat_id.describe()))?;

                let mode = parse_mode
                    .as_deref()
                    .map(str::trim)
                    .filter(|m| !m.is_empty());
                let is_md_v2 = mode.is_some_and(|m| m.eq_ignore_ascii_case("MarkdownV2"));

                let rendered = message.render();
                let formatted = if is_md_v2 {
                    escape_markdown_v2(&rendered)
                } else {
                    rendered
                };
                let mut text = clamp_chars(&formatted, TELEGRAM_MAX_CHARS);
                if is_md_v2 {
                    let trailing_escapes = text.chars().rev().take_while(|&c| c == '\\').count();
                    if trailing_escapes % 2 == 1 {
                        text.pop();
                    }
                }

                let mut body = json!({ "chat_id": chat, "text": text });
                if let Some(mode) = mode {
                    body["parse_mode"] = json!(mode);
                }

                Ok(Request {
                    url: format!("https://api.telegram.org/bot{token}/sendMessage"),
                    body,
                    headers: BTreeMap::new(),
                })
            }

            Channel::Discord {
                webhook_url,
                mention,
                username,
            } => {
                let url = webhook_url.resolve().ok_or_else(|| {
                    format!("discord webhook_url is unset ({})", webhook_url.describe())
                })?;

                let mut content = message.render();
                if let Some(mention) = mention.as_deref().map(str::trim).filter(|m| !m.is_empty()) {
                    content = format!("{mention} {content}");
                }
                let content = clamp_chars(&content, DISCORD_MAX_CHARS);

                let mut body = json!({ "content": content });
                if let Some(username) = username {
                    body["username"] = json!(username);
                }

                Ok(Request {
                    url,
                    body,
                    headers: BTreeMap::new(),
                })
            }

            Channel::Slack {
                webhook_url,
                mention,
            } => {
                let url = webhook_url.resolve().ok_or_else(|| {
                    format!("slack webhook_url is unset ({})", webhook_url.describe())
                })?;

                let mut text = message.render();
                if let Some(mention) = mention {
                    text = format!("{mention} {text}");
                }

                Ok(Request {
                    url,
                    body: json!({ "text": text }),
                    headers: BTreeMap::new(),
                })
            }

            Channel::Webhook { url, headers } => {
                let url = url
                    .resolve()
                    .ok_or_else(|| format!("webhook url is unset ({})", url.describe()))?;

                Ok(Request {
                    url,
                    // Structured rather than rendered: a webhook is consumed by
                    // a program, and giving it the fields saves it parsing prose.
                    body: json!({
                        "event": message.event.as_str(),
                        "title": message.title,
                        "text": message.text,
                        "project": message.project,
                    }),
                    headers: headers.clone(),
                })
            }
        }
    }
}

/// A prepared HTTP request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    /// Resolved target URL for the HTTP POST call.
    pub url: String,
    /// JSON body formatted for the target channel's wire contract.
    pub body: Value,
    /// Extra HTTP headers sent alongside `Content-Type: application/json`.
    pub headers: BTreeMap<String, String>,
}

/// What to say.
#[derive(Debug, Clone)]
pub struct Message {
    /// Lifecycle event that triggered this notification.
    pub event: Event,
    /// Short headline line.
    pub title: String,
    /// Optional detail body rendered below [`Self::title`].
    pub text: String,
    /// Optional project/repository name disambiguating concurrent sessions.
    pub project: Option<String>,
}

impl Message {
    /// One human-readable block.
    ///
    /// The project name is included because the whole point of a notification
    /// is that the reader is elsewhere, quite possibly running several sessions.
    pub fn render(&self) -> String {
        let mut out = self.title.clone();
        if let Some(project) = &self.project {
            out.push_str(&format!(" [{project}]"));
        }
        if !self.text.is_empty() {
            out.push('\n');
            out.push_str(&self.text);
        }
        out
    }
}

const DISCORD_MAX_CHARS: usize = 2000;
const TELEGRAM_MAX_CHARS: usize = 4096;

fn clamp_chars(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => text[..byte_idx].to_string(),
        None => text.to_string(),
    }
}

fn escape_markdown_v2(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    for ch in text.chars() {
        if matches!(
            ch,
            '\\' | '_'
                | '*'
                | '['
                | ']'
                | '('
                | ')'
                | '~'
                | '`'
                | '>'
                | '#'
                | '+'
                | '-'
                | '='
                | '|'
                | '{'
                | '}'
                | '.'
                | '!'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Notification settings, read from `.omh/config.json`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct NotifyConfig {
    /// Which events to send. Empty means none, which is the default: a plugin
    /// that starts messaging people the moment it is installed is a bad guest.
    pub events: Vec<Event>,
    /// Configured outbound destinations that receive matching events.
    pub channels: Vec<Channel>,
}

impl NotifyConfig {
    /// Whether `event` should be sent anywhere.
    ///
    /// `Manual` is always allowed: it is the caller explicitly asking, and
    /// filtering it would make the configuration untestable.
    pub fn wants(&self, event: Event) -> bool {
        !self.channels.is_empty() && (event == Event::Manual || self.events.contains(&event))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message() -> Message {
        Message {
            event: Event::Stop,
            title: "Session finished".to_string(),
            text: "3 files changed".to_string(),
            project: Some("harness".to_string()),
        }
    }

    fn literal(value: &str) -> Secret {
        Secret(value.to_string())
    }

    #[test]
    fn telegram_posts_to_the_bot_api_with_the_chat_id() {
        let channel = Channel::Telegram {
            bot_token: literal("123:ABC"),
            chat_id: literal("-100"),
            parse_mode: Some("HTML".to_string()),
        };

        let request = channel.request(&message()).unwrap();

        assert_eq!(
            request.url,
            "https://api.telegram.org/bot123:ABC/sendMessage"
        );
        assert_eq!(request.body["chat_id"], "-100");
        assert_eq!(request.body["parse_mode"], "HTML");
        assert!(
            request.body["text"]
                .as_str()
                .unwrap()
                .contains("Session finished")
        );
    }

    /// Without a parse mode the field must be absent, not null: Telegram
    /// rejects an explicit null.
    #[test]
    fn telegram_omits_the_parse_mode_when_unset() {
        let channel = Channel::Telegram {
            bot_token: literal("t"),
            chat_id: literal("c"),
            parse_mode: None,
        };

        let request = channel.request(&message()).unwrap();

        assert!(request.body.get("parse_mode").is_none());
    }

    #[test]
    fn discord_prefixes_the_mention_to_the_content() {
        let channel = Channel::Discord {
            webhook_url: literal("https://discord.test/hook"),
            mention: Some("<@42>".to_string()),
            username: Some("harness".to_string()),
        };

        let request = channel.request(&message()).unwrap();

        assert_eq!(request.url, "https://discord.test/hook");
        assert!(
            request.body["content"]
                .as_str()
                .unwrap()
                .starts_with("<@42> ")
        );
        assert_eq!(request.body["username"], "harness");
    }

    #[test]
    fn slack_sends_a_text_field() {
        let channel = Channel::Slack {
            webhook_url: literal("https://slack.test/hook"),
            mention: None,
        };

        let request = channel.request(&message()).unwrap();

        assert!(
            request.body["text"]
                .as_str()
                .unwrap()
                .contains("3 files changed")
        );
        assert!(request.body.get("content").is_none());
    }

    /// A webhook is read by a program, so it gets the fields rather than prose.
    #[test]
    fn a_webhook_gets_structured_fields_and_its_headers() {
        let channel = Channel::Webhook {
            url: literal("https://example.test/hook"),
            headers: BTreeMap::from([("X-Token".to_string(), "abc".to_string())]),
        };

        let request = channel.request(&message()).unwrap();

        assert_eq!(request.body["event"], "stop");
        assert_eq!(request.body["title"], "Session finished");
        assert_eq!(request.body["project"], "harness");
        assert_eq!(request.headers["X-Token"], "abc");
    }

    /// An unset secret must be a named error, not a request sent to
    /// `https://api.telegram.org/bot/sendMessage`.
    #[test]
    fn an_unresolved_secret_is_reported_by_name() {
        let channel = Channel::Telegram {
            bot_token: Secret("env:HARNESS_TEST_TOKEN_THAT_IS_UNSET".to_string()),
            chat_id: literal("c"),
            parse_mode: None,
        };

        let error = channel.request(&message()).unwrap_err();

        assert!(error.contains("bot_token"));
        assert!(error.contains("HARNESS_TEST_TOKEN_THAT_IS_UNSET"));
    }

    /// The description must name the variable but never the value.
    #[test]
    fn describing_a_literal_secret_does_not_reveal_it() {
        assert_eq!(literal("super-secret").describe(), "(literal)");
        assert_eq!(Secret("env:NAME".to_string()).describe(), "env:NAME");
    }

    #[test]
    fn an_env_secret_resolves_from_the_environment() {
        // SAFETY: single-threaded test process, and the variable is unique to
        // this test.
        unsafe { std::env::set_var("HARNESS_TEST_SECRET", "  resolved  ") };

        assert_eq!(
            Secret("env: HARNESS_TEST_SECRET ".to_string())
                .resolve()
                .as_deref(),
            Some("resolved")
        );
        assert_eq!(
            Secret("  literal-secret  ".to_string())
                .resolve()
                .as_deref(),
            Some("literal-secret")
        );
        assert!(Secret("   ".to_string()).resolve().is_none());
        assert!(Secret("env:   ".to_string()).resolve().is_none());

        unsafe { std::env::remove_var("HARNESS_TEST_SECRET") };
    }

    /// Nothing is sent until the user configures it. A plugin that messages
    /// people the moment it is installed is a bad guest.
    #[test]
    fn nothing_is_sent_by_default() {
        let config = NotifyConfig::default();

        assert!(!config.wants(Event::Stop));
        assert!(!config.wants(Event::Manual));
    }

    #[test]
    fn only_enabled_events_are_sent_but_manual_always_is() {
        let config: NotifyConfig = serde_json::from_value(json!({
            "events": ["stop"],
            "channels": [{ "kind": "slack", "webhook_url": "https://slack.test/h" }],
        }))
        .unwrap();

        assert!(config.wants(Event::Stop));
        assert!(!config.wants(Event::SessionStart));
        // Manual is the caller asking outright, and is how the config is tested.
        assert!(config.wants(Event::Manual));
    }

    #[test]
    fn channels_deserialize_by_kind() {
        let config: NotifyConfig = serde_json::from_value(json!({
            "events": ["stop", "failure-loop"],
            "channels": [
                { "kind": "telegram", "bot_token": "env:TG", "chat_id": "1" },
                { "kind": "discord", "webhook_url": "https://d.test/h" },
                { "kind": "webhook", "url": "https://w.test/h", "headers": { "A": "b" } },
            ],
        }))
        .unwrap();

        let kinds: Vec<&str> = config.channels.iter().map(Channel::kind).collect();
        assert_eq!(kinds, ["telegram", "discord", "webhook"]);
        assert_eq!(config.events.len(), 2);
    }

    #[test]
    fn the_rendered_message_names_the_project() {
        assert_eq!(
            message().render(),
            "Session finished [harness]\n3 files changed"
        );
    }

    #[test]
    fn a_message_with_no_body_is_just_its_title() {
        let message = Message {
            event: Event::Manual,
            title: "Test".to_string(),
            text: String::new(),
            project: None,
        };

        assert_eq!(message.render(), "Test");
    }

    #[test]
    fn event_names_round_trip() {
        for event in [
            Event::SessionStart,
            Event::Stop,
            Event::FailureLoop,
            Event::ModeComplete,
            Event::Manual,
        ] {
            assert_eq!(Event::parse(event.as_str()), Some(event));
        }
        assert_eq!(Event::parse("nonsense"), None);
    }

    #[test]
    fn telegram_filters_blank_parse_mode_escapes_markdown_v2_and_clamps_payloads() {
        let blank_mode = Channel::Telegram {
            bot_token: literal("t"),
            chat_id: literal("c"),
            parse_mode: Some("   ".to_string()),
        };
        let req_blank = blank_mode.request(&message()).unwrap();
        assert!(req_blank.body.get("parse_mode").is_none());

        let md_v2 = Channel::Telegram {
            bot_token: literal("t"),
            chat_id: literal("c"),
            parse_mode: Some("MarkdownV2".to_string()),
        };
        let req_md = md_v2.request(&message()).unwrap();
        assert_eq!(req_md.body["parse_mode"], "MarkdownV2");
        assert_eq!(
            req_md.body["text"],
            "Session finished \\[harness\\]\n3 files changed"
        );

        let huge = Message {
            event: Event::Stop,
            title: "🚀".repeat(5000),
            text: "!".repeat(200),
            project: None,
        };
        let tg_clamped = md_v2.request(&huge).unwrap();
        let tg_text = tg_clamped.body["text"].as_str().unwrap();
        assert!(tg_text.chars().count() <= TELEGRAM_MAX_CHARS);

        let discord = Channel::Discord {
            webhook_url: literal("https://discord.test/hook"),
            mention: Some("<@1>".to_string()),
            username: None,
        };
        let dc_clamped = discord.request(&huge).unwrap();
        let dc_text = dc_clamped.body["content"].as_str().unwrap();
        assert_eq!(dc_text.chars().count(), DISCORD_MAX_CHARS);
    }
}
