use std::sync::Arc;
use std::time::Duration;

use actlet::prelude::*;
use eventsource_client::Client;
use eventsource_client::ClientBuilder;
use eventsource_client::SSE;
use futures::StreamExt;
use launchdarkly_sdk_transport::HyperTransport;

use crate::config::RemoteOnairProgramTrackerConfig;
use crate::epg::EpgProgram;
use crate::epg::QueryProgram;
use crate::epg::QueryService;
use crate::models::MirakurunProgram;
use crate::models::ServiceId;
use crate::web::WebOnairProgram;

use super::OnairProgramChanged;

pub struct RemoteTracker<E>(Arc<Inner<E>>);

impl<E> RemoteTracker<E> {
    pub fn new(
        name: String,
        config: Arc<RemoteOnairProgramTrackerConfig>,
        epg: E,
        emitter: Emitter<OnairProgramChanged>,
    ) -> Self {
        RemoteTracker(Arc::new(Inner {
            name,
            config,
            epg,
            emitter,
        }))
    }
}

// actor

#[async_trait]
impl<E> Actor for RemoteTracker<E>
where
    E: Clone + Send + Sync + 'static,
    E: Call<QueryProgram>,
    E: Call<QueryService>,
{
    async fn started(&mut self, ctx: &mut Context<Self>) {
        tracing::debug!(tracker.name = self.0.name, "Started");
        let tracker = self.0.clone();
        ctx.spawn_task(async move { tracker.run().await });
    }

    async fn stopping(&mut self, _ctx: &mut Context<Self>) {
        tracing::debug!(tracker.name = self.0.name, "Stopping...");
    }

    async fn stopped(&mut self, _ctx: &mut Context<Self>) {
        tracing::debug!(tracker.name = self.0.name, "Stopped");
    }
}

// helpers

struct Inner<E> {
    name: String,
    config: Arc<RemoteOnairProgramTrackerConfig>,
    epg: E,
    emitter: Emitter<OnairProgramChanged>,
}

