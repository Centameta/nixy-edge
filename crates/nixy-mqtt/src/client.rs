//! Async MQTT client wrapper.

use std::time::Duration;

use rumqttc::{AsyncClient, Event, MqttOptions, Packet, QoS};
use serde::Serialize;
use tracing::{debug, error, info, warn};

use nixy_common::{EdgeError, Result};

/// MQTT connection configuration.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct MqttConfig {
    /// Broker hostname or IP address.
    pub host: String,
    /// Broker port (default: 1883, TLS: 8883).
    pub port: u16,
    /// Unique client identifier (must be unique per broker).
    pub client_id: String,
    /// Optional broker username.
    #[serde(default)]
    pub username: Option<String>,
    /// Optional broker password.
    #[serde(default)]
    pub password: Option<String>,
    /// Keep-alive interval in seconds.
    #[serde(default = "MqttConfig::default_keep_alive")]
    pub keep_alive_secs: u64,
    /// Capacity of the internal outbound message channel.
    #[serde(default = "MqttConfig::default_channel_capacity")]
    pub channel_capacity: usize,
}

impl MqttConfig {
    fn default_keep_alive() -> u64 {
        30
    }
    fn default_channel_capacity() -> usize {
        100
    }
}

/// Async MQTT client with JSON serialisation helpers.
///
/// Wraps [`rumqttc::AsyncClient`] and adds:
/// * JSON publish helpers.
/// * Structured logging via [`tracing`].
/// * Automatic reconnection (handled by the `rumqttc` event loop).
pub struct MqttClient {
    inner: AsyncClient,
}

impl MqttClient {
    /// Create a new [`MqttClient`] and return it together with the background
    /// event-loop future that must be driven by the caller.
    ///
    /// The caller should spawn the event-loop future on a Tokio task:
    ///
    /// ```rust,no_run
    /// # use nixy_mqtt::{MqttClient, MqttConfig};
    /// # async fn example() -> nixy_common::Result<()> {
    /// # let cfg = MqttConfig { host: "localhost".into(), port: 1883,
    /// #     client_id: "test".into(), username: None, password: None,
    /// #     keep_alive_secs: 30, channel_capacity: 10 };
    /// let (client, event_loop) = MqttClient::connect(&cfg)?;
    /// tokio::spawn(nixy_mqtt::client::run_event_loop(event_loop));
    /// # Ok(())
    /// # }
    /// ```
    pub fn connect(cfg: &MqttConfig) -> Result<(Self, rumqttc::EventLoop)> {
        let mut opts = MqttOptions::new(&cfg.client_id, &cfg.host, cfg.port);
        opts.set_keep_alive(Duration::from_secs(cfg.keep_alive_secs));

        if let (Some(user), Some(pass)) = (&cfg.username, &cfg.password) {
            opts.set_credentials(user, pass);
        }

        let (inner, event_loop) = AsyncClient::new(opts, cfg.channel_capacity);
        info!(
            host = %cfg.host,
            port = cfg.port,
            client_id = %cfg.client_id,
            "MQTT client created"
        );
        Ok((Self { inner }, event_loop))
    }

    /// Subscribe to a topic with QoS 1.
    ///
    /// # Errors
    /// Returns [`EdgeError::Mqtt`] if the subscription request cannot be sent.
    pub async fn subscribe(&self, topic: &str) -> Result<()> {
        self.inner
            .subscribe(topic, QoS::AtLeastOnce)
            .await
            .map_err(|e| EdgeError::Mqtt(e.to_string()))?;
        debug!(topic, "MQTT subscribed");
        Ok(())
    }

    /// Publish a raw byte payload with QoS 1 (at-least-once delivery).
    ///
    /// # Errors
    /// Returns [`EdgeError::Mqtt`] if the message cannot be enqueued.
    pub async fn publish_raw(&self, topic: &str, payload: Vec<u8>) -> Result<()> {
        self.inner
            .publish(topic, QoS::AtLeastOnce, false, payload)
            .await
            .map_err(|e| EdgeError::Mqtt(e.to_string()))?;
        debug!(topic, "MQTT published");
        Ok(())
    }

    /// Serialise `value` to JSON and publish it with QoS 1.
    ///
    /// # Errors
    /// Returns [`EdgeError::Serialization`] on JSON encoding failure or
    /// [`EdgeError::Mqtt`] if the message cannot be enqueued.
    pub async fn publish_json<T: Serialize>(&self, topic: &str, value: &T) -> Result<()> {
        let payload =
            serde_json::to_vec(value).map_err(|e| EdgeError::Serialization(e.to_string()))?;
        self.publish_raw(topic, payload).await
    }

    /// Publish with QoS 2 (exactly-once delivery) – used for OTA commands.
    ///
    /// # Errors
    /// Returns [`EdgeError::Mqtt`] if the message cannot be enqueued.
    pub async fn publish_qos2<T: Serialize>(&self, topic: &str, value: &T) -> Result<()> {
        let payload =
            serde_json::to_vec(value).map_err(|e| EdgeError::Serialization(e.to_string()))?;
        self.inner
            .publish(topic, QoS::ExactlyOnce, false, payload)
            .await
            .map_err(|e| EdgeError::Mqtt(e.to_string()))
    }
}

/// Drive the MQTT event loop, logging connection events.
///
/// This function runs forever and should be spawned as a Tokio task.
/// It handles automatic reconnection by polling the event loop continuously.
pub async fn run_event_loop(mut event_loop: rumqttc::EventLoop) {
    loop {
        match event_loop.poll().await {
            Ok(Event::Incoming(Packet::ConnAck(_))) => {
                info!("MQTT connected to broker");
            }
            Ok(Event::Incoming(Packet::Publish(p))) => {
                debug!(
                    topic = %p.topic,
                    payload_len = p.payload.len(),
                    "MQTT inbound message"
                );
            }
            Ok(Event::Incoming(Packet::Disconnect)) => {
                warn!("MQTT broker sent Disconnect");
            }
            Ok(_) => {}
            Err(e) => {
                error!(error = %e, "MQTT event loop error – will retry");
                // Back off briefly before retrying.
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        }
    }
}
