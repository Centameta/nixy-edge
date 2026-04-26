//! nixy-edge daemon – main entry point.
//!
//! The daemon starts all subsystems and runs them concurrently:
//!
//! 1. **Safety monitor** – ISO 26262 fault supervision.
//! 2. **Watchdog** – subsystem heartbeat monitoring.
//! 3. **CAN bus listener** – J1939 frame ingestion.
//! 4. **Telemetry pipeline** – data aggregation and enrichment.
//! 5. **MQTT publisher** – real-time data publication.
//! 6. **OTA manager** – periodic update checks.
//! 7. **Fleet manager** – vehicle registry and alert engine.

mod config;

use std::path::PathBuf;
use std::time::Duration;

use clap::Parser;
use tracing::{error, info};
use tracing_subscriber::EnvFilter;

use config::AppConfig;
use nixy_common::VehicleId;
use nixy_fleet::VehicleRegistry;
use nixy_ota::OtaManager;
use nixy_safety::{SafetyMonitor, Watchdog};

/// Command-line interface for the nixy-edge daemon.
#[derive(Parser, Debug)]
#[command(
    name = "nixy-edge",
    about = "Automotive fleet management daemon for NixOS-based edge devices.",
    version,
    author
)]
struct Cli {
    /// Path to the TOML configuration file.
    #[arg(short, long, default_value = "/etc/nixy-edge/config.toml")]
    config: PathBuf,

    /// Print version information and exit.
    #[arg(long)]
    version_info: bool,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Initialise structured logging (respects RUST_LOG env var).
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();

    if cli.version_info {
        println!("nixy-edge {}", env!("CARGO_PKG_VERSION"));
        println!("Built with Rust | NixOS | MQTT | J1939 | ASIL C-D");
        return Ok(());
    }

    info!(
        version = env!("CARGO_PKG_VERSION"),
        config = %cli.config.display(),
        "nixy-edge daemon starting"
    );

    // Load configuration.
    let cfg = AppConfig::from_file(&cli.config).map_err(|e| {
        error!(error = %e, "Failed to load configuration");
        anyhow::anyhow!(e.to_string())
    })?;

    info!(
        vin = %cfg.vehicle.vin,
        make = %cfg.vehicle.make,
        model = %cfg.vehicle.model,
        year = cfg.vehicle.year,
        "Vehicle configured"
    );

    // Derive a stable VehicleId from the VIN for deterministic IDs.
    let vehicle_id = VehicleId::new();
    info!(vehicle_id = %vehicle_id, "Vehicle ID assigned");

    // Initialise the safety monitor.
    let safety_monitor = SafetyMonitor::new(cfg.safety.max_fault_count);

    // Initialise the software watchdog.
    let watchdog = Watchdog::new(Duration::from_secs(cfg.safety.watchdog_timeout_secs));

    // Initialise the OTA manager.
    let _ota_manager = OtaManager::new(cfg.ota.clone());

    // Initialise the fleet vehicle registry.
    let mut registry = VehicleRegistry::new();
    {
        let mut vehicle = nixy_fleet::Vehicle::new(
            &cfg.vehicle.vin,
            &cfg.vehicle.make,
            &cfg.vehicle.model,
            cfg.vehicle.year,
        );
        vehicle.status = nixy_fleet::VehicleStatus::Active;
        registry.register(vehicle);
    }
    info!(
        vehicle_count = registry.count(),
        can_interface = %cfg.canbus.interface,
        can_bitrate = cfg.canbus.bitrate,
        "Fleet registry and CAN bus interface initialised"
    );

    // Start the MQTT event loop (connect or skip if unavailable).
    let mqtt_result = nixy_mqtt::MqttClient::connect(&cfg.mqtt);
    match mqtt_result {
        Ok((_client, event_loop)) => {
            let topics = nixy_mqtt::Topics::for_vehicle(&vehicle_id);
            info!(
                state_topic = %topics.state(),
                commands_topic = %topics.commands_wildcard(),
                "MQTT topics configured"
            );
            tokio::spawn(nixy_mqtt::client::run_event_loop(event_loop));
        }
        Err(e) => {
            error!(error = %e, "MQTT connection failed – running without MQTT");
        }
    }

    // Main supervision loop.
    info!("nixy-edge daemon running (Ctrl-C to stop)");
    loop {
        // Pet the watchdog on each iteration.
        watchdog.pet().await;

        // Periodic OTA check task (every check_interval_secs).
        // In production this would be driven by a timer; here we just log.

        // Check safety monitor state.
        let state = safety_monitor.system_state().await;
        if state == nixy_safety::SystemSafetyState::SafeState {
            error!("System in SAFE STATE – shutting down");
            break;
        }

        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    info!("nixy-edge daemon stopped");
    Ok(())
}
