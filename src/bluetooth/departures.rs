//! Which phones left on purpose, so that they are not called back.
//!
//! A phone that walks out of range and a phone whose owner pressed "disconnect" look the same on
//! D-Bus: `Connected` goes false. Only the first one wants to be called. BlueZ passes the reason on
//! since 5.83, which is newer than what Debian 13 ships, so it is read where BlueZ itself gets it:
//! the kernel's management channel. Listening there takes nothing away from bluetoothd.
//!
//! An iPhone that is told to disconnect does not hang up. It closes every channel on the link, and
//! two seconds later this side hangs up on a link with nothing on it. So the reason reads "ended
//! here", and that counts as leaving too, apart from two cases: an adapter that goes off drops
//! everyone, and a phone that was called and wants nothing leaves a link that is over in seconds.
//!
//! What is learned is kept next to the config. Without that an update of this client would call a
//! phone that was sent away the evening before.

use std::collections::{BTreeSet, HashMap};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

const AF_BLUETOOTH: i32 = 31;
const SOCK_RAW: i32 = 3;
const SOCK_NONBLOCK: i32 = 0o4000;
const SOCK_CLOEXEC: i32 = 0o2_000_000;
const BTPROTO_HCI: i32 = 1;
/// Not one adapter's socket but the management channel, which speaks for all of them.
const HCI_DEV_NONE: u16 = 0xFFFF;
const HCI_CHANNEL_CONTROL: u16 = 3;

const EVENT_NEW_SETTINGS: u16 = 0x0006;
const EVENT_DEVICE_CONNECTED: u16 = 0x000B;
const EVENT_DEVICE_DISCONNECTED: u16 = 0x000C;
/// The other side ended the connection. Out of range is a timeout, which is another number.
const REASON_REMOTE: u8 = 3;
/// This side ended it, which is also what is left of a phone that closed all its channels.
const REASON_LOCAL: u8 = 2;
const SETTING_POWERED: u8 = 1;
/// A link shorter than this was a call the phone did not take up.
const SHORTEST_VISIT: Duration = Duration::from_secs(10);
/// How long before the adapter reports that it is off the links it dropped may have been reported.
const POWER_OFF_WINDOW: Duration = Duration::from_secs(10);
/// `hci0`, the adapter the rest of this module works with.
const ADAPTER_INDEX: u16 = 0;

static FILE: OnceLock<PathBuf> = OnceLock::new();

/// Keep the list next to the config file at `config_path`. Called once, at startup.
pub fn init(config_path: &Path) {
    let directory = config_path.parent().unwrap_or_else(|| Path::new("."));
    let _ = FILE.set(directory.join("bluetooth-left.json"));
}

#[derive(Debug, PartialEq, Eq)]
enum Event {
    Connected(String),
    /// The phone ended the connection itself.
    Left(String),
    /// The link was ended on this side.
    Dropped(String),
    /// The adapter went off, and took its links with it.
    PoweredOff,
}

pub struct Departures {
    socket: Option<OwnedFd>,
    left: BTreeSet<String>,
    /// When each phone that is here arrived. One that was here before this client started is absent.
    since: HashMap<String, Instant>,
    /// Who left by a link that was ended on this side, and when.
    dropped: HashMap<String, Instant>,
    file: Option<PathBuf>,
}

