# Ubuntu server deployment (planned)

Own deployment of the fleet server on Ubuntu, including service configuration
and persistent storage provisioning. The fleet database is SQLite, through
[`crates/storage`](../../crates/storage/README.md); see the
[stack decision](../../docs/decisions.md#7-select-rust-components-by-milestone).
Schema migrations live in that crate and run when the server opens the database,
so host provisioning only has to provide a persistent directory and its backup.
