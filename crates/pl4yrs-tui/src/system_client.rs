use crate::{event::Event, pl4yrs_client::check_response};
use anyhow::Result;
use eventsource_stream::Eventsource;
use futures::StreamExt;
use pl4yrs_api::{
    system::{SetSsh, SettingsPatch, SshStatus, SystemSettings},
    updates::{InstallUpdate, RebootRequest, UpdateOperation, UpdateStage, UpdateStatus},
};
use std::time::Duration;
use tokio::sync::mpsc;

#[derive(Debug, Clone)]
pub enum SystemCommand {
    Refresh,
    Check,
    Settings(SettingsPatch),
    Ssh(SetSsh),
    Install(InstallUpdate),
    Reboot(RebootRequest),
}

#[derive(Debug, Clone)]
pub enum SystemEvent {
    Settings(SystemSettings),
    Ssh(SshStatus),
    Updates(Box<UpdateStatus>),
    Operation(UpdateOperation),
    Error(String),
    StreamDisconnected(String),
}

#[derive(Debug)]
pub struct SystemClient {
    tx: mpsc::Sender<SystemCommand>,
    commands: tokio::task::JoinHandle<()>,
    stream: tokio::task::JoinHandle<()>,
}

impl SystemClient {
    pub fn start(base: reqwest::Url, events: mpsc::UnboundedSender<Event>) -> Result<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(60))
            .build()?;
        let (tx, mut rx) = mpsc::channel(16);
        let command_base = base.clone();
        let command_events = events.clone();
        let commands = tokio::spawn(async move {
            refresh(&http, &command_base, &command_events).await;
            while let Some(command) = rx.recv().await {
                match execute(&http, &command_base, command).await {
                    Ok(operation) => {
                        let rebooting = operation
                            .as_ref()
                            .is_some_and(|op| op.stage == UpdateStage::Rebooting);
                        if let Some(operation) = operation {
                            let _ = command_events
                                .send(Event::System(SystemEvent::Operation(operation)));
                        }
                        if !rebooting {
                            refresh(&http, &command_base, &command_events).await;
                        }
                    }
                    Err(error) => {
                        let _ = command_events
                            .send(Event::System(SystemEvent::Error(error.to_string())));
                    }
                }
            }
        });
        let stream = tokio::spawn(async move {
            let http = match reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(5))
                .read_timeout(Duration::from_secs(45))
                .build()
            {
                Ok(http) => http,
                Err(error) => {
                    let _ = events.send(Event::System(SystemEvent::Error(error.to_string())));
                    return;
                }
            };
            loop {
                let result = tokio::select! {
                    _ = events.closed() => return,
                    result = Self::receive_events(&http, &base, &events) => result,
                };
                let reason = result
                    .err()
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "Update event stream closed".into());
                if events
                    .send(Event::System(SystemEvent::StreamDisconnected(reason)))
                    .is_err()
                {
                    return;
                }
                tokio::select! {
                    _ = events.closed() => return,
                    _ = tokio::time::sleep(Duration::from_secs(5)) => {},
                }
            }
        });
        Ok(Self {
            tx,
            commands,
            stream,
        })
    }

    pub fn send(
        &self,
        command: SystemCommand,
    ) -> Result<(), mpsc::error::TrySendError<SystemCommand>> {
        self.tx.try_send(command)
    }

    async fn receive_events(
        http: &reqwest::Client,
        base: &reqwest::Url,
        events: &mpsc::UnboundedSender<Event>,
    ) -> Result<()> {
        let response = check_response(
            http.get(base.join("/system/updates/events")?)
                .header(reqwest::header::ACCEPT, "text/event-stream")
                .send()
                .await?,
        )
        .await?;
        if !response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|s| s.starts_with("text/event-stream"))
        {
            anyhow::bail!("expected an update event stream");
        }
        let stream = response.bytes_stream().eventsource();
        futures::pin_mut!(stream);
        let mut last_operation = None;
        while let Some(event) = stream.next().await {
            let event = event?;
            match serde_json::from_str::<UpdateStatus>(&event.data) {
                Ok(status) => {
                    let identity = status
                        .operation
                        .as_ref()
                        .map(|op| (op.id.clone(), op.stage));
                    let rebooted = identity != last_operation
                        && status.operation.as_ref().is_some_and(|op| {
                            matches!(op.stage, UpdateStage::Completed | UpdateStage::RolledBack)
                        });
                    last_operation = identity;
                    if events
                        .send(Event::System(SystemEvent::Updates(Box::new(status))))
                        .is_err()
                    {
                        return Ok(());
                    }
                    if rebooted {
                        let settings = async {
                            Ok::<_, anyhow::Error>(
                                check_response(
                                    http.get(base.join("/system/settings")?)
                                        .timeout(Duration::from_secs(10))
                                        .send()
                                        .await?,
                                )
                                .await?
                                .json::<SystemSettings>()
                                .await?,
                            )
                        }
                        .await;
                        emit(events, settings.map(SystemEvent::Settings));
                    }
                }
                Err(error) => {
                    let _ = events.send(Event::System(SystemEvent::Error(format!(
                        "Invalid update event: {error}"
                    ))));
                }
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn for_test() -> (Self, mpsc::Receiver<SystemCommand>) {
        let (tx, rx) = mpsc::channel(16);
        (
            Self {
                tx,
                commands: tokio::spawn(async {}),
                stream: tokio::spawn(async {}),
            },
            rx,
        )
    }
}

impl Drop for SystemClient {
    fn drop(&mut self) {
        self.commands.abort();
        self.stream.abort();
    }
}

async fn execute(
    http: &reqwest::Client,
    base: &reqwest::Url,
    command: SystemCommand,
) -> Result<Option<UpdateOperation>> {
    let is_operation = matches!(
        &command,
        SystemCommand::Install(_) | SystemCommand::Reboot(_)
    );
    let request = match command {
        SystemCommand::Refresh => return Ok(None),
        SystemCommand::Check => http.post(base.join("/system/updates/check")?),
        SystemCommand::Settings(settings) => {
            http.patch(base.join("/system/settings")?).json(&settings)
        }
        SystemCommand::Ssh(ssh) => http.put(base.join("/system/ssh")?).json(&ssh),
        SystemCommand::Install(install) => http
            .post(base.join("/system/updates/install")?)
            .json(&install),
        SystemCommand::Reboot(reboot) => http.post(base.join("/system/reboot")?).json(&reboot),
    };
    let response = check_response(request.send().await?).await?;
    if is_operation {
        if response.status() != reqwest::StatusCode::ACCEPTED {
            anyhow::bail!("expected an asynchronous operation receipt");
        }
        let operation: UpdateOperation = response.json().await?;
        if operation.id.is_empty() {
            anyhow::bail!("operation receipt is missing its ID");
        }
        Ok(Some(operation))
    } else {
        Ok(None)
    }
}

async fn refresh(
    http: &reqwest::Client,
    base: &reqwest::Url,
    events: &mpsc::UnboundedSender<Event>,
) {
    let settings = async {
        Ok::<_, anyhow::Error>(
            check_response(http.get(base.join("/system/settings")?).send().await?)
                .await?
                .json::<SystemSettings>()
                .await?,
        )
    }
    .await;
    emit(events, settings.map(SystemEvent::Settings));
    let ssh = async {
        Ok::<_, anyhow::Error>(
            check_response(http.get(base.join("/system/ssh")?).send().await?)
                .await?
                .json::<SshStatus>()
                .await?,
        )
    }
    .await;
    emit(events, ssh.map(SystemEvent::Ssh));
    let updates = async {
        Ok::<_, anyhow::Error>(
            check_response(http.get(base.join("/system/updates")?).send().await?)
                .await?
                .json::<UpdateStatus>()
                .await?,
        )
    }
    .await;
    emit(
        events,
        updates.map(|status| SystemEvent::Updates(Box::new(status))),
    );
}

fn emit(events: &mpsc::UnboundedSender<Event>, result: Result<SystemEvent>) {
    let event = result.unwrap_or_else(|error| SystemEvent::Error(error.to_string()));
    let _ = events.send(Event::System(event));
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn server<F>(
        respond: F,
    ) -> (
        reqwest::Url,
        mpsc::UnboundedReceiver<String>,
        tokio::task::JoinHandle<()>,
    )
    where
        F: Fn(&str) -> (u16, String, &'static str) + Send + Sync + 'static,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url =
            reqwest::Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        let respond = Arc::new(respond);
        let task = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let respond = respond.clone();
                let tx = tx.clone();
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    loop {
                        let mut buffer = [0; 4096];
                        let count = socket.read(&mut buffer).await.unwrap();
                        if count == 0 {
                            return;
                        }
                        request.extend_from_slice(&buffer[..count]);
                        assert!(request.len() <= 16384);
                        if let Some(end) = request.windows(4).position(|b| b == b"\r\n\r\n") {
                            let headers =
                                String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
                            let length: usize = headers
                                .lines()
                                .find_map(|line| {
                                    line.strip_prefix("content-length:")
                                        .map(|value| value.trim().parse().unwrap())
                                })
                                .unwrap_or(0);
                            if request.len() >= end + 4 + length {
                                break;
                            }
                        }
                    }
                    let request = String::from_utf8(request).unwrap();
                    let (status, body, content_type) = respond(&request);
                    let _ = tx.send(request);
                    let response = format!(
                        "HTTP/1.1 {status} Test\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                });
            }
        });
        (url, rx, task)
    }

    fn operation(stage: UpdateStage) -> UpdateOperation {
        UpdateOperation {
            id: "op-1".into(),
            stage,
            version: Some("0.0.2".into()),
            progress: None,
            error: None,
            automatic: false,
        }
    }

    #[tokio::test]
    async fn administration_transport_preserves_confirmations_and_operation_receipts() {
        let (base, mut requests, task) = server(|request| {
            let stage = if request.starts_with("POST /system/reboot ") {
                Some(UpdateStage::Rebooting)
            } else if request.starts_with("POST /system/updates/install ") {
                Some(UpdateStage::Installing)
            } else {
                None
            };
            (
                if stage.is_some() { 202 } else { 200 },
                stage
                    .map(|stage| serde_json::to_string(&operation(stage)).unwrap())
                    .unwrap_or_else(|| "{}".into()),
                "application/json",
            )
        })
        .await;
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let cases = [
            (
                SystemCommand::Settings(SettingsPatch {
                    update: pl4yrs_api::system::UpdateSettingsPatch {
                        channel: Some(pl4yrs_api::system::UpdateChannel::Prerelease),
                        ..Default::default()
                    },
                }),
                "PATCH /system/settings ",
                json!({"update":{"channel":"prerelease","mode":null,"idle_reboot_minutes":null}}),
            ),
            (
                SystemCommand::Ssh(SetSsh {
                    enabled: false,
                    confirm_disable: true,
                }),
                "PUT /system/ssh ",
                json!({"enabled":false,"confirm_disable":true}),
            ),
            (
                SystemCommand::Install(InstallUpdate {
                    candidate_id: "candidate-1".into(),
                    confirm: true,
                    force: true,
                }),
                "POST /system/updates/install ",
                json!({"candidate_id":"candidate-1","confirm":true,"force":true}),
            ),
            (
                SystemCommand::Reboot(RebootRequest {
                    confirm: true,
                    force: false,
                }),
                "POST /system/reboot ",
                json!({"confirm":true,"force":false}),
            ),
        ];
        for (command, route, expected) in cases {
            let receipt = execute(&http, &base, command).await.unwrap();
            let request = requests.recv().await.unwrap();
            assert!(request.starts_with(route));
            let payload: serde_json::Value =
                serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
            assert_eq!(payload, expected);
            assert_eq!(receipt.is_some(), route.starts_with("POST"));
            if let Some(receipt) = receipt {
                assert_eq!(receipt.id, "op-1");
            }
        }
        task.abort();
    }

    #[tokio::test]
    async fn stream_reconnects_after_reboot_and_delivers_authoritative_completion() {
        let streams = Arc::new(AtomicUsize::new(0));
        let count = streams.clone();
        let (base, _, task) = server(move |request| {
            if request.starts_with("GET /system/settings ") {
                return (200, json!({"update":{"channel":"stable","mode":"manual","idle_reboot_minutes":30},"channel_source":"default","saved_channel":null,"config_error":null}).to_string(), "application/json");
            }
            if request.starts_with("GET /system/ssh ") { return (200, json!({"configured":false,"service_state":"inactive","last_result":null}).to_string(), "application/json"); }
            let is_stream = request.starts_with("GET /system/updates/events ");
            let seen = if is_stream { count.fetch_add(1, Ordering::SeqCst) + 1 } else { count.load(Ordering::SeqCst) };
            let status = UpdateStatus { operation: Some(operation(if seen >= 2 { UpdateStage::Completed } else { UpdateStage::Rebooting })), ..Default::default() };
            let json = serde_json::to_string(&status).unwrap();
            if is_stream { (200, format!("data: {json}\n\n"), "text/event-stream") } else { (200, json, "application/json") }
        }).await;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let client = SystemClient::start(base, tx).unwrap();
        let mut rebooting = false;
        let mut disconnected = false;
        tokio::time::timeout(Duration::from_secs(15), async {
            while let Some(event) = rx.recv().await {
                match event {
                    Event::System(SystemEvent::Updates(status)) => {
                        match status.operation.as_ref().map(|op| op.stage) {
                            Some(UpdateStage::Rebooting) => rebooting = true,
                            Some(UpdateStage::Completed) => break,
                            _ => {}
                        }
                    }
                    Event::System(SystemEvent::StreamDisconnected(_)) => disconnected = true,
                    Event::System(SystemEvent::Error(error)) => {
                        panic!("unexpected administration error: {error}")
                    }
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        assert!(rebooting && disconnected);
        assert!(streams.load(Ordering::SeqCst) >= 2);
        drop(client);
        task.abort();
    }
}
