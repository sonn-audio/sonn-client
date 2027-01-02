//! Shared ALSA outputs for players routed to different physical channels.

use crate::models::{DesiredPlayer, OutputChannelRouting, OutputType};
use anyhow::{anyhow, Context, Result};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

const BEGIN: &str = "# BEGIN SONN CLIENT CHANNEL ROUTING";
const END: &str = "# END SONN CLIENT CHANNEL ROUTING";
const MIX_RATE: u32 = 48_000;
const MIX_FORMAT: &str = "S16_LE";

/// Prepare the managed ALSA definitions and return each routed player's cpal device id.
#[cfg(target_os = "linux")]
pub fn configure(players: &[&DesiredPlayer]) -> Result<HashMap<String, String>> {
    let (definitions, aliases) = build_definitions(players)?;
    let changed = update_asoundrc(&definitions)?;
    if changed {
        let result = unsafe { alsa_sys::snd_config_update_free_global() };
        if result < 0 {
            return Err(anyhow!(
                "could not clear ALSA's cached channel-routing configuration (error {})",
                result
            ));
        }
        let result = unsafe { alsa_sys::snd_config_update() };
        if result < 0 {
            return Err(anyhow!(
                "ALSA rejected the channel-routing configuration (error {})",
                result
            ));
        }
    }
    Ok(aliases)
}

#[cfg(not(target_os = "linux"))]
pub fn configure(players: &[&DesiredPlayer]) -> Result<HashMap<String, String>> {
    if players.iter().any(|player| {
        player.output_channel_routing.is_some()
            || player.output_type == Some(OutputType::Mono)
    }) {
        return Err(anyhow!(
            "per-channel output routing is only supported on Linux ALSA devices"
        ));
    }
    Ok(HashMap::new())
}

fn build_definitions(players: &[&DesiredPlayer]) -> Result<(String, HashMap<String, String>)> {
    let mut groups: BTreeMap<String, Vec<&DesiredPlayer>> = BTreeMap::new();
    for player in players {
        if let Some(output) = player.output.as_deref() {
            if let Some(pcm) = physical_pcm(output)? {
                groups.entry(pcm).or_default().push(player);
            } else if player.output_channel_routing.is_some()
                || player.output_type == Some(OutputType::Mono)
            {
                return Err(anyhow!(
                    "player {} needs a direct ALSA hardware output for channel routing (selected {:?})",
                    player.client_id,
                    output
                ));
            }
        } else if player.output_channel_routing.is_some()
            || player.output_type == Some(OutputType::Mono)
        {
            return Err(anyhow!(
                "player {} needs a physical output for channel routing",
                player.client_id
            ));
        }
    }

    let mut definitions = String::new();
    let mut aliases = HashMap::new();
    let mut mixer_keys = HashSet::new();
    let mut route_keys = HashSet::new();

    for (pcm, group) in groups {
        let routed_count = group
            .iter()
            .filter(|player| {
                player.output_channel_routing.is_some()
                    || player.output_type == Some(OutputType::Mono)
            })
            .count();
        let channels = group
            .iter()
            .filter_map(|player| player.output_channels)
            .max();
        let needs_routing =
            routed_count > 0 || group.len() > 1 || channels.is_some_and(|count| count > 2);
        if !needs_routing {
            continue;
        }
        let channels = channels.ok_or_else(|| {
            anyhow!(
                "output {} has no reported channel count; cannot configure channel routing",
                pcm
            )
        })?;
        if channels == 0
            || (channels < 2
                && group
                    .iter()
                    .any(|player| player.output_type != Some(OutputType::Mono)))
        {
            return Err(anyhow!(
                "output {} has too few channels for its assigned output type",
                pcm
            ));
        }
        if group
            .iter()
            .any(|player| player.output_channel_routing.is_none())
        {
            return Err(anyhow!(
                "every player sharing output {} needs an explicit channel assignment",
                pcm
            ));
        }

        let mixer_key = stable_hash(&pcm);
        let ipc_key = ((mixer_key & 0x7fff_ffff) as u32).max(1);
        if !mixer_keys.insert(ipc_key) {
            return Err(anyhow!(
                "ALSA mixer identifier collision for output {}",
                pcm
            ));
        }
        let mixer_name = format!("sonn_client_mix_{mixer_key:016x}");
        let mut assigned = HashSet::new();
        definitions.push_str(&format!(
            "pcm.{mixer_name} {{\n    type dmix\n    ipc_key {ipc_key}\n    ipc_key_add_uid true\n    slave {{\n        pcm \"{pcm}\"\n        channels {channels}\n        rate {MIX_RATE}\n        format {MIX_FORMAT}\n    }}\n    bindings {{\n"
        ));
        for channel in 0..channels {
            definitions.push_str(&format!("        {channel} {channel}\n"));
        }
        definitions.push_str("    }\n}\n\n");
        for player in &group {
            let routing = player
                .output_channel_routing
                .as_ref()
                .expect("checked above");
            let route_key = stable_hash(&player.client_id);
            if !route_keys.insert(route_key) {
                return Err(anyhow!(
                    "ALSA route identifier collision for player {}",
                    player.client_id
                ));
            }
            let route_name = format!("sonn_client_route_{route_key:016x}");
            let alias_name = format!("sonn_client_player_{route_key:016x}");
            definitions.push_str(&format!(
                "pcm.{route_name} {{\n    type route\n    slave.pcm \"{mixer_name}\"\n    slave.channels {channels}\n"
            ));
            if let Some(channel) = validate_routing(
                &player.client_id,
                player.output_type,
                routing,
                channels,
                &mut assigned,
            )? {
                definitions.push_str(&format!(
                    "    ttable.0.{} 0.5\n    ttable.1.{} 0.5\n",
                    channel - 1,
                    channel - 1
                ));
            } else {
                for channel in &routing.left {
                    definitions.push_str(&format!("    ttable.0.{} 1\n", channel - 1));
                }
                for channel in &routing.right {
                    definitions.push_str(&format!("    ttable.1.{} 1\n", channel - 1));
                }
            }
            definitions.push_str("}\n\n");
            definitions.push_str(&format!(
                "pcm.{alias_name} {{\n    type plug\n    slave.pcm \"{route_name}\"\n}}\n\n"
            ));
            aliases.insert(player.client_id.clone(), format!("alsa:{alias_name}"));
        }
    }

    Ok((definitions, aliases))
}

