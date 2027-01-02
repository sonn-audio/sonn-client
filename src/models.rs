//! The management contract with Sonn Core.
//!
//! Audio never travels through these types -- that is the Sendspin protocol's job and it stays
//! untouched, so this client is an ordinary spec client to any Sendspin server. What lives here is
//! everything the *spec has no message for*: which sound card to open, which server to dial, what
//! the room is called. The device reports what it has, the server decides what to do with it, and
//! the reply to every request is the full desired state so a config change lands on the next poll.
//!
//! See `docs/PROTOCOL.md` for the endpoint shapes and the server-side view of these payloads.

use serde::{Deserialize, Serialize};

/// One audio output this device can play through, as offered to the server for selection.
///
/// `id` is what comes back in `DesiredPlayer::output`, so it has to be something we can resolve
/// again later: the cpal device id, which on Linux reads as `alsa:hw:CARD=DAC,DEV=0` -- cpal's host
/// prefix in front of the ALSA name. `name` is only ever shown to a human.
// `Hash` so the status loop can tell whether the card list changed without diffing it by hand.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OutputDeviceInfo {
    pub id: String,
    pub name: String,
    /// Maximum supported playback/capture channels. Direct Linux ALSA outputs use the underlying
    /// hardware PCM's reported capacity, not a plug layer's potentially expanded range.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channels: Option<u16>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sample_rates: Vec<u32>,
    /// True for the host's default output. The server picks this when the user has not chosen yet.
    #[serde(default)]
    pub is_default: bool,
}

/// What this build can do, so the server can offer the right things in its UI without probing.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(test, derive(Default))]
pub struct ClientCapabilities {
    /// Codecs we will accept for the player role, best first.
    pub codecs: Vec<String>,
    /// How many independently configured players this device can run at once.
    pub max_players: u8,
    /// Named extras this build ships: `source`, `beoremote`, `bluetooth`, `channel-routing`.
    pub features: Vec<String>,
}

/// A component this device manages on the server's behalf — software that is not part of the client
/// binary but has to be present for a feature to work.
///
/// Only one so far: the client itself, which updates through the same mechanism it would install
/// anything else with.
#[derive(Debug, Clone, Serialize)]
pub struct ComponentStatus {
    pub name: String,
    /// Version string recorded at install time, or null when nothing is installed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// `absent` | `installed` | `running` | `failed`
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(test, derive(Default))]
pub struct ClientRegisterRequest {
    /// Stable identity of the *device*, generated once and kept in config.toml. Also the default
    /// Sendspin `client_id` when the server does not assign one.
    pub device_id: String,
    pub agent: String,
    pub version: String,
    pub hostname: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ip: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mac: Option<String>,
    /// Hardware model, e.g. `Raspberry Pi 4 Model B Rev 1.4`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// OS description, e.g. `Debian GNU/Linux 12 (bookworm) aarch64`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
    /// CPU architecture, as the build reports it: `aarch64`, `arm`, `x86_64`.
    ///
    /// Its own field rather than something the server parses out of `os`: it decides which build of
    /// a managed component this device is handed, and guessing that wrong installs a daemon that
    /// cannot run.
    pub arch: String,
    pub outputs: Vec<OutputDeviceInfo>,
    /// Capture devices, for the source role. Same shape as outputs: a sound card is a sound card.
    pub inputs: Vec<OutputDeviceInfo>,
    pub capabilities: ClientCapabilities,
    /// What is installed of the managed components, so the server knows whether to offer the
    /// features that depend on them.
    pub components: Vec<ComponentStatus>,
    /// Every audioserver this device found, so each knows whether it is the only candidate.
    ///
    /// Alone, a server takes the device on and nothing has changed for the ordinary house. One of
    /// several, it offers the device on its screen and waits: which core a speaker belongs to is a
    /// person's answer, not a race between mDNS replies.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub servers: Vec<DiscoveredServerInfo>,
    /// Set when announcing to a server that did *not* get this device, so it can let go.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claimed_by: Option<String>,
    /// The server this device believes runs it, sent to every server it announces to.
    ///
    /// Not the same thing as `claimed_by`, which says "I have been given away, let go". This says
    /// "somebody already has me" -- so a server that has never seen this device does not adopt it
    /// merely because it happens to be the only one answering. That is what took a speaker away
    /// from its own server while that server was restarting: for a minute it really was the only
    /// one on the network, and there is no way to tell that minute from a house with one core.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attached_to: Option<String>,
}

