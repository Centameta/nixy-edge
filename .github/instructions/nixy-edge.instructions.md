---
description: Nixy Edge architecture decisions and bench workflow
applyTo: '**'
---

# Working on Nixy Edge

- Read the [decision log](../../docs/decisions.md) for architectural choices,
  the [roadmap](../../docs/architecture.md) for scope and acceptance criteria,
  and the [development guide](../../docs/development.md) for checks.
- Change only the packages needed to prove the requested behavior. Keep the
  shared wire codec `no_std` and keep deployment config out of executable
  packages. Don't register empty source placeholders as Cargo members.
- Keep field links and gateway uplinks independent. Add protocol-specific
  handling at the adapter boundary; don't require all sensors to speak Zenoh.
- For field hardware or deployment changes, check the
  [deployment profiles guide](../../docs/deployment-profiles.md). Treat
  standards as profile-specific until applicability and evidence are recorded.
- Distinguish a passing local smoke check from a running dashboard or a
  completed deployment milestone. If a change supersedes a decision, update
  the log with the replacement and its reason.
