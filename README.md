# Alyss Updater

The graphical updater for **Alyss**, built with Rust and GPUI.

It updates everything from one window:

- **System image** — `bootc upgrade` / `bootc switch`, with progress (percent, layers, speed, ETA)
- **Flatpak** apps — system and user
- **Homebrew** packages
- **Distrobox** containers

You can cancel an update at any time, and switch between the **Stable** and
**Unstable** channels. If a switch is cancelled, the previous channel stays.

## Settings

The settings page controls:

- automatic updates
- automatic update checks
- the update channel (Stable or Unstable)

Settings are saved in `~/.config/alyss/updater.toml`.

`alyss-updater --check` checks for a newer Alyss release and sends a desktop
notification. The `alyss-update-check.timer` user timer runs it periodically.

## Build

On Fedora, install the dependencies:

```bash
sudo dnf install cargo rust clang pkgconf-pkg-config \
  wayland-devel libxkbcommon-devel libxkbcommon-x11-devel \
  libxcb-devel libX11-devel libXcursor-devel libXi-devel libXrandr-devel \
  fontconfig-devel freetype-devel vulkan-loader-devel openssl-devel
```

Then build and test:

```bash
cargo test --locked
cargo build --release --locked
```

The binary is `target/release/alyss-updater`.

## Releases

Every commit on `main` runs the GitHub Actions workflow in
`.github/workflows/build.yml`. It runs the tests, builds the release binary
and publishes a new versioned release: `Version 0.1`, `Version 0.2`, … with
tags `v0.1`, `v0.2`, ….

Each release has two assets:

- `alyss-updater-x86_64`
- `alyss-updater-x86_64.sha256`

The newest binary is always available at:

```
https://github.com/5aether/alyss-updater/releases/latest/download/alyss-updater-x86_64
```

The Alyss image (`5aether/alyss`) downloads this binary in its `Containerfile`
and installs it as `/usr/bin/alyss-updater`.

## Source layout

| File | Purpose |
|:--|:--|
| `src/main.rs` | Entry point and window setup |
| `src/app.rs` | Main window, settings and update popup |
| `src/runner.rs` | Runs update commands, streams progress, handles cancel |
| `src/progress.rs` | Parses bootc, Flatpak and Homebrew output |
| `src/settings.rs` | Settings file, channels, update check |
| `src/releases.rs` | Fetches Alyss releases from GitHub |
| `src/sources.rs` | Detects Flatpak, Homebrew and Distrobox sources |
| `src/theme.rs`, `src/ui.rs` | Theme colors and shared widgets |
