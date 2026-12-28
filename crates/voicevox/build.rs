use protocol::Value;
use std::{env, fs, path::Path};

struct RuntimeTarget {
    name: &'static str,
    description: &'static str,
    url: &'static str,
    size: u64,
    sha256: &'static str,
    entry: &'static str,
}

fn runtime_for_target(os: &str, arch: &str) -> Option<RuntimeTarget> {
    match (os, arch) {
        ("macos", "aarch64") => Some(RuntimeTarget {
            name: "libvoicevox_onnxruntime.dylib",
            description: "macOS (Apple silicon)",
            url: "https://github.com/VOICEVOX/onnxruntime-builder/releases/download/voicevox_onnxruntime-1.23.2/voicevox_onnxruntime-osx-arm64-1.23.2.tgz",
            size: 5_697_683,
            sha256: "010bdb42fefb4ca73429c0d8d3df2cb20a3b6ca0affebac3c05dc450b9fe338d",
            entry: "voicevox_onnxruntime-osx-arm64-1.23.2/lib/libvoicevox_onnxruntime.1.23.2.dylib",
        }),
        ("macos", "x86_64") => Some(RuntimeTarget {
            name: "libvoicevox_onnxruntime.dylib",
            description: "macOS (Intel)",
            url: "https://github.com/VOICEVOX/onnxruntime-builder/releases/download/voicevox_onnxruntime-1.23.2/voicevox_onnxruntime-osx-x86_64-1.23.2.tgz",
            size: 6_616_066,
            sha256: "48d86ebd4a588e179c3e7e91741c76b5cf7606b30fd250eee2cf62857e8fca0e",
            entry: "voicevox_onnxruntime-osx-x86_64-1.23.2/lib/libvoicevox_onnxruntime.1.23.2.dylib",
        }),
        ("windows", "x86_64") => Some(RuntimeTarget {
            name: "voicevox_onnxruntime.dll",
            description: "Windows (x64)",
            url: "https://github.com/VOICEVOX/onnxruntime-builder/releases/download/voicevox_onnxruntime-1.23.2/voicevox_onnxruntime-win-x64-1.23.2.tgz",
            size: 5_414_881,
            sha256: "1bf9635d1c0ffd4e7345e0f628cecbabde65782c73c5051d52a52e7edf7ce11c",
            entry: "voicevox_onnxruntime-win-x64-1.23.2/lib/voicevox_onnxruntime.dll",
        }),
        ("linux", "x86_64") => Some(RuntimeTarget {
            name: "libvoicevox_onnxruntime.so",
            description: "Linux (x64)",
            url: "https://github.com/VOICEVOX/onnxruntime-builder/releases/download/voicevox_onnxruntime-1.23.2/voicevox_onnxruntime-linux-x64-1.23.2.tgz",
            size: 8_214_849,
            sha256: "0860cfbd5a80201b1bf95cae13ca2db8dc01f32f5674cc8193146047a9212fdb",
            entry: "voicevox_onnxruntime-linux-x64-1.23.2/lib/libvoicevox_onnxruntime.so.1.23.2",
        }),
        ("linux", "aarch64") => Some(RuntimeTarget {
            name: "libvoicevox_onnxruntime.so",
            description: "Linux (arm64)",
            url: "https://github.com/VOICEVOX/onnxruntime-builder/releases/download/voicevox_onnxruntime-1.23.2/voicevox_onnxruntime-linux-arm64-1.23.2.tgz",
            size: 7_313_378,
            sha256: "02cf370ce89c80b3ca7e0d7ab01f2bda89f9325975957e744e0cb684dd364901",
            entry: "voicevox_onnxruntime-linux-arm64-1.23.2/lib/libvoicevox_onnxruntime.so.1.23.2",
        }),
        _ => None,
    }
}

fn set_field(map: &mut Vec<(String, Value)>, key: &str, value: Value) {
    if let Some((_, existing)) = map.iter_mut().find(|(k, _)| k == key) {
        *existing = value;
    } else {
        map.push((key.to_string(), value));
    }
}

fn patch_runtime_download(descriptor: &mut Value, os: &str, arch: &str) {
    let Value::Map(root) = descriptor else {
        panic!("descriptor must be a CBOR map");
    };
    let Some((_, Value::List(slots))) = root.iter_mut().find(|(k, _)| k == "file_slots") else {
        panic!("descriptor is missing file_slots");
    };
    let Some(Value::Map(runtime_slot)) = slots
        .iter_mut()
        .find(|slot| slot.get("id").text() == Some("runtime"))
    else {
        panic!("descriptor is missing runtime file slot");
    };
    let Some((_, Value::List(downloads))) =
        runtime_slot.iter_mut().find(|(k, _)| k == "downloads")
    else {
        panic!("runtime slot is missing downloads");
    };
    let Some(Value::Map(entry)) = downloads.first_mut() else {
        panic!("runtime slot downloads is empty");
    };

    match runtime_for_target(os, arch) {
        Some(rt) => {
            set_field(entry, "name", rt.name.into());
            set_field(entry, "description", rt.description.into());
            set_field(entry, "url", rt.url.into());
            set_field(entry, "size", rt.size.into());
            set_field(entry, "sha256", rt.sha256.into());
            set_field(entry, "entry", rt.entry.into());
            set_field(entry, "unavailable", Value::Null);
        }
        None => {
            set_field(entry, "description", format!("{os} ({arch})").into());
            set_field(
                entry,
                "unavailable",
                format!("この環境 ({os}/{arch}) 向けの VOICEVOX ONNX Runtime は自動ダウンロードに対応していません").into(),
            );
        }
    }
}

fn main() {
    soraoto_plugin_build::generate("descriptor.json");

    let os = env::var("CARGO_CFG_TARGET_OS").expect("CARGO_CFG_TARGET_OS");
    let arch = env::var("CARGO_CFG_TARGET_ARCH").expect("CARGO_CFG_TARGET_ARCH");
    if os == "macos" && arch == "aarch64" {
        return;
    }

    let out_dir = env::var("OUT_DIR").expect("OUT_DIR");
    let cbor_path = Path::new(&out_dir).join("descriptor.cbor");
    let bytes = fs::read(&cbor_path).expect("read generated descriptor.cbor");
    let mut descriptor = Value::decode(&bytes).expect("decode generated descriptor.cbor");
    patch_runtime_download(&mut descriptor, &os, &arch);
    fs::write(&cbor_path, descriptor.encode()).expect("write patched descriptor.cbor");
}
