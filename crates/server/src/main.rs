//! CLI entry point for `soraoto-sound-server`.
use server::{
    App, News, Options, RunningServer,
    link::{Broker, LinkInfo},
};
use std::{io::Write, sync::Arc};
use tokio::sync::broadcast;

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
    let (pair, code) = (options.pair, options.code.clone());
    let running = RunningServer::start(options).await.unwrap_or_else(|e| fail(e));
    for plugin in running.app.plugins() {
        if plugin.state == "broken" {
            eprintln!("{}: {}", plugin.path.display(), plugin.reason);
        } else {
            eprintln!("{} {}", plugin.name, plugin.version);
        }
    }
    println!("ws://127.0.0.1:{}/v1", running.app.port);
    let app = running.app.clone();
    if let Some(code) = code {
        match app.link.register(&app, &code).await {
            Ok(()) => eprintln!("the relay can be used"),
            Err(reason) => eprintln!("the code does not work: {reason}"),
        }
    }
    let news = app.news.subscribe();
    if pair {
        app.link.show_code(&app);
        if let Some((url, _)) = app.link.info().qr {
            println!("{}\n{url}\nThe code ends in 5 minutes.", server::link::qr_text(&url));
        }
    }
    tokio::spawn(tell(app, news));
    running.wait().await;
}

/// Says what the user has to know about devices and the broker.
async fn tell(app: Arc<App>, mut news: broadcast::Receiver<News>) {
    let mut was = LinkInfo::default();
    while !matches!(news.recv().await, Err(broadcast::error::RecvError::Closed) | Ok(News::Shutdown)) {
        let now = app.link.info();
        if now.broker != was.broker {
            match &now.broker {
                Broker::Lost(why) if !matches!(was.broker, Broker::Connecting | Broker::Lost(_)) => eprintln!("the broker is gone: {why}"),
                Broker::Replaced => eprintln!("another program uses this room now"),
                Broker::Moved => eprintln!("another sound server uses the code of the relay now"),
                _ => {}
            }
        }
        if let Some((id, name)) = now.paired.as_ref().filter(|p| was.paired.as_ref() != Some(p)) {
            eprintln!("a new device may use this server: {name} ({id})");
            if now.advise_awake {
                eprintln!("the phone cannot reach a computer that sleeps: keep_awake in config.yaml");
            }
        }
        was = now;
    }
}
