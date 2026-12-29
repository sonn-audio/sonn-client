//! The players behind this device's inputs that can say what they do.
//!
//! A control hook is normally called once per command. A hook that also knows the way back -- a CD
//! changer on MasterLink names its disc and track by itself -- can be kept running instead: it is
//! started as `<hook> watch`, takes its commands as lines on stdin (`next`, `disc 3`) and prints
//! one JSON object per line whenever something changed:
//!
//! ```text
//! {}                                                        listening; nothing known yet
//! {"state":"playing","disc":3,"track":2,"position":0}
//! ```
//!
//! `position` is in seconds at the moment of the line, and is left out when it is not known. The
//! first line is what says that the hook knows `watch` at all: until then, and for every hook that
//! never prints one, commands go through [`crate::hooks::run_control_hook`] as they always did.

use crate::models::{DesiredSource, PlayingReport};
use crate::{hooks, status::Registry};
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

const RETRY_FIRST: Duration = Duration::from_secs(5);
const RETRY_MAX: Duration = Duration::from_secs(300);

/// One watched hook per source. Dropping this ends them.
pub struct Decks {
    statuses: Registry,
    running: HashMap<String, Deck>,
}

struct Deck {
    script: String,
    commands: mpsc::UnboundedSender<String>,
    listening: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Deck {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Decks {
    pub fn new(statuses: Registry) -> Self {
        Self {
            statuses,
            running: HashMap::new(),
        }
    }

    pub fn reconcile(&mut self, sources: &[DesiredSource]) {
        let wanted: HashMap<&str, &str> = sources
            .iter()
            .filter(|source| source.is_enabled())
            .filter_map(|source| {
                let hook = source.control_hook.as_deref()?.trim();
                (!hook.is_empty()).then_some((source.client_id.as_str(), hook))
            })
            .collect();
        let statuses = &self.statuses;
        self.running.retain(|client_id, deck| {
            let keep = wanted.get(client_id.as_str()) == Some(&deck.script.as_str());
            if !keep {
                statuses.set_playing(client_id, None);
            }
            keep
        });
        for (client_id, script) in wanted {
            if self.running.contains_key(client_id) {
                continue;
            }
            let (commands, inbox) = mpsc::unbounded_channel();
            let listening = Arc::new(AtomicBool::new(false));
            let task = tokio::spawn(watch(
                client_id.to_string(),
                script.to_string(),
                inbox,
                Arc::clone(&listening),
                self.statuses.clone(),
            ));
            self.running.insert(
                client_id.to_string(),
                Deck {
                    script: script.to_string(),
                    commands,
                    listening,
                    task,
                },
            );
        }
    }

    /// Whether a watched hook took the command. If not, it is for the hook to be run with.
    pub fn send(&self, client_id: &str, command: &str, args: &[String]) -> bool {
        let Some(deck) = self.running.get(client_id) else {
            return false;
        };
        if !deck.listening.load(Ordering::Acquire) {
            return false;
        }
        let mut line = command.to_string();
        for arg in args {
            line.push(' ');
            line.push_str(arg);
        }
        // One command is one line, whatever is in it.
        line = line.replace(['\n', '\r'], " ");
        deck.commands.send(line).is_ok()
    }
}

enum Ended {
    /// It printed something, so it is a hook that can be watched, and it is worth starting again.
    Lost,
    /// It never printed a line; the exit code says whether it could be a passing trouble.
    Silent(Option<i32>),
}

async fn watch(
    client_id: String,
    script: String,
    mut inbox: mpsc::UnboundedReceiver<String>,
    listening: Arc<AtomicBool>,
    statuses: Registry,
) {
    let mut wait = RETRY_FIRST;
    loop {
        let ended = watch_once(&client_id, &script, &mut inbox, &listening, &statuses).await;
        listening.store(false, Ordering::Release);
        statuses.set_playing(&client_id, None);
        match ended {
            Ended::Lost => {
                warn!("input {}: its hook stopped listening", client_id);
                wait = RETRY_FIRST;
            }
            // Success or "usage": a hook that does one command at a time.
            Ended::Silent(Some(0 | 2)) => {
                debug!("input {}: its hook cannot be watched", client_id);
                return;
            }
            Ended::Silent(_) => {}
        }
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(RETRY_MAX);
    }
}

async fn watch_once(
    client_id: &str,
    script: &str,
    inbox: &mut mpsc::UnboundedReceiver<String>,
    listening: &AtomicBool,
    statuses: &Registry,
) -> Ended {
    let child = hooks::shell_argv(script, "watch", &[])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(err) => {
            warn!("input {}: hook could not be started: {}", client_id, err);
            return Ended::Silent(None);
        }
    };
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return Ended::Silent(None);
    };
    if let Some(stderr) = child.stderr.take() {
        let client_id = client_id.to_string();
        // Ends with the hook. What it complains about is the only clue to why it stopped.
        tokio::spawn(async move {
            let mut complaints = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = complaints.next_line().await {
                warn!("input {}: hook: {}", client_id, line);
            }
        });
    }
    let mut lines = BufReader::new(stdout).lines();
    let mut heard = false;
    loop {
        tokio::select! {
            line = lines.next_line() => {
                let Ok(Some(line)) = line else { break };
                let Ok(news) = serde_json::from_str::<PlayingReport>(&line) else {
                    debug!("input {}: hook said {:?}", client_id, line);
                    continue;
                };
                if !heard {
                    heard = true;
                    info!("input {}: its hook keeps listening", client_id);
                    // Anything still waiting was for the one before.
                    while inbox.try_recv().is_ok() {}
                    listening.store(true, Ordering::Release);
                }
                if news.state.is_some() {
                    statuses.set_playing(client_id, Some(news));
                }
            }
            Some(command) = inbox.recv() => {
                let written = async {
                    stdin.write_all(command.as_bytes()).await?;
                    stdin.write_all(b"\n").await?;
                    stdin.flush().await
                }
                .await;
                if let Err(err) = written {
                    warn!("input {}: {} did not reach its hook: {}", client_id, command, err);
                    break;
                }
            }
        }
    }
    if heard {
        return Ended::Lost;
    }
    Ended::Silent(child.wait().await.ok().and_then(|status| status.code()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(hook: &str) -> DesiredSource {
        DesiredSource {
            client_id: "cd".into(),
            control_hook: Some(hook.into()),
            ..Default::default()
        }
    }

    /// `sh -c '<script>' sh`, as one hook text.
    fn hook(script: &str) -> String {
        format!("sh -c '{}' sh", script)
    }

    async fn until(what: impl Fn() -> bool) {
        for _ in 0..200 {
            if what() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("did not happen");
    }

    #[tokio::test]
    async fn a_watched_hook_takes_commands_and_tells_what_plays() {
        let statuses = Registry::new();
        let mut decks = Decks::new(statuses.clone());
        let script = hook(
            r#"echo "{}"; while read a b; do echo "{\"state\":\"playing\",\"disc\":$b,\"track\":1,\"position\":0}"; done"#,
        );
        decks.reconcile(&[source(&script)]);
        assert!(
            !decks.send("cd", "disc", &["3".into()]),
            "not before it listens"
        );
        until(|| decks.send("cd", "disc", &["4".into()])).await;
        until(|| statuses.playing("cd").is_some()).await;
        let playing = statuses.playing("cd").unwrap();
        assert_eq!((playing.disc, playing.track), (Some(4), Some(1)));
        assert!(playing.position.unwrap() < 5.0);

        decks.reconcile(&[]);
        assert!(statuses.playing("cd").is_none());
        assert!(!decks.send("cd", "next", &[]));
    }

    #[tokio::test]
    async fn a_hook_that_does_one_command_at_a_time_is_left_alone() {
        let mut decks = Decks::new(Registry::new());
        decks.reconcile(&[source(&hook("exit 2"))]);
        until(|| decks.running["cd"].task.is_finished()).await;
        assert!(!decks.send("cd", "next", &[]));
    }
}
