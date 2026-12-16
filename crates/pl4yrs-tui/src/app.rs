use crate::system_client::{SystemClient, SystemCommand, SystemEvent};
use crate::{
    event::{AppEvent, Event, EventHandler},
    pl4yrs_client::{BackendCommand, BackendEvent, Pl4yrsClient},
};
use anyhow::{Error, Result};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use pl4yrs_api::system::{
    SetSsh, SettingSource, SettingsPatch, SshStatus, SystemSettings, UpdateChannel, UpdateMode,
    UpdateSettingsPatch,
};
use pl4yrs_api::updates::{InstallUpdate, RebootRequest, UpdateStatus};
use pl4yrs_api::{
    control::Volume,
    playback::{PlayerState, PlayerStatus},
};
use ratatui::DefaultTerminal;
use std::time::Duration;
#[cfg(test)]
use tokio::sync::mpsc::Receiver;
use tokio::{sync::mpsc::error::TrySendError, time::Instant};

const PENDING_COMMAND_TIMEOUT: Duration = Duration::from_secs(5);

/// Application.
#[derive(Debug)]
pub struct App {
    /// Is the application running?
    pub running: bool,
    /// Event handler.
    pub events: EventHandler,

    pub client: Pl4yrsClient,
    pub status: Option<PlayerStatus>,
    pub last_error: Option<String>,
    pub connection_status: Option<ConnectionStatus>,

    pub pending_playback: Option<PendingPlayback>,
    pub view: AppView,
    pub system_scroll: u16,
    pub terminal_size: (u16, u16),
    pub system_client: SystemClient,
    pub settings: Option<SystemSettings>,
    pub ssh: Option<SshStatus>,
    pub updates: Option<UpdateStatus>,
    pub system_error: Option<String>,
    pub system_stream_error: Option<String>,
    pub confirmation: Option<SystemConfirmation>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppView {
    Player,
    System,
}

#[derive(Debug, Clone)]
pub struct SystemConfirmation {
    pub message: String,
    pub command: SystemCommand,
}

#[derive(Debug)]
pub enum ConnectionStatus {
    Connecting,
    Connected,
    Disconnected(String),
}

#[derive(Debug, Copy, Clone)]
pub struct PendingPlayback {
    pub intent: PlayerState,
    pub base_state: PlayerState,
    pub since: Instant,
}

impl App {
    pub fn new(base_url: reqwest::Url) -> Result<App, Error> {
        let events = EventHandler::new();
        let system_client = SystemClient::start(base_url.clone(), events.sender())?;
        let pl4yrs_client = Pl4yrsClient::start(base_url, events.sender())?;

        Ok(App {
            running: true,
            events,
            client: pl4yrs_client,
            status: None,
            last_error: None,
            connection_status: None,
            pending_playback: None,
            view: AppView::Player,
            system_scroll: 0,
            terminal_size: (80, 24),
            system_client,
            settings: None,
            ssh: None,
            updates: None,
            system_error: None,
            system_stream_error: None,
            confirmation: None,
        })
    }

    /// Run the application's main loop.
    pub async fn run(mut self, mut terminal: DefaultTerminal) -> color_eyre::Result<()> {
        while self.running {
            terminal.draw(|frame| {
                self.terminal_size = (frame.area().width, frame.area().height);
                frame.render_widget(&self, frame.area());
            })?;
            match self.events.next().await? {
                Event::Tick => self.tick(),
                Event::Crossterm(event) => match event {
                    crossterm::event::Event::Key(key_event)
                        if key_event.kind == crossterm::event::KeyEventKind::Press =>
                    {
                        self.handle_key_events(key_event)?
                    }
                    _ => {}
                },
                Event::App(app_event) => match app_event {
                    AppEvent::Quit => self.quit(),
                    AppEvent::VolumeDecrease => self.volume_decrease(),
                    AppEvent::VolumeIncrease => self.volume_increase(),
                    AppEvent::TogglePlayback => self.toggle_playback(),
                },
                Event::System(event) => self.system_event(event),
                Event::Backend(backend_event) => match backend_event {
                    BackendEvent::Connecting => self.backend_connecting(),
                    BackendEvent::Connected => self.backend_connected(),
                    BackendEvent::Disconnected(message) => self.backend_disconnected(message),
                    BackendEvent::RequestFailed(message) => self.backend_failed(message),
                    BackendEvent::StatusReceived(status) => self.backend_update_status(status),
                    BackendEvent::MalformedStatus(message) => {
                        self.backend_malformed_status(message)
                    }
                },
            }
        }
        Ok(())
    }

