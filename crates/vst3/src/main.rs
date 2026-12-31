//! `soraoto-vst3`: VST3 scanner (`--scan`), isolated bundle prober (`--probe`), and per-plugin
//! host process (`--plugin <vst-id> [--bundle <path>] [--describe]`).
mod com;
mod editor;
mod module;
mod scanner;
mod vst;

use plugin_host_common::descriptor::{build_full_descriptor, build_ui_archive};
use std::{borrow::Cow, io::Write, path::PathBuf};

fn main() {
    // Before any plugin is loaded, as it may print.
    let mut out = plugin::own_stdout();
    let args: Vec<String> = std::env::args().skip(1).collect();

    if args.iter().any(|a| a == "--scan") {
        let force = args.iter().any(|a| a == "--force");
        let cache_path = std::env::var_os("SORAOTO_SCAN_CACHE").map(PathBuf::from);
        let bytes = scanner::scan_cbor(cache_path.as_deref(), force);
        out.write_all(&bytes).expect("stdout");
        return;
    }

    if let Some(pos) = args.iter().position(|a| a == "--probe") {
        let Some(bundle) = args.get(pos + 1) else {
            eprintln!("usage: soraoto-vst3 --probe <bundle-path>");
            std::process::exit(2);
        };
        match scanner::probe_bundle_in_process(std::path::Path::new(bundle)) {
            Ok(plugins) => {
                let bytes = scanner::encode_probe_cbor(&plugins);
                out.write_all(&bytes).expect("stdout");
                return;
            }
            Err(err) => {
                eprintln!("{err}");
                std::process::exit(1);
            }
        }
    }

    let Some(plugin_id) = args.iter().position(|a| a == "--plugin").and_then(|i| args.get(i + 1)) else {
        eprintln!(
            "usage: soraoto-vst3 --scan [--force] | --probe <bundle> | --plugin <vst-id> [--bundle <path>] [--describe]"
        );
        std::process::exit(2);
    };
    let bundle_hint = args
        .iter()
        .position(|a| a == "--bundle")
        .and_then(|i| args.get(i + 1))
        .map(PathBuf::from);

    let info = match scanner::find_plugin_by_id(plugin_id, bundle_hint.as_deref()) {
        Ok(info) => info,
        Err(err) => {
            eprintln!("soraoto-vst3: {err}");
            std::process::exit(1);
        }
    };

    let details = vst::inspect_details(&info);
    let meta = info.to_plugin_meta();
    let descriptor = build_full_descriptor(&meta, &details.units, &details.params, &details.presets, &details.outputs, details.timeline).encode();
    let archive = build_ui_archive(&meta, &details.units, &details.params, &details.presets);
    vst::set_active_plugin(info, &details);

    let program = plugin::Program {
        descriptor: Cow::Owned(descriptor),
        archive: Cow::Owned(archive),
        make: vst::make_instance,
    };

    if args.iter().any(|a| a == "--describe") {
        plugin::main(program);
        return;
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        editor::run_main_loop(|| {
            std::thread::spawn(move || {
                plugin::main(program);
            });
        });
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        plugin::main(program);
    }
}