impl Departures {
    pub fn open() -> Self {
        let socket = match open_management() {
            Ok(socket) => Some(socket),
            Err(err) => {
                warn!("bluetooth: cannot tell why a phone disconnects, so it will be called back: {err}");
                None
            }
        };
        let file = FILE.get().cloned();
        let left = file
            .as_deref()
            .and_then(|file| std::fs::read(file).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self {
            socket,
            left,
            since: HashMap::new(),
            dropped: HashMap::new(),
            file,
        }
    }

    /// Take in what happened since the last time.
    ///
    /// `connected` is who BlueZ said was here, and has to be read before this is called: whatever
    /// BlueZ already knew then is waiting on the socket by now, and what came later is newer.
    pub fn update(&mut self, connected: &[String]) {
        let before = self.left.clone();
        for address in connected {
            self.left.remove(address);
        }
        for event in self.pending() {
            self.apply(event);
        }
        if self.left != before {
            self.save();
        }
    }

    /// Whether this phone was disconnected on the phone itself, and has not been back since.
    pub fn left(&self, address: &str) -> bool {
        self.left.contains(address)
    }

    fn apply(&mut self, event: Event) {
        match event {
            Event::Connected(address) => {
                self.left.remove(&address);
                self.dropped.remove(&address);
                self.since.insert(address, Instant::now());
            }
            Event::Left(address) => {
                info!("bluetooth: {address} disconnected, and is not called back");
                self.since.remove(&address);
                self.left.insert(address);
            }
            Event::Dropped(address) => {
                let since = self.since.remove(&address);
                if since.is_some_and(|since| since.elapsed() < SHORTEST_VISIT) {
                    debug!("bluetooth: {address} did not stay");
                    return;
                }
                info!("bluetooth: {address} disconnected, and is not called back");
                self.dropped.insert(address.clone(), Instant::now());
                self.left.insert(address);
            }
            Event::PoweredOff => {
                for (address, at) in self.dropped.drain() {
                    if at.elapsed() < POWER_OFF_WINDOW {
                        self.left.remove(&address);
                    }
                }
            }
        }
    }

    fn pending(&self) -> Vec<Event> {
        let mut events = Vec::new();
        let Some(socket) = &self.socket else {
            return events;
        };
        let mut buffer = [0u8; 2048];
        loop {
            // SAFETY: the descriptor is open for as long as `socket` lives, and the kernel writes at
            // most `buffer.len()` bytes into a buffer of that size.
            let read = unsafe { recv(socket.as_raw_fd(), buffer.as_mut_ptr(), buffer.len(), 0) };
            match usize::try_from(read) {
                Ok(0) => return events,
                Ok(length) => events.extend(parse(&buffer[..length])),
                Err(_) => {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    if err.kind() != io::ErrorKind::WouldBlock {
                        debug!("bluetooth: the management channel: {err}");
                    }
                    return events;
                }
            }
        }
    }

    fn save(&self) {
        let Some(file) = &self.file else {
            return;
        };
        let written = serde_json::to_vec(&self.left)
            .map_err(io::Error::from)
            .and_then(|bytes| std::fs::write(file, bytes));
        if let Err(err) = written {
            warn!("bluetooth: could not keep {}: {err}", file.display());
        }
    }
}

/// One management event, if it is one of the three that matter here.
///
/// Six bytes of header (event, adapter, length), then the address, its type, and for a disconnect
/// the reason. The type is zero for classic Bluetooth, which is the only kind that carries a
/// phone's audio here.
fn parse(packet: &[u8]) -> Option<Event> {
    let word = |at: usize| Some(u16::from_le_bytes([*packet.get(at)?, *packet.get(at + 1)?]));
    let event = word(0)?;
    if word(2)? != ADAPTER_INDEX {
        return None;
    }
    let body = packet.get(6..)?;
    if event == EVENT_NEW_SETTINGS {
        return (*body.first()? & SETTING_POWERED == 0).then_some(Event::PoweredOff);
    }
    let address = body.get(..6)?;
    if *body.get(6)? != 0 {
        return None;
    }
    // The address travels backwards.
    let address = address
        .iter()
        .rev()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(":");
    match event {
        EVENT_DEVICE_CONNECTED => Some(Event::Connected(address)),
        EVENT_DEVICE_DISCONNECTED => match *body.get(7)? {
            REASON_REMOTE => Some(Event::Left(address)),
            REASON_LOCAL => Some(Event::Dropped(address)),
            _ => None,
        },
        _ => None,
    }
}

#[repr(C)]
struct SockaddrHci {
    family: u16,
    device: u16,
    channel: u16,
}

fn open_management() -> io::Result<OwnedFd> {
    // SAFETY: a plain call with constants; the result is checked before it is used.
    let raw = unsafe {
        socket(
            AF_BLUETOOTH,
            SOCK_RAW | SOCK_NONBLOCK | SOCK_CLOEXEC,
            BTPROTO_HCI,
        )
    };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the kernel just handed this descriptor out, and nothing else owns it.
    let owned = unsafe { OwnedFd::from_raw_fd(raw) };
    let address = SockaddrHci {
        family: AF_BLUETOOTH as u16,
        device: HCI_DEV_NONE,
        channel: HCI_CHANNEL_CONTROL,
    };
    // SAFETY: `address` outlives the call, and the length passed is its own.
    let bound = unsafe {
        bind(
            owned.as_raw_fd(),
            &address,
            std::mem::size_of::<SockaddrHci>() as u32,
        )
    };
    if bound < 0 {
        return Err(io::Error::last_os_error());
    }
    info!("bluetooth: a phone that disconnects itself will not be called back");
    Ok(owned)
}

extern "C" {
    fn socket(domain: i32, kind: i32, protocol: i32) -> i32;
    fn bind(fd: i32, address: *const SockaddrHci, length: u32) -> i32;
    fn recv(fd: i32, buffer: *mut u8, length: usize, flags: i32) -> isize;
}

#[cfg(test)]
mod tests {
    use super::*;

