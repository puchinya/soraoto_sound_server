//! Background server supervisor bridging `server::RunningServer` and the ElwindUI UI thread.

use crate::lang::msg;
use server::{App, Options, PluginInfo, RunningServer, SiteInfo, WaitingInfo, config::Language, link::LinkInfo, traffic::Record};
use std::{path::PathBuf, sync::Arc};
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
    pub development: bool,
    pub language: Language,
    pub websocket: bool,
    pub webrtc: bool,
    pub devices: usize,
    pub sound_memory: (u64, u64),
    pub awake_error: Option<String>,
    /// Why a setting could not be kept.
    pub setting_error: Option<String>,
    pub vst3: bool,
    pub au: bool,
    pub link: LinkInfo,
    pub records: Vec<Record>,
    /// The answer to what the user asked of the broker.
    pub note: Option<String>,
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
            keep_awake: config.as_ref().is_some_and(|c| c.keep_awake()),
            development: config.as_ref().is_some_and(|c| c.development()),
            language: config.as_ref().map(|c| c.language()).unwrap_or_default(),
            websocket: config.as_ref().is_none_or(|c| c.websocket()),
            webrtc: config.as_ref().is_some_and(|c| c.webrtc()),
            devices: config.as_ref().map_or(2, |c| c.devices()),
            sound_memory: config.as_ref().map_or((500, 500), |c| c.sound_memory()),
            awake_error: None,
            setting_error: None,
            vst3: config.as_ref().is_some_and(|c| c.vst3()),
            au: config.as_ref().is_some_and(|c| c.au()),
            link: LinkInfo::default(),
            records: Vec::new(),
            note: None,
        }
    }

    fn from_running(running: &RunningServer) -> Self {
        Self::from_app(&running.app)
    }

    fn from_app(app: &App) -> Self {
        let snap = app.snapshot();
        Self {
            phase: ServerPhase::Running,
            port: Some(snap.port),
            home: snap.home,
            connections: snap.connections,
            waiting: snap.waiting,
            plugins: snap.plugins,
            sites: snap.sites,
            keep_awake: snap.keep_awake,
            development: snap.development,
            language: snap.language,
            websocket: snap.websocket,
            webrtc: snap.webrtc,
            devices: snap.devices,
            sound_memory: snap.sound_memory,
            awake_error: snap.awake_error,
            setting_error: None,
            vst3: snap.vst3,
            au: snap.au,
            link: snap.link,
            records: app.link.traffic.list(),
            note: None,
        }
    }
}

pub enum Command {
    Start,
    Stop,
    Restart,
    ChangePort(u16),
    KeepAwake(bool),
    Development(bool),
    Language(Language),
    WebSocket(bool),
    WebRtc(bool),
    Devices(usize),
    /// In MB.
    SoundMemory(u64),
    SetVst3(bool),
    SetAu(bool),
    Rescan,
    RestartPlugin(String),
    RevokeSite(String),
    AnswerWaiting(bool),
    ShowCode,
    HideCode,
    Reconnect,
    /// The user has seen the device that came in, and the advice.
    SeenPhone,
    RevokeDevice(String),
    RegisterCode(String),
    CheckRelay,
    Shutdown(oneshot::Sender<()>),
}

