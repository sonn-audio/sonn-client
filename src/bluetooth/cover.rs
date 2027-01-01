//! The cover of what the phone plays, from the phone itself.
//!
//! AVRCP carries the tags and no picture: it carries a *handle*, and the picture behind it is
//! fetched over a second connection to the phone, OBEX on an L2CAP channel of its own (the Basic
//! Imaging Profile). Which channel stands in the phone's service record. The phone only hands out
//! handles while that connection is open, so it is opened when the phone arrives and kept: a cover
//! then comes with every next track. BlueZ asks for the handle by itself and passes it on in `Track`.
//!
//! Done here rather than through `obexd`, which is another package, on another bus, and needs
//! bluetoothd to run in its experimental mode before it says where the channel is.
//!
//! Blocking sockets on a thread of its own, one per phone.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::mpsc as requests;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use tokio::sync::mpsc;
use tracing::{debug, info};

use super::metadata::NowPlaying;

/// How long to leave a phone alone after its connection for covers broke.
const RETRY_AFTER: Duration = Duration::from_secs(60);
/// Far more than a phone sends; what is larger is not a cover.
const MAX_COVER_BYTES: usize = 1024 * 1024;
/// The largest side asked for.
const MAX_COVER_PIXELS: u32 = 1000;

/// A cover, and the track it belongs to: the tags and the picture travel separately.
#[derive(Debug, Clone)]
pub struct Cover {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub jpeg: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Wanted {
    title: Option<String>,
    artist: Option<String>,
    album: Option<String>,
    handle: String,
}

struct Phone {
    address: String,
    requests: requests::Sender<Wanted>,
    asked: Option<Wanted>,
    /// When its connection was found gone; it is tried again a while later.
    gone: Option<Instant>,
}

/// Follows the phone that plays, and hands on the cover of each of its tracks.
pub struct Covers {
    found: mpsc::Sender<Cover>,
    phone: Option<Phone>,
}

impl Covers {
    pub fn new(found: mpsc::Sender<Cover>) -> Self {
        Self { found, phone: None }
    }

