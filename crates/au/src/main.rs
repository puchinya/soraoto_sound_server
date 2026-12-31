//! `soraoto-au`: macOS Audio Unit (AU) scanner and isolated per-plugin host process (with AppKit native editor support).
#[cfg(target_os = "macos")]
mod au;
#[cfg(target_os = "macos")]
mod editor;
#[cfg(target_os = "macos")]
mod ffi;

#[cfg(target_os = "macos")]
fn main() {
    use plugin_host_common::descriptor::{build_full_descriptor, build_ui_archive};
    use plugin_host_common::tempo::TimelineNeed;
    use std::{borrow::Cow, io::Write, thread};

    // Before any plugin is loaded, as it may print.
    let mut out = plugin::own_stdout();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--scan") {
        let bytes = au::scan_cbor();
        out.write_all(&bytes).expect("stdout");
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

    let details = au::inspect_details(&info);
    let meta = info.to_plugin_meta();
    // An Audio Unit cannot be asked what it needs.
    let descriptor = build_full_descriptor(&meta, &details.units, &details.params, &details.presets, &details.outputs, TimelineNeed::Position).encode();
    let archive = build_ui_archive(&meta, &details.units, &details.params, &details.presets);
    au::set_active_plugin(info, &details);

    let program = plugin::Program {
        descriptor: Cow::Owned(descriptor),
        archive: Cow::Owned(archive),
        make: au::make_instance,
    };

    // `--describe` runs headless and exits immediately without starting AppKit.
    if args.iter().any(|a| a == "--describe") {
        plugin::main(program);
        return;
    }

    // Live host mode: initialize AppKit + main-thread dispatcher FIRST, then start the pipe worker
    // so every AU lifecycle call runs on `com.apple.main-thread` from the very first instance.
    editor::run_appkit_main_loop(|| {
        thread::spawn(move || {
            plugin::main(program);
        });
    });
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("soraoto-au is only supported on macOS.");
    std::process::exit(1);
}