fn with(running: &Option<RunningServer>, f: impl FnOnce(&Arc<App>)) {
    if let Some(server) = running {
        f(&server.app);
    }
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
                            ServerPhase::Error(msg!("port-save-failed", err: err)),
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
                Command::Development(_) | Command::Language(_) | Command::WebSocket(_) | Command::WebRtc(_) | Command::Devices(_) | Command::SoundMemory(_) => {
                    let saved = match &running {
                        Some(server) => match cmd {
                            Command::Development(on) => server.app.set_development(on),
                            Command::Language(l) => server.app.config.set_language(l).map_err(|e| e.to_string()),
                            Command::WebSocket(on) => server.app.set_websocket(on),
                            Command::WebRtc(on) => server.app.set_webrtc(on),
                            Command::Devices(n) => server.app.set_devices(n),
                            Command::SoundMemory(mb) => server.app.set_sound_memory(mb),
                            _ => Ok(()),
                        },
                        None => options.resolve_home().and_then(|home| {
                            server::config::Config::open(home.join("config.yaml"))
                                .and_then(|c| match cmd {
                                    Command::Development(on) => c.set_development(on),
                                    Command::Language(l) => c.set_language(l),
                                    Command::WebSocket(on) => c.set_websocket(on),
                                    Command::WebRtc(on) => c.set_webrtc(on),
                                    Command::Devices(n) => c.set_devices(n),
                                    Command::SoundMemory(mb) => c.set_sound_memory(mb),
                                    _ => Ok(()),
                                })
                                .map_err(|e| e.to_string())
                        }),
                    };
                    let mut snap = match &running {
                        Some(server) => UiSnapshot::from_running(server),
                        None => UiSnapshot::inactive(ServerPhase::Stopped, &options),
                    };
                    snap.setting_error = saved.err();
                    send(snap);
                }
                Command::SetVst3(on) => match &running {
                    Some(server) => {
                        let (app, updates) = (server.app.clone(), updates.clone());
                        elwindui::core::task::spawn_background(async move {
                            let res = app.set_vst3(on).await;
                            let mut snap = UiSnapshot::from_app(&app);
                            snap.setting_error = res.err();
                            let _ = updates.send(snap);
                        });
                    }
                    None => {
                        let saved = options.resolve_home().and_then(|home| {
                            server::config::Config::open(home.join("config.yaml"))
                                .and_then(|c| c.set_vst3(on))
                                .map_err(|e| e.to_string())
                        });
                        let mut snap = UiSnapshot::inactive(ServerPhase::Stopped, &options);
                        snap.setting_error = saved.err();
                        send(snap);
                    }
                },
                Command::SetAu(on) => match &running {
                    Some(server) => {
                        let (app, updates) = (server.app.clone(), updates.clone());
                        elwindui::core::task::spawn_background(async move {
                            let res = app.set_au(on).await;
                            let mut snap = UiSnapshot::from_app(&app);
                            snap.setting_error = res.err();
                            let _ = updates.send(snap);
                        });
                    }
                    None => {
                        let saved = options.resolve_home().and_then(|home| {
                            server::config::Config::open(home.join("config.yaml"))
                                .and_then(|c| c.set_au(on))
                                .map_err(|e| e.to_string())
                        });
                        let mut snap = UiSnapshot::inactive(ServerPhase::Stopped, &options);
                        snap.setting_error = saved.err();
                        send(snap);
                    }
                },
                Command::Rescan => {
                    if let Some(server) = &running {
                        server.app.rescan().await;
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
                // The news of these come by themselves.
                Command::ShowCode => with(&running, |app| app.link.show_code(app)),
                Command::HideCode => with(&running, |app| {
                    if app.link.info().qr.is_some() {
                        app.link.hide_code(app);
                    }
                }),
                Command::Reconnect => with(&running, |app| app.link.reconnect(app)),
                Command::SeenPhone => with(&running, |app| app.link.seen(app)),
                Command::RevokeDevice(id) => with(&running, |app| drop(app.revoke(&id))),
                // The broker may take a while, and the rest goes on.
                Command::RegisterCode(code) => with(&running, |app| {
                    let (app, updates) = (app.clone(), updates.clone());
                    elwindui::core::task::spawn_background(async move {
                        let note = crate::phone::code_line(&app.link.register(&app, &code).await);
                        let _ = updates.send(UiSnapshot { note: Some(note), ..UiSnapshot::from_app(&app) });
                    });
                }),
                Command::CheckRelay => with(&running, |app| {
                    let (app, updates) = (app.clone(), updates.clone());
                    elwindui::core::task::spawn_background(async move {
                        let status = app.link.status(&app).await;
                        let note = if status.get("relay").text() == Some("unreachable") { msg!("broker-unreachable") } else { msg!("checked") };
                        let _ = updates.send(UiSnapshot { note: Some(note.into()), ..UiSnapshot::from_app(&app) });
                    });
                }),
                Command::Shutdown(done) => {
                    stop_server(&mut running, &mut news_rx).await;
                    let _ = done.send(());
                    break;
                }
            }
        }
    });
}
