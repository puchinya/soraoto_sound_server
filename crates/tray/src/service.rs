//! Background server supervisor bridging `server::RunningServer` and the ElwindUI UI thread.

use server::{Options, PluginInfo, RunningServer, SiteInfo, WaitingInfo};
use std::path::PathBuf;
use tokio::sync::{broadcast, mpsc, oneshot};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServerPhase {
    Starting,
    Running,
    Stopped,
    Error(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiSnapshot {
    pub phase: ServerPhase,
    pub port: Option<u16>,
    pub home: PathBuf,
    pub connections: Vec<String>,
    pub waiting: Option<WaitingInfo>,
    pub plugins: Vec<PluginInfo>,
    pub sites: Vec<SiteInfo>,
}

impl UiSnapshot {
    fn inactive(phase: ServerPhase, options: &Options) -> Self {
        let home = options.resolve_home().unwrap_or_else(|_| PathBuf::from("~/.soraoto_sound_server"));
        Self {
            phase,
            port: options.port,
            home,
            connections: Vec::new(),
            waiting: None,
            plugins: Vec::new(),
            sites: Vec::new(),
        }
    }

    fn from_running(running: &RunningServer) -> Self {
        let snap = running.app.snapshot();
        Self {
            phase: ServerPhase::Running,
            port: Some(snap.port),
            home: snap.home,
            connections: snap.connections,
            waiting: snap.waiting,
            plugins: snap.plugins,
            sites: snap.sites,
        }
    }
}

pub enum Command {
    Start,
    Stop,
    Restart,
    Rescan,
    RestartPlugin(String),
    RevokeSite(String),
    AnswerWaiting(bool),
    Shutdown(oneshot::Sender<()>),
}

pub fn spawn_supervisor(
    options: Options,
    mut commands: mpsc::UnboundedReceiver<Command>,
    updates: mpsc::UnboundedSender<UiSnapshot>,
) {
    elwindui::core::task::spawn_background(async move {
        let mut running: Option<RunningServer> = None;
        let mut news_rx: Option<broadcast::Receiver<server::News>> = None;

        let send = |snap: UiSnapshot| {
            let _ = updates.send(snap);
        };

        async fn start_server(
            options: &Options,
            running: &mut Option<RunningServer>,
            news_rx: &mut Option<broadcast::Receiver<server::News>>,
            updates: &mpsc::UnboundedSender<UiSnapshot>,
        ) {
            let _ = updates.send(UiSnapshot::inactive(ServerPhase::Starting, options));
            match RunningServer::start(options.clone()).await {
                Ok(server) => {
                    *news_rx = Some(server.app.news.subscribe());
                    let _ = updates.send(UiSnapshot::from_running(&server));
                    *running = Some(server);
                }
                Err(err) => {
                    *news_rx = None;
                    *running = None;
                    let _ = updates.send(UiSnapshot::inactive(ServerPhase::Error(err), options));
                }
            }
        }

        async fn stop_server(
            running: &mut Option<RunningServer>,
            news_rx: &mut Option<broadcast::Receiver<server::News>>,
        ) {
            *news_rx = None;
            if let Some(server) = running.take() {
                server.shutdown().await;
            }
        }

        start_server(&options, &mut running, &mut news_rx, &updates).await;

        loop {
            let cmd = match news_rx.as_mut() {
                Some(rx) => {
                    tokio::select! {
                        cmd = commands.recv() => cmd,
                        ev = rx.recv() => {
                            match ev {
                                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {
                                    if let Some(server) = &running {
                                        send(UiSnapshot::from_running(server));
                                    }
                                }
                                Err(broadcast::error::RecvError::Closed) => {
                                    news_rx = None;
                                }
                            }
                            continue;
                        }
                    }
                }
                None => commands.recv().await,
            };

            let Some(cmd) = cmd else {
                stop_server(&mut running, &mut news_rx).await;
                break;
            };

            match cmd {
                Command::Start => {
                    if running.is_none() {
                        start_server(&options, &mut running, &mut news_rx, &updates).await;
                    }
                }
                Command::Stop => {
                    stop_server(&mut running, &mut news_rx).await;
                    send(UiSnapshot::inactive(ServerPhase::Stopped, &options));
                }
                Command::Restart => {
                    stop_server(&mut running, &mut news_rx).await;
                    start_server(&options, &mut running, &mut news_rx, &updates).await;
                }
                Command::Rescan => {
                    if let Some(server) = &running {
                        server.app.scan().await;
                        send(UiSnapshot::from_running(server));
                    }
                }
                Command::RestartPlugin(id) => {
                    if let Some(server) = &running {
                        let _ = server.app.restart_plugin(&id);
                        send(UiSnapshot::from_running(server));
                    }
                }
                Command::RevokeSite(origin) => {
                    if let Some(server) = &running {
                        let _ = server.app.revoke_site(&origin);
                        send(UiSnapshot::from_running(server));
                    }
                }
                Command::AnswerWaiting(allow) => {
                    if let Some(server) = &running {
                        let _ = server.app.answer_waiting(allow);
                        send(UiSnapshot::from_running(server));
                    }
                }
                Command::Shutdown(done) => {
                    stop_server(&mut running, &mut news_rx).await;
                    let _ = done.send(());
                    break;
                }
            }
        }
    });
}