/// One audioserver this device can see, as it advertised itself.
#[derive(Debug, Clone, Serialize)]
pub struct DiscoveredServerInfo {
    pub name: String,
    pub url: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ClientStatusRequest {
    /// Device-level roll-up: `playing` when any player is streaming, else `connected`/`idle`/`error`.
    pub state: String,
    pub version: String,
    pub uptime_s: u64,
    pub players: Vec<PlayerStatusReport>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<SourceStatusReport>,
    /// Re-sent only when the set of sound cards changed -- a USB DAC plugged in after boot has to
    /// show up in the picker without waiting for a restart.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outputs: Option<Vec<OutputDeviceInfo>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inputs: Option<Vec<OutputDeviceInfo>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub components: Vec<ComponentStatus>,
    /// Present only while a remote-pairing window is open or has just finished.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pairing: Option<PairingStatusReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub beoremote: Option<BeoremoteStatusReport>,
    /// What the radio is doing: visible or not, which phones are paired, what is playing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bluetooth: Option<crate::bluetooth::BluetoothStatus>,
}

/// How the Beoremote One bridge is doing, so the server can say "remote connected" instead of the
/// user guessing from a silent menu.
#[derive(Debug, Clone, Serialize)]
pub struct BeoremoteStatusReport {
    /// `disabled` | `waiting` | `connected` | `error` -- `waiting` means the remote's service is not
    /// registered with bluez yet, which is the usual reason a remote shows three dots.
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zone_id: Option<u32>,
    /// Menu revision currently published to the remote.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub menu_revision: Option<String>,
    /// Whether B&O's key socket has a peer -- when false, keys go to the kernel as evdev instead.
    pub hid_connected: bool,
    /// The remotes paired to this device, in the room or not.
    ///
    /// Pairing one is easy to repeat and hard to undo from a remote that has no screen for it, so
    /// the list is worth showing: three BEORCs on a device usually means two of them are ghosts of
    /// an earlier attempt, and only this end can say so.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub devices: Vec<PairedRemote>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// One remote this device has paired.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PairedRemote {
    pub address: String,
    pub name: String,
    pub connected: bool,
    /// `one` | `essence`. Which model this is, decided here rather than left to whoever renders it:
    /// the two are not variants of one remote. A Beoremote One has a display we fill with menus and
    /// eight keys a room can assign; an Essence has five fixed buttons and a wheel, so every one of
    /// those settings is meaningless to it. Recognising them by name is the client's job already --
    /// see `pairing::is_remote_name` -- so it says which it found instead of publishing the name and
    /// making a screen guess.
    pub kind: String,
}

/// What the player behind an input says it does. See [`crate::deck`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PlayingReport {
    /// `playing` | `paused` | `stopped`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disc: Option<u32>,
    /// Absent while a changer is moving to another disc.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track: Option<u32>,
    /// Seconds into the track, at the moment of the report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SourceStatusReport {
    pub client_id: String,
    /// `idle` | `connecting` | `connected` | `streaming` | `error`
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codec: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sample_rate: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bit_depth: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channels: Option<u16>,
    /// Normalized input level, so the server (and the user) can see the turntable is playing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub level: Option<f32>,
    /// `present` | `absent`
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signal: Option<String>,
    /// What the player on this input says it plays, when its hook can tell.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub playing: Option<PlayingReport>,
    /// The `client_id` this source has on the Sendspin wire: its public key. `client_id` above
    /// is the name the server configured it under.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sendspin_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clock_rtt_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PairingStatusReport {
    /// `scanning` | `pairing` | `paired` | `failed` | `timeout`
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlayerStatusReport {
    pub client_id: String,
    /// `idle` | `connecting` | `connected` | `streaming` | `error`
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codec: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sample_rate: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bit_depth: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channels: Option<u16>,
    pub volume: u8,
    pub muted: bool,
    pub static_delay_ms: u16,
    /// The `client_id` this player has on the Sendspin wire: its public key. `client_id` above
    /// is the name the server configured it under.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sendspin_id: Option<String>,
    /// Round-trip time of the last clock sync exchange, in ms. The one number that says whether
    /// this device can hold sync at all.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clock_rtt_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clock_quality: Option<String>,
    /// What the sound card was given of the current stream, against what the server sent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivered: Option<DeliveredReport>,
    /// How much slower the sound card runs than the server's clock, in parts per billion. Negative
    /// for one that runs fast.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub card_drift_ppb: Option<i64>,
    /// How many readings of five seconds that was taken over. More say it more exactly.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub card_drift_readings: Option<u32>,
    /// How much later than its timestamp the audio sounds, in microseconds. Negative when early.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sync_error_us: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// Counted in samples since the stream began or was cleared. See `sendspin::audio::Delivered`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct DeliveredReport {
    pub samples: u64,
    /// Not the value they arrived with: software volume, or a card with fewer bits.
    pub altered: u64,
    /// Left out, or played twice, to keep time with the other rooms.
    pub dropped: u64,
    pub repeated: u64,
    /// Silence where the stream had run dry.
    pub missing: u64,
    /// Times playback moved to another place in the stream at once.
    pub jumps: u64,
}

/// The server's desired state for this device. Returned by both register and status, so every poll
/// is also a config fetch.
/// A server too old to answer the question only ever spoke to devices it had taken on, so silence
/// means yes. See [`DesiredConfig::claimed`].
fn claimed_by_default() -> bool {
    true
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct DesiredConfig {
    /// Whether the server that answered is running this device.
    ///
    /// Absent from servers too old to know the question, which is read as yes: they only ever
    /// answered devices they had taken on. False means it is waiting to be picked, and everything
    /// else in this answer is empty.
    #[serde(default = "claimed_by_default")]
    pub claimed: bool,
    /// When that server last heard from the device it claims. Only used to settle the rare case of
    /// two servers both believing they have it.
    #[serde(default)]
    pub claimed_at: Option<String>,
    /// Set when a person claimed this device on that server just now.
    ///
    /// The one thing that moves a device away from the server it belongs to. Anything else claiming
    /// is either its own server (fine) or a server that should not have it -- an older build, or one
    /// that adopted it while its real server was restarting.
    #[serde(default)]
    pub claimed_by_hand: bool,
    /// Friendly device name. Only used for logs and as a fallback player name.
    #[serde(default)]
    pub device_name: Option<String>,
    /// Sendspin endpoint to dial, e.g. `ws://192.168.1.209:7090/sendspin`. Absent means "not yet
    /// configured": we stay registered and keep polling, playing nothing.
    #[serde(default)]
    pub sendspin_url: Option<String>,
    #[serde(default)]
    pub poll_interval_ms: Option<u64>,
    #[serde(default)]
    pub players: Vec<DesiredPlayer>,
    /// Inputs this device should offer as Sendspin sources.
    #[serde(default)]
    pub sources: Vec<DesiredSource>,
    /// Beoremote One support, for a device with a remote paired to it.
    #[serde(default)]
    pub beoremote: Option<DesiredBeoremote>,
    #[serde(default)]
    pub bluetooth: Option<DesiredBluetooth>,
    /// Managed software the server wants installed here.
    #[serde(default)]
    pub components: Vec<DesiredComponent>,
    /// One-shot commands queued for this device since the last poll, oldest first. Vocabulary is
    /// the server's; we hand each one to the command hook untouched.
    #[serde(default)]
    pub commands: Vec<DeviceCommand>,
    /// Transport for the gear on an input: start it, skip a track, pick a disc.
    ///
    /// Its own list rather than a device command, because it is addressed at one of this device's
    /// sources and runs that source's own hook. The Sendspin source role carries no command at all,
    /// so this is the channel that has one.
    #[serde(default)]
    pub source_commands: Vec<SourceCommand>,
}

/// One transport command for the hardware behind a source.
#[derive(Debug, Clone, Deserialize)]
pub struct SourceCommand {
    /// Which of this device's sources it is for.
    pub client_id: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
}

/// One Sendspin source: a capture device offered to the server as a selectable input.
///
/// The zone side of this is the server's business. All this device does is capture, measure and
/// send -- and say when it hears something, because an analogue input is started by a human at the
/// turntable, not by the server.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct DesiredSource {
    /// Sendspin `client_id`. This is what the server's line-in input configuration points at.
    pub client_id: String,
    #[serde(default)]
    pub name: Option<String>,
    /// `OutputDeviceInfo::id` of the capture device. Absent means the host default.
    #[serde(default)]
    pub input: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
    /// Capture format. PCM only for now -- the server transcodes, so there is nothing to gain from
    /// encoding on a Pi.
    #[serde(default)]
    pub codec: Option<String>,
    #[serde(default)]
    pub sample_rate: Option<u32>,
    #[serde(default)]
    pub bit_depth: Option<u8>,
    #[serde(default)]
    pub channels: Option<u16>,
    /// How much audio goes in one chunk. Smaller is more responsive and more overhead.
    #[serde(default)]
    pub frame_ms: Option<u64>,
    /// Level below which the input counts as silent, in dBFS. The server may also push this live
    /// over Sendspin as VAD settings; whichever arrived last wins.
    #[serde(default)]
    pub threshold_db: Option<f32>,
    /// How long a level change must persist before it is reported.
    #[serde(default)]
    pub hold_ms: Option<u64>,
    /// Transport controls to advertise for the device wired to this input. Each one that arrives is
    /// handed to `control_hook`.
    #[serde(default)]
    pub controls: Option<Vec<String>>,
    /// Script run for transport controls and activation, as `<script> <control>` --
    /// `activate`, `deactivate`, `play`, `pause`, `next`, `previous`. This is how a BeoSound 9000 on
    /// MasterLink gets switched on when the server selects its line-in.
    #[serde(default)]
    pub control_hook: Option<String>,
    /// Stream without waiting to be asked. For an input that is always live and a server that
    /// selects a source only once it reports audio.
    #[serde(default)]
    pub always_on: Option<bool>,
}

/// Bluetooth audio into a zone: a phone pairs with this device and plays to the room.
///
/// The audio does not travel any further than this binary before it becomes an ordinary source: A2DP
/// is terminated here and streamed to the server the same way a line input is, so the server needs
/// no receiver and no codec. What comes down is a switch, the name a phone should see, how long to
/// stay visible when someone asks, and whether the phone may drive the room (AVRCP).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct DesiredBluetooth {
    #[serde(default)]
    pub enabled: Option<bool>,
    /// Zone this audio belongs to. Required to do anything.
    #[serde(default)]
    pub zone_id: Option<u32>,
    /// What a phone sees in its list. The room's name, not the box's.
    #[serde(default)]
    pub name: Option<String>,
    /// How long to stay visible after someone opens the pairing window.
    #[serde(default)]
    pub discoverable_seconds: Option<u32>,
    /// A fixed passkey for phones that ask for one; most pair with a confirmation instead.
    #[serde(default)]
    pub pin: Option<String>,
    /// Whether the phone's transport keys and its metadata are welcome.
    #[serde(default)]
    pub control: Option<bool>,
    /// What to decode to, in Hz. The room's output rate, so the server never has to resample a
    /// stream that has no clock of its own.
    #[serde(default)]
    pub sample_rate: Option<u32>,
    /// Sendspin `client_id` the decoded audio is sent under.
    ///
    /// The server names it because the server is the end that has to recognise it: a phone's audio
    /// arrives here as an ordinary source, and something at the far end has to know which room it
    /// belongs to.
    #[serde(default)]
    pub client_id: Option<String>,
}

