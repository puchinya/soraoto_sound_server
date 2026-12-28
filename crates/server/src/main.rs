//! CLI entry point for `soraoto-sound-server`.
use server::{Options, RunningServer};
use std::io::Write;

fn fail(e: impl std::fmt::Display) -> ! {
    eprintln!("{e}");
    std::process::exit(1)
}

#[tokio::main]
async fn main() {
    if std::env::args().skip(1).eq(["--licenses"]) {
        // Whoever closes the pipe has read enough.
        let _ = write!(std::io::stdout(), "{}\n{}", server::LICENSE, server::THIRD_PARTY_LICENSES);
        return;
    }
    let options = Options::parse_args(std::env::args().skip(1), false).unwrap_or_else(|e| fail(e));
    let running = RunningServer::start(options).await.unwrap_or_else(|e| fail(e));
    for plugin in running.app.plugins() {
        if plugin.state == "broken" {
            eprintln!("{}: {}", plugin.path.display(), plugin.reason);
        } else {
            eprintln!("{} {}", plugin.name, plugin.version);
        }
    }
    println!("ws://127.0.0.1:{}/v1", running.app.port);
    running.wait().await;
}