fn physical_pcm(output: &str) -> Result<Option<String>> {
    let id = output.strip_prefix("alsa:").unwrap_or(output);
    let hardware = id
        .strip_prefix("plughw:")
        .or_else(|| id.strip_prefix("hw:"));
    let Some(hardware) = hardware else {
        return Ok(None);
    };
    if hardware.is_empty()
        || !hardware
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_,=.-:".contains(&byte))
    {
        return Err(anyhow!("invalid ALSA hardware output id {:?}", output));
    }
    Ok(Some(format!("hw:{hardware}")))
}

pub fn is_direct_alsa_output(output: Option<&str>) -> bool {
    output
        .and_then(|output| physical_pcm(output).ok().flatten())
        .is_some()
}

fn validate_routing(
    client_id: &str,
    output_type: Option<OutputType>,
    routing: &OutputChannelRouting,
    channels: u16,
    assigned: &mut HashSet<u16>,
) -> Result<Option<u16>> {
    if output_type == Some(OutputType::Mono) {
        let channel = routing.mono_channel.ok_or_else(|| {
            anyhow!(
                "player {} must assign a physical mono output channel",
                client_id
            )
        })?;
        if channel == 0 || channel > channels {
            return Err(anyhow!(
                "player {} assigns unavailable output channel {} (output has {})",
                client_id,
                channel,
                channels
            ));
        }
        if !assigned.insert(channel) {
            return Err(anyhow!(
                "output channel {} is assigned to more than one stereo side/player",
                channel
            ));
        }
        return Ok(Some(channel));
    }

    if routing.left.is_empty() || routing.right.is_empty() {
        return Err(anyhow!(
            "player {} must assign at least one channel to each stereo side",
            client_id
        ));
    }
    for channel in routing.left.iter().chain(&routing.right) {
        if *channel == 0 || *channel > channels {
            return Err(anyhow!(
                "player {} assigns unavailable output channel {} (output has {})",
                client_id,
                channel,
                channels
            ));
        }
        if !assigned.insert(*channel) {
            return Err(anyhow!(
                "output channel {} is assigned to more than one stereo side/player",
                channel
            ));
        }
    }
    Ok(None)
}