    /// Handles the key events and updates the state of [`App`].
    pub fn handle_key_events(&mut self, key_event: KeyEvent) -> color_eyre::Result<()> {
        if matches!(key_event.code, KeyCode::Char('c' | 'C'))
            && key_event.modifiers == KeyModifiers::CONTROL
        {
            self.events.send(AppEvent::Quit);
            return Ok(());
        }
        if self.confirmation.is_some() {
            match key_event.code {
                KeyCode::Enter | KeyCode::Char('y' | 'Y') => {
                    if self.terminal_size.0 < 40 || self.terminal_size.1 < 10 {
                        self.system_error =
                            Some("Enlarge the terminal to review the confirmation".into());
                        return Ok(());
                    }
                    if let Some(confirmation) = self.confirmation.take() {
                        self.send_system_command(confirmation.command);
                    }
                }
                KeyCode::Esc | KeyCode::Char('n' | 'N') => self.confirmation = None,
                _ => {}
            }
            return Ok(());
        }
        if key_event.code == KeyCode::Tab {
            self.view = if self.view == AppView::Player {
                AppView::System
            } else {
                AppView::Player
            };
            if self.view == AppView::System {
                self.send_system_command(SystemCommand::Refresh);
            }
            return Ok(());
        }
        if self.view == AppView::System {
            self.handle_system_key(key_event.code);
            return Ok(());
        }
        match key_event.code {
            KeyCode::Esc | KeyCode::Char('q') => self.events.send(AppEvent::Quit),
            KeyCode::Char('c' | 'C') if key_event.modifiers == KeyModifiers::CONTROL => {
                self.events.send(AppEvent::Quit)
            }
            KeyCode::Char('+') => self.events.send(AppEvent::VolumeIncrease),
            KeyCode::Char('-') => self.events.send(AppEvent::VolumeDecrease),
            KeyCode::Char(' ') => self.events.send(AppEvent::TogglePlayback),
            _ => {}
        }
        Ok(())
    }

    /// Handles the tick event of the terminal.
    ///
    /// The tick event is where you can update the state of your application with any logic that
    /// needs to be updated at a fixed frame rate. E.g. polling a server, updating an animation.
    pub fn tick(&mut self) {
        if let Some(pending) = self.pending_playback
            && pending.since.elapsed() > PENDING_COMMAND_TIMEOUT
        {
            self.pending_playback = None;
            self.last_error =
                Some("No response from player - the command may not have been applied".to_owned());
        }
    }

    /// Set running to false to quit the application.
    pub fn quit(&mut self) {
        self.running = false;
    }

    pub fn system_event(&mut self, event: SystemEvent) {
        match event {
            SystemEvent::Settings(settings) => self.settings = Some(settings),
            SystemEvent::Ssh(ssh) => self.ssh = Some(ssh),
            SystemEvent::Operation(operation) => {
                self.updates
                    .get_or_insert_with(UpdateStatus::default)
                    .operation = Some(operation);
            }
            SystemEvent::Updates(updates) => {
                self.updates = Some(*updates);
                self.system_stream_error = None;
            }
            SystemEvent::Error(error) => self.system_error = Some(error),
            SystemEvent::StreamDisconnected(error) => self.system_stream_error = Some(error),
        }
    }

    fn send_system_command(&mut self, command: SystemCommand) {
        self.system_error = None;
        if let Err(error) = self.system_client.send(command) {
            self.system_error = Some(format!("System request could not be queued: {error}"));
        }
    }