    pub fn follow(&mut self, playing: Option<&NowPlaying>) {
        let Some((playing, address)) =
            playing.and_then(|playing| Some((playing, playing.address.as_deref()?)))
        else {
            // The phone left: its thread ends with the sender, and the connection with the thread.
            self.phone = None;
            return;
        };
        let expired = self.phone.as_ref().is_some_and(|phone| {
            phone.address != address || phone.gone.is_some_and(|at| at.elapsed() >= RETRY_AFTER)
        });
        if expired {
            self.phone = None;
        }
        let phone = self
            .phone
            .get_or_insert_with(|| connect(address, self.found.clone()));
        if phone.gone.is_some() {
            return;
        }
        let Some(handle) = playing.cover_handle.clone() else {
            return;
        };
        let wanted = Wanted {
            title: playing.title.clone(),
            artist: playing.artist.clone(),
            album: playing.album.clone(),
            handle,
        };
        if phone.asked.as_ref() == Some(&wanted) {
            return;
        }
        if phone.requests.send(wanted.clone()).is_err() {
            phone.gone = Some(Instant::now());
            return;
        }
        phone.asked = Some(wanted);
    }
}

fn connect(address: &str, found: mpsc::Sender<Cover>) -> Phone {
    let (requests, wanted) = requests::channel();
    let phone = address.to_string();
    std::thread::spawn(move || {
        if let Err(err) = serve(&phone, &wanted, &found) {
            // Most phones without covers end here, which is no fault.
            debug!("bluetooth: no covers from {phone}: {err:#}");
        }
    });
    Phone {
        address: address.to_string(),
        requests,
        asked: None,
        gone: None,
    }
}

fn serve(
    address: &str,
    wanted: &requests::Receiver<Wanted>,
    found: &mpsc::Sender<Cover>,
) -> Result<()> {
    let bytes = parse_address(address).context("an address")?;
    let Some(psm) = cover_channel(bytes).context("read the phone's service record")? else {
        bail!("the phone offers none");
    };
    let mut session = Obex::open(bytes, psm)?;
    info!("bluetooth: {address} sends its covers");

    // The tracks of one album often share a handle; the picture is then sent on, not fetched again.
    let mut last: Option<(String, Vec<u8>)> = None;
    while let Ok(mut track) = wanted.recv() {
        // Skipped through: only the last one is still wanted.
        while let Ok(newer) = wanted.try_recv() {
            track = newer;
        }
        let jpeg = match &last {
            Some((handle, jpeg)) if *handle == track.handle => jpeg.clone(),
            _ => match session.cover(&track.handle)? {
                Some(jpeg) => jpeg,
                None => continue,
            },
        };
        last = Some((track.handle, jpeg.clone()));
        let cover = Cover {
            title: track.title,
            artist: track.artist,
            album: track.album,
            jpeg,
        };
        if found.blocking_send(cover).is_err() {
            break;
        }
    }
    Ok(())
}

// ------------------------------------------------------------------------------ service record

const PSM_SDP: u16 = 1;
const UUID_L2CAP: u32 = 0x0100;
const UUID_OBEX: u32 = 0x0008;

/// Where the phone hands out covers, out of its AVRCP target record; `None` when it does not.
fn cover_channel(address: [u8; 6]) -> Result<Option<u16>> {
    let socket = Channel::connect(address, PSM_SDP, false)?;
    let mut lists = Vec::new();
    let mut continuation = vec![0u8];
    for transaction in 1u16..=32 {
        // ServiceSearchAttribute: everything with the AVRCP target's uuid, and of it only the
        // additional protocols, which is where the second connection is named.
        let mut body = vec![0x35, 0x03, 0x19, 0x11, 0x0C, 0xFF, 0xFF];
        body.extend([0x35, 0x03, 0x09, 0x00, 0x0D]);
        body.extend(&continuation);
        let mut request = vec![0x06];
        request.extend(transaction.to_be_bytes());
        request.extend((body.len() as u16).to_be_bytes());
        request.extend(body);
        socket.send(&request)?;

        let answer = socket.receive()?;
        ensure!(
            answer.len() >= 7 && answer[0] == 0x07,
            "an answer that is not one"
        );
        let count = usize::from(u16::from_be_bytes([answer[5], answer[6]]));
        let part = answer.get(7..7 + count).context("a short answer")?;
        lists.extend_from_slice(part);
        continuation = answer.get(7 + count..).unwrap_or_default().to_vec();
        if continuation.first().is_none_or(|length| *length == 0) {
            break;
        }
    }
    Ok(obex_psm(&lists))
}

/// One data element of a service record.
enum Element<'a> {
    Number(u32),
    Uuid(u32),
    List(&'a [u8]),
    Other,
}

fn element(bytes: &[u8]) -> Option<(Element<'_>, &[u8])> {
    let (head, rest) = bytes.split_first()?;
    let (length, rest) = match head & 7 {
        size @ 0..=4 => (if head >> 3 == 0 { 0 } else { 1usize << size }, rest),
        5 => (usize::from(*rest.first()?), &rest[1..]),
        6 => (
            usize::from(u16::from_be_bytes([*rest.first()?, *rest.get(1)?])),
            &rest[2..],
        ),
        _ => (
            usize::try_from(u32::from_be_bytes(rest.get(..4)?.try_into().ok()?)).ok()?,
            &rest[4..],
        ),
    };
    let body = rest.get(..length)?;
    // A uuid of sixteen bytes has its short form in the first four.
    let number = || {
        body.iter()
            .take(4)
            .fold(0u32, |sum, byte| (sum << 8) | u32::from(*byte))
    };
    let element = match head >> 3 {
        1 => Element::Number(number()),
        3 => Element::Uuid(number()),
        6 | 7 => Element::List(body),
        _ => Element::Other,
    };
    Some((element, &rest[length..]))
}

fn elements(mut bytes: &[u8]) -> Vec<Element<'_>> {
    let mut all = Vec::new();
    while let Some((element, rest)) = element(bytes) {
        all.push(element);
        bytes = rest;
    }
    all
}

