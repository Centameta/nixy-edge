# Ubuntu server deployment (planned)

Own deployment of the fleet server on Ubuntu, including service configuration
and persistent storage provisioning. The fleet database engine remains open
in the [stack decision](../../docs/decisions.md#7-select-rust-components-by-milestone).
Any schema migrations live with the Rust storage crate, not in host provisioning.
