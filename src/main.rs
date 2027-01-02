//! Sonn Client -- a Sendspin-only audio endpoint.
//!
//! One protocol on the device and nothing else. AirPlay, DLNA, Cast, Spotify and Bluetooth all still
//! reach this speaker, but they are terminated on the server, which turns them into a Sendspin stream
//! aimed here. That is what makes a room a room: one clock, one buffer model, one place where sync is
//! solved. The price is that the device has to be told *what* to be, which is what the small
//! management API in `docs/PROTOCOL.md` is for -- the device reports its sound cards, the server picks
//! one, and no one has to SSH into a Pi to change a setting.

mod alsa_quiet;
mod alsa_routing;
mod beoremote;
mod bluetooth;
mod components;
mod config;
mod deck;
mod devices;
mod discovery;
mod health;
mod hooks;
mod identity;
mod install;
mod logbuf;
mod models;
mod pairing;
mod player;
mod sendspin_keys;
mod server_api;
mod source;
mod status;
mod supervisor;
mod update;

use anyhow::Result;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::time::Instant;
use tokio::sync::watch;
use tracing::{debug, info, warn};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use crate::discovery::DiscoveredServer;
use crate::models::{
    ClientCapabilities, ClientRegisterRequest, ClientStatusRequest, DesiredConfig, DeviceCommand,
    OutputDeviceInfo, SourceCommand,
};
use crate::server_api::{ServerApi, StatusOutcome};
use crate::supervisor::SupervisorContext;

const DEFAULT_POLL_MS: u64 = 5_000;
const MIN_POLL_MS: u64 = 1_000;
const NEWS_SETTLE: Duration = Duration::from_millis(60);
const MAX_POLL_MS: u64 = 60_000;
/// How many failed status posts before we assume the server moved and start over from discovery.
const MAX_STATUS_FAILURES: u32 = 3;
/// How long a server that was found may stay silent before this device looks for it elsewhere. A
/// restart fits in it, and everything here keeps running meanwhile; only a server that came back on
/// another address has to wait it out.
const SERVER_GRACE: Duration = Duration::from_secs(120);
const REGISTER_ATTEMPTS: u32 = 3;
/// Players one device can run at once. A build limit, not a licence.
const MAX_PLAYERS: u8 = 4;
/// How long a server that has no client API is left alone. Long enough that it stops filling the
/// journal, short enough that upgrading that server does not need a visit to the device.
const DECLINED_RETRY_AFTER: Duration = Duration::from_secs(10 * 60);
/// How often the other servers are asked whether somebody has claimed this device there.
const CLAIM_CHECK: Duration = Duration::from_secs(30);
/// Pause when every audioserver on the network has declined, so the search does not become a poll.
const DISCOVERY_BACKOFF: Duration = Duration::from_secs(60);
/// How many log lines are sent when the server does not say. Enough to cover a startup or a failed
/// pairing without making the answer a file.
const DEFAULT_LOG_LINES: usize = 200;
/// Named extras this build ships, so the server can offer the matching configuration.
const FEATURES: [&str; 4] = [
    "source",
    "beoremote",
    "bluetooth",
    "channel-routing",
];

