//! Relays the original telemetry bytes between the node and server bench keys.

use std::error::Error;

#[tokio::main(worker_threads = 1)]
async fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    let session = zenoh::open(zenoh::Config::from_env()?).await?;
    // Accept node telemetry before an upstream subscriber exists so collection
    // does not depend on the fleet server being reachable at gateway startup.
    let nodes = session.declare_subscriber("bench/nodes/telemetry").await?;
    let upstream = session.declare_publisher("bench/gateway/telemetry").await?;
    eprintln!("Relaying node telemetry");

    let mut dropping = false;
    loop {
        let sample = nodes.recv_async().await?;
        if upstream.matching_status().await?.matching() {
            if dropping {
                eprintln!("Fleet server subscribed; forwarding node telemetry again");
                dropping = false;
            }
            upstream.put(sample.payload().clone()).await?;
        } else if !dropping {
            eprintln!(
                "No fleet server subscribed to bench/gateway/telemetry; dropping node telemetry until the uplink is ready"
            );
            dropping = true;
        }
    }
}
