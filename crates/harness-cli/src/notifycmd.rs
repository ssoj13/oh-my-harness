//! Sending the notifications that [`harness_core::notify`] describes.
//!
//! Split from the core module so the request shapes stay testable without a
//! network. This half owns the HTTP client and the failure policy.
//!
//! # Failure policy
//!
//! A notification that cannot be delivered must never take the session with
//! it. Telegram being down is not a reason to fail a Stop hook, so [`deliver`]
//! collects per-channel outcomes and never returns an error for the caller to
//! propagate. The outcomes are reported when a person asked (`harness notify`,
//! or the MCP tool) and dropped when a hook fired automatically.

use std::process::ExitCode;
use std::time::Duration;

use harness_core::notify::{Event, Message, NotifyConfig};
use harness_core::store::Config;
use serde_json::{Value, json};

/// Long enough for a slow webhook, short enough that a hook stays responsive.
///
/// Hooks run on a budget measured in seconds; a hung connection here would
/// stall the tool call that triggered it.
const TIMEOUT: Duration = Duration::from_secs(10);

/// What happened on one channel.
#[derive(Debug)]
pub struct Outcome {
    pub channel: &'static str,
    pub ok: bool,
    pub detail: String,
}

impl Outcome {
    fn to_json(&self) -> Value {
        json!({ "channel": self.channel, "ok": self.ok, "detail": self.detail })
    }
}

/// Send `message` to every configured channel.
///
/// Every channel is attempted even when an earlier one failed: they are
/// independent destinations, and a bad Telegram token should not cost the
/// Slack message.
pub fn deliver(config: &NotifyConfig, message: &Message) -> Vec<Outcome> {
    if !config.wants(message.event) {
        return Vec::new();
    }

    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .user_agent(concat!("oh-my-harness/", env!("CARGO_PKG_VERSION")))
        .build()
        .new_agent();

    config
        .channels
        .iter()
        .map(|channel| match channel.request(message) {
            Err(detail) => Outcome {
                channel: channel.kind(),
                ok: false,
                detail,
            },
            Ok(request) => {
                let mut call = agent.post(&request.url);
                for (name, value) in &request.headers {
                    call = call.header(name.as_str(), value.as_str());
                }

                match call.send_json(&request.body) {
                    Ok(response) => Outcome {
                        channel: channel.kind(),
                        ok: true,
                        detail: format!("HTTP {}", response.status()),
                    },
                    Err(error) => Outcome {
                        channel: channel.kind(),
                        ok: false,
                        detail: error.to_string(),
                    },
                }
            }
        })
        .collect()
}

/// Send an event raised by a hook, ignoring the result.
///
/// Hooks have no one to report to: their stdout is the verdict protocol and
/// their stderr is a log nobody reads during a normal run. Delivery is
/// best-effort by design.
pub fn notify_event(
    project: Option<&std::path::Path>,
    state_dir: &std::path::Path,
    event: Event,
    title: &str,
    text: &str,
) {
    let config = Config::load(state_dir);
    if !config.notify.wants(event) {
        return;
    }

    let message = Message {
        event,
        title: title.to_string(),
        text: text.to_string(),
        project: project_name(project, state_dir),
    };
    deliver(&config.notify, &message);
}

/// Name of the project a state directory belongs to.
pub(crate) fn project_name(
    explicit_project: Option<&std::path::Path>,
    state_dir: &std::path::Path,
) -> Option<String> {
    let project = if let Some(proj) = explicit_project.filter(|p| !p.as_os_str().is_empty()) {
        if proj.file_name().is_some() {
            proj.to_path_buf()
        } else {
            std::fs::canonicalize(proj).ok()?
        }
    } else if state_dir.file_name().and_then(|n| n.to_str())
        == Some(harness_core::paths::STATE_DIR_NAME)
    {
        let parent = state_dir
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| std::path::Path::new("."));
        if parent.file_name().is_some() {
            parent.to_path_buf()
        } else {
            std::fs::canonicalize(parent).ok()?
        }
    } else {
        let proj = harness_core::paths::project();
        if proj.file_name().is_some() {
            proj
        } else {
            std::fs::canonicalize(proj).ok()?
        }
    };

    project
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
}

/// Outcomes as JSON, for the MCP tool.
pub fn outcomes_json(outcomes: &[Outcome]) -> Value {
    json!({
        "sent": outcomes.iter().filter(|outcome| outcome.ok).count(),
        "failed": outcomes.iter().filter(|outcome| !outcome.ok).count(),
        "channels": outcomes.iter().map(Outcome::to_json).collect::<Vec<_>>(),
    })
}

