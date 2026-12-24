# Changelog

## 0.1.1

- When dimming ends, the brightness goes back to about where it was, not to half.
- A fault in the phone connection ends that session and connects again, instead of leaving the window waiting.
- A kept developer disk image that the iPhone refuses (a newer iOS) is downloaded again.
- With two graphics cards, the one that can decode the video is used.
- Windows N editions without the Media Feature Pack get a message saying what to install.
- The log names the Windows build, graphics card, iPhone model and iOS version.
- A setup list in the window shows what the PC and iPhone still need, and how to get it.
- HEVC Video Extensions are no longer required: without them the iPhone is asked for H.264.
- The menu's first line shows USB or Wi-Fi, and HEVC or H.264.

## 0.1.0

First release. Tested on an iPhone 16 Pro with iOS 27.2.1 on Windows 11.

- Live picture and sound of the iPhone in a phone-shaped window, with touch and keyboard control. No app on the phone.
- USB and Wi-Fi. The app finds the phone by itself, the cable first, and reconnects after PC sleep.
- Mouse taps, holds and drags; trackpad swipes and pinch follow the fingers; wheel and Ctrl+wheel; right click is a long press.
- Home, App Switcher, Spotlight and Control Center shortcuts; zoom steps; the window turns with the phone.
- Clipboard in both directions, text and pictures (up to 30 MB). Screenshots saved as PNG and copied.
- Drop a file on the window to send it to the phone.
- Options: dim the iPhone, silence it, lock it on close, always on top. Ctrl+M mutes on the PC.
- Tray icon: turn off and on, start with Windows (in the tray, turned off), quit. Closing the window turns it off.
- Dimming and silence are undone on close, turn off and shutdown, and remembered per iPhone after a crash or pulled cable. When the PC sleeps the brightness comes back; the phone stays muted until the next close or turn off.
- If Developer Mode is off, says so and asks the phone to show the switch in Settings (not yet tried on a phone that never had it).
- Window position and size remembered; log in `%LOCALAPPDATA%`.
- Per-user installer and app icon.
