//! Relays the original telemetry bytes between the node and server bench keys.

use std::error::Error;

#[tokio::main(worker_threads = 1)]
async fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    let session = zenoh::open(zenoh::Config::from_env()?).await?;
    let upstream = session.declare_publisher("bench/gateway/telemetry").await?;
    // Don't signal readiness to the node until the server can receive the first reading.
    let matching = upstream.matching_listener().await?;
    if !upstream.matching_status().await?.matching() {
        eprintln!("Waiting for the fleet server to subscribe");
        while !matching.recv_async().await?.matching() {}
    }
    let nodes = session.declare_subscriber("bench/nodes/telemetry").await?;
    eprintln!("Relaying node telemetry");

    loop {
        let sample = nodes.recv_async().await?;
        upstream.put(sample.payload().clone()).await?;
    }
}
