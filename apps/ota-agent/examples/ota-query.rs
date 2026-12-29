//! `ota-query` — bench helper that sends one Zenoh query and prints its replies.
//!
//! `bench/check-ota-agent.sh` uses this to drive the `bench/device/ota`
//! queryable (`begin`/`chunk`/`commit`, `docs/m4-signed-ota.md` §4.3.2) from a
//! shell script. Every reply payload is printed on its own line; the exit
//! status is non-zero when no reply arrives or the query fails. It is a
//! development tool only and is not part of the `ota-agent` binary.

#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::process::ExitCode;
use std::time::Duration;

const USAGE: &str = "usage: ota-query <key> <json-payload> [timeout-ms]";
const DEFAULT_TIMEOUT_MS: u64 = 2000;

#[tokio::main(worker_threads = 1)]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (key, payload, timeout_ms) = match args.as_slice() {
        [key, payload] => (key.as_str(), payload.as_str(), DEFAULT_TIMEOUT_MS),
        [key, payload, timeout] => match timeout.parse::<u64>() {
            Ok(value) if value > 0 => (key.as_str(), payload.as_str(), value),
            _ => {
                eprintln!("{USAGE}");
                return ExitCode::from(2);
            }
        },
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match run(key, payload.as_bytes(), timeout_ms).await {
        Ok(0) => {
            eprintln!("ota-query: no replies for {key}");
            ExitCode::from(1)
        }
        Ok(_) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("ota-query: {error}");
            ExitCode::from(1)
        }
    }
}

async fn run(key: &str, payload: &[u8], timeout_ms: u64) -> Result<usize, String> {
    let config = zenoh::Config::from_env().map_err(|error| error.to_string())?;
    let session = zenoh::open(config)
        .await
        .map_err(|error| error.to_string())?;
    let replies = session
        .get(key)
        .payload(payload.to_vec())
        .timeout(Duration::from_millis(timeout_ms))
        .await
        .map_err(|error| error.to_string())?;
    let mut count = 0usize;
    while let Ok(reply) = replies.recv_async().await {
        match reply.result() {
            Ok(sample) => {
                let bytes = sample.payload().to_bytes();
                println!("{}", String::from_utf8_lossy(bytes.as_ref()));
                count += 1;
            }
            Err(error) => eprintln!("ota-query: reply error: {error}"),
        }
    }
    Ok(count)
}