fn stable_hash(value: &str) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in value.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn update_asoundrc(definitions: &str) -> Result<bool> {
    let home = std::env::var_os("HOME").ok_or_else(|| anyhow!("HOME is not set"))?;
    let path = PathBuf::from(home).join(".asoundrc");
    let existing = match fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(err).with_context(|| format!("reading {}", path.display())),
    };
    let updated = replace_managed_block(&existing, definitions)?;
    if updated == existing {
        return Ok(false);
    }

    write_atomic(&path, updated.as_bytes())?;
    Ok(true)
}

fn replace_managed_block(existing: &str, definitions: &str) -> Result<String> {
    let begin_count = existing.matches(BEGIN).count();
    let end_count = existing.matches(END).count();
    if begin_count != end_count || begin_count > 1 {
        return Err(anyhow!(
            "{} contains an incomplete or duplicated Sonn Client routing block",
            ".asoundrc"
        ));
    }
    if begin_count == 0 {
        if definitions.is_empty() {
            return Ok(existing.to_string());
        }
        let mut updated = existing.to_string();
        if !updated.is_empty() && !updated.ends_with('\n') {
            updated.push('\n');
        }
        updated.push_str(BEGIN);
        updated.push('\n');
        updated.push_str(definitions);
        updated.push_str(END);
        updated.push('\n');
        return Ok(updated);
    }

    let begin = existing.find(BEGIN).expect("count checked");
    let end = existing.find(END).expect("count checked");
    if end < begin {
        return Err(anyhow!(
            "{} has a Sonn Client routing end marker before its start marker",
            ".asoundrc"
        ));
    }
    let mut after_end = end + END.len();
    if definitions.is_empty() && existing[after_end..].starts_with('\n') {
        after_end += 1;
    }
    let mut updated = String::with_capacity(existing.len() + definitions.len());
    updated.push_str(&existing[..begin]);
    if !definitions.is_empty() {
        updated.push_str(BEGIN);
        updated.push('\n');
        updated.push_str(definitions);
        updated.push_str(END);
    }
    updated.push_str(&existing[after_end..]);
    Ok(updated)
}

