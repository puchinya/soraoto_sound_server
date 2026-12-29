//! Descriptor and minimal stored-ZIP archive builder shared by AU and VST3 hosts.
use crate::state::STATE_SLOT;
use protocol::{Value, map};

/// Metadata used to build a `PluginDescriptorV1` for an external plugin.
#[derive(Clone, Debug)]
pub struct PluginMeta {
    pub id: String,
    pub name: String,
    pub vendor: String,
    pub version: String,
    pub format: &'static str,
}

/// Builds a `PluginDescriptorV1` CBOR value including the writable `states` slot and `open_editor` command.
pub fn build_descriptor(meta: &PluginMeta, parameters: Vec<Value>) -> Value {
    map! {
        "abi_major" => 1u32,
        "abi_minor" => 0u32,
        "id" => meta.id.as_str(),
        "vendor" => meta.vendor.as_str(),
        "name" => meta.name.as_str(),
        "version" => meta.version.as_str(),
        "kinds" => vec![Value::from("instrument")],
        "audio_buses" => vec![
            map! {
                "id" => 1u32,
                "name" => "Main Out",
                "direction" => "output",
                "role" => "main",
                "channels" => 2u32,
                "main" => true,
            },
        ],
        "event_buses" => vec![
            map! {
                "id" => 1u32,
                "name" => "Notes",
                "direction" => "input",
                "main" => true,
            },
        ],
        "renderer" => true,
        "state_targets" => vec![Value::from("song")],
        "file_slots" => vec![
            map! {
                "id" => STATE_SLOT,
                "name" => "Plugin States",
                "writable" => true,
                "extensions" => vec![Value::from("bin")],
                "max_bytes" => 64u64 << 20,
                "max_count" => 1024u64,
            },
        ],
        "commands" => vec![
            map! {
                "id" => "open_editor",
                "name" => "Open Editor",
                "description" => "Opens the native plugin editor window on the host computer.",
                "parameters" => Vec::<Value>::new(),
                "result" => "none",
                "timeout_ms" => 5000u32,
            },
        ],
        "parameters" => parameters,
    }
}

/// Builds a minimal valid stored (uncompressed) ZIP archive from `(path, bytes)` entries.
pub fn build_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();

    for &(name, data) in entries {
        let name_bytes = name.as_bytes();
        let offset = out.len() as u32;
        let crc = crc32(data);
        let size = data.len() as u32;

        // Local file header (30 bytes + name)
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(&0u16.to_le_bytes()); // method: store
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0u16.to_le_bytes()); // mod date
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes()); // compressed size
        out.extend_from_slice(&size.to_le_bytes()); // uncompressed size
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);

        // Central directory header (46 bytes + name)
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes()); // version made by
        central.extend_from_slice(&20u16.to_le_bytes()); // version needed
        central.extend_from_slice(&0u16.to_le_bytes()); // flags
        central.extend_from_slice(&0u16.to_le_bytes()); // method: store
        central.extend_from_slice(&0u16.to_le_bytes()); // mod time
        central.extend_from_slice(&0u16.to_le_bytes()); // mod date
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes()); // extra len
        central.extend_from_slice(&0u16.to_le_bytes()); // comment len
        central.extend_from_slice(&0u16.to_le_bytes()); // disk start
        central.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        central.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name_bytes);
    }

    let central_offset = out.len() as u32;
    let central_size = central.len() as u32;
    out.extend_from_slice(&central);

    // End of central directory record (22 bytes)
    let count = entries.len() as u16;
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // disk number
    out.extend_from_slice(&0u16.to_le_bytes()); // central dir disk
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&central_size.to_le_bytes());
    out.extend_from_slice(&central_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // comment len
    out
}

/// Builds a minimal placeholder `/ui/main.soraotoui` archive for headless Step 2 hosts
/// (replaced by parameter-driven UI generation in Step 3).
pub fn build_minimal_archive(meta: &PluginMeta) -> Vec<u8> {
    let ui = format!(
        "// Auto-generated minimal UI for {}\ncolumn {{\n  presets {{}}\n}}\n",
        meta.name.replace(['\r', '\n'], " ")
    );
    build_zip(&[("ui/main.soraotoui", ui.as_bytes())])
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in bytes {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_valid_stored_zip_and_descriptor() {
        let meta = PluginMeta {
            id: "au.aumu.646c7320.6170706c".into(),
            name: "DLSMusicDevice".into(),
            vendor: "Apple".into(),
            version: "1.0.0".into(),
            format: "au",
        };
        let desc = build_descriptor(&meta, Vec::new());
        assert_eq!(desc.get("id").text(), Some("au.aumu.646c7320.6170706c"));
        assert_eq!(desc.get("file_slots").list()[0].get("id").text(), Some("states"));

        let zip = build_minimal_archive(&meta);
        assert!(zip.starts_with(b"PK\x03\x04"));
        assert!(zip.windows(4).any(|w| w == b"PK\x05\x06"));
        let target = b"ui/main.soraotoui";
        assert!(zip.windows(target.len()).any(|w| w == target));
    }
}