impl<E> Inner<E>
where
    E: Clone + Send + Sync + 'static,
    E: Call<QueryProgram>,
    E: Call<QueryService>,
{
    async fn run(&self) {
        loop {
            self.process_events().await;
            tracing::debug!(tracker.name = self.name, "Reconnect after 10s");
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
    }

    async fn process_events(&self) {
        let Some(client) = self.build_client() else {
            return;
        };
        let mut es = client.stream();
        while let Some(event) = es.next().await {
            match event {
                Ok(SSE::Connected(_)) => {
                    tracing::debug!(tracker.name = self.name, "EventSource opened");
                }
                Ok(SSE::Comment(_)) => {}
                Ok(SSE::Event(message)) => {
                    if message.event_type != "onair.program-changed" {
                        continue;
                    }
                    tracing::debug!(tracker.name = self.name, "Message arrived");
                    let service_id = match parse_message_data(&message.data) {
                        Ok(service_id) => service_id,
                        Err(err) => {
                            tracing::error!(
                                %err,
                                tracker.name = self.name,
                                message.data,
                                "Failed to parse JSON",
                            );
                            continue;
                        }
                    };
                    match self.epg.call(QueryService { service_id }).await {
                        Ok(Ok(_)) => (), // found in EPG
                        _ => continue,
                    }
                    let onair_program = match self.fetch_onair_program(service_id).await {
                        Ok(onair_program) => onair_program,
                        Err(err) => {
                            tracing::error!(
                                %err,
                                tracker.name = self.name,
                                %service_id,
                                "Failed to fetch on-air program",
                            );
                            continue;
                        }
                    };
                    self.emit(onair_program).await;
                }
                Err(err) => {
                    tracing::debug!(
                        %err,
                        tracker.name = self.name,
                        "Error, close EventSource",
                    );
                    return;
                }
            }
        }
    }

    fn build_client(&self) -> Option<impl Client> {
        let url = self.config.events_url().to_string();
        let transport = match HyperTransport::builder()
            .connect_timeout(Duration::from_secs(10))
            .build_http()
        {
            Ok(transport) => transport,
            Err(err) => {
                tracing::error!(
                    %err,
                    tracker.name = self.name,
                    "Failed to build HyperTransport",
                );
                return None;
            }
        };
        match ClientBuilder::for_url(&url) {
            Ok(builder) => Some(builder.build_with_transport(transport)),
            Err(err) => {
                tracing::error!(%err, tracker.name = self.name, "Invalid SSE URL");
                None
            }
        }
    }

    async fn emit(&self, onair_program: WebOnairProgram) {
        if !self.config.matches(onair_program.service_id) {
            return;
        }

        if onair_program.is_empty() {
            // In this case, we cannot get TSID from MirakurunProgram.
            // It's needed for creating ServiceId.
            tracing::debug!(
                tracker.name = self.name,
                "No program contained in WebOnairProgram",
            );
            return;
        }

        let msg = OnairProgramChanged {
            service_id: onair_program.service_id(),
            current: self.convert_program(onair_program.current).await,
            next: self.convert_program(onair_program.next).await,
        };
        self.emitter.emit(msg).await;
    }

    // MirakurunProgram is not compatible with EpgProgram.
    // Some of information might be lost...
    //
    // The same situation occurs when fetching on-air program information from
    // web endpoints that broadcasters provide, such as NHK's Now On Air API
    // (ver.2).
    async fn convert_program(&self, program: Option<MirakurunProgram>) -> Option<Arc<EpgProgram>> {
        let program = program?;
        let program_id = program.id;
        let mut converted = EpgProgram::new(program_id);
        converted.start_at = program.start_at;
        converted.duration = program.duration;
        converted.scrambled = !program.is_free;
        converted.name = program.name;
        converted.description = program.description;
        converted.extended = program.extended;
        converted.genres = program.genres;
        // Supplement properties with information in EPG.
        if let Ok(Ok(epg)) = self.epg.call(QueryProgram { program_id }).await {
            let check: MirakurunProgram = epg.clone().into();
            if program.video != check.video {
                tracing::debug!(
                    tracker.name = self.name,
                    %program.id,
                    maybe_lost = "program.video",
                );
            }
            converted.video = epg.video;
            if program.audio != check.audio || program.audios != check.audios {
                tracing::debug!(
                    tracker.name = self.name,
                    %program.id,
                    maybe_lost = "program.audios",
                );
            }
            converted.audios = epg.audios;
            if program.series != check.series {
                tracing::debug!(
                    tracker.name = self.name,
                    %program.id,
                    maybe_lost = "program.series",
                );
            }
            converted.series = epg.series;
            if program.related_items != check.related_items {
                tracing::debug!(
                    tracker.name = self.name,
                    %program.id,
                    maybe_lost = "program.event_group",
                );
            }
            converted.event_group = epg.event_group;
        }
        Some(Arc::new(converted))
    }

    async fn fetch_onair_program(&self, service_id: ServiceId) -> reqwest::Result<WebOnairProgram> {
        reqwest::get(self.config.onair_url_of(service_id))
            .await?
            .json::<WebOnairProgram>()
            .await
    }
}

fn parse_message_data(data: &str) -> Result<ServiceId, serde_json::Error> {
    use crate::events::OnairProgramChanged;
    let event: OnairProgramChanged = serde_json::from_str(data)?;
    Ok(event.service_id)
}

impl RemoteOnairProgramTrackerConfig {
    pub fn matches(&self, service_id: ServiceId) -> bool {
        if !self.services.is_empty() && !self.services.contains(&service_id) {
            return false;
        }
        if !self.excluded_services.is_empty() && self.excluded_services.contains(&service_id) {
            return false;
        }
        true
    }
}

impl WebOnairProgram {
    fn is_empty(&self) -> bool {
        self.current.is_none() && self.next.is_none()
    }

    fn service_id(&self) -> ServiceId {
        if let Some(ref program) = self.current {
            program.id.into()
        } else if let Some(ref program) = self.next {
            program.id.into()
        } else {
            unreachable!()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use maplit::hashset;
    use std::io::ErrorKind;
    use test_log::test;
    use tokio::io::AsyncReadExt;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;
    use tokio::time::timeout;

    macro_rules! config {
        ($url:expr) => {
            RemoteOnairProgramTrackerConfig {
                url: $url.parse().unwrap(),
                ..Default::default()
            }
        };
    }

    #[test]
    fn test_config_matches() {
        let mut config = config!("http://dummy/");
        assert!(config.matches((1, 1).into()));
        assert!(config.matches((1, 2).into()));

        config.services = hashset![(1, 1).into()];
        assert!(config.matches((1, 1).into()));
        assert!(!config.matches((1, 2).into()));

        config.excluded_services = hashset![(1, 1).into()];
        assert!(!config.matches((1, 1).into()));
        assert!(!config.matches((1, 2).into()));
    }

    async fn spawn_sse_bom_server(chunks: Vec<Vec<u8>>) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut buf = [0u8; 2048];
            let _ = socket.read(&mut buf).await;

            let headers = concat!(
                "HTTP/1.1 200 OK\r\n",
                "Content-Type: text/event-stream\r\n",
                "Cache-Control: no-cache\r\n",
                "Connection: close\r\n",
                "\r\n",
            );
            if socket.write_all(headers.as_bytes()).await.is_err() {
                return;
            }

            for chunk in chunks {
                if socket.write_all(&chunk).await.is_err() {
                    break;
                }
                let _ = socket.flush().await;
            }
            let _ = socket.shutdown().await;
        });

        addr
    }

    #[tokio::test]
    async fn test_sse_bom_does_not_panic_and_parses_event() {
        // Verify that a UTF-8 BOM split across 1-byte chunks does not panic
        // and that the following SSE event is still parsed.
        let payload = concat!(
            "event: onair.program-changed\n",
            "data: {\"serviceId\":1}\n",
            "\n",
        );
        let mut body = Vec::new();
        body.extend_from_slice(b"\xEF\xBB\xBF");
        body.extend_from_slice(payload.as_bytes());

        let chunks = body.chunks(1).map(|c| c.to_vec()).collect();
        let addr = spawn_sse_bom_server(chunks).await;
        let url = format!("http://{addr}/events");

        let transport = HyperTransport::builder()
            .connect_timeout(Duration::from_secs(10))
            .build_http()
            .unwrap();
        let client = ClientBuilder::for_url(&url)
            .unwrap()
            .build_with_transport(transport);

        let (tx, mut rx) = mpsc::channel(4);
        let handle = tokio::spawn(async move {
            let mut es = client.stream();
            while let Some(event) = es.next().await {
                match event {
                    Ok(SSE::Event(message)) => {
                        let _ = tx.send((message.event_type, message.data)).await;
                    }
                    Ok(SSE::Connected(_)) | Ok(SSE::Comment(_)) => {}
                    Err(err) => {
                        let _ = tx.send((String::from("__error__"), err.to_string())).await;
                        break;
                    }
                }
            }
        });

        let received = timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("timed out waiting for SSE event")
            .expect("stream closed before receiving event");

        assert_eq!(received.0, "onair.program-changed");
        assert_eq!(received.1, r#"{"serviceId":1}"#);

        let join_res = timeout(Duration::from_secs(5), handle)
            .await
            .expect("stream task hung after EOF");
        assert!(join_res.is_ok(), "stream task panicked on BOM input");
    }

    #[tokio::test]
    async fn test_sse_bom_only_prefix_before_eof_does_not_panic() {
        // Verify that EOF right after a BOM prefix exits cleanly without panicking.
        let addr = spawn_sse_bom_server(vec![vec![0xEF], vec![0xBB], vec![0xBF]]).await;
        let url = format!("http://{addr}/events");

        let transport = HyperTransport::builder()
            .connect_timeout(Duration::from_secs(10))
            .build_http()
            .unwrap();
        let client = ClientBuilder::for_url(&url)
            .unwrap()
            .build_with_transport(transport);

        let mut es = client.stream();
        let mut saw_error = false;
        while let Some(event) = timeout(Duration::from_secs(5), es.next())
            .await
            .expect("timed out on BOM-only stream")
        {
            if event.is_err() {
                saw_error = true;
                break;
            }
        }
        let _ = saw_error;
    }

    #[test]
    fn test_parse_message_data_rejects_invalid_json() {
        let err = parse_message_data("not-json").unwrap_err();
        assert!(err.is_syntax() || err.is_data() || err.is_eof());
        let _ = ErrorKind::InvalidData;
    }
}