impl DesiredConfig {
    /// What this device's Bluetooth adapter should be called.
    ///
    /// One radio, one name, and it is the room's: a phone looking for a speaker, a Beoremote One
    /// listing its products, AirPlay and DLNA all show the same thing to the same person. The
    /// Bluetooth zone names it when there is one, because that is the name a stranger reads; the
    /// remote's zone otherwise.
    pub fn adapter_name(&self) -> Option<String> {
        self.bluetooth
            .as_ref()
            .filter(|entry| entry.enabled == Some(true))
            .and_then(|entry| entry.name.clone())
            .or_else(|| {
                self.beoremote
                    .as_ref()
                    .filter(|entry| entry.is_enabled())
                    .and_then(|entry| entry.zone_name.clone())
            })
            .map(|name| name.trim().to_string())
            .filter(|name| !name.is_empty())
    }
}

/// Beoremote One support for this device.
///
/// The client serves the remote's own GATT service on stock BlueZ and reads its keys from the
/// kernel's input devices; the menus are filled from the server and what the user picks goes back
/// up. The menu itself is entirely the server's: a new playlist appears on the remote with nothing
/// deployed here.
#[derive(Debug, Clone, Default, Deserialize)]
/// Which remote models a room listens to. Absent fields mean "yes", so a server that names only the
/// one it wants switched off says exactly that.
pub struct DesiredRemoteModels {
    #[serde(default)]
    pub one: Option<bool>,
    #[serde(default)]
    pub essence: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct DesiredBeoremote {
    #[serde(default)]
    pub enabled: Option<bool>,
    /// Zone whose menu this remote shows and whose keys it drives. Required to do anything.
    #[serde(default)]
    pub zone_id: Option<u32>,
    /// That zone's name, which is what the adapter is called -- see `adapter_name`.
    #[serde(default)]
    pub zone_name: Option<String>,
    /// Base URL for the beoremote API. Absent means the server we are registered with.
    #[serde(default)]
    pub api_base_url: Option<String>,
    /// How often to re-read the menu. The server also has a revision, so a poll that finds nothing
    /// changed costs one request and disturbs the remote not at all.
    #[serde(default)]
    pub menu_poll_ms: Option<u64>,
    /// Which remote models this room listens to. Absent means all of them, which is what a room
    /// configured before this existed has been doing.
    #[serde(default)]
    pub models: Option<DesiredRemoteModels>,
    /// Sendspin `client_id` of the player whose volume the remote's volume keys move. Absent means
    /// the first player on this device.
    #[serde(default)]
    pub volume_player: Option<String>,
    /// Volume points per key press, on the 0-100 scale.
    #[serde(default)]
    pub volume_step: Option<u8>,
}

/// Software the server wants present on this device.
///
/// One so far: `sonn-client` itself. The shape is deliberately general -- a name, a version, a url
/// and a hash -- because that is all installing anything needs, but a name this build does not know
/// is refused rather than fetched.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct DesiredComponent {
    /// Known name: `sonn-client`, for a device updating itself. Anything else is refused rather
    /// than guessed at.
    pub name: String,
    /// Version the server wants installed. A mismatch with what is here triggers a fetch.
    #[serde(default)]
    pub version: Option<String>,
    /// Where to fetch the tarball.
    #[serde(default)]
    pub url: Option<String>,
    /// Hex sha256 of the tarball. Required: this replaces software the device runs.
    #[serde(default)]
    pub sha256: Option<String>,
    /// False removes the component's service instead of installing it.
    #[serde(default)]
    pub enabled: Option<bool>,
}