/// The channel of the protocol stack that ends in OBEX, wherever in the lists it stands.
fn obex_psm(bytes: &[u8]) -> Option<u16> {
    let children = elements(bytes);
    let mut psm = None;
    let mut obex = false;
    for child in &children {
        let Element::List(protocol) = child else {
            continue;
        };
        match elements(protocol).as_slice() {
            [Element::Uuid(UUID_L2CAP), Element::Number(number), ..] => {
                psm = u16::try_from(*number).ok();
            }
            [Element::Uuid(UUID_OBEX), ..] => obex = true,
            _ => {}
        }
    }
    if obex && psm.is_some() {
        return psm;
    }
    children.iter().find_map(|child| match child {
        Element::List(inner) => obex_psm(inner),
        _ => None,
    })
}

// ---------------------------------------------------------------------------------------- obex

const OBEX_CONNECT: u8 = 0x80;
const OBEX_GET: u8 = 0x83;
const OBEX_CONTINUE: u8 = 0x90;
const OBEX_SUCCESS: u8 = 0xA0;
const HEADER_TYPE: u8 = 0x42;
const HEADER_TARGET: u8 = 0x46;
const HEADER_BODY: u8 = 0x48;
const HEADER_END_OF_BODY: u8 = 0x49;
const HEADER_CONNECTION: u8 = 0xCB;
const HEADER_IMAGE_HANDLE: u8 = 0x30;
const HEADER_IMAGE_DESCRIPTOR: u8 = 0x71;
/// The cover art service, as the Basic Imaging Profile names it.
const COVER_ART: [u8; 16] = [
    0x71, 0x63, 0xDD, 0x54, 0x4A, 0x7E, 0x11, 0xE2, 0xB4, 0x7C, 0x00, 0x50, 0xC2, 0x49, 0x00, 0x48,
];

struct Obex {
    channel: Channel,
    connection: Option<Vec<u8>>,
}

impl Obex {
    fn open(address: [u8; 6], psm: u16) -> Result<Self> {
        let channel = Channel::connect(address, psm, true).context("open the cover channel")?;
        let mut session = Self {
            channel,
            connection: None,
        };
        // Version 1.5, no flags, packets of up to 8 kB.
        let mut body = vec![0x15, 0x00, 0x20, 0x00];
        body.extend(header(HEADER_TARGET, &COVER_ART));
        let answer = session.exchange(&packet(OBEX_CONNECT, &body))?;
        ensure!(answer[0] == OBEX_SUCCESS, "refused with {:#04x}", answer[0]);
        session.connection = headers(answer.get(7..).unwrap_or_default())
            .into_iter()
            .find(|(id, _)| *id == HEADER_CONNECTION)
            .map(|(_, value)| value.to_vec());
        Ok(session)
    }

    /// The picture behind a handle, as large as the phone has it. `None` when it has none.
    fn cover(&mut self, handle: &str) -> Result<Option<Vec<u8>>> {
        let sizes = self.get("x-bt/img-properties", handle, None)?;
        let largest = sizes.and_then(|xml| largest_jpeg(&String::from_utf8_lossy(&xml)));
        if let Some(pixels) = largest {
            let descriptor = format!(
                "<image-descriptor version=\"1.0\">\r\n<image encoding=\"JPEG\" pixel=\"{pixels}\"/>\r\n</image-descriptor>\r\n"
            );
            let image = self.get("x-bt/img-img", handle, Some(&descriptor))?;
            if let Some(jpeg) = image.filter(|image| is_jpeg(image)) {
                return Ok(Some(jpeg));
            }
        }
        // Every phone that sends covers has this one, 200 pixels wide.
        let thumbnail = self.get("x-bt/img-thm", handle, None)?;
        Ok(thumbnail.filter(|image| is_jpeg(image)))
    }

    fn get(
        &mut self,
        kind: &str,
        handle: &str,
        descriptor: Option<&str>,
    ) -> Result<Option<Vec<u8>>> {
        let mut body = Vec::new();
        if let Some(connection) = &self.connection {
            body.push(HEADER_CONNECTION);
            body.extend(connection);
        }
        body.extend(header(HEADER_TYPE, format!("{kind}\0").as_bytes()));
        let handle: Vec<u8> = handle
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_be_bytes)
            .collect();
        body.extend(header(HEADER_IMAGE_HANDLE, &handle));
        if let Some(descriptor) = descriptor {
            body.extend(header(HEADER_IMAGE_DESCRIPTOR, descriptor.as_bytes()));
        }

