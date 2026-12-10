//! Publishes a repeatable temperature sequence for the local fleet bench.

use std::{error::Error, time::Duration};
use wire_protocol::{Message, NodeId, Reading, RecordId, encode};

#[tokio::main(worker_threads = 1)]
async fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    let session = zenoh::open(zenoh::Config::from_env()?).await?;
    let publisher = session.declare_publisher("bench/nodes/telemetry").await?;
    let matching = publisher.matching_listener().await?;
    if !publisher.matching_status().await?.matching() {
        eprintln!("Waiting for the edge gateway to subscribe");
        while !matching.recv_async().await?.matching() {}
    }
    eprintln!("Publishing simulated STM32 readings once per second");

    let mut cadence = tokio::time::interval(Duration::from_secs(1));
    cadence.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    for sequence in 1_u128.. {
        cadence.tick().await;
        let message = Message::Telemetry(Reading {
            node: NodeId([1; 16]),
            record: RecordId(sequence.to_be_bytes()),
            temperature_centi_c: 2_000 + i16::try_from(sequence % 100)?,
        });
        let mut buffer = [0; 64];
        publisher.put(encode(&message, &mut buffer)?).await?;
    }
    Ok(())
}
