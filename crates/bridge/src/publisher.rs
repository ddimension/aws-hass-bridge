//! Outgoing messages: MQTT (AWS IoT Basic Ingest) or one JSON line per message on stdout.

use crate::mqtt::MqttClient;
use ahb_protocol::{Kind, Message, ingest_topic};
use tracing::{error, warn};

#[derive(Clone)]
pub enum Publisher {
    Mqtt {
        client: MqttClient,
        thing: String,
    },
    /// `--no-mqtt`: prints `{"topic":..., "payload":...}` lines.
    Stdout {
        thing: String,
    },
    #[cfg(test)]
    Memory(
        std::sync::Arc<std::sync::Mutex<Vec<(String, Message)>>>,
        String,
    ),
}

fn kind(msg: &Message) -> Option<Kind> {
    match msg {
        Message::Response(_) => Some(Kind::Resp),
        Message::State(_) => Some(Kind::State),
        Message::Discovery(_) => Some(Kind::Disc),
        Message::Heartbeat(_) => Some(Kind::Hb),
        Message::Request(_) | Message::Account(_) => None,
    }
}

impl Publisher {
    fn thing(&self) -> &str {
        match self {
            Publisher::Mqtt { thing, .. } | Publisher::Stdout { thing } => thing,
            #[cfg(test)]
            Publisher::Memory(_, thing) => thing,
        }
    }

    /// Publishes `msg`. Returns false (after logging) if it was not sent.
    pub fn publish(&self, msg: &Message) -> bool {
        let Some(kind) = kind(msg) else {
            error!("refusing to publish a request message");
            return false;
        };
        let topic = ingest_topic(self.thing(), kind);
        let payload = match msg.to_bytes() {
            Ok(p) => p,
            Err(e) => {
                error!(%topic, "not publishing: {e}");
                return false;
            }
        };
        match self {
            Publisher::Mqtt { client, .. } => {
                let ok = client.publish(&topic, kind == Kind::Hb, payload);
                if !ok {
                    warn!(%topic, "MQTT publish queue full or closed, message dropped");
                }
                ok
            }
            Publisher::Stdout { .. } => {
                let payload = String::from_utf8_lossy(&payload);
                let topic = serde_json::Value::from(topic);
                println!(r#"{{"topic":{topic},"payload":{payload}}}"#);
                true
            }
            #[cfg(test)]
            Publisher::Memory(sink, _) => {
                if let Ok(mut s) = sink.lock() {
                    s.push((topic, msg.clone()));
                }
                true
            }
        }
    }
}