        let mut request = packet(OBEX_GET, &body);
        let mut object = Vec::new();
        loop {
            let answer = self.exchange(&request)?;
            for (id, value) in headers(&answer[3..]) {
                if id == HEADER_BODY || id == HEADER_END_OF_BODY {
                    object.extend_from_slice(value);
                }
            }
            ensure!(object.len() <= MAX_COVER_BYTES, "a cover without an end");
            match answer[0] {
                OBEX_CONTINUE => request = packet(OBEX_GET, &[]),
                OBEX_SUCCESS => return Ok(Some(object)),
                refused => {
                    debug!("bluetooth: {kind} refused with {refused:#04x}");
                    return Ok(None);
                }
            }
        }
    }

    /// One request and its answer, which is at least its three bytes of head.
    fn exchange(&self, request: &[u8]) -> Result<Vec<u8>> {
        self.channel.send(request)?;
        let mut answer = self.channel.receive()?;
        loop {
            ensure!(answer.len() >= 3, "a short answer");
            let length = usize::from(u16::from_be_bytes([answer[1], answer[2]]));
            ensure!(length >= 3, "a short answer");
            if answer.len() >= length {
                answer.truncate(length);
                return Ok(answer);
            }
            answer.extend(self.channel.receive()?);
        }
    }
}

fn packet(opcode: u8, body: &[u8]) -> Vec<u8> {
    let mut packet = vec![opcode];
    packet.extend(((body.len() + 3) as u16).to_be_bytes());
    packet.extend(body);
    packet
}

fn header(id: u8, value: &[u8]) -> Vec<u8> {
    packet(id, value)
}

/// The headers of a packet. The top two bits of each say how long it is.
fn headers(mut bytes: &[u8]) -> Vec<(u8, &[u8])> {
    let mut all = Vec::new();
    while let Some(id) = bytes.first().copied() {
        let (from, to) = match id >> 6 {
            0 | 1 if bytes.len() >= 3 => (3, usize::from(u16::from_be_bytes([bytes[1], bytes[2]]))),
            2 => (1, 2),
            3 => (1, 5),
            _ => break,
        };
        let Some(value) = bytes.get(from..to) else {
            break;
        };
        all.push((id, value));
        bytes = &bytes[to..];
    }
    all
}

/// The largest fixed size in the phone's list, as the phone writes it: `280*280`.
fn largest_jpeg(xml: &str) -> Option<String> {
    xml.split('<')
        .filter(|tag| tag.starts_with("native") || tag.starts_with("variant"))
        .filter(|tag| attribute(tag, "encoding") == Some("JPEG"))
        .filter_map(|tag| {
            let pixels = attribute(tag, "pixel")?;
            let (width, height) = pixels.split_once('*')?;
            let side = width.parse::<u32>().ok()?.max(height.parse().ok()?);
            (side <= MAX_COVER_PIXELS).then(|| (side, pixels.to_string()))
        })
        .max_by_key(|(side, _)| *side)
        .map(|(_, pixels)| pixels)
}

fn attribute<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let (_, rest) = tag.split_once(&format!("{name}=\""))?;
    rest.split_once('"').map(|(value, _)| value)
}

fn is_jpeg(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0xFF, 0xD8, 0xFF])
}

// -------------------------------------------------------------------------------------- socket

const AF_BLUETOOTH: i32 = 31;
const SOCK_SEQPACKET: i32 = 5;
const SOCK_CLOEXEC: i32 = 0o2_000_000;
const BTPROTO_L2CAP: i32 = 0;
const SOL_SOCKET: i32 = 1;
const SO_RCVTIMEO: i32 = 20;
const SO_SNDTIMEO: i32 = 21;
const SOL_L2CAP: i32 = 6;
const L2CAP_OPTIONS: i32 = 1;
/// Enhanced retransmission, which OBEX on a channel of its own is required to use.
const L2CAP_MODE_ERTM: u8 = 3;
const MTU: u16 = 32_767;
const MSG_NOSIGNAL: i32 = 0x4000;
const TIMEOUT_SECONDS: isize = 10;

