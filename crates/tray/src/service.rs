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
    pub keep_awake: bool,
    pub awake_error: Option<String>,
}

impl UiSnapshot {
    fn inactive(phase: ServerPhase, options: &Options) -> Self {
        let home = options.resolve_home().unwrap_or_else(|_| PathBuf::from("~/.soraoto_sound_server"));
        let config = server::config::Config::open(home.join("config.yaml")).ok();
        let port = options.port.or_else(|| config.as_ref().map(|c| c.port()));
        Self {
            phase,
            port,
            home,
            connections: Vec::new(),
            waiting: None,
            plugins: Vec::new(),
            sites: Vec::new(),
            keep_awake: config.is_some_and(|c| c.keep_awake()),
            awake_error: None,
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
            keep_awake: snap.keep_awake,
            awake_error: snap.awake_error,
        }
    }
}

pub enum Command {
    Start,
    Stop,
    Restart,
    ChangePort(u16),
    KeepAwake(bool),
    Rescan,
    RestartPlugin(String),
    RevokeSite(String),
    AnswerWaiting(bool),
    Shutdown(oneshot::Sender<()>),
}

pub fn spawn_supervisor(
    mut options: Options,
    mut commands: mpsc::UnboundedReceiver<Command>,
    updates: mpsc::UnboundedSender<UiSnapshot>,
) {
    elwindui::core::task::spawn_background(async move {
        let mut running: Option<RunningServer> = None;
        let mut news_rx: Option<broadcast::Receiver<server::News>> = None;
        let mut was_stopped = false;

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
                    was_stopped = false;
                    if running.is_none() {
                        start_server(&options, &mut running, &mut news_rx, &updates).await;
                    }
                }
                Command::Stop => {
                    was_stopped = true;
                    stop_server(&mut running, &mut news_rx).await;
                    send(UiSnapshot::inactive(ServerPhase::Stopped, &options));
                }
                Command::Restart => {
                    was_stopped = false;
                    stop_server(&mut running, &mut news_rx).await;
                    start_server(&options, &mut running, &mut news_rx, &updates).await;
                }
                Command::ChangePort(port) => {
                    let save_res = if let Some(server) = &running {
                        server.app.config.set_port(port).map_err(|e| e.to_string())
                    } else {
                        options
                            .resolve_home()
                            .and_then(|home| {
                                server::config::Config::open(home.join("config.yaml"))
                                    .and_then(|c| c.set_port(port))
                                    .map_err(|e| e.to_string())
                            })
                    };
                    if let Err(err) = save_res {
                        send(UiSnapshot::inactive(
                            ServerPhase::Error(format!("ポート設定の保存に失敗しました: {err}")),
                            &options,
                        ));
                        continue;
                    }
                    // Clear CLI --port override so the persisted config port takes effect.
                    options.port = None;
                    if running.is_some() || !was_stopped {
                        stop_server(&mut running, &mut news_rx).await;
                        start_server(&options, &mut running, &mut news_rx, &updates).await;
                    } else {
                        send(UiSnapshot::inactive(ServerPhase::Stopped, &options));
                    }
                }
                Command::KeepAwake(on) => match &running {
                    // The update carries the reason when the system refuses.
                    Some(server) => {
                        let saved = server.app.set_keep_awake(on);
                        let mut snap = UiSnapshot::from_running(server);
                        snap.awake_error = saved.err();
                        send(snap);
                    }
                    None => {
                        let saved = options.resolve_home().and_then(|home| {
                            server::config::Config::open(home.join("config.yaml"))
                                .and_then(|c| c.set_keep_awake(on))
                                .map_err(|e| e.to_string())
                        });
                        let mut snap = UiSnapshot::inactive(ServerPhase::Stopped, &options);
                        snap.awake_error = saved.err();
                        send(snap);
                    }
                },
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
