//! `soraoto-au`: macOS Audio Unit (AU) scanner and isolated per-plugin host process.
#[cfg(target_os = "macos")]
mod au;
#[cfg(target_os = "macos")]
mod ffi;

#[cfg(target_os = "macos")]
fn main() {
    use plugin_host_common::descriptor::{build_descriptor, build_minimal_archive};
    use std::{borrow::Cow, io::Write};

    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--scan") {
        let bytes = au::scan_cbor();
        std::io::stdout().write_all(&bytes).expect("stdout");
        return;
    }

    let Some(plugin_id) = args.iter().position(|a| a == "--plugin").and_then(|i| args.get(i + 1)) else {
        eprintln!("usage: soraoto-au --scan | soraoto-au --plugin <au-id> [--describe]");
        std::process::exit(2);
    };

    let Some((_, info)) = au::find_component(plugin_id) else {
        eprintln!("soraoto-au: Audio Unit not found: {plugin_id}");
        std::process::exit(1);
    };

    let meta = info.to_plugin_meta();
    let descriptor = build_descriptor(&meta, Vec::new()).encode();
    let archive = build_minimal_archive(&meta);
    au::set_active_info(info);

    plugin::main(plugin::Program {
        descriptor: Cow::Owned(descriptor),
        archive: Cow::Owned(archive),
        make: au::make_instance,
    });
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("soraoto-au is only supported on macOS.");
    std::process::exit(1);
}
