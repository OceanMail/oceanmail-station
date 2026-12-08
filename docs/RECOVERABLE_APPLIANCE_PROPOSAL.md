# Recoverable OceanMail Station appliance — proposal

Date: 2026-12-06
Status: PROPOSED — not an accepted implementation specification or authorization to begin development.

## Direction and rationale

The owner favors retaining Linux and deploying Station as a self-contained, recoverable appliance rather than a conventional mutable server. Debian minimal is the preferred baseline; Debian-based Armbian remains a candidate for ARM hardware requiring board-specific support. No distribution or hardware benchmark has established an efficiency advantage. The detailed storage and update architecture below is a proposal, not a settled decision.

Marine installations must tolerate abrupt power loss, intermittent connectivity, limited bandwidth, extended offline periods and limited technical support. Recovery should not require Internet access.

## Candidate storage layout

| Area | Purpose | Illustrative size |
| --- | --- | --- |
| Boot / EFI | Bootloader, verified boot and slot selection | 512 MiB |
| System A | Bootable OS, drivers and system services | 8 GiB |
| System B | Alternate bootable OS | 8 GiB |
| Application A | OceanMail software and application dependencies | TBD |
| Application B | Alternate OceanMail software version | TBD |
| Factory recovery | Independent bootable recovery environment and known-good installation image | 8 GiB |
| Update staging | Resumable downloads, manifests, verification and installation workspace | 8 GiB |
| Configuration | Station identity, credentials and persistent settings | 1 GiB |
| Work / data | Mailboxes, queues, databases, relay payloads and other operational state | Remaining capacity |

Sizes are examples only; measure actual image sizes, update workspace, endurance and capacity requirements before selection. Application slots may be logical versioned read-only directories rather than physical partitions. Prefer fixed GPT partitions where practical; no LVM requirement established. ARM boot layouts may differ from UEFI x86.

## OS update and rollback

System A and B are interchangeable, not permanently primary and secondary. Download into persistent staging, verify a signed manifest and payload integrity, install only to the inactive slot, and select it for a trial boot. Retain the previous known-good slot until the candidate passes bounded operational health checks. Boot attempt limits and watchdog/health failures must trigger automatic fallback. Never overwrite the active slot during an update. Test power interruptions at every transition, including boot-selection metadata writes.

A separate failed-update recovery partition is unnecessary if A/B rollback works. Independent factory recovery covers failure of both slots. Consider RAUC and Mender; neither is selected.

## Application placement

Do not mix executable software with mutable work data. Preferred candidate: independent A/B application deployments to permit small OceanMail-only updates without transferring a full OS image over a constrained link. An alternative is bundling application and OS together in each system slot, potentially using delta updates. Evaluate simplicity versus bandwidth and compatibility.

Track a compatible OS/application combination in a durable activation manifest; activate or roll back the combination consistently. Define explicit dependency/ABI constraints, including modem and radio-control software. Never assume an independently updated application works on an older OS. Database migrations must be backward-compatible or have a tested transactional recovery strategy; rollback must preserve messages and queues accepted since activation. No irreversible schema migration before a safe rollback strategy exists.

## Factory recovery

Provide an independently bootable recovery environment with its own kernel, drivers, filesystem and installation utilities, and a locally available trusted image. Protect it from routine writes; consider authenticated, explicitly authorized recovery maintenance so an aging factory image does not become an unrecoverable security or hardware compatibility liability. A permanently immutable original image versus a separately maintainable recovery image remains an open decision.

Recovery modes:
- System repair: repair boot selection and filesystems.
- System reinstall: restore system/application slots while preserving identity, configuration and data where compatible.
- Configuration reset: reset operational settings while preserving identity and user data.
- Factory reset: explicitly authorized destructive reset of user data, credentials and identity, restoring factory software. Define secure erasure and re-enrollment semantics.

Recovery must be usable offline even if both OS slots fail. Shared bootloader/storage remain possible single points of failure; supply an independent external recovery medium and backups. A recovery partition on the same SSD cannot protect against SSD failure.

## Storage and security

Candidate filesystems: FAT32 EFI where applicable; read-only ext4 and optionally dm-verity for system slots; SquashFS or verified ext4 for application/recovery images; ext4 for staging; protected encrypted ext4 (e.g. LUKS-backed, subject to key-management design) for configuration and operational data; tmpfs for appropriate temporary files. Read-only mounts alone do not guarantee immutability. Evaluate authenticated boot and signed recovery images.

Update confidentiality is not required by this proposal. SHA-256 integrity checks must be bound to an authenticated signed release manifest; hashes alone do not establish authenticity. Define signing trust roots, key rotation, offline verification, version/rollback policy, and recovery authorization. Do not embed production credentials in factory images. Preserve existing per-user key separation and offline storage security requirements; unattended boot and recovery key handling remain open.

Isolate staging, logs and payload capacity; bound logs and define retention and free-space thresholds. Resume interrupted downloads, verify completed content, reject corrupted or unauthorized packages, and avoid blocking normal communications during staging. Define safe activation scheduling and offline health checks that do not require Internet or a reachable RF peer.

## Validation before adoption

- Compare A/B system-only versus independent application slots and delta/package updates; measure bandwidth, storage and maintenance cost.
- Prototype boot selection, trial activation, health gates, watchdog and recovery on candidate x86-64 and ARM64 hardware.
- Inject power loss, corrupted packages, invalid signatures, incompatible versions, failed migrations, full disks, failed boots and dual-slot corruption.
- Verify identity, key material and queued messages survive nondestructive recovery and rollback without loss or duplication.
- Verify offline factory reset, re-enrollment, external recovery and backup restoration.
- Measure boot time, idle power, write endurance and image/update sizes; confirm hardware and modem support.

## Open decisions

Final partition count and sizing; physical versus logical application slots; bootloader and verified-boot chain; update framework and distribution policy; recovery immutability and maintenance model; encryption and unattended key access; application/OS compatibility contracts; migration and backup strategy; factory-reset authorization. No production implementation, RF testing or architecture acceptance is authorized by this document.
