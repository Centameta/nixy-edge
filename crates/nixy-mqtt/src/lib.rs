//! `nixy-mqtt`: MQTT client for real-time vehicle telemetry publishing.
//!
//! Uses [MQTT v3.1.1](https://docs.oasis-open.org/mqtt/mqtt/v3.1.1/mqtt-v3.1.1.html)
//! via the [`rumqttc`] crate.  The client publishes telemetry, safety events,
//! and OTA status; it subscribes to command topics so that the fleet back-end
//! can send remote commands to vehicles.
//!
//! # Topic structure
//!
//! | Direction | Topic | Payload |
//! |-----------|-------|---------|
//! | Publish   | `nixy/{vid}/telemetry/state` | [`VehicleState`] JSON |
//! | Publish   | `nixy/{vid}/telemetry/gps`   | [`GpsData`] JSON |
//! | Publish   | `nixy/{vid}/telemetry/engine`| [`EngineData`] JSON |
//! | Publish   | `nixy/{vid}/safety/events`   | Safety event JSON |
//! | Publish   | `nixy/{vid}/ota/status`      | OTA status JSON |
//! | Subscribe | `nixy/{vid}/commands/#`      | Remote commands |
//!
//! All payloads are UTF-8 JSON.  QoS 1 (at-least-once) is used for telemetry;
//! QoS 2 (exactly-once) is used for OTA commands.

pub mod client;
pub mod topics;

pub use client::{MqttClient, MqttConfig};
pub use topics::Topics;
