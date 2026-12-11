# Deployment profiles and assurance

The local bench is a development tool. It does not qualify hardware, certify
a product, or establish that a deployment is safe. Evaluate each product
variant against its intended function, installation, jurisdiction, and
customer requirements. Record requirements and evidence before making claims.

## Environment and installation

| Candidate deployment | Conditions to assess |
| --- | --- |
| Vehicle cabin | Installation location, heat soak, vibration, supply transients, EMC, and whether the device can affect vehicle functions. |
| Ship or offshore installation | Salt corrosion, condensation, spray or flooding, vibration, power quality, and applicable flag, class, or operator requirements. Assess hazardous-area rules only where the installation is classified. |
| Wind turbine | Temperature cycles, vibration, lightning and surge exposure, access for maintenance, and separation from turbine control and protection systems. |
| Forest or remote outdoor site | Rain, dust, UV, condensation, temperature extremes, limited power and connectivity, and service access. |
| Other indoor sites | Local temperature, humidity, dust, cleaning or washdown, wiring, and access. Indoor does not necessarily mean a controlled environment. |

Set measurable limits for the selected installation. Evaluate enclosure,
connectors, cable glands, mounting, and cooling in the installed
configuration, not just as individual parts.

## Sensor workloads

The gateway may ingest scalar readings, events, or high-rate streams from
cameras, lidar, and radar. Don't put raw frames or point clouds into the
bench temperature message. Describe each source's payload format, rate,
timing and synchronization needs, and expected offline behavior. For larger
streams, decide whether to process locally, upload summaries, or retain
selected raw captures. Define bandwidth and storage budgets, behavior under
overload, and privacy and retention rules before recording or uploading
data. Loss of raw captures must not silently block other telemetry.

## Standards applicability

These are reference points for review, not a universal checklist or a claim
of conformity. Confirm applicable editions, contractual requirements, and
acceptance evidence for each profile.

| Reference | What it covers |
| --- | --- |
| **IP65 ([IEC 60529](https://webstore.iec.ch/en/publication/2452))** | An enclosure ingress rating: dust-tight and protected against water jets. A candidate where exposure warrants it. It does not establish immersion, salt corrosion, or EMC performance. |
| **[ISO 9001](https://www.iso.org/iso-9001-quality-management.html)** | An organization's quality management system. It is not a product safety or enclosure rating. |
| **[ISO 26262](https://www.iso.org/standard/68383.html)** | Functional safety for safety-related electrical/electronic systems in road vehicles. Assess the intended function and integration; cabin placement alone does not determine applicability or ASIL. |
| **Cybersecurity references** | Evaluate [ISO/SAE 21434](https://www.iso.org/standard/70918.html) for relevant road-vehicle programs and IEC 62443 for applicable industrial automation and control deployments. Other sector and customer requirements may apply. |

Define trust boundaries, device and operator identities, command permissions,
update integrity and recovery, and vulnerability response. Keep monitoring
and advisory analytics outside safety control loops unless a product has
explicitly scoped and assessed that safety function. Define what the system
does when data is missing, stale, or invalid; losing a network path is not
proof that equipment is off or safe.

## Release evidence

For a field pilot or release, record the intended use and exclusions, exact
hardware and software revisions, applicable requirements and their owners,
and how each requirement is verified. Link relevant hazard and threat
assessments, test reports, and any required approvals. Use simulation for
repeatable fault tests and real hardware or qualified testing for claims
that depend on installation, physical exposure, or certification.
