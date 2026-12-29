<img src="./c2a/catplay_c2a/assets/catplay-ios-icon-256.png" alt="CatPlay" width="128">

## CatPlay (Carlinkit 5.0 U2AC Fork)

This repository is a fork of [catplay-labs/catplay](https://github.com/catplay-labs/catplay) focused on adding beta support for the **Carlinkit 5.0 (U2AC)** hardware (`NXP i.MX6UL` + `Broadcom BCM4358`), along with UI, iAP2, and stability improvements.

For all other supported dongles (Ingenic X1600, Allwinner V821B/V851S/V553, Anyka), see the [upstream repository](https://github.com/catplay-labs/catplay).

### Added hardware support
- **Carlinkit 5.0 (U2AC):** NXP i.MX6UL SoC + Broadcom BCM4358 Wi-Fi/Bluetooth radio (paired with the `u2ac-imx6ul` branch of [macp-sh/catplay-firmware](https://github.com/macp-sh/catplay-firmware))

### Feature & stability changes over upstream
- **Multi-iPhone switcher UI:** Always-dark UI with a CarPlay app to switch, disconnect, and forget paired iPhones
- **On-screen phone rename:** CarPlay keyboard to set friendly names per paired iPhone (persisted via BlueZ alias)
- **GPS & Now Playing sync:** Forwards the car's GPS and seek commands to the iPhone, and Now Playing metadata to the car
- **Automatic iOS Wi-Fi unglitching:** Detects and recovers iPhones that accept CarPlay invites without connecting
- **Video, audio, touch & session fixes:** Non-blocking video forwarding, the intended 75 ms latency for main high audio (was 32 ms), touch-move coalescing and stuck-touch fix, ChipIdea UDC rebind handling, and cleaner connect/disconnect behaviour

<p align="center">
  <img src="./docs/ui-preview.webp" alt="CatPlay selection menu, phone switching, phone details, on-screen rename keyboard, and pairing screens" width="760">
</p>

## What is CatPlay?

CatPlay is a from-scratch, dual-role (transmitter/receiver) implementation of the CarPlay protocol in Rust, including AirPlay, HomeKit, MFi, and iAP2, with both USB and Wi-Fi/Bluetooth support. It requires no proprietary CarPlay SDK and runs on wireless CarPlay dongles equipped with an Apple MFi chip using a custom embedded Linux firmware.

## Quick start (Beta)

| Port Status | Marketing ID | SoC | Radio | Release | Flashing guide |
|-------------|--------------|-----|-------|---------|----------------|
| 🧪 Beta | Carlinkit 5.0 (U2AC) | NXP i.MX6UL | BCM4358 | [Releases](https://github.com/macp-sh/catplay/releases) | [Carlinkit 5.0 U2AC.md](https://github.com/macp-sh/catplay-firmware/blob/u2ac-imx6ul/docs/Carlinkit%205.0%20U2AC.md) |

> **Warning, read before flashing:** The "Carlinkit 5.0 (U2AC)" product name covers multiple hardware revisions. Verify the release SHA-256 before flashing. The installer stops before writing unless it finds an **i.MX6UL** SoC and a **BCM4358** radio, and it saves your **stock flash backup** to the USB stick: keep that file. Never flash another dongle's backup, and never write the unsigned image directly with a chip programmer. Change the default Wi-Fi/SSH password after setup.

## Car compatibility

Tested on this fork:

| Car | Head Unit | Compatible | Issues |
|-----|-----------|------------|--------|
| VW Golf | MIB2 | Yes | None |

Other head units may work (see [upstream's compatibility list](https://github.com/catplay-labs/catplay#car-compatibility) for vehicles tested on other CatPlay ports), though head-unit quirks are expected during beta. If you test another vehicle, please open an issue with your car/head unit, iOS version, chip markings, and logs (with Bluetooth MAC addresses, phone names, and Wi-Fi credentials removed).

## iOS compatibility
Tested on iOS 27.

## Known limitations
- **Beta hardware scope:** Only Carlinkit 5.0 (U2AC) with i.MX6UL + BCM4358 is targeted by this fork.
- **iOS Wi-Fi Auto-Join:** Leave Auto-Join disabled for the dongle's Wi-Fi network. Joining Wi-Fi before Bluetooth finishes triggers an iOS stuck-invite state. Automatic unglitching recovers it after a short delay, provided the `hostapd` control socket is active.

## Building from source
Full firmware images are built via [macp-sh/catplay-firmware](https://github.com/macp-sh/catplay-firmware) (`u2ac-imx6ul` branch). Source builds of `catplay_c2a` embed the bundled Inter font by default (see `c2a/catplay_c2a/build.rs`).