/// One Sendspin player instance: a sound card, a name, and the timing/volume state to start with.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct DesiredPlayer {
    /// Sendspin `client_id`. This is what the zone's output configuration points at, so it must be
    /// stable for as long as the user expects that room to keep working.
    pub client_id: String,
    #[serde(default)]
    pub name: Option<String>,
    /// `OutputDeviceInfo::id` to open. Absent/empty means the host default.
    #[serde(default)]
    pub output: Option<String>,
    /// Maximum channel count the selected physical output reported to the server.
    #[serde(default)]
    pub output_channels: Option<u16>,
    /// Physical output layout. Absent means stereo for existing configurations.
    #[serde(default)]
    pub output_type: Option<OutputType>,
    /// Physical output channels receiving the player's stereo samples, or their mono downmix.
    #[serde(default)]
    pub output_channel_routing: Option<OutputChannelRouting>,
    /// False parks the player without unregistering it -- the room stays configured, just silent.
    #[serde(default)]
    pub enabled: Option<bool>,
    /// Codecs to advertise, best first. Absent means everything this build can decode.
    #[serde(default)]
    pub codecs: Option<Vec<String>>,
    #[serde(default)]
    pub sample_rate: Option<u32>,
    #[serde(default)]
    pub bit_depth: Option<u8>,
    #[serde(default)]
    pub channels: Option<u16>,
    /// Delay this device's chain adds *after* the audio port (an amp, an active speaker). We
    /// subtract it from server timestamps and so play that much earlier.
    #[serde(default)]
    pub static_delay_ms: Option<u16>,
    /// Starting volume/mute. Live changes arrive over Sendspin as player commands, not here.
    #[serde(default)]
    pub volume: Option<u8>,
    #[serde(default)]
    pub muted: Option<bool>,
    #[serde(default)]
    pub buffer_ms: Option<u32>,
    #[serde(default)]
    pub required_lead_time_ms: Option<u32>,
    /// Hardware volume: run this command with the effective level (0-100) instead of applying gain
    /// in software. Same contract as the reference client's `--hook-set-volume`, so an existing
    /// script keeps working. Server-pushed because which speaker needs it is a server-side fact.
    #[serde(default)]
    pub volume_hook: Option<String>,
    /// Where volume is applied: `auto` (the default), `software`, `alsa` or `hook`.
    ///
    /// `auto` means the card's own mixer when it has one, and software gain when it does not -- a
    /// speaker with real volume should use it, and attenuating in software costs bits the card would
    /// not have cost. Naming one outright is for the card that has a mixer nobody wants driven.
    #[serde(default)]
    pub volume_control: Option<String>,
    /// ALSA mixer element to drive. Absent means the client picks one (Digital, Master, PCM, then
    /// whatever the card offers).
    #[serde(default)]
    pub mixer_element: Option<String>,
    /// Whether to spread percentages perceptually across the mixer's range (`amixer -M`).
    ///
    /// Absent means the client works it out by reading the mixer, which is right for both kinds of
    /// hardware; this is for the card that cannot be read, or read wrongly.
    #[serde(default)]
    pub mixer_mapped: Option<bool>,
}

