# Raspberry Pi deployment (planned)

Own Pi gateway service definitions and, later, the offline NixOS image and
signed OS update configuration. First deploy the gateway as a restartable
service with a persistent [Turso spool](../../docs/decisions.md#7-select-rust-components-by-milestone)
on the bench Pi. Verify transaction and restart durability on that Pi before
counting the spool as ready.