    fn confirm_system(&mut self, command: SystemCommand, message: impl Into<String>) {
        self.confirmation = Some(SystemConfirmation {
            command,
            message: message.into(),
        });
    }

    fn handle_system_key(&mut self, key: KeyCode) {
        match key {
            KeyCode::Esc => self.view = AppView::Player,
            KeyCode::Up => self.system_scroll = self.system_scroll.saturating_sub(1),
            KeyCode::Down => self.system_scroll = self.system_scroll.saturating_add(1),
            KeyCode::PageUp => self.system_scroll = self.system_scroll.saturating_sub(10),
            KeyCode::PageDown => self.system_scroll = self.system_scroll.saturating_add(10),
            KeyCode::Home => self.system_scroll = 0,
            KeyCode::Char('q') => self.events.send(AppEvent::Quit),
            KeyCode::Char('g') => self.send_system_command(SystemCommand::Refresh),
            KeyCode::Char('u') => self.send_system_command(SystemCommand::Check),
            KeyCode::Char('c') => {
                if let Some(settings) = &self.settings {
                    if settings.channel_source == SettingSource::Override {
                        self.system_error =
                            Some("Release channel is pinned by a CLI/environment override".into());
                        return;
                    }
                    let channel = if settings.update.channel == UpdateChannel::Stable {
                        UpdateChannel::Prerelease
                    } else {
                        UpdateChannel::Stable
                    };
                    let patch = SettingsPatch {
                        update: UpdateSettingsPatch {
                            channel: Some(channel),
                            ..Default::default()
                        },
                    };
                    self.confirm_system(SystemCommand::Settings(patch), format!("Change release channel to {channel:?}? Image flavor is preserved and no downgrade is performed."));
                }
            }
            KeyCode::Char('a') => {
                if let Some(settings) = &self.settings {
                    let mode = if settings.update.mode == UpdateMode::Manual {
                        UpdateMode::Automatic
                    } else {
                        UpdateMode::Manual
                    };
                    let message = if mode == UpdateMode::Automatic {
                        format!(
                            "Enable automatic updates? New releases will be installed immediately, including during playback. Reboot follows {} continuous idle minutes.",
                            settings.update.idle_reboot_minutes
                        )
                    } else {
                        "Disable automatic installation/reboot? Any installation already writing finishes safely; staged updates remain available.".into()
                    };
                    self.confirm_system(
                        SystemCommand::Settings(SettingsPatch {
                            update: UpdateSettingsPatch {
                                mode: Some(mode),
                                ..Default::default()
                            },
                        }),
                        message,
                    );
                }
            }
            KeyCode::Char('+' | '-') => {
                if let Some(settings) = &self.settings {
                    let minutes = settings.update.idle_reboot_minutes;
                    let next = if key == KeyCode::Char('+') {
                        minutes.saturating_add(5).min(1440)
                    } else {
                        minutes.saturating_sub(5).max(1)
                    };
                    self.send_system_command(SystemCommand::Settings(SettingsPatch {
                        update: UpdateSettingsPatch {
                            idle_reboot_minutes: Some(next),
                            ..Default::default()
                        },
                    }));
                }
            }
            KeyCode::Char('s') => {
                if let Some(ssh) = &self.ssh {
                    let enabled = !(ssh.configured || ssh.service_state == "active");
                    let message = if enabled {
                        "Enable provisioned SSH access? A previously configured authorized public key is required."
                    } else {
                        "Disable SSH? Remote access and this TUI session may end if you are connected over SSH. Configured keys will be retained."
                    };
                    self.confirm_system(
                        SystemCommand::Ssh(SetSsh {
                            enabled,
                            confirm_disable: !enabled,
                        }),
                        message,
                    );
                }
            }
            KeyCode::Char('i' | 'I') => {
                let force = key == KeyCode::Char('I');
                if let Some(candidate) = self
                    .updates
                    .as_ref()
                    .and_then(|updates| updates.candidate.as_ref())
                {
                    let message = if force {
                        format!(
                            "Install {} and reboot, explicitly allowing interruption of playback or unknown player state?",
                            candidate.version
                        )
                    } else {
                        format!(
                            "Install {} and reboot? Active or unknown playback blocks reboot unless explicitly overridden.",
                            candidate.version
                        )
                    };
                    self.confirm_system(
                        SystemCommand::Install(InstallUpdate {
                            candidate_id: candidate.id.clone(),
                            confirm: true,
                            force,
                        }),
                        message,
                    );
                } else {
                    self.system_error =
                        Some("No compatible newer release is available; press u to check".into());
                }
            }
            KeyCode::Char('r' | 'R') => {
                let force = key == KeyCode::Char('R');
                self.confirm_system(SystemCommand::Reboot(RebootRequest { confirm: true, force }), if force { "Reboot now, explicitly allowing interruption of playback or unknown player state?" } else { "Reboot now? A verified staged update will be applied; otherwise the current system restarts. Active or unknown playback blocks this action." });
            }
            _ => {}
        }
    }

