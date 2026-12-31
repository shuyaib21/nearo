# Nearo on Ubuntu

The Linux app lives in `linux/`. It is written in Rust with Tauri 2, speaks the same KDE Connect protocol as the Mac app, and draws its windows with the same pages the Mac app serves in a browser (`Nearo/Web`). Nothing in the Mac project depends on it.

It supports Ubuntu 26.04 and 24.04, on Wayland and X11.

## Install

```sh
sudo apt install ./dist/nearo_1.3.1_amd64.deb
```

Then open **Nearo** from the app menu, and install [KDE Connect](https://kdeconnect.kde.org/download.html) on the phone. Both must be on the same network.

If the firewall is on, let the phone in:

```sh
sudo ufw allow 1714:1764/udp
sudo ufw allow 1714:1764/tcp
```

## Uninstall

```sh
sudo apt remove nearo       # or: sudo apt purge nearo
sudo apt autoremove         # libraries nothing else needs
```

Like any package, this leaves your own files alone. To delete the settings, pairings and cached photos too:

```sh
rm -r ~/.config/nearo ~/.local/share/nearo ~/.cache/nearo
rm -f ~/.config/autostart/nearo.desktop
```

## Build from scratch

Build on the oldest Ubuntu you want to support: a package built on 24.04 also installs on 26.04, but not the other way round.

1. Install the tools:

   ```sh
   sudo apt update
   sudo apt install git build-essential pkg-config dpkg-dev libwebkit2gtk-4.1-dev libayatana-appindicator3-dev libssl-dev
   ```

2. Install Rust 1.90 or newer (one from [rustup](https://rustup.rs) works too). On 26.04:

   ```sh
   sudo apt install cargo
   ```

   On 24.04, whose default Rust is too old:

   ```sh
   sudo apt install cargo-1.91
   export PATH=/usr/lib/rust-1.91/bin:$PATH
   ```

3. Get the code and build:

   ```sh
   git clone https://github.com/shuyaib21/nearo.git
   cd nearo
   git switch ubuntu-deb
   ./build-deb.sh
   ```

The package is written to `dist/nearo_<version>_<architecture>.deb`. The version comes from `linux/Cargo.toml`. On an arm64 computer the same script makes an arm64 package; that has not been tried.

To run the unit tests: `cd linux && cargo test`. To check the package: `lintian dist/nearo_*.deb`.

## Where things are

| Path | Contents |
| --- | --- |
| `~/.config/nearo/settings.json` | Settings |
| `~/.local/share/nearo` | This computer's key (readable only by you), pairings, contacts, calls |
| `~/.cache/nearo` | Thumbnails and other files that can be rebuilt |
| `~/Nearo/<phone>` | The phone's storage while it is connected |
| `~/.config/autostart/nearo.desktop` | Made by Settings → Open at Login |

`linux/ui/changes.txt` lists every wording and behavior change made to the shared pages. The build stops if one no longer matches, so a change to `Nearo/Web` can't silently break the Linux app.

## What differs from the Mac app

| On the Mac | On Linux |
| --- | --- |
| Menu bar | Tray icon with a menu |
| Widgets and Control Center | Tray menu, and `nearo widget-status --json` for scripts and panels |
| Finder menu and Share menu | Right-click in Files (GNOME), or `nearo --send FILE` from other file managers |
| Phone drive in Finder | A folder in `~/Nearo` and an entry in the Files sidebar, through `sshfs` |
| Running Apple Shortcuts from the phone | Your own commands, under Commands |
| `http://nearo.localhost` through Apache | `http://nearo.localhost:8765` |
| Updates itself | Install the newer .deb |
| File transfer and clock over USB debugging (ADB) | Not included; Wi-Fi is used instead |
| Bluetooth connection (beta) | Not included; use Wi-Fi or Tailscale |
| Importing pairings from the KDE Connect app | Not included; pair again |

## Known issues

- **Wayland asks before a phone may control the pointer.** GNOME shows its Remote Desktop dialog the first time. Stopping it from the top bar turns remote input off until you allow it again in Settings → Permissions.
- **On Wayland, letters missing from your keyboard layout are pasted.** Bengali typed on the phone, for example, is pasted with Ctrl+V, so it doesn't arrive in terminals.
- **On Wayland, the call card opens in the middle of the screen**, because apps can't choose their position.
- **Quit KDE Connect or GSConnect first.** They use the same port, so only one can run at a time.
- **GNOME without the AppIndicator extension shows no tray icon.** Ubuntu includes it. Closing the window keeps Nearo running; opening Nearo again brings the window back.
- **Call history over Bluetooth needs `bluez-obexd`** and a phone paired in the Bluetooth settings. It has been tested only against a simulated phone.
- **Remote input on KDE Plasma's Wayland session has not been tested.**
