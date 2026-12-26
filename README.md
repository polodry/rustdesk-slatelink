# RustDesk SlateLink

[Install from GitHub Releases](https://github.com/polodry/rustdesk-slatelink/releases/latest) · [Checks](https://github.com/polodry/rustdesk-slatelink/actions/workflows/slatelink.yml)

Independent fork of RustDesk. The first release targets Linux x86-64 hosts and Android 13+ ARM64 tablets. RustDesk handles ordinary remote sessions. SlateLink adds a native Android session for local HEVC streaming, pen, touch, keyboard, mouse, gamepad and audio.

### Linux

Download `rustdesk-slatelink-linux-x86_64.tar.gz`, extract it, and run `./install.sh` as your desktop user. Launch **RustDesk SlateLink**. Open **Settings → SlateLink** for display placement, refresh rate, encoder, pen mapping and input forwarding. Click **Save** before the next session. KVM controls apply immediately. Use Computer layout & KVM to pair a nearby PC or enter its address and confirm the code. The advanced panel supports drag layout. The devices must run the SlateLink user services.

The installer preserves the system RustDesk service, configuration and custom binaries. It updates known SlateLink host and agent symlinks. It includes user services and fallback binaries for a prepared Linux desktop. On a new host you still need PipeWire, a screen capture portal, GStreamer with HEVC plugins, uinput access, Python 3, PySide6 for the advanced panel and ADB for USB. Review the bundled services and enable them with `systemctl --user enable --now slatelink-agent slatelink-kvm` when ready. Login-screen availability depends on your system RustDesk service and compositor. This installer does not enable unattended access.

### Linux system service

RustDesk checks that the UI and server use the same executable. If the system service is active and the matching RustDesk version is installed, use a trusted release and run `sudo ./install-system-ui.sh` from your desktop account. On subsequent updates, `./install.sh` requests sudo and updates both components together. If either startup check fails the installer restores the prior release. The upgrade restarts the service, disconnecting remote users. It installs a root-owned build under `/usr/local/share/rustlink` and a systemd override. Open **RustLink** to change security settings. The original package stays installed. To revert, remove only `/etc/systemd/system/rustdesk.service.d/50-rustlink.conf`, reload systemd, restart rustdesk and rerun the user installer.

### Android

Install `rustdesk-slatelink-android-arm64.apk`. Connect to a new PC by entering its RustDesk ID on the home screen. On a saved Linux device card in grid or portrait view, tap **RustDesk** for compatibility or **SlateLink** for performance. The first SlateLink connection can ask for RustDesk sign-in and Wayland input consent. To set addresses manually or pair via USB, open **Settings → SlateLink → USB pairing & saved addresses**.

The first encrypted Linux desktop connection opens a second, short RustDesk file-transfer session using the same in-memory login. It downloads a private five-minute invitation from the active user's SlateLink agent. This requires a regular Linux home at `/home/<username>`, an updated agent, a reachable local Wi-Fi address and permission for file transfer, keyboard, audio and clipboard. Allow local discovery or specify the PC's Wi-Fi address. RustDesk stays connected if enrollment fails. A stock RustDesk PC without the agent continues to work in compatibility mode.

After enrollment, **SlateLink • Performance** can reconnect directly to an unlocked desktop without another RustDesk login. **Pair via USB** remains available for ADB-authorized tablets. Select USB or Wi-Fi separately for the stream. RustDesk can automatically select a relay for sign-in and file transfer. SlateLink still verifies the local PC separately. Use trusted networks and keep agent ports off the internet.

* **RustDesk • Compatibility** uses normal RustDesk authentication, including with unmodified RustDesk installations. The regular ID entry and peer list also use this mode.
* **SlateLink • Performance** connects directly to a previously paired, unlocked PC. It checks the agent signature and uses the native tablet stream and input. If verification fails or the PC is locked, a saved RustDesk ID opens the normal login flow. Without an ID, the device card shows the connection error.
* **Auto** signs in to RustDesk first. After the first image, an encrypted Linux connection with matching ID, hostname and permissions can switch to SlateLink after two readiness checks. The RustDesk session stays open for fallback on lock or video loss, which may use extra bandwidth. Back returns to RustDesk. With only a RustDesk ID saved, Auto uses the hostname learned from the authenticated peer.

Change PCs from the home screen after leaving the stream. Each RustDesk enrollment creates a separate credential. The tablet stores it under the PC's ID and hostname and proves possession for control and clipboard connections. RustDesk protects the enrollment transfer. SlateLink media and input still use their own local transport.

**Removing access.** Forget on the tablet deletes the local association. RustDesk password changes do not invalidate previously enrolled SlateLink devices. To revoke all RustDesk-issued SlateLink credentials on a PC, stop its user agent, delete `~/.config/slatelink/rustlink-devices.json` and restart the agent. The preexisting USB key is independent. Older PCs sharing one USB key belong to one trust group. That legacy mechanism is still available for direct connections.

The performance client is currently Android ARM64 and the performance host is Linux x86-64. Computer-to-computer screen sessions use RustDesk. When the host receives tablet pointer input, KVM holds the pointer on that PC until about half a second after the gesture. Pause before crossing a shared edge with a physical mouse. KVM pairing is separate from tablet pairing. Close the standalone stream before using the fork to avoid competing for the same ports.

### Checking frame rate

On GNOME the physical display sets the capture cadence. Use sustained motion on the captured display and compare `fps`, `changed_buffer_fps` and `drops` in `~/.cache/slatelink/host.log`. Changed buffers approximate new compositor frames. Idle repeats around 40 fps at 60 Hz are expected. These counters do not measure Android presentation.

### Updates and source

Install later releases from the same GitHub page. On Android keep the fork installed to retain its settings. On Linux close the fork, run the new installer, restart the active agent with `systemctl --user try-restart slatelink-agent slatelink-kvm` after closing any stream and reopen the fork. The previous installed application is retained under `~/.local/opt/rustdesk-slatelink/previous`. The fork suppresses stock update prompts on the target platforms. A weekly workflow rehearses merging upstream and runs tests. Publishing reviewed builds remains manual.

The first build is based on RustDesk 7e4f03952b6a94a96690de212b2e7c5411bd232f. The native RustDesk libraries and generated bridge come from that commit's upstream CI. For rebuilding, follow the upstream Flutter build workflow with the matching toolchain and Flutter patch. Build the SlateLink host separately with `cargo build --release --locked --manifest-path slatelink/slatelink-host/Cargo.toml`. The Linux packager takes an extracted matching deb root, a Flutter Linux release assembly directory, a host release directory and an output directory. Android uses the fork application ID, local release signing properties and an increasing SLATELINK_VERSION_CODE. Keep the release signing key private and backed up. After verifying both targets use `slatelink/release.sh slatelink-VERSION ASSET_DIRECTORY` on the published slatelink branch. Keep this fork's workflow and release path separate from the upstream nightly jobs.

Upstream documentation follows. The original project's license and notices are retained.

---

<p align="center">
  <img src="res/logo-header.svg" alt="RustDesk - Your remote desktop"><br>
  <a href="#raw-steps-to-build">Build</a> •
  <a href="#how-to-build-with-docker">Docker</a> •
  <a href="#file-structure">Structure</a> •
  <a href="#screenshots">Screenshots</a><br>
  [<a href="docs/README-UA.md">Українська</a>] | [<a href="docs/README-CS.md">česky</a>] | [<a href="docs/README-ZH.md">中文</a>] | [<a href="docs/README-HU.md">Magyar</a>] | [<a href="docs/README-ES.md">Español</a>] | [<a href="docs/README-FA.md">فارسی</a>] | [<a href="docs/README-FR.md">Français</a>] | [<a href="docs/README-DE.md">Deutsch</a>] | [<a href="docs/README-PL.md">Polski</a>] | [<a href="docs/README-ID.md">Indonesian</a>] | [<a href="docs/README-FI.md">Suomi</a>] | [<a href="docs/README-ML.md">മലയാളം</a>] | [<a href="docs/README-BN.md">বাংলা</a>] | [<a href="docs/README-JP.md">日本語</a>] | [<a href="docs/README-NL.md">Nederlands</a>] | [<a href="docs/README-IT.md">Italiano</a>] | [<a href="docs/README-RU.md">Русский</a>] | [<a href="docs/README-PTPT.md">Português (Portugal)</a>] | [<a href="docs/README-PTBR.md">Português (Brasil)</a>] | [<a href="docs/README-EO.md">Esperanto</a>] | [<a href="docs/README-KR.md">한국어</a>] | [<a href="docs/README-AR.md">العربي</a>] | [<a href="docs/README-VN.md">Tiếng Việt</a>] | [<a href="docs/README-DA.md">Dansk</a>] | [<a href="docs/README-GR.md">Ελληνικά</a>] | [<a href="docs/README-TR.md">Türkçe</a>] | [<a href="docs/README-NO.md">Norsk</a>] | [<a href="docs/README-RO.md">Română</a>] | [<a href="docs/README-KA.md">ქართული</a>]<br>
  <b>We need your help to translate this README, <a href="https://github.com/rustdesk/rustdesk/tree/master/src/lang">RustDesk UI</a> and <a href="https://github.com/rustdesk/doc.rustdesk.com">RustDesk Doc</a> to your native language</b>
</p>

> [!Caution]
> **Misuse Disclaimer:** <br>
> The developers of RustDesk do not condone or support any unethical or illegal use of this software. Misuse, such as unauthorized access, control or invasion of privacy, is strictly against our guidelines. The authors are not responsible for any misuse of the application.


Chat with us: [Discord](https://discord.gg/nDceKgxnkV) | [Twitter](https://twitter.com/rustdesk) | [Reddit](https://www.reddit.com/r/rustdesk) | [YouTube](https://www.youtube.com/@rustdesk)

[![RustDesk Server Pro](https://img.shields.io/badge/RustDesk%20Server%20Pro-Advanced%20Features-blue)](https://rustdesk.com/pricing.html)

Yet another remote desktop solution, written in Rust. Works out of the box with no configuration required. You have full control of your data, with no concerns about security. You can use our rendezvous/relay server, [set up your own](https://rustdesk.com/server), or [write your own rendezvous/relay server](https://github.com/rustdesk/rustdesk-server-demo).

![image](https://user-images.githubusercontent.com/71636191/171661982-430285f0-2e12-4b1d-9957-4a58e375304d.png)

RustDesk welcomes contribution from everyone. See [CONTRIBUTING.md](docs/CONTRIBUTING.md) for help getting started.

[**FAQ**](https://github.com/rustdesk/rustdesk/wiki/FAQ)

[**BINARY DOWNLOAD**](https://github.com/rustdesk/rustdesk/releases)

[**NIGHTLY BUILD**](https://github.com/rustdesk/rustdesk/releases/tag/nightly)

[<img src="https://f-droid.org/badge/get-it-on.png"
    alt="Get it on F-Droid"
    height="80">](https://f-droid.org/en/packages/com.carriez.flutter_hbb)
[<img src="https://flathub.org/api/badge?svg&locale=en"
    alt="Get it on Flathub"
    height="80">](https://flathub.org/apps/com.rustdesk.RustDesk)

## Dependencies

Desktop versions use Flutter or Sciter (deprecated) for GUI. This tutorial is for Sciter only, since it is easier and more friendly to start. Check out our [CI](https://github.com/rustdesk/rustdesk/blob/master/.github/workflows/flutter-build.yml) for building the Flutter version.

Please download Sciter dynamic library yourself.

[Windows](https://raw.githubusercontent.com/c-smile/sciter-sdk/master/bin.win/x64/sciter.dll) |
[Linux](https://raw.githubusercontent.com/c-smile/sciter-sdk/master/bin.lnx/x64/libsciter-gtk.so) |
[macOS](https://raw.githubusercontent.com/c-smile/sciter-sdk/master/bin.osx/libsciter.dylib)

## Raw Steps to build

- Prepare your Rust development env and C++ build env

- Install [vcpkg](https://github.com/microsoft/vcpkg), and set `VCPKG_ROOT` env variable correctly

  - Windows: vcpkg install libvpx:x64-windows-static libyuv:x64-windows-static opus:x64-windows-static aom:x64-windows-static
  - Linux/macOS: vcpkg install libvpx libyuv opus aom

- run `cargo run`

## [Build](https://rustdesk.com/docs/en/dev/build/)

## How to Build on Linux

### Ubuntu 18 (Debian 10)

```sh
sudo apt install -y zip g++ gcc git curl wget nasm yasm libgtk-3-dev clang libxcb-randr0-dev libxdo-dev \
        libxfixes-dev libxcb-shape0-dev libxcb-xfixes0-dev libasound2-dev libpulse-dev cmake make \
        libclang-dev ninja-build libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev
```

### openSUSE Tumbleweed

```sh
sudo zypper install gcc-c++ git curl wget nasm yasm gcc gtk3-devel clang libxcb-devel libXfixes-devel cmake alsa-lib-devel gstreamer-devel gstreamer-plugins-base-devel xdotool-devel
```

### Fedora 28 (CentOS 8)

```sh
sudo yum -y install gcc-c++ git curl wget nasm yasm gcc gtk3-devel clang libxcb-devel libxdo-devel libXfixes-devel pulseaudio-libs-devel cmake alsa-lib-devel gstreamer1-devel gstreamer1-plugins-base-devel
```

### Arch (Manjaro)

```sh
sudo pacman -Syu --needed unzip git cmake gcc curl wget yasm nasm zip make pkg-config clang gtk3 xdotool libxcb libxfixes alsa-lib pipewire
```

### Install vcpkg

```sh
git clone https://github.com/microsoft/vcpkg
cd vcpkg
git checkout 2023.04.15
cd ..
vcpkg/bootstrap-vcpkg.sh
export VCPKG_ROOT=$HOME/vcpkg
vcpkg/vcpkg install libvpx libyuv opus aom
```

### Fix libvpx (For Fedora)

```sh
cd vcpkg/buildtrees/libvpx/src
cd *
./configure
sed -i 's/CFLAGS+=-I/CFLAGS+=-fPIC -I/g' Makefile
sed -i 's/CXXFLAGS+=-I/CXXFLAGS+=-fPIC -I/g' Makefile
make
cp libvpx.a $HOME/vcpkg/installed/x64-linux/lib/
cd
```

### Build

```sh
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source $HOME/.cargo/env
git clone --recurse-submodules https://github.com/rustdesk/rustdesk
cd rustdesk
mkdir -p target/debug
wget https://raw.githubusercontent.com/c-smile/sciter-sdk/master/bin.lnx/x64/libsciter-gtk.so
mv libsciter-gtk.so target/debug
VCPKG_ROOT=$HOME/vcpkg cargo run
```

## How to build with Docker

Begin by cloning the repository and building the Docker container:

```sh
git clone https://github.com/rustdesk/rustdesk
cd rustdesk
git submodule update --init --recursive
docker build -t "rustdesk-builder" .
```

Then, each time you need to build the application, run the following command:

```sh
docker run --rm -it -v $PWD:/home/user/rustdesk -v rustdesk-git-cache:/home/user/.cargo/git -v rustdesk-registry-cache:/home/user/.cargo/registry -e PUID="$(id -u)" -e PGID="$(id -g)" rustdesk-builder
```

Note that the first build may take longer before dependencies are cached, subsequent builds will be faster. Additionally, if you need to specify different arguments to the build command, you may do so at the end of the command in the `<OPTIONAL-ARGS>` position. For instance, if you wanted to build an optimized release version, you would run the command above followed by `--release`. The resulting executable will be available in the target folder on your system, and can be run with:

```sh
target/debug/rustdesk
```

Or, if you're running a release executable:

```sh
target/release/rustdesk
```

Please ensure that you run these commands from the root of the RustDesk repository, or the application may not find the required resources. Also note that other cargo subcommands such as `install` or `run` are not currently supported via this method as they would install or run the program inside the container instead of the host.

## File Structure

- **[libs/hbb_common](https://github.com/rustdesk/hbb_common)**: config, tcp/udp wrapper, and some other utility functions shared with the server
- **[libs/base](https://github.com/rustdesk/rustdesk/tree/master/libs/base)**: protobuf, fs functions for file transfer, keyboard and platform code used only by this app
- **[libs/scrap](https://github.com/rustdesk/rustdesk/tree/master/libs/scrap)**: screen capture and video codecs
- **[libs/enigo](https://github.com/rustdesk/rustdesk/tree/master/libs/enigo)**: platform specific keyboard/mouse control
- **[libs/clipboard](https://github.com/rustdesk/rustdesk/tree/master/libs/clipboard)**: file copy and paste implementation for Windows, Linux, macOS.
- **[src/ui](https://github.com/rustdesk/rustdesk/tree/master/src/ui)**: obsolete Sciter UI (deprecated)
- **[src/server](https://github.com/rustdesk/rustdesk/tree/master/src/server)**: audio/clipboard/input/video services, and network connections
- **[src/client.rs](https://github.com/rustdesk/rustdesk/tree/master/src/client.rs)**: start a peer connection
- **[src/rendezvous_mediator.rs](https://github.com/rustdesk/rustdesk/tree/master/src/rendezvous_mediator.rs)**: Communicate with [rustdesk-server](https://github.com/rustdesk/rustdesk-server), wait for remote direct (TCP hole punching) or relayed connection
- **[src/platform](https://github.com/rustdesk/rustdesk/tree/master/src/platform)**: platform specific code
- **[flutter](https://github.com/rustdesk/rustdesk/tree/master/flutter)**: Flutter code for desktop and mobile

## Screenshots

![Connection Manager](https://github.com/rustdesk/rustdesk/assets/28412477/db82d4e7-c4bc-4823-8e6f-6af7eadf7651)

![Connected to a Windows PC](https://github.com/rustdesk/rustdesk/assets/28412477/9baa91e9-3362-4d06-aa1a-7518edcbd7ea)

![File Transfer](https://github.com/rustdesk/rustdesk/assets/28412477/39511ad3-aa9a-4f8c-8947-1cce286a46ad)

![TCP Tunneling](https://github.com/rustdesk/rustdesk/assets/28412477/78e8708f-e87e-4570-8373-1360033ea6c5)

