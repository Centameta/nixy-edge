//! MQTT topic name builder.
//!
//! All topic paths follow the pattern `nixy/{vehicle_id}/{category}/{name}`.

/// Topic-name builder for a specific vehicle.
#[derive(Debug, Clone)]
pub struct Topics {
    prefix: String,
}

impl Topics {
    /// Create a topic builder for the given vehicle identifier.
    pub fn for_vehicle(vehicle_id: impl std::fmt::Display) -> Self {
        Self {
            prefix: format!("nixy/{vehicle_id}"),
        }
    }

    /// Full vehicle state snapshot topic.
    #[must_use]
    pub fn state(&self) -> String {
        format!("{}/telemetry/state", self.prefix)
    }

    /// GPS telemetry topic.
    #[must_use]
    pub fn gps(&self) -> String {
        format!("{}/telemetry/gps", self.prefix)
    }

    /// Engine telemetry topic.
    #[must_use]
    pub fn engine(&self) -> String {
        format!("{}/telemetry/engine", self.prefix)
    }

    /// Fuel telemetry topic.
    #[must_use]
    pub fn fuel(&self) -> String {
        format!("{}/telemetry/fuel", self.prefix)
    }

    /// Driver behaviour events topic.
    #[must_use]
    pub fn driver_events(&self) -> String {
        format!("{}/telemetry/driver_events", self.prefix)
    }

    /// Safety events topic.
    #[must_use]
    pub fn safety_events(&self) -> String {
        format!("{}/safety/events", self.prefix)
    }

    /// OTA status topic.
    #[must_use]
    pub fn ota_status(&self) -> String {
        format!("{}/ota/status", self.prefix)
    }

    /// Wildcard subscription topic for inbound commands.
    #[must_use]
    pub fn commands_wildcard(&self) -> String {
        format!("{}/commands/#", self.prefix)
    }

    /// Specific command topic.
    #[must_use]
    pub fn command(&self, name: &str) -> String {
        format!("{}/commands/{name}", self.prefix)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn topic_structure() {
        let t = Topics::for_vehicle("test-vehicle-id");
        assert_eq!(t.state(), "nixy/test-vehicle-id/telemetry/state");
        assert_eq!(t.gps(), "nixy/test-vehicle-id/telemetry/gps");
        assert_eq!(t.safety_events(), "nixy/test-vehicle-id/safety/events");
        assert_eq!(t.ota_status(), "nixy/test-vehicle-id/ota/status");
        assert_eq!(
            t.commands_wildcard(),
            "nixy/test-vehicle-id/commands/#"
        );
        assert_eq!(
            t.command("ota_trigger"),
            "nixy/test-vehicle-id/commands/ota_trigger"
        );
    }
}