/// `getsockopt` and `setsockopt` want the C layout of these, padding included.
#[repr(C)]
#[derive(Default)]
struct L2capOptions {
    outgoing_mtu: u16,
    incoming_mtu: u16,
    flush_timeout: u16,
    mode: u8,
    checksum: u8,
    max_transmit: u8,
    window: u16,
}

#[repr(C)]
struct SockaddrL2 {
    family: u16,
    psm: u16,
    address: [u8; 6],
    cid: u16,
    address_type: u8,
}

/// `long` is the machine's word, on 32 bits too.
#[repr(C)]
struct Timeval {
    seconds: isize,
    microseconds: isize,
}

struct Channel(OwnedFd);

impl Channel {
    fn connect(address: [u8; 6], psm: u16, retransmit: bool) -> Result<Self> {
        // SAFETY: a plain call with constants; the result is checked before it is used.
        let raw = unsafe { socket(AF_BLUETOOTH, SOCK_SEQPACKET | SOCK_CLOEXEC, BTPROTO_L2CAP) };
        if raw < 0 {
            return Err(io::Error::last_os_error()).context("a bluetooth socket");
        }
        // SAFETY: the kernel just handed this descriptor out, and nothing else owns it.
        let channel = Self(unsafe { OwnedFd::from_raw_fd(raw) });
        let timeout = Timeval {
            seconds: TIMEOUT_SECONDS,
            microseconds: 0,
        };
        channel.set(SOL_SOCKET, SO_RCVTIMEO, &timeout)?;
        channel.set(SOL_SOCKET, SO_SNDTIMEO, &timeout)?;
        if retransmit {
            let mut options = L2capOptions::default();
            let mut length = size_of_val(&options) as u32;
            // SAFETY: `options` is valid for writes of `length` bytes, its own size.
            let read = unsafe {
                getsockopt(
                    channel.0.as_raw_fd(),
                    SOL_L2CAP,
                    L2CAP_OPTIONS,
                    (&raw mut options).cast(),
                    &mut length,
                )
            };
            if read < 0 {
                return Err(io::Error::last_os_error()).context("the channel's options");
            }
            options.outgoing_mtu = MTU;
            options.incoming_mtu = MTU;
            options.mode = L2CAP_MODE_ERTM;
            channel.set(SOL_L2CAP, L2CAP_OPTIONS, &options)?;
        }

        let peer = SockaddrL2 {
            family: AF_BLUETOOTH as u16,
            psm: psm.to_le(),
            address,
            cid: 0,
            address_type: 0,
        };
        // SAFETY: `peer` outlives the call, and the length passed is its own.
        let connected =
            unsafe { connect_to(channel.0.as_raw_fd(), &peer, size_of_val(&peer) as u32) };
        if connected < 0 {
            return Err(io::Error::last_os_error())
                .with_context(|| format!("connect to channel {psm:#06x}"));
        }
        Ok(channel)
    }

    fn set<T>(&self, level: i32, name: i32, value: &T) -> Result<()> {
        // SAFETY: `value` is valid for reads of the length passed, its own size.
        let set = unsafe {
            setsockopt(
                self.0.as_raw_fd(),
                level,
                name,
                std::ptr::from_ref(value).cast(),
                size_of_val(value) as u32,
            )
        };
        if set < 0 {
            return Err(io::Error::last_os_error()).context("set up the channel");
        }
        Ok(())
    }

    fn send(&self, bytes: &[u8]) -> Result<()> {
        // SAFETY: the pointer and length are those of `bytes`.
        let sent = unsafe {
            send_to(
                self.0.as_raw_fd(),
                bytes.as_ptr(),
                bytes.len(),
                MSG_NOSIGNAL,
            )
        };
        if sent < 0 {
            return Err(io::Error::last_os_error()).context("ask the phone");
        }
        Ok(())
    }

    fn receive(&self) -> Result<Vec<u8>> {
        let mut buffer = vec![0u8; 65_535];
        // SAFETY: the kernel writes at most `buffer.len()` bytes into a buffer of that size.
        let read =
            unsafe { receive_from(self.0.as_raw_fd(), buffer.as_mut_ptr(), buffer.len(), 0) };
        match usize::try_from(read) {
            Ok(0) => bail!("the phone closed the channel"),
            Ok(length) => {
                buffer.truncate(length);
                Ok(buffer)
            }
            Err(_) => Err(io::Error::last_os_error()).context("hear from the phone"),
        }
    }
}