#[tokio::main]
async fn main() -> Result<()> {
    let (command, arguments, log_level) = parse_args()?;
    let argument = arguments.first().cloned();
    // Two layers over one filter: the usual one to stdout (the journal, when systemd started this)
    // and a second into the in-memory buffer the server can ask for. Same lines, no colour codes in
    // the copy that travels.
    tracing_subscriber::registry()
        .with(tracing_subscriber::EnvFilter::new(default_log_filter(
            command.as_deref(),
            log_level,
        )))
        .with(tracing_subscriber::fmt::layer())
        .with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(logbuf::MakeLog),
        )
        .init();
    alsa_quiet::install();

    match command.as_deref() {
        Some("--help") | Some("-h") => {
            print_usage();
            Ok(())
        }
        Some("--version") | Some("-V") => {
            println!("sonn-client (test-pius){}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some("devices") => devices::print_devices(),
        Some("install") => install::run_install().await,
        Some("pair-remote") => run_pair_remote(argument, arguments.get(1).cloned()).await,
        Some("bluetooth") => run_bluetooth(argument, arguments.get(1).cloned()).await,
        Some("run") | None => run().await,
        _ => {
            print_usage();
            anyhow::bail!("unknown command");
        }
    }
}

async fn run() -> Result<()> {
    let (mut config, config_path) = config::load_or_create_config()?;
    info!(
        "sonn-client {} as {} (config {})",
        env!("CARGO_PKG_VERSION"),
        config.device_id,
        config_path.display()
    );
    sendspin_keys::init(&config_path);
    bluetooth::init(&config_path);
    let identity = identity::collect();
    let hooks = Arc::new(hooks::HookRunner::new(
        config.device_id.clone(),
        config.on_connect.clone(),
        config.on_command.clone(),
    ));
    let statuses = status::Registry::new();
    // Shared with the supervisor, which fills it while a zone's Bluetooth is running.
    let bluetooth_commands = bluetooth::CommandBus::default();
    health::spawn(statuses.clone());
    spawn_shutdown_handler(Arc::clone(&hooks));
    // Said out loud at startup, because the alternative is reading a log full of the wrong server and
    // having no way to tell whether the config was even picked up.
    info!("{}", describe_server_preference(&config));
    let unrecognised = config.unrecognised_keys();
    if !unrecognised.is_empty() {
        warn!(
            "{} contains {} this build does not know, which will be ignored: {}",
            config_path.display(),
            if unrecognised.len() == 1 {
                "a setting"
            } else {
                "settings"
            },
            unrecognised.join(", ")
        );
    }

    // Servers that answered "no such endpoint", and when. Cleared by a restart, which is the same
    // moment someone would have upgraded the server they were expecting to use.
    let mut declined: HashMap<String, Instant> = HashMap::new();

    // Outer loop: attach to a server, run until contact is lost, start over. A server that is
    // rebooted, renamed or moved to another address needs no help from anyone here.
    loop {
        let candidates = discover_candidates(&config, &declined).await;

        // Before listing, so a card that appears meanwhile is still seen as new.
        let cards = devices::CardWatch::new();
        let outputs = devices::list_output_devices().unwrap_or_else(|err| {
            // Reported as no outputs rather than fatal: the device still registers, so the server can
            // show it with an empty card list instead of the user seeing nothing at all.
            warn!("could not enumerate audio outputs: {:#}", err);
            Vec::new()
        });
        let inputs = devices::list_input_devices().unwrap_or_else(|err| {
            warn!("could not enumerate audio inputs: {:#}", err);
            Vec::new()
        });
        let mut request = build_register_request(&config, &identity, &outputs, &inputs, &statuses);
        request.servers = candidates
            .iter()
            .map(|server| models::DiscoveredServerInfo {
                name: server.instance_name.clone(),
                url: server.base_url.clone(),
            })
            .collect();

        let Some((server, api, desired)) =
            announce(&candidates, &request, &mut declined, &mut config).await
        else {
            // Nobody has this device: either nothing answered, or every server that did is waiting
            // for somebody to say it is theirs. Announcing again is what keeps it on their screens.
            tokio::time::sleep(Duration::from_secs(10)).await;
            continue;
        };
        info!("attaching to {}", api.base_url());

        hooks
            .connection_event("connected", api.base_url(), &server.instance_name)
            .await;

        let (desired_tx, desired_rx) = watch::channel(desired);
        let (stop_tx, stop_rx) = watch::channel(false);
        request.attached_to = Some(api.base_url().to_string());
        let polling = status_loop(
            api.clone(),
            request.clone(),
            statuses.clone(),
            Arc::clone(&hooks),
            desired_tx,
            stop_tx,
            cards,
            bluetooth_commands.clone(),
            is_pinned(&config),
        );
        let others = other_servers(&candidates, api.base_url());
        let moved_to: Arc<Mutex<Option<String>>> = Arc::default();
        let taken = Arc::clone(&moved_to);
        // Dropping the poller is what ends the supervisor below, so being taken over does too.
        let poller = tokio::spawn(async move {
            tokio::select! {
                _ = polling => {}
                _ = wait_until_taken(others, request, taken, CLAIM_CHECK) => {}
            }
        });

        // Returns when the poller gives up on this server (or its sender is dropped), having first
        // stopped every player, source and bridge it started.
        supervisor::run(
            desired_rx,
            SupervisorContext {
                statuses: statuses.clone(),
                fallback_volume_hook: config.volume_hook.clone(),
                server_base_url: api.base_url().to_string(),
                api: api.clone(),
                device_id: config.device_id.clone(),
                bluetooth_commands: bluetooth_commands.clone(),
            },
            stop_rx,
        )
        .await;

        poller.abort();
        let _ = poller.await;
        hooks
            .connection_event("disconnected", api.base_url(), &server.instance_name)
            .await;
        let moved_to = moved_to.lock().ok().and_then(|mut url| url.take());
        match moved_to {
            Some(url) => {
                info!("{} was given this device; leaving {}", url, api.base_url());
                // The next announcement names it, which makes it answer that it has us, and the one
                // we leave is told where we went.
                config::remember_server(&mut config, Some(&url));
            }
            None => warn!("lost contact with {}; rediscovering", api.base_url()),
        }
    }
}

/// A server pinned in config.toml, or every one mDNS turns up. Never gives up: a device that boots
/// before the network is a normal event.
///
/// All of them, not the first: this device announces itself to every audioserver it can see, and
/// the one that is given it answers that it is. Picking the fastest to reply was fine while a house
/// had one core and wrong the moment it had two -- the same speaker could land on a different one
/// after every restart.
///
/// `declined` holds the servers that answered "no such endpoint". They are skipped while that answer
/// is still fresh, so a network with two audioservers -- one upgraded, one not -- stops asking the
/// one that cannot use this device at all.
async fn discover_candidates(
    config: &config::Config,
    declined: &HashMap<String, Instant>,
) -> Vec<DiscoveredServer> {
    if let Some(url) = config
        .server_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
    {
        // A pinned server is never skipped: there is nothing else to fall back to, and the operator
        // gets to see it keep trying rather than have the device quietly give up on their choice.
        return vec![DiscoveredServer::from_base_url(url)];
    }

    loop {
        let preferred_name = config.preferred_server_name.clone();
        let preferred_mac = config.preferred_server_mac.clone();
        // Discovery blocks for up to 8 seconds waiting for mDNS answers, so it does not belong on an
        // async worker.
        let discovered = tokio::task::spawn_blocking(move || {
            discovery::discover_servers(preferred_name.as_deref(), preferred_mac.as_deref())
        })
        .await;
        match discovered {
            Ok(Ok(servers)) => {
                let fresh: Vec<DiscoveredServer> = servers
                    .iter()
                    .filter(|server| match declined.get(&server.base_url) {
                        Some(when) => when.elapsed() >= DECLINED_RETRY_AFTER,
                        None => true,
                    })
                    .cloned()
                    .collect();
                if !fresh.is_empty() {
                    for server in &fresh {
                        info!("discovered {} at {}", server.instance_name, server.base_url);
                    }
                    return fresh;
                }
                if !servers.is_empty() {
                    warn!(
                        "the {} audioserver(s) found do not support Sonn clients; waiting {} minutes before asking again",
                        servers.len(),
                        DECLINED_RETRY_AFTER.as_secs() / 60
                    );
                    tokio::time::sleep(DISCOVERY_BACKOFF).await;
                    continue;
                }
            }
            Ok(Err(err)) => warn!("mDNS discovery found nothing: {:#}", err),
            Err(err) => warn!("discovery task failed: {}", err),
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

/// Introduce this device to every server it can see, and return the one that has it.
///
/// The whole point of announcing to all of them: with one core in the house nothing changes -- it
/// takes the device on and answers with its settings. With two, both show it as waiting until a
/// person picks one, and only then does this device have a server. Whoever was not picked is told
/// so on the spot, so the speaker disappears from their screen instead of sitting there offline
/// forever.
///
/// `None` means nobody has it yet, which is a normal state and not a failure.
async fn announce(
    candidates: &[DiscoveredServer],
    request: &ClientRegisterRequest,
    declined: &mut HashMap<String, Instant>,
    config: &mut config::Config,
) -> Option<(DiscoveredServer, ServerApi, DesiredConfig)> {
    let mut claimed: Vec<(DiscoveredServer, ServerApi, DesiredConfig)> = Vec::new();
    let mut others: Vec<ServerApi> = Vec::new();

    for server in candidates {
        let Ok(api) = ServerApi::new(&server.base_url, &server.register_path, &server.status_path)
        else {
            continue;
        };
        match register(&api, request).await {
            Registration::Accepted(desired) if desired.claimed => {
                claimed.push((server.clone(), api, *desired));
            }
            Registration::Accepted(_) => {
                // The server that has been running this device saying it no longer does is the one
                // way this device is released: somebody moved it, on that server's screen. Anything
                // else answering the same way is simply not its server.
                if config.attached_server.as_deref() == Some(api.base_url()) {
                    info!("{} let this device go", api.base_url());
                    config::remember_server(config, None);
                } else {
                    info!(
                        "{} can see this device and is waiting for someone to claim it",
                        server.instance_name
                    );
                }
                others.push(api);
            }
            Registration::NotSupported => {
                declined.insert(api.base_url().to_string(), Instant::now());
                // A pinned server is not skipped and discovery is not run, so nothing else would
                // slow this loop down. Wait before asking the same server the same question.
                if is_pinned(&*config) {
                    tokio::time::sleep(DISCOVERY_BACKOFF).await;
                }
            }
            Registration::Unreachable => {}
        }
    }

    // The server this device belongs to is only left behind on purpose: it let go (answered that it
    // no longer has us, handled above) or somebody claimed this device somewhere else. A server that
    // simply claims -- an older build, or one that adopted us while ours was restarting -- does not
    // take it over, and if ours is not answering at all we wait for it rather than walk off.
    if let Some(attached) = config.attached_server.clone() {
        let ours_answered = claimed.iter().any(|(_, api, _)| api.base_url() == attached);
        let by_hand = claimed
            .iter()
            .any(|(_, _, desired)| desired.claimed_by_hand);
        if !ours_answered && !by_hand {
            if !claimed.is_empty() {
                info!(
                    "{} says it has this device, but it belongs to {}; waiting for that one",
                    claimed[0].1.base_url(),
                    attached
                );
            }
            return None;
        }
    }

    if claimed.len() > 1 {
        // Two servers that both have the device written down -- one of them from an older build, or
        // from having adopted it while the other was restarting. This device's own answer settles
        // it: the server it was attached to keeps it. Only when it has no memory of one does the
        // tie fall back to who heard from it last.
        warn!(
            "{} servers say they have this device; keeping the one it belongs to, or was just given to",
            claimed.len()
        );
        let attached = config.attached_server.clone();
        claimed.sort_by(|left, right| {
            rank(
                (&left.1, &left.2),
                (&right.1, &right.2),
                attached.as_deref(),
            )
        });
    }

    let chosen = claimed
        .first()
        .map(|(server, api, _)| (server.clone(), api.clone()))?;
    // Written down, so the next announcement can say whose this device is -- to every server,
    // including after a reboot. Without it, a server that has this device in its config from an
    // earlier mistake claims it just as loudly as the one actually running it, and which of the two
    // wins is the order they happened to answer in.
    config::remember_server(config, Some(chosen.1.base_url()));
    for api in others
        .into_iter()
        .chain(claimed.iter().skip(1).map(|(_, api, _)| api.clone()))
    {
        say_goodbye(&api, request, chosen.1.base_url()).await;
    }
    claimed.into_iter().next()
}

/// Which of two servers that both say they have this device comes first.
///
/// Whoever a person just picked: the server this device leaves still has it written down, and says
/// so just as loudly. Then the one it belongs to, then who heard from it last.
fn rank(
    left: (&ServerApi, &DesiredConfig),
    right: (&ServerApi, &DesiredConfig),
    attached: Option<&str>,
) -> std::cmp::Ordering {
    let ours = |api: &ServerApi| attached == Some(api.base_url());
    right
        .1
        .claimed_by_hand
        .cmp(&left.1.claimed_by_hand)
        .then_with(|| ours(right.0).cmp(&ours(left.0)))
        .then_with(|| right.1.claimed_at.cmp(&left.1.claimed_at))
}

/// The servers in earshot that do not run this device.
fn other_servers(candidates: &[DiscoveredServer], attached: &str) -> Vec<ServerApi> {
    candidates
        .iter()
        .filter_map(|server| {
            ServerApi::new(&server.base_url, &server.register_path, &server.status_path).ok()
        })
        .filter(|api| api.base_url() != attached)
        .collect()
}

/// Keeps announcing this device to the servers that do not have it, and returns when a person has
/// claimed it on one of them, which is then in `taken`.
///
/// Such a server cannot reach this device: the claim sits there until we ask. Without this it would
/// be heard at the next restart, and until then the speaker is on both screens and moves nowhere.
/// Any other answer is ignored, as in `announce`: only a person moves a device.
async fn wait_until_taken(
    others: Vec<ServerApi>,
    request: ClientRegisterRequest,
    taken: Arc<Mutex<Option<String>>>,
    every: Duration,
) {
    if others.is_empty() {
        return std::future::pending().await;
    }
    loop {
        tokio::time::sleep(every).await;
        for api in &others {
            match api.register(&request).await {
                Ok(desired) if desired.claimed && desired.claimed_by_hand => {
                    if let Ok(mut url) = taken.lock() {
                        *url = Some(api.base_url().to_string());
                    }
                    return;
                }
                Ok(_) => {}
                Err(err) => debug!("could not ask {}: {:#}", api.base_url(), err),
            }
        }
    }
}

/// Tell a server this device went to another one. One attempt: it is a courtesy, and the next
/// announcement would say the same thing again anyway.
async fn say_goodbye(api: &ServerApi, request: &ClientRegisterRequest, chosen: &str) {
    let mut farewell = request.clone();
    farewell.claimed_by = Some(chosen.to_string());
    match api.register(&farewell).await {
        Ok(_) => info!(
            "told {} that this device went to {}",
            api.base_url(),
            chosen
        ),
        Err(err) => debug!("could not tell {}: {:#}", api.base_url(), err),
    }
}

/// What a server had to say when this device introduced itself.
enum Registration {
    Accepted(Box<DesiredConfig>),
    /// The server answered, but has no client API. Retrying changes nothing.
    NotSupported,
    /// Nobody answered, or answered badly. Worth trying again.
    Unreachable,
}

async fn register(api: &ServerApi, request: &ClientRegisterRequest) -> Registration {
    for attempt in 1..=REGISTER_ATTEMPTS {
        match api.register(request).await {
            Ok(desired) => {
                info!(
                    "registered {} with {} output(s); {} player(s) configured",
                    request.device_id,
                    request.outputs.len(),
                    desired.players.len()
                );
                // The first honest moment to call an update successful: this build started *and*
                // reached a server. Until now the previous binary was still standing by.
                update::confirm_started();
                return Registration::Accepted(Box::new(desired));
            }
            Err(err) => {
                let detail = format!("{:#}", err);
                if detail.contains("404") {
                    // A settled answer, not a hiccup: this server is running a build without the
                    // client API. Asking it four more times only fills the journal.
                    warn!(
                        "{} does not support Sonn clients (404); looking for another audioserver",
                        api.base_url()
                    );
                    return Registration::NotSupported;
                }
                warn!(
                    "registration attempt {}/{} failed: {}",
                    attempt, REGISTER_ATTEMPTS, detail
                );
            }
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
    Registration::Unreachable
}

/// Report what we are doing, receive what we should be doing. Every reply is the full desired state,
/// so a change made in the UI takes effect one poll later without the server reaching back in.
#[allow(clippy::too_many_arguments)]
async fn status_loop(
    api: ServerApi,
    // How this device introduced itself, for a server that forgot it in a restart.
    mut introduction: ClientRegisterRequest,
    statuses: status::Registry,
    hooks: Arc<hooks::HookRunner>,
    desired_tx: watch::Sender<DesiredConfig>,
    stop_tx: watch::Sender<bool>,
    mut cards: devices::CardWatch,
    bluetooth_commands: bluetooth::CommandBus,
    // Whether this device was told which server to use, rather than having found one.
    pinned: bool,
) {
    let device_id = introduction.device_id.clone();
    let mut outputs = introduction.outputs.clone();
    let mut inputs = introduction.inputs.clone();
    let mut reported_outputs = hash_outputs(&outputs);
    let mut reported_inputs = hash_outputs(&inputs);
    let mut failures = 0u32;
    let mut silent_since: Option<Instant> = None;
    let mut interval = Duration::from_millis(DEFAULT_POLL_MS);

    let mut decks = deck::Decks::new(statuses.clone());

    loop {
        tokio::select! {
            _ = tokio::time::sleep(interval) => {}
            // A changer says the same thing in a few telegrams, so let it finish.
            _ = statuses.news() => tokio::time::sleep(NEWS_SETTLE).await,
        }

        if cards.changed() {
            outputs = devices::list_output_devices().unwrap_or_default();
            inputs = devices::list_input_devices().unwrap_or_default();
        }
        let outputs_hash = hash_outputs(&outputs);
        let inputs_hash = hash_outputs(&inputs);
        let request = ClientStatusRequest {
            state: statuses.device_state(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            uptime_s: statuses.uptime().as_secs(),
            players: statuses.reports(),
            sources: statuses.source_reports(),
            // Only when the set changed: a USB DAC plugged in after boot has to appear in the
            // picker, and repeating an unchanged list on every poll is noise.
            outputs: (outputs_hash != reported_outputs).then(|| outputs.clone()),
            inputs: (inputs_hash != reported_inputs).then(|| inputs.clone()),
            components: statuses.components(),
            pairing: statuses.pairing(),
            beoremote: statuses.beoremote(),
            bluetooth: statuses.bluetooth(),
        };

        match api.post_status(&device_id, &request).await {
            Ok(StatusOutcome::Unknown) => {
                // A server that has forgotten this device knows nothing about its sound cards, so
                // what it hands back would be a desired state built on a blank. Registering again
                // is the whole fix. A server that was only restarted still has this device in its
                // settings, and then nothing here has to stop for it.
                info!(
                    "{} does not know this device; registering again",
                    api.base_url()
                );
                introduction.outputs = outputs.clone();
                introduction.inputs = inputs.clone();
                introduction.components = statuses.components();
                if let Registration::Accepted(desired) = register(&api, &introduction).await {
                    if desired.claimed {
                        failures = 0;
                        silent_since = None;
                        reported_outputs = outputs_hash;
                        reported_inputs = inputs_hash;
                        decks.reconcile(&desired.sources);
                        if desired_tx.send(*desired).is_err() {
                            return;
                        }
                        continue;
                    }
                }
                let _ = stop_tx.send(true);
                return;
            }
            Ok(StatusOutcome::Desired(desired)) => {
                let desired = *desired;
                if failures >= MAX_STATUS_FAILURES {
                    info!("{} answers again", api.base_url());
                }
                failures = 0;
                silent_since = None;
                reported_outputs = outputs_hash;
                reported_inputs = inputs_hash;
                interval = poll_interval(&desired);
                for command in &desired.commands {
                    // Built-ins first: a command this client can carry out itself should not need a
                    // script on the device to be useful.
                    if handle_builtin_command(
                        command,
                        &statuses,
                        &bluetooth_commands,
                        &api,
                        &device_id,
                    )
                    .await
                    {
                        continue;
                    }
                    hooks.command(&command.command, &command.args).await;
                }
                // Transport for the gear on an input goes to that input's own hook, so the script
                // that speaks to a BeoSound is configured with the input rather than with the box.
                for command in &desired.source_commands {
                    run_source_command(&desired, command, &bluetooth_commands, &decks).await;
                }
                decks.reconcile(&desired.sources);
                if desired_tx.send(desired).is_err() {
                    // Nobody left to act on it.
                    return;
                }
            }
            Err(err) => {
                failures += 1;
                let silent = silent_since.get_or_insert_with(Instant::now).elapsed();
                if failures <= MAX_STATUS_FAILURES {
                    warn!(
                        "status post failed ({}/{}): {:#}",
                        failures, MAX_STATUS_FAILURES, err
                    );
                }
                if failures == MAX_STATUS_FAILURES {
                    // Tearing down has a real cost: the Bluetooth sink disappears, and the phone
                    // playing through it drops back to its own speaker; a watched hook loses what
                    // its player does. A server being restarted should not empty the room.
                    warn!(
                        "{} is not answering; keeping everything running until it does",
                        api.base_url()
                    );
                }
                // With a pinned server there is nothing to rediscover, so nothing to gain either.
                if !pinned && failures >= MAX_STATUS_FAILURES && silent >= SERVER_GRACE {
                    let _ = stop_tx.send(true);
                    return;
                }
            }
        }
    }
}

fn poll_interval(desired: &DesiredConfig) -> Duration {
    let ms = desired
        .poll_interval_ms
        .unwrap_or(DEFAULT_POLL_MS)
        .clamp(MIN_POLL_MS, MAX_POLL_MS);
    Duration::from_millis(ms)
}

fn build_register_request(
    config: &config::Config,
    identity: &identity::DeviceIdentity,
    outputs: &[OutputDeviceInfo],
    inputs: &[OutputDeviceInfo],
    statuses: &status::Registry,
) -> ClientRegisterRequest {
    ClientRegisterRequest {
        device_id: config.device_id.clone(),
        agent: "sonn-client".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        hostname: identity.hostname.clone(),
        ip: identity.ip.clone(),
        mac: identity.mac.clone(),
        model: identity.model.clone(),
        os: identity.os.clone(),
        arch: identity.arch.clone(),
        outputs: outputs.to_vec(),
        inputs: inputs.to_vec(),
        capabilities: ClientCapabilities {
            codecs: player::supported_codecs(),
            max_players: MAX_PLAYERS,
            features: FEATURES.iter().map(|entry| entry.to_string()).collect(),
        },
        components: statuses.components(),
        // Filled in by the caller, which is the one that knows what it found. See `announce`.
        servers: Vec::new(),
        claimed_by: None,
        attached_to: config.attached_server.clone(),
    }
}

/// Commands this client carries out itself, rather than handing to a script.
///
/// Returns true when it was one of ours. Pairing is the case that matters: it is the one thing a user
/// would otherwise need a terminal for, and the server can offer it as a button instead.
async fn handle_builtin_command(
    command: &DeviceCommand,
    statuses: &status::Registry,
    bluetooth_commands: &bluetooth::CommandBus,
    api: &ServerApi,
    device_id: &str,
) -> bool {
    match command.command.as_str() {
        "pair_remote" => {
            let address = command.args.first().cloned();
            let statuses = statuses.clone();
            // Spawned: the pairing window is up to 90 seconds and the status loop has to keep
            // reporting while it is open -- that report is how the UI shows progress.
            tokio::spawn(async move {
                if let Err(err) = pairing::pair_remote(&statuses, address, None).await {
                    warn!("pairing failed to start: {:#}", err);
                }
            });
            true
        }
        // Hand over the log. Asked for rather than streamed: see `logbuf`.
        "send_logs" => {
            let lines = command
                .args
                .first()
                .and_then(|count| count.parse::<usize>().ok())
                .unwrap_or(DEFAULT_LOG_LINES);
            let lines = logbuf::lines(lines);
            let api = api.clone();
            let device_id = device_id.to_string();
            // Spawned so a slow or absent server cannot hold up the rest of this poll's commands.
            tokio::spawn(async move {
                let count = lines.len();
                match api.post_logs(&device_id, &lines).await {
                    Ok(()) => info!("sent {count} log lines"),
                    Err(err) => warn!("could not send the log: {err:#}"),
                }
            });
            true
        }
        // Forget one remote. Pairing another is a button away, and a device that has collected
        // three BEORCs from earlier attempts has no way to say so for itself.
        "forget_remote" => {
            let Some(address) = command.args.first().cloned() else {
                warn!("forget_remote needs the address of the remote to forget");
                return true;
            };
            tokio::spawn(async move {
                if let Err(err) = pairing::forget_remote(&address).await {
                    warn!("could not forget {address}: {err:#}");
                }
            });
            true
        }
        // Be findable for the window the zone configured. Nothing else opens it: a speaker that is
        // permanently discoverable is one every passer-by can see.
        "bluetooth_discoverable" => {
            if !bluetooth_commands.send(bluetooth::Command::Discoverable) {
                warn!("bluetooth is not set up for a zone on this device");
            }
            true
        }
        "bluetooth_forget" => {
            match command.args.first() {
                Some(address) => {
                    if !bluetooth_commands.send(bluetooth::Command::Forget(address.clone())) {
                        warn!("bluetooth is not set up for a zone on this device");
                    }
                }
                None => warn!("bluetooth_forget needs the address of the phone to forget"),
            }
            true
        }
        _ => false,
    }
}

/// Hand one transport command to the hook of the source it names.
///
/// Silence here is a command that reaches nothing, so a source without a hook says so once rather
/// than leaving someone pressing a button that is quietly discarded.
async fn run_source_command(
    desired: &DesiredConfig,
    command: &SourceCommand,
    bluetooth: &bluetooth::CommandBus,
    decks: &deck::Decks,
) {
    // Bluetooth first: its input has no hook and no capture device, because the thing to command is
    // the phone, and AVRCP is the wire for it.
    if desired
        .bluetooth
        .as_ref()
        .and_then(|entry| entry.client_id.as_deref())
        .is_some_and(|client_id| client_id == command.client_id)
    {
        let Some(control) = bluetooth::PlayerControl::parse(&command.command) else {
            warn!("a phone has no {} key", command.command);
            return;
        };
        info!("bluetooth: {} on the phone", command.command);
        if !bluetooth.send(bluetooth::Command::Control(control)) {
            warn!(
                "bluetooth: {} went nowhere; the radio is not running",
                command.command
            );
        }
        return;
    }
    let Some(source) = desired
        .sources
        .iter()
        .find(|source| source.client_id == command.client_id)
    else {
        warn!(
            "command {} is for input {}, which this device does not have",
            command.command, command.client_id
        );
        return;
    };
    let Some(hook) = source
        .control_hook
        .as_deref()
        .map(str::trim)
        .filter(|hook| !hook.is_empty())
    else {
        warn!(
            "input {} has no control hook, so {} goes nowhere",
            command.client_id, command.command
        );
        return;
    };
    info!(
        "input {}: {} {}",
        command.client_id,
        command.command,
        command.args.join(" ")
    );
    if !decks.send(&command.client_id, &command.command, &command.args) {
        hooks::run_control_hook(hook, &command.command, &command.args).await;
    }
}

fn hash_outputs(outputs: &[OutputDeviceInfo]) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    outputs.hash(&mut hasher);
    hasher.finish()
}

/// systemd stopping us is the normal way this process ends. Fire the disconnect hook first, so a
/// device that switched an amplifier on when it joined switches it off again when it leaves.
fn spawn_shutdown_handler(hooks: Arc<hooks::HookRunner>) {
    tokio::spawn(async move {
        let mut term =
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(signal) => signal,
                Err(err) => {
                    warn!("cannot listen for SIGTERM: {}", err);
                    return;
                }
            };
        tokio::select! {
            _ = term.recv() => info!("SIGTERM received"),
            result = tokio::signal::ctrl_c() => {
                if let Err(err) = result {
                    warn!("cannot listen for SIGINT: {}", err);
                    return;
                }
                info!("SIGINT received");
            }
        }
        // The server fields are empty here: which server we were attached to is not knowable from a
        // signal handler, and the hook's job at this point is to shut hardware down.
        hooks.connection_event("disconnected", "", "").await;
        // Hand the GATT application back before going. bluez hands out handles by looking for free
        // space, so an application it still believes in pushes the next one higher up -- and a
        // Beoremote One caches handles, so it would keep writing to where the service used to be.
        beoremote::unregister_leftovers().await;
        std::process::exit(0);
    });
}

/// `sonn-client bluetooth [name] [seconds]`, for trying the radio without a server.
///
/// The same module the server drives, with a name and a window given by hand: the device becomes
/// findable, a phone can pair, and what it plays and which phones are known is printed as it
/// happens. It is the only way to see whether the radio side of a zone works without configuring one.
async fn run_bluetooth(name: Option<String>, window: Option<String>) -> Result<()> {
    let statuses = status::Registry::new();
    let seconds = window
        .as_deref()
        .and_then(|seconds| seconds.parse::<u64>().ok())
        .unwrap_or(180);
    let config = bluetooth::BluetoothConfig {
        zone_id: 0,
        name: name.unwrap_or_else(|| "Sonn".to_string()),
        discoverable: std::time::Duration::from_secs(seconds),
        pin: None,
        control: true,
        // No server in this mode: the radio is exercised, the audio has nowhere to go.
        server_url: None,
        client_id: String::new(),
        sample_rate: 48_000,
    };
    println!(
        "Findable as \"{}\" for {}s. Pair from a phone; ctrl-c to stop.",
        config.name, seconds
    );

    let (commands, receiver) = tokio::sync::mpsc::channel(4);
    // Nothing is playing in this mode, so volume requests have nowhere to go; the channel exists
    // because the module takes one, and reading the phone's slider is still worth seeing in the log.
    let (volume_tx, mut volume_rx) = tokio::sync::mpsc::channel(4);
    tokio::spawn(async move { while volume_rx.recv().await.is_some() {} });
    // Nowhere to show a picture here; say that it came.
    let (covers, mut found) = tokio::sync::mpsc::channel::<bluetooth::Cover>(2);
    tokio::spawn(async move {
        while let Some(cover) = found.recv().await {
            println!("cover: {} bytes", cover.jpeg.len());
        }
    });
    let radio = tokio::spawn(bluetooth::run(
        config,
        statuses.clone(),
        receiver,
        volume_tx,
        covers,
    ));
    // Open the window straight away: a command line that has to be told twice is a worse tool.
    let _ = commands.send(bluetooth::Command::Discoverable).await;

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(seconds);
    let mut last = String::new();
    while tokio::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        let Some(report) = statuses.bluetooth() else {
            continue;
        };
        // Only when it changed: a screen that repeats itself hides the moment something happened.
        let line = describe_bluetooth(&report);
        if line != last {
            println!("{line}");
            last = line;
        }
    }
    radio.abort();
    Ok(())
}

fn describe_bluetooth(report: &bluetooth::BluetoothStatus) -> String {
    let phones = if report.devices.is_empty() {
        "no phones paired".to_string()
    } else {
        report
            .devices
            .iter()
            .map(|phone| {
                let state = match (phone.connected, phone.streaming) {
                    (_, true) => "streaming",
                    (true, false) => "connected",
                    (false, false) => "paired",
                };
                format!("{} ({state})", phone.name)
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    let playing = match &report.now_playing {
        Some(track) => format!(
            " -- {} / {}",
            track.artist.as_deref().unwrap_or("?"),
            track.title.as_deref().unwrap_or("?")
        ),
        None => String::new(),
    };
    format!(
        "{}: {phones}{playing}",
        if report.discoverable {
            "findable"
        } else {
            "not findable"
        }
    )
}

/// `sonn-client pair-remote [address] [seconds]`, for pairing a Beoremote One by hand. The same flow the server
/// triggers with a `pair_remote` command, so the button in the UI and the command line cannot drift.
async fn run_pair_remote(address: Option<String>, window: Option<String>) -> Result<()> {
    let statuses = status::Registry::new();
    // Optional, because a window is a matter of how far away the remote is and how long it takes to
    // walk over to it -- not something a default can know.
    let window = window
        .as_deref()
        .and_then(|seconds| seconds.parse::<u64>().ok())
        .map(std::time::Duration::from_secs);
    println!(
        "Put the remote into pairing mode now (waiting {}s).",
        window.map(|window| window.as_secs()).unwrap_or(90)
    );
    pairing::pair_remote(&statuses, address, window).await?;
    match statuses.pairing() {
        Some(report) => {
            println!(
                "{}{}{}",
                report.state,
                report
                    .address
                    .map(|address| format!(" {}", address))
                    .unwrap_or_default(),
                report
                    .message
                    .map(|message| format!(" -- {}", message))
                    .unwrap_or_default()
            );
        }
        None => println!("nothing to report"),
    }
    Ok(())
}

fn print_usage() {
    eprintln!("Usage:");
    eprintln!("  sonn-client [--log-level <level>] [run]");
    eprintln!("  sonn-client install");
    eprintln!("  sonn-client devices");
    eprintln!("  sonn-client pair-remote [address] [seconds]");
    eprintln!("  sonn-client bluetooth [name] [seconds]");
    eprintln!("  sonn-client --help");
    eprintln!("  sonn-client --version");
    eprintln!();
    eprintln!("Log levels: error, warn, info, debug, trace. The service logs at info unless told");
    eprintln!("otherwise (--log-level, or RUST_LOG); the one-shot commands stay quiet.");
    eprintln!();
    eprintln!("Examples:");
    eprintln!("  sudo sonn-client install         # write the systemd unit and start the service");
    eprintln!(
        "  sonn-client devices              # list the sound cards the server will be offered"
    );
    eprintln!("  sonn-client --log-level info run # run in the foreground with logs");
    eprintln!("  sudo sonn-client pair-remote     # pair a Beoremote One without a terminal dance");
}

fn is_pinned(config: &config::Config) -> bool {
    config
        .server_url
        .as_deref()
        .map(str::trim)
        .is_some_and(|url| !url.is_empty())
}

/// Which server this device will attach to, in the words of the config that decided it.
fn describe_server_preference(config: &config::Config) -> String {
    let set = |value: &Option<String>| {
        value
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    if let Some(url) = set(&config.server_url) {
        return format!("pinned to {} (server_url); mDNS discovery is skipped", url);
    }
    if let Some(mac) = set(&config.preferred_server_mac) {
        return format!("looking for the audioserver with mac {} and no other", mac);
    }
    if let Some(name) = set(&config.preferred_server_name) {
        return format!("looking for the audioserver named {:?} and no other", name);
    }
    "no server pinned; attaching to whichever audioserver mDNS finds first".to_string()
}

/// What to log when nobody said.
///
/// The service is the whole point of this program and it runs unattended, so it logs at `info` by
/// default: a device that fails to find its server has to say so in `journalctl`, and silence is the
/// one thing that cannot be diagnosed remotely. The one-shot commands print their own output and stay
/// quiet. `--log-level` wins over everything; `RUST_LOG` is honoured in between so the usual Rust
/// habit works on a device with no way to edit the unit file.
fn default_log_filter(command: Option<&str>, requested: Option<String>) -> String {
    if let Some(level) = requested {
        return level;
    }
    if let Ok(env) = std::env::var("RUST_LOG") {
        if !env.trim().is_empty() {
            return env;
        }
    }
    match command {
        // Crate-scoped: at plain `info` the HTTP and mDNS crates fill the journal with traffic
        // nobody asked about.
        Some("run") | Some("install") | None => "sonn_client=info".to_string(),
        _ => "off".to_string(),
    }
}

fn parse_args() -> Result<(Option<String>, Vec<String>, Option<String>)> {
    let mut args = std::env::args().skip(1);
    let mut command = None;
    let mut arguments: Vec<String> = Vec::new();
    let mut log_level = None;

    while let Some(arg) = args.next() {
        if arg == "--log-level" {
            let level = args
                .next()
                .ok_or_else(|| anyhow::anyhow!("--log-level requires a value"))?;
            log_level = Some(level);
            continue;
        }
        if let Some(level) = arg.strip_prefix("--log-level=") {
            log_level = Some(level.to_string());
            continue;
        }
        if command.is_none() {
            command = Some(arg);
        } else {
            arguments.push(arg);
        }
    }

    Ok((command, arguments, log_level))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_configured_server_is_stated_in_plain_words() {
        let mut config = config::Config {
            device_id: "test".to_string(),
            preferred_server_name: None,
            preferred_server_mac: None,
            server_url: None,
            on_connect: None,
            on_command: None,
            volume_hook: None,
            attached_server: None,
            unrecognised: Default::default(),
        };
        assert!(describe_server_preference(&config).contains("no server pinned"));

        // Whitespace-only counts as unset, the same way the resolver treats it -- otherwise the log
        // would claim a pin that nothing honours.
        config.preferred_server_name = Some("   ".to_string());
        assert!(describe_server_preference(&config).contains("no server pinned"));

        config.preferred_server_name = Some("Test Audioserver".to_string());
        assert!(describe_server_preference(&config).contains("Test Audioserver"));

        config.server_url = Some("http://192.168.1.209:7090".to_string());
        let stated = describe_server_preference(&config);
        assert!(stated.contains("192.168.1.209"), "the url wins: {stated}");
        assert!(is_pinned(&config));
    }

    fn server(base_url: &str) -> ServerApi {
        ServerApi::new(
            base_url,
            "/api/sonnclients/register",
            "/api/sonnclients/{device_id}/status",
        )
        .unwrap()
    }

    fn answer(json: &str) -> DesiredConfig {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn a_server_picked_by_hand_comes_before_the_one_that_still_has_the_device() {
        use std::cmp::Ordering;
        let (old, new) = (
            server("http://192.0.2.1:7090"),
            server("http://192.0.2.2:7090"),
        );
        let ours = Some("http://192.0.2.1:7090");
        let known = answer(r#"{"claimed":true,"claimed_at":"2026-01-01T00:00:00Z"}"#);
        let later = answer(r#"{"claimed":true,"claimed_at":"2026-01-02T00:00:00Z"}"#);
        let by_hand = answer(r#"{"claimed":true,"claimed_by_hand":true}"#);

        assert_eq!(
            rank((&old, &known), (&new, &by_hand), ours),
            Ordering::Greater
        );
        assert_eq!(rank((&old, &known), (&new, &later), ours), Ordering::Less);
        assert_eq!(
            rank((&old, &known), (&new, &later), None),
            Ordering::Greater
        );
    }

    #[tokio::test]
    async fn a_claim_on_another_server_is_heard_while_this_one_still_answers() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let serving = tokio::spawn(async move {
            // Not ours, then an old entry that claims by itself, then a person.
            for body in [
                r#"{"claimed":false}"#,
                r#"{"claimed":true}"#,
                r#"{"claimed":true,"claimed_by_hand":true}"#,
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut asked = [0u8; 4096];
                let _ = socket.read(&mut asked).await.unwrap();
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        let taken = Arc::default();
        wait_until_taken(
            vec![server(&url)],
            ClientRegisterRequest::default(),
            Arc::clone(&taken),
            Duration::from_millis(1),
        )
        .await;
        assert_eq!(taken.lock().unwrap().as_deref(), Some(url.as_str()));
        serving.await.unwrap();
    }

    #[test]
    fn the_service_logs_and_the_one_shot_commands_do_not() {
        // A device nobody is watching has to leave a trail; `devices` and `bluetooth` print their
        // answer and would only be cluttered by one.
        assert_eq!(default_log_filter(Some("run"), None), "sonn_client=info");
        assert_eq!(default_log_filter(None, None), "sonn_client=info");
        assert_eq!(default_log_filter(Some("devices"), None), "off");

        assert_eq!(
            default_log_filter(Some("run"), Some("debug".to_string())),
            "debug",
            "an explicit --log-level wins"
        );
        assert_eq!(
            default_log_filter(Some("devices"), Some("trace".to_string())),
            "trace"
        );
    }
}