/// Physical output layout selected in the server's admin UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutputType {
    Mono,
    Stereo,
}

/// One-based physical output channel assignments.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct OutputChannelRouting {
    #[serde(default)]
    pub mono_channel: Option<u16>,
    #[serde(default)]
    pub left: Vec<u16>,
    #[serde(default)]
    pub right: Vec<u16>,
}

/// Where a player's volume is applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumeControl {
    Auto,
    Software,
    Alsa,
    Hook,
}

impl DesiredPlayer {
    /// A player with nothing configured, for tests that care about one field at a time.
    #[cfg(test)]
    pub fn named(client_id: &str) -> Self {
        Self {
            client_id: client_id.to_string(),
            name: None,
            output: None,
            output_channels: None,
            output_type: None,
            output_channel_routing: None,
            enabled: None,
            codecs: None,
            sample_rate: None,
            bit_depth: None,
            channels: None,
            static_delay_ms: None,
            volume: None,
            muted: None,
            buffer_ms: None,
            required_lead_time_ms: None,
            volume_hook: None,
            volume_control: None,
            mixer_element: None,
            mixer_mapped: None,
        }
    }

    pub fn volume_control(&self) -> VolumeControl {
        match self
            .volume_control
            .as_deref()
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("software") => VolumeControl::Software,
            Some("alsa") | Some("mixer") => VolumeControl::Alsa,
            Some("hook") => VolumeControl::Hook,
            // Anything else, including a value from a newer server, means "decide for me" rather
            // than a failure: the worst outcome of guessing here is volume in software.
            _ => VolumeControl::Auto,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct DeviceCommand {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
}

impl DesiredSource {
    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }

    /// Everything a source can only change by reconnecting. Signal thresholds are absent: those are
    /// applied to a running capture, exactly as the server's live VAD settings are.
    pub fn restart_key(&self, sendspin_url: &str) -> String {
        format!(
            "{}|{}|{}|{}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}",
            sendspin_url,
            self.client_id,
            self.name.as_deref().unwrap_or_default(),
            self.input.as_deref().unwrap_or_default(),
            self.codec,
            self.sample_rate,
            self.bit_depth,
            self.channels,
            self.frame_ms,
            self.controls,
            self.always_on,
        )
    }
}

impl DesiredBeoremote {
    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(false) && self.zone_id.is_some()
    }
}

