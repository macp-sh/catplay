---
name: Bug report
about: Report a CarPlay, UI, or hardware issue on the U2AC beta
title: "[U2AC] "
labels: bug
---

## Environment
- **Car & year:** (e.g. VW Golf Mk7.5 2019)
- **Head unit:** (e.g. MIB2 / MIB2.5)
- **iOS version:** (e.g. iOS 27.x)
- **Release version / commit:** (from the GitHub release you flashed)
- **Dongle hardware (run `carlinkit_otalib` over SSH, or see `flash.log` on the install USB stick):**
  - SoC / Radio: (e.g. i.MX6UL / BCM4358)
  - HAB / Flash layout: (e.g. `closed (Carlinkit SRK)` / `Legacy`; leave out the `HWID`)

## What happened?
A clear description of the problem and whether it is reproducible.

## Steps to reproduce
1. 
2. 
3. 

## Logs
> **Privacy warning:** Logs include **Bluetooth MAC addresses**, phone names, and may include Wi-Fi details. Please scrub any personal identifiers before uploading.

Attach `/var/log/catplay.log` and the output of `dmesg`. See [Collecting logs](https://github.com/macp-sh/catplay-firmware/blob/u2ac-imx6ul/docs/Carlinkit%205.0%20U2AC.md#collecting-logs-for-bug-reports) for the commands.