    pub fn fetch_status(&mut self) {
        self.send_backend_command(BackendCommand::FetchStatus);
    }

    fn send_backend_command(&mut self, cmd: BackendCommand) {
        match self.client.try_send(cmd) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                self.last_error =
                    Some("Too many pending requests; please try again shortly.".to_owned());
            }
            Err(TrySendError::Closed(_)) => {
                self.last_error = Some("The backend command worker is unavailable.".to_owned());
            }
        }
    }

    pub fn backend_connecting(&mut self) {
        self.connection_status = Some(ConnectionStatus::Connecting);
    }

    pub fn backend_connected(&mut self) {
        self.connection_status = Some(ConnectionStatus::Connected);
    }

    pub fn backend_disconnected(&mut self, message: String) {
        self.connection_status = Some(ConnectionStatus::Disconnected(message));
    }

    pub fn backend_failed(&mut self, message: String) {
        self.pending_playback = None;
        self.last_error = Some(message);
    }

    pub fn backend_update_status(&mut self, status: PlayerStatus) {
        if let Some(pending) = self.pending_playback
            && status.state != pending.base_state
        {
            // Player's reported state changed for some reason (could be a server command)
            self.pending_playback = None;
        }
        self.status = Some(status);
        self.last_error = None;
    }

    pub fn backend_malformed_status(&mut self, message: String) {
        self.last_error = Some(message);
    }

    pub fn volume_increase(&mut self) {
        let Some(output) = self.status.as_ref().and_then(|s| s.output.as_ref()) else {
            return;
        };
        let volume = output.group_volume.unwrap_or(output.volume);
        let volume = Volume::from_clamped(volume.saturating_add(1));
        self.set_volume(volume);
    }

    pub fn volume_decrease(&mut self) {
        let Some(output) = self.status.as_ref().and_then(|s| s.output.as_ref()) else {
            return;
        };
        let volume = output.group_volume.unwrap_or(output.volume);
        let volume = Volume::from_clamped(volume.saturating_sub(1));
        self.set_volume(volume);
    }

    fn set_volume(&mut self, volume: Volume) {
        self.send_backend_command(BackendCommand::SetVolume(volume));
    }

    pub fn toggle_playback(&mut self) {
        if self.pending_playback.is_some() {
            return;
        }

        let Some(current_state) = self.status.as_ref().map(|s| s.state) else {
            return;
        };

        let (cmd, intent) = match current_state {
            PlayerState::Playing | PlayerState::Buffering => {
                (BackendCommand::Pause, PlayerState::Paused)
            }
            _ => (BackendCommand::Play, PlayerState::Playing),
        };

        self.pending_playback = Some(PendingPlayback {
            intent,
            base_state: current_state,
            since: Instant::now(),
        });
        self.send_backend_command(cmd);
    }

    #[cfg(test)]
    pub(crate) fn for_test() -> (Self, Receiver<BackendCommand>) {
        let (client, command_rx) = Pl4yrsClient::for_test();
        (
            App {
                running: true,
                events: EventHandler::new(),
                client,
                status: None,
                last_error: None,
                connection_status: None,
                pending_playback: None,
                view: AppView::Player,
                system_scroll: 0,
                terminal_size: (80, 24),
                system_client: SystemClient::for_test().0,
                settings: None,
                ssh: None,
                updates: None,
                system_error: None,
                system_stream_error: None,
                confirmation: None,
            },
            command_rx,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn system_app() -> (App, Receiver<SystemCommand>) {
        let (mut app, _) = App::for_test();
        let (client, rx) = SystemClient::for_test();
        app.system_client = client;
        app.view = AppView::System;
        (app, rx)
    }

    fn key(app: &mut App, code: KeyCode) {
        app.handle_key_events(KeyEvent::new(code, KeyModifiers::NONE))
            .unwrap();
    }

    #[tokio::test]
    async fn force_install_requires_confirmation_and_is_not_sticky() {
        let (mut app, mut rx) = system_app();
        app.updates = Some(UpdateStatus {
            candidate: Some(pl4yrs_api::updates::UpdateCandidate {
                id: "asset-1".into(),
                version: "0.0.5".into(),
                tag: "v0.0.5".into(),
                asset_name: "system.rugixb".into(),
            }),
            ..Default::default()
        });
        key(&mut app, KeyCode::Char('I'));
        assert!(
            app.confirmation
                .as_ref()
                .unwrap()
                .message
                .contains("interruption")
        );
        assert!(rx.try_recv().is_err());
        key(&mut app, KeyCode::Esc);
        assert_eq!(app.view, AppView::System);
        assert!(app.running);
        key(&mut app, KeyCode::Char('I'));
        key(&mut app, KeyCode::Char('y'));
        assert!(matches!(
            rx.try_recv(),
            Ok(SystemCommand::Install(InstallUpdate {
                force: true,
                confirm: true,
                ..
            }))
        ));
        key(&mut app, KeyCode::Char('r'));
        key(&mut app, KeyCode::Enter);
        assert!(matches!(
            rx.try_recv(),
            Ok(SystemCommand::Reboot(RebootRequest {
                force: false,
                confirm: true
            }))
        ));
    }

    #[tokio::test]
    async fn ssh_disable_warns_and_small_terminal_cannot_confirm() {
        let (mut app, mut rx) = system_app();
        app.ssh = Some(SshStatus {
            configured: true,
            service_state: "active".into(),
            last_result: None,
        });
        key(&mut app, KeyCode::Char('s'));
        assert!(
            app.confirmation
                .as_ref()
                .unwrap()
                .message
                .contains("session may end")
        );
        app.terminal_size = (20, 5);
        key(&mut app, KeyCode::Char('y'));
        assert!(app.confirmation.is_some());
        assert!(rx.try_recv().is_err());
        app.terminal_size = (80, 24);
        key(&mut app, KeyCode::Char('y'));
        assert!(matches!(
            rx.try_recv(),
            Ok(SystemCommand::Ssh(SetSsh {
                enabled: false,
                confirm_disable: true
            }))
        ));
    }

    #[tokio::test]
    async fn channel_pin_and_automatic_mode_confirmation_are_explicit() {
        let (mut app, mut rx) = system_app();
        app.settings = Some(SystemSettings {
            update: Default::default(),
            channel_source: SettingSource::Override,
            saved_channel: None,
            config_error: None,
        });
        key(&mut app, KeyCode::Char('c'));
        assert!(app.confirmation.is_none());
        assert!(app.system_error.as_ref().unwrap().contains("pinned"));
        key(&mut app, KeyCode::Char('a'));
        assert!(
            app.confirmation
                .as_ref()
                .unwrap()
                .message
                .contains("including during playback")
        );
        key(&mut app, KeyCode::Char('y'));
        assert!(matches!(
            rx.try_recv(),
            Ok(SystemCommand::Settings(SettingsPatch {
                update: UpdateSettingsPatch {
                    mode: Some(UpdateMode::Automatic),
                    ..
                }
            }))
        ));
    }

    #[tokio::test]
    async fn system_failures_do_not_replace_player_connection_state() {
        let (mut app, _) = system_app();
        app.connection_status = Some(ConnectionStatus::Connected);
        app.system_event(SystemEvent::Error("old backend has no settings API".into()));
        assert!(matches!(
            app.connection_status,
            Some(ConnectionStatus::Connected)
        ));
        assert!(app.last_error.is_none());
    }

    use pl4yrs_api::playback::{PlayerOutput, PlayerState};
    use std::panic;

    fn status_with(state: PlayerState) -> PlayerStatus {
        PlayerStatus {
            state,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn toggle_from_paused_sends_play_and_marks_pending() {
        let (mut app, mut rx) = App::for_test();
        app.backend_update_status(status_with(PlayerState::Paused));
        app.toggle_playback();

        assert!(matches!(rx.try_recv(), Ok(BackendCommand::Play)));
        let pending = app.pending_playback.unwrap();
        assert_eq!(pending.intent, PlayerState::Playing);
        assert_eq!(pending.base_state, PlayerState::Paused);
    }

    #[tokio::test]
    async fn toggle_while_pending_sends_nothing() {
        let (mut app, mut rx) = App::for_test();
        app.backend_update_status(status_with(PlayerState::Paused));
        app.toggle_playback();
        rx.try_recv().unwrap();
        app.toggle_playback();

        assert!(rx.try_recv().is_err());
        assert!(app.pending_playback.is_some());
    }

    #[tokio::test]
    async fn state_change_releases_pending_even_if_not_the_intent() {
        let (mut app, _rx) = App::for_test();
        app.backend_update_status(status_with(PlayerState::Paused));
        app.toggle_playback();
        app.backend_update_status(status_with(PlayerState::Stopped));

        assert!(app.pending_playback.is_none());
    }

    #[tokio::test]
    async fn status_update_with_unchanged_state_keeps_pending() {
        let (mut app, _rx) = App::for_test();
        app.backend_update_status(status_with(PlayerState::Paused));
        app.toggle_playback();
        app.backend_update_status(status_with(PlayerState::Paused));

        assert!(app.pending_playback.is_some());
    }

    #[tokio::test]
    async fn request_failure_clears_pending() {
        let (mut app, _rx) = App::for_test();
        app.backend_update_status(status_with(PlayerState::Paused));
        app.toggle_playback();
        app.backend_failed("cannot reach sendspin daemon".into());

        assert!(app.pending_playback.is_none());
        assert!(app.last_error.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn pending_command_times_out() {
        let (mut app, mut rx) = App::for_test();
        app.backend_update_status(status_with(PlayerState::Paused));
        app.toggle_playback();
        rx.try_recv().unwrap();

        tokio::time::advance(Duration::from_secs(PENDING_COMMAND_TIMEOUT.as_secs() - 1)).await;
        app.tick();
        assert!(app.pending_playback.is_some());
        assert!(app.last_error.is_none());

        tokio::time::advance(Duration::from_secs(2)).await;
        app.tick();

        assert!(app.pending_playback.is_none());
        assert!(app.last_error.unwrap().contains("No response"));
    }

    #[tokio::test]
    async fn volume_unaffected_by_playback_pending() {
        let (mut app, mut rx) = App::for_test();

        app.backend_update_status(PlayerStatus {
            state: PlayerState::Paused,
            output: Some(PlayerOutput {
                volume: 42,
                group_volume: Some(42),
                ..Default::default()
            }),
            ..Default::default()
        });

        app.toggle_playback();
        assert!(matches!(rx.try_recv(), Ok(BackendCommand::Play)));

        app.volume_increase();

        match rx.try_recv() {
            Ok(BackendCommand::SetVolume(v)) => assert_eq!(v.get(), 43),
            other => panic!("expected SetVolume, got {other:?}"),
        }
    }
}
