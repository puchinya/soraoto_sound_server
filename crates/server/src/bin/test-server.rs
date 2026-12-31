//! The server without a screen, for the tests of this repository and of `soraoto_dsl`. It is not given out.
//!
//! It says its address in the first line of the standard output. A line `yes` or `no` in the standard input
//! answers the site that waits, and `revoke ID` takes the permission of a site or a device back. `--pair` says the address of a QR code, and `--code CODE` registers for the relay.
use server::{News, Options, RunningServer};
use std::io::{BufRead, Write};
use tokio::sync::broadcast::error::RecvError;

fn fail(e: impl std::fmt::Display) -> ! {
    eprintln!("{e}");
    std::process::exit(1)
}
/// The test may have stopped listening.
fn say(line: &str) {
    let _ = writeln!(std::io::stdout(), "{line}");
}

#[tokio::main]
async fn main() {
    let (mut pair, mut code, mut rest) = (false, None, Vec::new());
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--pair" => pair = true,
            "--code" => code = Some(args.next().unwrap_or_else(|| fail("--code CODE"))),
            _ => rest.push(a),
        }
    }
    let options = Options::parse_args(rest).unwrap_or_else(|e| fail(e));
    let running = RunningServer::start(options).await.unwrap_or_else(|e| fail(e));
    let app = running.app.clone();
    say(&format!("ws://127.0.0.1:{}/v1", app.port));

    let answers = app.clone();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            match line.trim().split_once(' ').unwrap_or((line.trim(), "")) {
                ("yes", "") => drop(answers.answer_waiting(true)),
                ("no", "") => drop(answers.answer_waiting(false)),
                ("revoke", id) if !id.is_empty() => answers.revoke(id).unwrap_or_else(|e| fail(e)),
                _ => fail(format!("yes, no or revoke ID, not {line}")),
            }
        }
    });

    if let Some(code) = code
        && let Err(reason) = app.link.register(&app, &code).await
    {
        eprintln!("the code does not work: {reason}");
    }
    let mut news = app.news.subscribe();
    if pair {
        app.link.show_code(&app);
        if let Some((url, _)) = app.link.info().qr {
            say(&url);
        }
    }
    tokio::spawn(async move {
        let mut was = None;
        while !matches!(news.recv().await, Err(RecvError::Closed) | Ok(News::Shutdown)) {
            let now = app.link.info().paired;
            if let Some((id, name)) = now.as_ref().filter(|_| now != was) {
                say(&format!("a new device may use this server: {name} ({id})"));
            }
            was = now;
        }
    });
    running.wait().await;
}