/// The address in the order the kernel takes it, which is backwards.
fn parse_address(address: &str) -> Option<[u8; 6]> {
    let mut bytes = address
        .split(':')
        .map(|byte| u8::from_str_radix(byte, 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    bytes.reverse();
    bytes.try_into().ok()
}

extern "C" {
    fn socket(domain: i32, kind: i32, protocol: i32) -> i32;
    fn getsockopt(fd: i32, level: i32, name: i32, value: *mut u8, length: *mut u32) -> i32;
    fn setsockopt(fd: i32, level: i32, name: i32, value: *const u8, length: u32) -> i32;
    #[link_name = "connect"]
    fn connect_to(fd: i32, address: *const SockaddrL2, length: u32) -> i32;
    #[link_name = "send"]
    fn send_to(fd: i32, buffer: *const u8, length: usize, flags: i32) -> isize;
    #[link_name = "recv"]
    fn receive_from(fd: i32, buffer: *mut u8, length: usize, flags: i32) -> isize;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(hex: &str) -> Vec<u8> {
        (0..hex.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).expect("hex"))
            .collect()
    }

    #[test]
    fn the_channel_is_read_from_the_record_of_an_iphone() {
        // Attribute 0x000D as an iPhone answers it: browsing on 0x001B, then OBEX on 0x1009.
        let lists = bytes(
            "3528352609000D35213510350619010009001B3506190017090104350D35061901000910093503190008",
        );
        assert_eq!(obex_psm(&lists), Some(0x1009));
        // The same phone as older ones answer: browsing alone.
        let browsing = bytes(
            "351935170900 0D35123510350619010009001B3506190017090104"
                .replace(' ', "")
                .as_str(),
        );
        assert_eq!(obex_psm(&browsing), None);
        assert_eq!(obex_psm(&[0x35, 0x00]), None);
        for length in 0..lists.len() {
            // Cut off anywhere, it says nothing rather than something wrong.
            assert!(matches!(obex_psm(&lists[..length]), None | Some(0x1009)));
        }
    }

    #[test]
    fn the_largest_picture_is_asked_for() {
        let phone = "<image-properties version=\"1.0\" handle=\"1000003\">\n\
            <native encoding=\"JPEG\" pixel=\"200*200\" />\n\
            <variant encoding=\"JPEG\" pixel=\"280*280\" />\n</image-properties>";
        assert_eq!(largest_jpeg(phone).as_deref(), Some("280*280"));
        // Not a png, not a range, and not one of several megabytes.
        let others = "<native encoding=\"PNG\" pixel=\"500*500\"/>\
            <variant encoding=\"JPEG\" pixel=\"100*100-800*800\"/>\
            <variant encoding=\"JPEG\" pixel=\"4000*4000\"/>";
        assert_eq!(largest_jpeg(others), None);
    }

    #[test]
    fn headers_are_read_by_the_length_they_carry() {
        let mut body = vec![HEADER_CONNECTION, 1, 2, 3, 4];
        body.extend([0x97, 1]);
        body.extend(header(HEADER_END_OF_BODY, b"abc"));
        let read = headers(&body);
        assert_eq!(read[0], (HEADER_CONNECTION, &[1u8, 2, 3, 4][..]));
        assert_eq!(read[2], (HEADER_END_OF_BODY, &b"abc"[..]));
        // A length that runs past the packet, or is less than itself, ends the reading.
        assert!(headers(&[HEADER_BODY, 0, 9, 1]).is_empty());
        assert!(headers(&[HEADER_BODY, 0, 1, 1]).is_empty());
    }

    #[test]
    fn an_address_is_turned_round() {
        assert_eq!(
            parse_address("80:B9:89:03:20:C7"),
            Some([0xC7, 0x20, 0x03, 0x89, 0xB9, 0x80])
        );
        assert_eq!(parse_address("80:B9"), None);
    }
}