fn write_atomic(path: &Path, contents: &[u8]) -> Result<()> {
    let parent = path.parent().context("asoundrc path has no parent")?;
    let temporary = parent.join(format!(
        ".asoundrc.sonn-client-{}-{}.tmp",
        std::process::id(),
        stable_hash(&format!("{:?}", std::time::SystemTime::now()))
    ));
    let permissions = match fs::metadata(path) {
        Ok(metadata) => Some(metadata.permissions()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => {
            return Err(err).with_context(|| format!("reading permissions on {}", path.display()))
        }
    };
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temporary)
        .with_context(|| format!("creating {}", temporary.display()))?;
    let write_result = (|| {
        if let Some(permissions) = permissions {
            fs::set_permissions(&temporary, permissions)
                .with_context(|| format!("preserving permissions on {}", path.display()))?;
        }
        file.write_all(contents)
            .with_context(|| format!("writing {}", temporary.display()))?;
        file.sync_all()
            .with_context(|| format!("syncing {}", temporary.display()))?;
        Ok::<(), anyhow::Error>(())
    })();
    if let Err(err) = write_result {
        drop(file);
        return match fs::remove_file(&temporary) {
            Ok(()) => Err(err),
            Err(cleanup) if cleanup.kind() == std::io::ErrorKind::NotFound => Err(err),
            Err(cleanup) => Err(err.context(format!(
                "also failed to remove {}: {}",
                temporary.display(),
                cleanup
            ))),
        };
    }
    drop(file);
    if let Err(err) = fs::rename(&temporary, path) {
        return match fs::remove_file(&temporary) {
            Ok(()) => Err(err).with_context(|| format!("replacing {}", path.display())),
            Err(cleanup) if cleanup.kind() == std::io::ErrorKind::NotFound => {
                Err(err).with_context(|| format!("replacing {}", path.display()))
            }
            Err(cleanup) => Err(err).with_context(|| {
                format!(
                    "replacing {} (also failed to remove {}: {})",
                    path.display(),
                    temporary.display(),
                    cleanup
                )
            }),
        };
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn player(client_id: &str, routing: Option<OutputChannelRouting>) -> DesiredPlayer {
        DesiredPlayer {
            client_id: client_id.to_string(),
            output: Some("alsa:hw:CARD=USB,DEV=0".to_string()),
            output_channels: Some(8),
            output_type: Some(OutputType::Stereo),
            output_channel_routing: routing,
            ..DesiredPlayer::default()
        }
    }

    #[test]
    fn builds_independent_stereo_routes_into_one_shared_mixer() {
        let left = player(
            "kitchen",
            Some(OutputChannelRouting {
                left: vec![1, 3],
                right: vec![2, 4],
                mono_channel: None,
            }),
        );
        let bedroom = player(
            "bedroom",
            Some(OutputChannelRouting {
                left: vec![5],
                right: vec![6],
                mono_channel: None,
            }),
        );

        let (definitions, aliases) =
            build_definitions(&[&left, &bedroom]).expect("valid channel assignments");
        assert_eq!(aliases.len(), 2);
        assert!(definitions.contains("ttable.0.0 1"));
        assert!(definitions.contains("ttable.0.2 1"));
        assert!(definitions.contains("ttable.1.5 1"));
        assert!(definitions.contains("\n        7 7\n"));
        assert_eq!(definitions.matches("type dmix").count(), 1);
        assert_eq!(definitions.matches("type route").count(), 2);
    }

    #[test]
    fn downmixes_a_stereo_player_to_its_selected_mono_channel() {
        let mono = DesiredPlayer {
            output_type: Some(OutputType::Mono),
            ..player(
                "mono-room",
                Some(OutputChannelRouting {
                    mono_channel: Some(7),
                    ..OutputChannelRouting::default()
                }),
            )
        };
        let (definitions, aliases) =
            build_definitions(&[&mono]).expect("valid mono channel assignment");

        assert_eq!(aliases.len(), 1);
        assert!(definitions.contains("ttable.0.6 0.5"));
        assert!(definitions.contains("ttable.1.6 0.5"));
        assert!(!definitions.contains("ttable.0.6 1"));
    }

    #[test]
    fn non_direct_multichannel_output_keeps_standard_playback() {
        let standard = DesiredPlayer {
            output: Some("alsa:default".to_string()),
            output_channels: Some(8),
            output_type: Some(OutputType::Stereo),
            ..DesiredPlayer::default()
        };
        let (definitions, aliases) =
            build_definitions(&[&standard]).expect("standard output needs no channel routing");

        assert!(definitions.is_empty());
        assert!(aliases.is_empty());
    }

    #[test]
    fn rejects_shared_or_unavailable_channels() {
        let first = player(
            "kitchen",
            Some(OutputChannelRouting {
                left: vec![1],
                right: vec![2],
                mono_channel: None,
            }),
        );
        let collision = player(
            "bedroom",
            Some(OutputChannelRouting {
                left: vec![2],
                right: vec![3],
                mono_channel: None,
            }),
        );
        assert!(build_definitions(&[&first, &collision]).is_err());

        let unavailable = player(
            "office",
            Some(OutputChannelRouting {
                left: vec![1],
                right: vec![9],
                mono_channel: None,
            }),
        );
        assert!(build_definitions(&[&unavailable]).is_err());

        let duplicate_mono = DesiredPlayer {
            output_type: Some(OutputType::Mono),
            ..player(
                "mono",
                Some(OutputChannelRouting {
                    mono_channel: Some(1),
                    ..OutputChannelRouting::default()
                }),
            )
        };
        assert!(build_definitions(&[&first, &duplicate_mono]).is_err());
    }

    #[test]
    fn requires_explicit_routing_for_multichannel_and_shared_outputs() {
        let unassigned = player("kitchen", None);
        assert!(build_definitions(&[&unassigned]).is_err());

        let routed = player(
            "bedroom",
            Some(OutputChannelRouting {
                left: vec![3],
                right: vec![4],
                mono_channel: None,
            }),
        );
        assert!(build_definitions(&[&unassigned, &routed]).is_err());
    }

    #[test]
    fn managed_block_update_preserves_user_configuration() {
        let current = "pcm.!default { type plug }\n";
        let first = replace_managed_block(current, "pcm.test { type null }\n").unwrap();
        let updated = replace_managed_block(&first, "pcm.test { type plug }\n").unwrap();
        assert!(updated.starts_with(current));
        assert!(updated.contains("pcm.test { type plug }"));
        assert!(!updated.contains("type null"));
        assert_eq!(replace_managed_block(&updated, "").unwrap(), current);
    }
}
