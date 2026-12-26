# Changelog

## 0.1.2

- Security: over Wi-Fi another device on the same network could pose as the iPhone and receive what is typed and pasted. The iPhone now has to prove that it is the one paired with this PC, on Wi-Fi and on the cable.
- Small packets such as touches are sent to the iPhone at once (`TCP_NODELAY`). The effect on the delay has not been measured.
- The iPhone is told every 50 ms which pictures arrived, as Apple's own tool does. This may prevent smearing in fast motion; not yet checked on a phone.
- Plugging the cable in while on Wi-Fi changes to the cable, and pulling it changes to Wi-Fi, without waiting for 6 seconds of silence first. The last picture stays for up to 3 seconds meanwhile. Not yet tried on a phone.
- Ctrl+R turns the picture 90 degrees at a time, for a letterboxed video or app. This only changes what is shown; it does not tell the phone to rotate.
- A "Hide from screen sharing" option (off by default) keeps the window out of Teams, Zoom and recordings. Windows gives no guarantee here, so it is offered as "hide", not "protect".
- A "Global shortcut to show or hide" option (off by default): Ctrl+Alt+Shift+H shows the window, or hides it in the tray, from any program. Hiding turns SquirCast off, as closing does, so showing it connects again.
- After a crash a small report (version, time, what happened, the last log lines) is kept on this PC, and the next start asks once whether to open it. Nothing is sent anywhere and there is no telemetry; quoted text and addresses are taken out.
- Locking the PC (Win+L) ends the phone session, as sleep and shutdown do, so a locked PC does not keep streaming, playing sound or syncing the clipboard, and gives the iPhone its own sound and brightness back; unlocking connects again and silences and dims it as before. Checked on a phone.
- When the PC goes to sleep, the brightness keys are no longer pressed on the iPhone: it stays dimmed as well as silenced, and the next connection carries on from there. Locking the PC, quitting and turning SquirCast off still give sound and brightness back. Not yet tried on a phone.
- When the PC goes to sleep right after SquirCast was turned off, the iPhone is still locked in time if that option is on, and Mute is not pressed into a connection that is going away. Not yet tried on a phone.
- On Wi-Fi, a VPN that takes over the home network (Tailscale with a shared subnet) no longer carries picture and sound: SquirCast connects to the iPhone directly, and through the VPN only if that gets no answer. Checked on a phone: the bypass runs, but the stutter it was suspected to cause was still there, so something else is also involved.
- On Wi-Fi, Windows acknowledges the iPhone's packets at once. Before, small packets such as sound came in bursts about 45 ms apart (measured with a stand-in for the phone: 10 ms now). Ran in a real session; its own effect on the picture was not separately measured.
- `MIRROR_DELAY=1` writes a line to the log for every minute of streaming that says how evenly the iPhone's packets arrive, to tell a network stutter from a slow PC. Used on a phone: with no VPN detour, no acknowledgement delay and Wi-Fi power saving turned off, packets still arrived late for tens of milliseconds, often several times a second, with none actually lost — pointing at the Wi-Fi radio link itself, not at SquirCast.
- What SquirCast remembers about a silenced or dimmed iPhone survives a file that could not be written or was damaged, and Mute is no longer pressed when there is no time left to let go of it. Checked on a phone: a silenced iPhone stayed in sync after a lock and unlock. The iPhone still does not say whether it is muted, so a mute set or cleared by hand on the phone itself can still fall out of step.
- The log says when Mute was pressed, and which way.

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