/// `harness notify`: send a message by hand, or test the configuration.
pub fn run(
    project: &std::path::Path,
    state_dir: &std::path::Path,
    event: Option<String>,
    title: String,
    text: Option<String>,
) -> ExitCode {
    let config = Config::load(state_dir);

    if config.notify.channels.is_empty() {
        eprintln!(
            "notify: no channels configured. Add a `notify` block to {}/config.json; \
             see the configure-notifications skill.",
            state_dir.display()
        );
        return ExitCode::FAILURE;
    }

    let event = match event.as_deref() {
        None => Event::Manual,
        Some(raw) => match Event::parse(raw) {
            Some(event) => event,
            None => {
                eprintln!("notify: unknown event {raw:?}");
                return ExitCode::FAILURE;
            }
        },
    };

    let message = Message {
        event,
        title,
        text: text.unwrap_or_default(),
        project: project_name(Some(project), state_dir),
    };

    let outcomes = deliver(&config.notify, &message);
    if outcomes.is_empty() {
        println!(
            "notify: {} is not an enabled event; nothing sent",
            event.as_str()
        );
        return ExitCode::SUCCESS;
    }

    let mut failed = false;
    for outcome in &outcomes {
        let mark = if outcome.ok { "ok " } else { "ERR" };
        println!("{mark} {:<9} {}", outcome.channel, outcome.detail);
        failed |= !outcome.ok;
    }

    // A partial send is a failure: the person testing their configuration needs
    // to know one channel is broken, even though the others worked.
    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With nothing configured, delivery must not attempt a request - and in
    /// particular must not construct an HTTP agent on every hook.
    #[test]
    fn an_unconfigured_project_sends_nothing() {
        let outcomes = deliver(
            &NotifyConfig::default(),
            &Message {
                event: Event::Manual,
                title: "t".into(),
                text: String::new(),
                project: None,
            },
        );

        assert!(outcomes.is_empty());
    }

    /// A configured channel whose secret does not resolve fails as that
    /// channel, rather than being skipped silently or panicking.
    #[test]
    fn an_unresolvable_secret_fails_only_its_own_channel() {
        let config: NotifyConfig = serde_json::from_value(json!({
            "events": ["stop"],
            "channels": [{
                "kind": "telegram",
                "bot_token": "env:HARNESS_TEST_ABSENT_TOKEN",
                "chat_id": "1",
            }],
        }))
        .unwrap();

        let outcomes = deliver(
            &config,
            &Message {
                event: Event::Stop,
                title: "t".into(),
                text: String::new(),
                project: None,
            },
        );

        assert_eq!(outcomes.len(), 1);
        assert!(!outcomes[0].ok);
        assert!(outcomes[0].detail.contains("bot_token"));
    }

    #[test]
    fn a_disabled_event_sends_nothing() {
        let config: NotifyConfig = serde_json::from_value(json!({
            "events": ["stop"],
            "channels": [{ "kind": "slack", "webhook_url": "https://slack.test/h" }],
        }))
        .unwrap();

        let outcomes = deliver(
            &config,
            &Message {
                event: Event::SessionStart,
                title: "t".into(),
                text: String::new(),
                project: None,
            },
        );

        assert!(outcomes.is_empty());
    }

    #[test]
    fn outcomes_are_counted_for_the_caller() {
        let outcomes = vec![
            Outcome {
                channel: "slack",
                ok: true,
                detail: "HTTP 200".into(),
            },
            Outcome {
                channel: "telegram",
                ok: false,
                detail: "boom".into(),
            },
        ];

        let json = outcomes_json(&outcomes);

        assert_eq!(json["sent"], 1);
        assert_eq!(json["failed"], 1);
        assert_eq!(json["channels"][1]["channel"], "telegram");
    }

    #[test]
    fn project_name_resolves_local_and_centralized_state_dirs() {
        assert_eq!(
            project_name(None, std::path::Path::new("/work/my-repo/.omh")).as_deref(),
            Some("my-repo")
        );
        // Relative `.omh` resolves via current directory canonicalization rather than None.
        assert!(project_name(None, std::path::Path::new(".omh")).is_some());
        // Centralized state dir (`<OMH_STATE_DIR>/<project_id>`) must not report the
        // parent `<OMH_STATE_DIR>` directory name as the project name, and an explicit
        // hook project root wins even when the process CWD is `${PLUGIN_ROOT}`.
        let central = std::path::Path::new("/central-state-root/my-repo-1234abcd");
        let ws = std::path::Path::new("/work/real-workspace");
        assert_ne!(
            project_name(None, central).as_deref(),
            Some("central-state-root")
        );
        assert_eq!(
            project_name(Some(ws), central).as_deref(),
            Some("real-workspace")
        );
    }
}