    const PHONE: &str = "AA:BB:CC:DD:EE:0F";

    fn departures() -> Departures {
        Departures {
            socket: None,
            left: BTreeSet::new(),
            since: HashMap::new(),
            dropped: HashMap::new(),
            file: None,
        }
    }

    fn disconnected(reason: u8) -> Vec<u8> {
        vec![
            0x0C, 0, 0, 0, 8, 0, 0x0F, 0xEE, 0xDD, 0xCC, 0xBB, 0xAA, 0, reason,
        ]
    }

    #[test]
    fn a_phone_out_of_range_has_not_left() {
        assert_eq!(
            parse(&disconnected(REASON_REMOTE)),
            Some(Event::Left(PHONE.to_string()))
        );
        assert_eq!(
            parse(&disconnected(REASON_LOCAL)),
            Some(Event::Dropped(PHONE.to_string()))
        );
        // Unknown, out of range, failed authentication, suspended.
        for reason in [0, 1, 4, 5] {
            assert_eq!(parse(&disconnected(reason)), None);
        }
    }

    #[test]
    fn other_adapters_other_links_and_half_packets_say_nothing() {
        let mut other_adapter = disconnected(REASON_REMOTE);
        other_adapter[2] = 1;
        assert_eq!(parse(&other_adapter), None);
        let mut low_energy = disconnected(REASON_REMOTE);
        low_energy[12] = 1;
        assert_eq!(parse(&low_energy), None);
        let whole = disconnected(REASON_REMOTE);
        for length in 0..whole.len() {
            assert_eq!(parse(&whole[..length]), None);
        }
    }

    #[test]
    fn a_phone_that_comes_back_is_welcome_again() {
        let mut departures = departures();
        departures.apply(Event::Left(PHONE.to_string()));
        assert!(departures.left(PHONE));
        departures.update(&[]);
        assert!(departures.left(PHONE));
        departures.update(&[PHONE.to_string()]);
        assert!(!departures.left(PHONE));

        departures.apply(Event::Left(PHONE.to_string()));
        let connected = [0x0B, 0, 0, 0, 13, 0, 0x0F, 0xEE, 0xDD, 0xCC, 0xBB, 0xAA, 0];
        departures.apply(parse(&connected).expect("an event"));
        assert!(!departures.left(PHONE));
    }

    #[test]
    fn a_phone_that_closed_all_its_channels_has_left() {
        let mut departures = departures();
        // Here since before this client started, so nothing is known of when it came.
        departures.apply(Event::Dropped(PHONE.to_string()));
        assert!(departures.left(PHONE));
    }

    #[test]
    fn a_call_the_phone_did_not_take_up_is_not_a_goodbye() {
        let mut departures = departures();
        departures.apply(Event::Connected(PHONE.to_string()));
        departures.apply(Event::Dropped(PHONE.to_string()));
        assert!(!departures.left(PHONE));
    }

    #[test]
    fn an_adapter_that_goes_off_sends_nobody_away() {
        let settings = |powered: u8| [0x06, 0, 0, 0, 4, 0, powered, 0, 0, 0];
        assert_eq!(parse(&settings(0)), Some(Event::PoweredOff));
        assert_eq!(parse(&settings(SETTING_POWERED)), None);

        let mut departures = departures();
        let earlier = "AA:BB:CC:DD:EE:01";
        departures.apply(Event::Left(earlier.to_string()));
        departures.apply(Event::Dropped(PHONE.to_string()));
        departures.apply(Event::PoweredOff);
        assert!(!departures.left(PHONE));
        assert!(departures.left(earlier));
    }
}