impl DesiredComponent {
    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }
}

impl DesiredPlayer {
    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }

    /// Everything that can only change by rebuilding the player.
    ///
    /// Volume, mute and static delay are absent on purpose: those apply to a running player. Where
    /// the volume *goes*, though, is decided when the player is built -- the mixer is opened there,
    /// on the scale chosen there -- so changing that has to cost a restart. A moment of silence when
    /// someone changes how a speaker's volume works is the honest price; a setting that only takes
    /// effect after the next reboot is not.
    pub fn restart_key(&self, sendspin_url: &str) -> String {
        format!(
            "{}|{}|{}|{}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}",
            sendspin_url,
            self.client_id,
            self.name.as_deref().unwrap_or_default(),
            self.output.as_deref().unwrap_or_default(),
            self.codecs,
            self.sample_rate,
            self.bit_depth,
            self.channels,
            self.output_channels,
            self.output_type,
            self.output_channel_routing,
            self.buffer_ms,
            self.required_lead_time_ms,
            self.volume_control,
            self.volume_hook,
            self.mixer_element,
            self.mixer_mapped,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deserializes_mono_output_routing_from_server_wire_fields() {
        let player: DesiredPlayer = serde_json::from_str(
            r#"{"client_id":"mono-room","output_type":"mono","output_channel_routing":{"mono_channel":4}}"#,
        )
        .expect("valid server player config");

        assert_eq!(player.output_type, Some(OutputType::Mono));
        assert_eq!(
            player
                .output_channel_routing
                .and_then(|routing| routing.mono_channel),
            Some(4)
        );
    }

    #[test]
    fn changing_where_the_volume_goes_rebuilds_the_player() {
        let url = "ws://server/sendspin";
        let plain = DesiredPlayer::named("speaker");
        let key = plain.restart_key(url);

        // The mixer is opened when the player is built, on the scale chosen there. A change that
        // only takes effect after the next reboot is a setting nobody can trust.
        for changed in [
            DesiredPlayer {
                volume_control: Some("alsa".to_string()),
                ..DesiredPlayer::named("speaker")
            },
            DesiredPlayer {
                mixer_mapped: Some(false),
                ..DesiredPlayer::named("speaker")
            },
            DesiredPlayer {
                mixer_element: Some("Digital".to_string()),
                ..DesiredPlayer::named("speaker")
            },
            DesiredPlayer {
                volume_hook: Some("/usr/local/bin/beolab-volume".to_string()),
                ..DesiredPlayer::named("speaker")
            },
        ] {
            assert_ne!(changed.restart_key(url), key);
        }

        // The level itself still applies to a running player: nobody should hear a gap because the
        // server nudged the volume.
        let seeded = DesiredPlayer {
            volume: Some(40),
            muted: Some(true),
            static_delay_ms: Some(120),
            ..DesiredPlayer::named("speaker")
        };
        assert_eq!(seeded.restart_key(url), key);
    }

    #[test]
    fn changing_physical_channel_routing_rebuilds_the_player() {
        let url = "ws://server/sendspin";
        let base = DesiredPlayer::named("speaker");
        let key = base.restart_key(url);
        for changed in [
            DesiredPlayer {
                output_channels: Some(8),
                ..base.clone()
            },
            DesiredPlayer {
                output_channel_routing: Some(OutputChannelRouting {
                    mono_channel: None,
                    left: vec![1, 3],
                    right: vec![2, 4],
                }),
                ..base.clone()
            },
            DesiredPlayer {
                output_type: Some(OutputType::Mono),
                output_channel_routing: Some(OutputChannelRouting {
                    mono_channel: Some(5),
                    ..OutputChannelRouting::default()
                }),
                ..base.clone()
            },
        ] {
            assert_ne!(changed.restart_key(url), key);
        }
    }
}
