<div align="center">

<img src="assets/squircast.svg" width="112" height="112" alt="SquirCast icon">

# SquirCast

**Your iPhone in a window on Windows, over USB or Wi-Fi, with no app on the phone**

![Windows 11](https://img.shields.io/badge/Windows-11-0078D4)
![iOS 27+](https://img.shields.io/badge/iOS-27%2B-black)
![Rust](https://img.shields.io/badge/Rust-native-DE6428)
[![Licence: MIT](https://img.shields.io/badge/licence-MIT-2ea44f)](LICENSE)

[Features](#features) · [Setup](#setup-once) · [Install](#install) · [Controls](#use) · [Troubleshooting](#troubleshooting) · [Credits](#credits)

</div>

<!-- SCREENSHOT PLACEHOLDER: add a picture of the SquirCast window here. -->

SquirCast is not affiliated with or endorsed by Apple. iPhone is a trademark of Apple Inc. iOS is a trademark of Cisco, used by Apple under licence.

## Features

- Live picture and sound in a phone-shaped window that turns with the phone.
- Touch with the mouse or trackpad, including swipes and pinch. Type with the PC keyboard.
- Copy and paste text and pictures between PC and phone.
- Screenshots, and file sending by drag and drop.
- Optionally dims and silences the iPhone while you use it from the PC.
- Tray icon to turn it off and on without quitting, and start with Windows.

## Tested on

One setup only: **iPhone 16 Pro, iOS 27.2.1, Windows 11**.

- It needs iOS 27 or newer. Older iOS versions will not work.
- Other iPhones, other iOS 27 versions, iPad and Windows 10 are **untested**. Other screen sizes are handled in code but were not tried on a real device.
- The PC needs a graphics card that can decode HEVC or H.264 video.

## Setup (once)

On the PC, from the Microsoft Store:

1. Install **Apple Devices** and open it once.
2. Recommended: install **HEVC Video Extensions**. Without it SquirCast asks the iPhone for H.264, which Windows can decode itself.

On the iPhone:

3. Turn on **Developer Mode**: Settings > Privacy & Security > Developer Mode > on. The phone restarts; unlock it, tap **Turn On** and enter the passcode.
   If there is no Developer Mode entry, do steps 4 to 6 first: SquirCast asks the phone to show it. Then turn it on. (Not tried yet on a phone that never had the entry.)

First connection, with a **cable** and **Internet**:

4. Plug the iPhone in and unlock it.
5. Tap **Trust** on the phone and enter the passcode.
6. Start SquirCast. The first time it downloads Apple's developer disk image and prepares the phone.

After that, unplug if you like: with the PC and the phone on the same network, SquirCast connects over Wi-Fi. If Windows Firewall asks, allow it on private networks.

## Install

Download `squircast-setup-<version>.exe` from this repository's Releases page and run it. It installs for your user only, with no administrator rights, and can add a desktop shortcut and start with Windows. It warns if Apple Devices or HEVC Video Extensions are missing. The plain `squircast.exe` on the same page runs without installing.

Uninstall from Windows Settings; it asks whether to delete SquirCast's settings, logs and downloads too.

The program is not code signed, so Windows SmartScreen may say "Windows protected your PC". Choose **More info** > **Run anyway** if you downloaded it from this repository. Or build it yourself (below).

## Use

The iPhone must be unlocked to connect. Keyboard shortcuts work while the SquirCast window has the focus. Set the phone's hardware keyboard layout to US.

| Do | How |
|---|---|
| Tap, hold, drag | Left mouse button |
| Long press | Right click on the picture |
| Scroll, swipe pages | Two fingers on the trackpad, or the mouse wheel |
| Zoom in the phone | Pinch on the trackpad, or Ctrl + wheel |
| Wake a dark screen | Click it |
| Type | PC keyboard (Ctrl acts as Command) |
| Home | Ctrl+1 |
| App Switcher | Ctrl+2 |
| Search (Spotlight) | Ctrl+3 |
| Control Center | Ctrl+4 |
| Paste the PC clipboard (text or picture) | Ctrl+V |
| Screenshot | Ctrl+S: saved in `Pictures\SquirCast` and copied |
| Mute on this PC | Ctrl+M |
| Bigger, smaller, actual size | Ctrl + `+`, `-`, `0` |
| Send a file | Drop it on the window |
| Show the title bar | Move the pointer to the top of the window |
| Move the window | Drag the title bar |
| Menu | Three dots in the title bar, or right click on the phone's frame |

Text or pictures copied on the phone are put on the PC clipboard automatically.

A dropped file goes into the folder of an app that shares its documents with the Files app (VLC is preferred). The message says which one.

**Tray icon:** click it to open the window. Closing the window turns SquirCast off. Its menu has:

- **Turn off** / **Turn on**: Turn off disconnects the phone, hides the window and stays in the tray. Turn on (or a click on the icon) connects again.
- **Start with Windows**, the options below, and **Quit**, the way to exit completely

## Settings

Tick these in the window menu or the tray menu:

| Option | Default | What it does |
|---|---|---|
| Dim iPhone while mirroring | Off | Turns the phone's brightness down; puts it back to about where it was when you quit, turn SquirCast off or lock the PC. After PC sleep it stays down until then. |
| Lock iPhone when closing | Off | Locks the phone when you quit or turn SquirCast off, and when the PC is locked or goes to sleep. |
| Always on top | Off | Keeps the window above others. |
| Silence iPhone while mirroring | On | Mutes the phone itself; unmutes when you quit, turn SquirCast off or lock the PC. After PC sleep it stays muted until then. |
| Global shortcut to show or hide | Off | Ctrl+Alt+Shift+H, from any program, shows the window or turns SquirCast off to the tray. |
| Start with Windows (tray menu) | Off | When you sign in, starts SquirCast in the tray, turned off. Click the icon to connect. |

Files are in `%LOCALAPPDATA%\squircast`. For a fixed or VPN address of the phone, put the IP or host name on one line in a file named `address` there (not tested with a VPN).

## Troubleshooting

The log is `%LOCALAPPDATA%\squircast\log` (the run before it is `log.old`). After a crash the next start offers to open a short report, kept there as `crash.txt`. It is not sent anywhere; paste it into an issue if you want to.

| Problem | Try |
|---|---|
| A message about media playback parts (Windows N editions) | Add "Media Feature Pack" in Settings > System > Optional features, then restart. |
| "Cannot reach the Apple device service" | Install Apple Devices and open it once. |
| Message about the video decoder | Install HEVC Video Extensions, update the graphics driver, restart SquirCast. |
| Stays on "Searching for iPhone" | Unlock the phone. Use the cable. For Wi-Fi, check both are on the same network and the first cable connection was done. |
| "Could not prepare your iPhone" | Unlock it, check Developer Mode, check the Internet connection. The preparation is repeated after every phone restart. |
| Trust was refused | Unplug, plug in again and tap Trust. |
| Picture or sound stutters on Wi-Fi | Start SquirCast with the environment variable `MIRROR_DELAY=1`. Every minute the log then says how late the sound came and how many video packets were missing. Large numbers mean the network, small ones the PC. |

### Known limits

- **Without HEVC Video Extensions** the picture comes as H.264. This is newer and less tried than HEVC.
- Until the PC and the iPhone are set up, the window lists what is there and what is missing.
- **Dimming** works by pressing the phone's brightness keys. The screen can flash or brighten, mostly because auto-brightness raises it again; SquirCast then dims it again. When it ends, the brightness goes back to within one step of where it was; if the phone does not report its level, to about half.
- **Silencing uses the phone's Mute key**, which toggles. The phone does not say whether it is muted, so SquirCast only remembers its own presses. If you change mute or volume on the phone while connected, or a press gets lost, it can end up the wrong way round and stays so. To set it right while connected: turn the option off, raise the volume with the phone's button until you hear it, then turn the option on again.
- **Lip sync** between sound and picture can be slightly off, especially after a stall or on weak Wi-Fi. It has not been measured.
- Wi-Fi is less smooth than the cable on a weak network.
- The installer and program are **not signed** (see SmartScreen above).

## Build and test

Windows, with Rust (MSVC toolchain, edition 2024) and the Visual Studio C++ build tools.

```
cargo build --release -p mirror-app
target\release\squircast.exe
cargo test --workspace
```

Installer (needs [Inno Setup](https://jrsoftware.org/isinfo.php) 6.3 or newer and PowerShell 7), after the release build:

```
pwsh installer/notices.ps1
iscc installer/squircast.iss
```

Some tests need a desktop session, a graphics device and an audio output, so run them on a real PC; the release workflow skips them. Behaviour that needs an iPhone is checked by hand.

## Credits

Created and maintained by [Anurodh1122](https://github.com/Anurodh1122).

- [idevice](https://github.com/jkcoxson/idevice) by jkcoxson: the connection to the iPhone (MIT).
- [iDevBench / iPhone-location-spoofer](https://github.com/YK3D/iPhone-location-spoofer) by YK3D: screen streaming, input and pairing code ported from its MIT-licensed `standalone` part.
- [iphone-control](https://github.com/Derrors/iphone-control) by Derrors: notes on the developer disk image for iOS 27 (MIT).
- [DeveloperDiskImage](https://github.com/doronz88/DeveloperDiskImage) by doronz88: where Apple's image is downloaded from at run time.
- Fraunhofer FDK AAC: sound decoding.

## Licence

SquirCast's own code: [MIT](LICENSE).

Third-party parts keep their own licences: see [THIRD_PARTY.md](THIRD_PARTY.md). Note that the bundled Fraunhofer FDK AAC decoder is under its own licence, which **grants no patent rights**.
