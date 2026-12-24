//! MQTT connection to AWS IoT Core (mutual TLS, port 8883).

use crate::config::MqttSettings;
use ahb_protocol::req_filter;
use anyhow::{Context, Result, anyhow};
use rumqttc::{
    AsyncClient, Event, EventLoop, MqttOptions, Outgoing, Packet, QoS, TlsConfiguration, Transport,
};
use rustls::RootCertStore;
use std::fs::File;
use std::io::BufReader;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{info, warn};

/// What the event loop tells the service.
pub enum MqttEvent {
    /// (Re)connected and subscribed: publish everything again.
    Connected,
    /// Payload of a message on the request topic.
    Request(Vec<u8>),
    /// Connection to AWS IoT lost (retrying).
    Disconnected,
}

#[derive(Clone)]
pub struct MqttClient(AsyncClient);

impl MqttClient {
    /// Queues a publish without blocking. QoS 0 for heartbeats, QoS 1 otherwise.
    pub fn publish(&self, topic: &str, qos0: bool, payload: Vec<u8>) -> bool {
        let qos = if qos0 {
            QoS::AtMostOnce
        } else {
            QoS::AtLeastOnce
        };
        self.0.try_publish(topic, qos, false, payload).is_ok()
    }

    pub async fn disconnect(&self) {
        let _ = self.0.disconnect().await;
    }
}

pub fn tls_config(s: &MqttSettings) -> Result<rustls::ClientConfig> {
    let open = |p: &std::path::Path| {
        File::open(p)
            .map(BufReader::new)
            .with_context(|| format!("opening {}", p.display()))
    };
    let certs = rustls_pemfile::certs(&mut open(s.cert)?)
        .collect::<Result<Vec<_>, _>>()
        .context("reading certificate PEM")?;
    let key = rustls_pemfile::private_key(&mut open(s.key)?)
        .context("reading key PEM")?
        .ok_or_else(|| anyhow!("no private key found in {}", s.key.display()))?;
    let roots = RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    // uses the process-wide provider installed in main
    rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_client_auth_cert(certs, key)
        .context("client certificate and key do not match")
}

/// Connection options for IoT Core (mutual TLS, port 8883).
pub fn options(thing: &str, settings: &MqttSettings) -> Result<MqttOptions> {
    let mut opts = MqttOptions::new(thing, settings.endpoint, 8883);
    opts.set_keep_alive(Duration::from_secs(30))
        .set_clean_session(true)
        .set_max_packet_size(
            ahb_protocol::MAX_MESSAGE_BYTES + 1024,
            ahb_protocol::MAX_MESSAGE_BYTES + 1024,
        )
        .set_transport(Transport::tls_with_config(TlsConfiguration::Rustls(
            Arc::new(tls_config(settings)?),
        )));
    Ok(opts)
}

/// Creates the client and starts the event loop task. The task ends after `disconnect()`.
pub fn connect(
    thing: &str,
    settings: &MqttSettings,
    events: mpsc::Sender<MqttEvent>,
) -> Result<(MqttClient, tokio::task::JoinHandle<()>)> {
    let opts = options(thing, settings)?;
    let (client, eventloop) = AsyncClient::new(opts, 1024);
    let task = tokio::spawn(drive(client.clone(), eventloop, req_filter(thing), events));
    Ok((MqttClient(client), task))
}

async fn drive(
    client: AsyncClient,
    mut eventloop: EventLoop,
    filter: String,
    events: mpsc::Sender<MqttEvent>,
) {
    let mut backoff = Duration::from_secs(1);
    loop {
        let event = match eventloop.poll().await {
            Ok(e) => e,
            Err(e) => {
                warn!("MQTT connection error: {e}; retrying in {backoff:?}");
                let _ = events.try_send(MqttEvent::Disconnected);
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(60));
                continue;
            }
        };
        let msg = match event {
            Event::Incoming(Packet::ConnAck(_)) => {
                backoff = Duration::from_secs(1);
                info!("MQTT connected");
                if let Err(e) = client.try_subscribe(&filter, QoS::AtLeastOnce) {
                    warn!("MQTT subscribe failed: {e}");
                }
                MqttEvent::Connected
            }
            Event::Incoming(Packet::Publish(p)) => MqttEvent::Request(p.payload.to_vec()),
            Event::Outgoing(Outgoing::Disconnect) => return,
            _ => continue,
        };
        if events.send(msg).await.is_err() {
            return;
        }
    }
}
