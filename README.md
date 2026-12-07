# remdes

An extremely lightweight remote desktop streaming solution focused on low-latency.

## Usage
Client
```cmd
Usage: client [OPTIONS]

Options:
      --ru <ADDRESS>         The sharer's address: a host name or IP, and its port if not 54287. Connects right away; without it, the window asks
      --lu <LU>              Local UDP address [default: any interface, any free port]
      --hwdec <HWDEC>        Hardware decoder: auto, none (decode on the CPU), or an FFmpeg device type such as d3d11va, vaapi, cuda, vulkan or videotoolbox [default: auto]
      --no-audio             Don't play the sharer's audio
      --password <PASSWORD>  The sharer's password, if it has one. Better given in the environment, which other users can't see [env: REMDES_PASSWORD]
      --watch                The password is the sharer's one for guests (its --watch-password), which lets this viewer watch, never join as admin
      --admin                Join as admin, to control the sharer (and lend that to others): it takes a device the sharer lets in as admin, and a one-time code from the authenticator app after the password
      --device-id            Print this device's ID, which sharers know it by (to put it on a sharer's list of admins), and quit
  -h, --help                 Print help
```
Server
```cmd
Usage: server [OPTIONS] --window <WINDOW>   (Windows)
Usage: server [OPTIONS]                     (Linux: the desktop asks what to share)

Options:
  -w, --window <WINDOW>           Target window whose title contains the given substring (Windows only)
      --node <NODE>               Capture this PipeWire video node instead of asking the desktop which screen or window to share (Linux only)
      --lu <LU>                   Local UDP address, where viewers connect [default: 127.0.0.1:54287; with --open-port, port 54287 of any]
      --open-port                 Ask the router to forward the port to this computer (by PCP, NAT-PMP or UPnP), so that viewers on the internet can connect straight to it, at the address this prints. Needs a password
      --password <PASSWORD>       The password viewers need. Each address gets 8 wrong guesses, and one more every 6 hours. Better given in the environment, which other users can't see [env: REMDES_PASSWORD]
      --watch-password <WATCH_PASSWORD>  A second password, for guests: it lets viewers watch, but never join as admin. Viewers tick "Guest password" to give it. It takes --password, and must be another [env: REMDES_WATCH_PASSWORD]
      --control                   Let an admin control this computer's mouse and keyboard (and lend that to other viewers). Viewers join to watch; one that asks to join as admin needs a device on the list of admins (admins.txt in the state folder, see --enroll-admin), and a one-time code from an authenticator app after the password (see --setup-2fa). A device that gave one needs none for a week after. Each address gets 3 wrong codes, and one more every 6 hours. The tray menu turns control on and off
      --enroll-admin              Put the next device that joins as admin (with the password and a one-time code) on the list of admins: for a device's first time
      --setup-2fa                 Show how to add this server to an authenticator app (Google Authenticator, say), setting up its secret if there's none, and quit
      --reset-2fa                 The same with a new secret: codes from the old one stop working
      --allow-sleep               Let the computer sleep while the server runs (viewers can't connect while it sleeps) (Linux only)
      --gpu <GPU>                 The GPU to encode on: its render node, such as /dev/dri/renderD128 [default: an NVIDIA GPU if there's one (NVENC), else the first that encodes HEVC with VA-API, as Intel's and AMD's do] (Linux only)
  -t, --tps <TPS>                 The most frames per second to share (fewer if the screen shows fewer) [default: 240]
  -b, --bitrate <BITRATE>         Target bitrate in Mbps. It drops while the network can't carry it, and recovers after [default: 20]
      --no-congestion-control     Keep the bitrate fixed even when the network can't carry it, instead of lowering it until queues on the way clear
  -p, --preset <PRESET>           Encoder preset, from 1 (fastest) to 7 (best quality) [default: 1]
      --yuv444                    Make the original stream full color (HEVC 4:4:4; what --dump writes, and what viewers get when nothing else can be encoded). Each viewer's Full color option chooses for it
      --whole-frames              Send each frame once it's all encoded, instead of each of its slices as soon as NVENC has it (on GPUs that can)
      --fec <FEC>                 Forward error correction: recovery packets added to each frame, so losing up to that many of its packets costs nothing. "auto" sizes them to the packet loss the viewer reports, down to none once the network has stayed clean long enough to go without; a number is a fixed percentage of each frame's packets (0 disables) [default: auto]
      --no-tray                   Don't show the tray icon, whose menu switches to another screen or window (Linux only)
      --no-audio                  Start without sound (on Linux, the tray icon can turn it on)
      --audio-node <AUDIO_NODE>   Share the sound of this PipeWire node (an application's stream, or a device) instead of the sound of what's shared (Linux only)
      --dump <DUMP>               Also write the encoded stream to this file (raw HEVC, playable with ffplay or mpv)
  -h, --help                      Print help
```
## Watching
Without `--ru`, the client's window asks where to connect. **Save** keeps a sharer in the list beside the form, under a name of your choosing; a click on it connects, and a right click changes or forgets it. "Save the password" keeps the password in the system's keyring (Secret Service on Linux, such as KWallet or GNOME Keyring; Credential Manager on Windows), never in the settings file. "Join as admin" asks to control the sharer, and "Guest password" gives the sharer's second password, for guests (see [Remote control](#remote-control)); without either, you watch.

While it shows the stream:
- **F1**, or the cog button that shows in the top right corner when the mouse moves, opens the options (the × in their corner, or F1 again, closes them). Left of the button, while you may control the sharer, is what hands it the mouse and keyboard:
  - Play audio.
  - Game mode: for games. It asks for every frame (whatever the frame rate option says) in plain color (4:2:0, whatever Full color says), which games hardly look different in, and which takes 1.5 to 2 ms less to encode and to decode at 1440p, and fewer bits. While you control the sharer and a game hides the pointer, as games that turn with the mouse do, the mouse's motion goes to the game rather than where the pointer is; when the pointer shows again, yours comes back where the sharer's is.
  - Resolution, frame rate and bitrate: the most the sharer should send. "Original" and "No limit" leave it to the sharer: the size of what's shared, its frame rate, and the bitrate the server was given (`--bitrate`; less for a smaller picture or fewer frames). Less saves the network and the viewer's decoder.
  - Full color: 4:4:4 instead of 4:2:0, for sharper colored text, at the cost of more bandwidth and decoding. Each viewer chooses, whatever the server's `--yuv444`. If the sharer's GPU can't encode it, the viewer gets 4:2:0.
  - Full screen.
  - Frame rate and latency: shown in the top left corner all the time, as pictures shown a second and about how long a picture takes from reaching the sharer to being on your screen. That's the sharer's part (from getting the picture to starting to send its frame, which it tells), half the round trip (the sharer gives back a stamp from the viewer's reports, with how long it kept it), and the viewer's part (from a frame's first packet to its picture being drawn). It leaves out how long the sharer's desktop takes to hand the picture over, and the time until the display shows what was drawn. On Wayland the compositor tells that last part, when it can: the options and the client's per-second stats show it apart, as "on screen N ms after the swap", with how many pictures never showed (the next came before the screen was ready for it); the stats also tell how many the compositor showed straight from the window's buffer ("zero-copy", as it may in full screen) and how many at a refresh. The slider under it sets how see-through the corner's background is while the sharer has the mouse and keyboard (30% at first; its text stays as it is). Otherwise it's as the other panels are; it fades from one to the other in a fifth of a second.
  - My own pointer: while you control the sharer, the window's pointer takes the shape of the sharer's and moves at once, without waiting for the pictures. Off, the sharer's pointer shows where the sharer has it. That takes a sharer that sends its pointer apart from the pictures (Linux, on desktops whose screen sharing can: KDE and GNOME); otherwise the pointer is in the pictures, as before.
  - What comes in: the picture's size, frames per second and bitrate, latency and its parts, how long after the swap pictures reach the screen (Wayland), decoding time, time spent in network queues, packet loss.
  - Disconnect.
- While the options button shows, the top left corner shows the sharer (its name in the list, if it has one) and its address, and who's watching: which of them is the admin, and which has the mouse and keyboard. The admin sees everyone's address; the others see their own, and "Viewer 2" and so on for the rest. A right click on a viewer opens its menu: **Rename** names it (for you only), and the admin also has **Give control** (or **Take control back**) and **Kick** (see [Remote control](#remote-control)). Names go with the viewer's device, not its address, so they stay right when an address changes.
- **F11**, **Alt+Enter** or a double click switch to full screen and back.
- The window's controls follow the system's light or dark theme and its accent color, and change with it: on Linux what the desktop says through its portal (KDE, GNOME and others; without one, they're dark), on Windows the "app mode" and accent color in its settings.
- **Escape** closes the options, then leaves full screen, then disconnects.

Changes apply at once, for whatever sharer comes next too: they're kept in `remdes/client.txt` in the user's settings folder (Linux: `~/.config`; Windows: `%APPDATA%`; macOS: `~/Library/Application Support`). The window takes the picture's size, unless it was sized by hand or the screen has no room, so that it shows pixel for pixel; otherwise the picture is scaled to the window, sharply, with black bars where their shapes differ.

The server encodes once for each quality its viewers want, up to 4 at a time, each scaled down on the GPU from what's captured; viewers that want the same get the same stream. Past 4, a viewer gets the best there is that doesn't exceed what it wants (or else the least). When a viewer wants something nobody else gets, the server may have to start another encoder, which takes about 0.2 s; that viewer waits, but the others' pictures go on (a frame may come a few milliseconds late while the driver sets it up). It keeps the encoders it had, while anyone watches, to change their size and bitrate in a few milliseconds instead.

## Connecting
The server has a single UDP port, 54287, which everything goes through. By default it only takes connections from the same computer; `--lu 0.0.0.0:54287` opens it to others (`--lu [::]:54287`: IPv6 too). Viewers then connect to its address, if they can reach it: from the same network, or through a router that forwards the port.

The server can ask the router to forward the port itself, by PCP, NAT-PMP or UPnP, whichever the router speaks (many have UPnP on; some have it all turned off):
```sh
REMDES_PASSWORD='a long passphrase' server --open-port  # says the public address
REMDES_PASSWORD='a long passphrase' client --ru 203.0.113.5
```
- It asks again at least every 20 minutes, as routers forget when they restart, and takes the port back when the server ends. (If the server is killed, the router goes on forwarding for up to an hour; some, until they restart.) If another computer has port 54287 forwarded, the router may forward another: the server says which.
- It doesn't help behind two routers, such as a home router behind the provider's (carrier-grade NAT, or a modem that routes too), unless the outer one forwards the port too. The server says so when the router's own address is private.
- It's for IPv4. Over IPv6 there's nothing to forward, but a firewall in the router may have to let viewers in.
- It needs a password: anyone on the internet could watch otherwise.

Either way, the stream goes straight from the sharer to the viewers, and nothing else has to run anywhere. Where neither works, such as behind two routers, or a router that forwards no ports, a VPN between the computers (WireGuard, Tailscale, ZeroTier, ...) puts them in one network: connect to the sharer's address in it.

## Password and encryption
Without a password, anyone who can reach the server's port can watch. With one, viewers must know it:
```sh
REMDES_PASSWORD='a long passphrase' server --lu 0.0.0.0:54287
REMDES_PASSWORD='a long passphrase' client --ru 203.0.113.5
```
(On Windows: `set REMDES_PASSWORD=a long passphrase` in the terminal first, or pass `--password`.)
- The password never crosses the network, and neither does anything to try guesses against: client and server agree on keys with SPAKE2 (a password-authenticated key exchange), and each proves to the other that it knows the password. Someone who records it can't guess offline, and someone who pretends to be either side gets a single guess.
- Each address (an IPv6 address counts as its /64 network) gets 8 wrong guesses; one more comes back every 6 hours, up to 8 again. Right answers cost nothing. The count lives in the server's memory, so restarting the server resets it.
- Video, audio and control messages are encrypted and authenticated (AES-256-GCM), with new keys for every session: nobody on the way can see, change, forge or repeat them. They can still see that a stream is there, how much data it takes, and block it.
- Without a password the stream is encrypted all the same, so listening in gets nothing. But nothing proves who is at the other end: someone who can change the traffic on the way could sit in between. Use a password on networks you don't trust.
- A client that was given a password won't join a server that has none, since that could be anyone.
- The cryptography comes from Rust libraries (`spake2`, `aes-gcm`, `hkdf`). This program's use of them hasn't been audited.

## Remote control
A server started with `--control` (or with "Let viewers control this computer" checked in its tray menu) has an admin, who controls its mouse, keyboard and game controllers, and may lend that to another viewer. Everyone else watches. Joining as admin ("Join as admin" in the form, `--admin` on the command line) takes three things: the password, a device on the server's list of admins, and then the 6-digit code of an authenticator app.
```sh
server --setup-2fa       # shows a QR code: Google Authenticator > + > Scan a QR code
REMDES_PASSWORD='a long passphrase' server --lu 0.0.0.0:54287 --control --enroll-admin
```
- **Devices.** Each client makes a key pair once (`device-key` in its settings folder, readable only by the user); the public half is the device's ID, which `client --device-id` prints. Joining, the client proves it has the private half by signing what's unique to that handshake, sealed so only the server sees the ID. A signature is good for that session only, so a recording of one gets nobody in. The list of admins is `admins.txt` in the server's state folder (`~/.local/state/remdes` on Linux, `%APPDATA%\remdes` on Windows): one ID a line, then a name; `#` starts a comment. It's read each time, so changes count at once. `--enroll-admin` puts the next device that joins as admin (with the password and a code) on the list, for a device's first time; the server says which it was. A device that isn't listed is refused before the code is asked for, and its window shows its ID, to put on the list.
- **One admin at a time.** Another device asking to join as admin while there's one is refused. The same device takes its own place, after its connection broke, say.
- **Lending.** The admin's menu on a viewer gives it control; while it's lent, the admin only watches, and **Ctrl+Alt+Shift+Z** (or Take control back in the menu) takes it back at once. One viewer has control at a time. When the admin leaves, the lend ends.
- **Kicking.** Kick, after a confirmation, ends the viewer's session and turns its device away for good: it goes in `banned.txt`, beside the list of admins (take its line out to let it back). A ban goes by device, so a viewer that makes a new key gets in again with the password: change the password if that matters.
- Each address gets 3 wrong codes (apart from its 8 password guesses), and one more every 6 hours; and the server takes no more than 10 wrong codes a day from everywhere together. Each code is good once, and codes from a minute before or after count, for clocks that are a little off. The secret is kept in `~/.local/state/remdes/2fa-secret`; `--reset-2fa` makes a new one.
- A code is good for a week on the device that gave it: the client keeps a secret from that session in the system's keyring, and the server keeps a hash of it, with when it expires (`~/.local/state/remdes/2fa-remembered`, readable only by the user). The week counts from the code, not from the last visit. `--reset-2fa` forgets them all. Without a keyring, the client asks for a code each time.
- For guests, `--watch-password` (or `REMDES_WATCH_PASSWORD`) sets a second password, which they give with "Guest password" ticked (`--watch` on the command line). It never lets them join as admin, though the admin may lend them control. Watching with the main password needs no code either; only joining as admin does.
- Turning control off (in the tray menu) takes it from everyone at once, and lets go of every key they held.
- In the viewer, **Ctrl+Alt+Shift+Z** hands the mouse and keyboard to the sharer (all of it, Alt+Tab and the Windows key too), and takes them back: only those keys do. While the window isn't focused, nothing stays pressed on the sharer, and back in the window the sharer has the mouse and keyboard again. Keys go by where they are on the keyboard; the sharer's layout says what they mean.
- On Linux the server acts through virtual input devices (`/dev/uinput`, which needs write access: most desktops give it to the user at the computer). They work on the lock screen too, and KDE shows the lock screen to viewers, so a viewer can unlock the computer. The screen may turn off; it comes back when the viewer moves the mouse. The server keeps the computer from sleeping once it shares something (see `--allow-sleep`), since nobody can connect to one that sleeps. The pointer goes where it is on the picture across the whole desktop, which is right when the shared screen is the only one. In game mode, while a game hides the pointer, the mouse's motion goes through a third device, a mouse that only moves, so games that turn with the mouse do.
- Game controllers: a controller in the viewer's hands (Xbox, PlayStation 4 and 5, Switch Pro and others SDL knows, by USB or Bluetooth) is a controller at the sharer as soon as the viewer has control; no need for Ctrl+Alt+Shift+Z. Up to 4, and they go when control does.
  - At the sharer each is a virtual Xbox 360 controller, the kind games, Steam and Proton take as it is: buttons, sticks, triggers and the D-pad, and rumble, which comes back to the controller in the viewer's hands. Buttons go by where they are: the bottom one is A, also on a Switch controller, which says B there. A PlayStation controller's touchpad click and the extra buttons (Share, Capture, the microphone button) don't come through, nor do motion sensors, the touchpad itself, lights or adaptive triggers: an Xbox 360 controller has none of those.
  - Only while the viewer's window has the focus: elsewhere, the controllers let go of everything at the sharer. If the viewer goes quiet (a dropped connection), its controllers let go after half a second, and hold again what it holds when it's back.
  - The client lists them in the options (F1). A Switch 2 Pro Controller needs SDL 3.4 or later, by USB (on Linux the client uses the system's SDL; Windows builds have SDL 2 built in, which doesn't know it).
  - Linux servers only, like the rest of remote control; they need the same `/dev/uinput` access, and nothing else.
- Not on Windows servers yet.

## Compatibility
- Client and server must speak the same version of the protocol: update both together. If they don't match, the client says so. (Those from before everything went through UDP don't answer each other at all.)
- Client is cross-platform. It decodes with FFmpeg: running it needs the FFmpeg libraries (libavcodec, libavutil), and building it also needs their headers and clang. Windows builds made as below need nothing installed.
- Server runs on Windows and Linux, and needs an NVIDIA GPU (NVENC) with a recent driver, or on Linux a GPU whose VA-API driver encodes HEVC (Intel's and AMD's); the display must be connected to that GPU. NVENC comes first where there's both; `--gpu` chooses.
  - VA-API has been checked on an Intel laptop GPU (UHD Graphics, Comet Lake, iHD driver), sharing its screen zero-copy from KWin's compressed buffers: its pictures are as close to what's shared as FFmpeg's own VA-API encoder gets with the same bitrate, and a 1080p frame takes about 6 ms to encode there (1.4 to turn it into YUV, 4.7 in the encoder), against about 2 ms with NVENC on an RTX 3070 at full clocks. Not yet on AMD GPUs, nor Intel's newer ones. Many Intel GPUs can't encode full color (4:4:4): viewers that ask for it get plain color.
  - Windows captures with Windows Graphics Capture.
  - Linux captures through the desktop's ScreenCast portal and PipeWire (GNOME, KDE, wlroots desktops, ...), zero-copy when the compositor shares GPU buffers. The first time, the desktop asks what to share by default: pick your main monitor itself, not a virtual screen (a separate, empty 60 Hz desktop). Later runs share it without asking. When the desktop asks anyway (the saved choice no longer works, say), the server says so, and waits for the answer for as long as it takes.
    - The tray icon shows what's shared and how many watch. Its menu shares another screen or window until the server stops ("Share another screen or window..."), or changes the default ("Change what's shared by default..."); viewers stay connected through the switch. "Share audio" turns the sound on and off. The dialog opens on the sharing computer, so someone has to be there to pick.
    - When what's shared goes away (its window closes, the screen is unplugged, or the desktop stops sharing it), viewers are told. With the tray icon the server stays, and something else can be picked; without it, the server ends.
    - The default is kept in `~/.local/state/remdes/screencast-token`. Building needs the PipeWire and D-Bus development files and clang.
  - Audio is the sound of what's shared, encoded with Opus. For a whole screen that's everything the default output plays; for a window, only what its app plays (two windows of one app can't be told apart).
    - Linux: switching what's shared switches the sound too. Finding a window's app takes KDE (KWin); on other desktops a shared window has no sound, unless `--audio-node` picks some.
    - Windows: the server always shares a window, so the sound is its app's (WASAPI process loopback, which takes Windows 10 version 2004 or later).
  - The server loads libopus at runtime: on Linux install libopus. Windows builds made with `scripts/build-windows.sh` have it built in; other Windows builds look for `opus.dll` (or MSYS2's `libopus-0.dll`) next to `server.exe`. Without it the server shares video only. The client decodes audio with FFmpeg and plays it through SDL. When the client runs on the sharing computer itself while a whole screen is shared, the server records the client's playback too and the sound loops: pass `--no-audio` to either.
- NVIDIA GPUs lower their clocks when lightly loaded, and encoding slows down with them: in tests on an RTX 3070, a 640x360 frame took 0.9 ms at full clocks and 4 to 9 ms after the GPU dropped to its idle state a few seconds in. Decoding on an NVIDIA GPU slows down the same way. On one computer, a 1440p frame took 9 ms from the server getting it to its display at full clocks, and 17 ms after a few seconds with little to do. For the lowest latency, set the power management mode to "Prefer maximum performance" (Windows: NVIDIA Control Panel, Manage 3D settings, for `server.exe` and `client.exe`; Linux on X11: `nvidia-settings`, PowerMizer). On Linux, Wayland or not, `sudo nvidia-smi --lock-gpu-clocks=1500,2100` keeps the clocks up until the next reboot (`sudo nvidia-smi --reset-gpu-clocks` undoes it): on an RTX 3070, beside a light game, it took a 1440p frame's encoding from 6.3 to about 3 ms and Game mode's latency from the game's frame to the viewer's screen from 23 to 16 ms, for about 2 W more at idle (the memory clock still drops). An experiment for Wayland, where that setting doesn't apply: `server --warm-gpu <percent>` (Linux) keeps the GPU busy that share of every 10 ms with a small shader of its own. Compare the server's per-second encode times with and without it, with `nvidia-smi --query-gpu=clocks.gr,clocks.video,pstate --format=csv -l 1` alongside. Not yet run on an NVIDIA GPU; on an Intel laptop GPU, 50% raised its clock from 300 to about 810 MHz.

## Building for Windows on Linux
```sh
scripts/build-windows.sh            # client and server; or name one: client, server
```
Needs rustup's `x86_64-pc-windows-gnu` target, MinGW-w64, CMake, make and curl (Arch: `rustup target add x86_64-pc-windows-gnu; pacman -S mingw-w64-gcc cmake`). The programs land in `target/x86_64-pc-windows-gnu/release/`.
- `client.exe` is one self-contained file for 64-bit Windows 10 and 11: FFmpeg (HEVC and Opus decoding, on the GPU through D3D11VA or DXVA2), SDL2 and the C runtime are linked in. The script builds that FFmpeg from source the first time (about a minute; NASM too, if it isn't installed) into `target/windows-deps`, and checks that the programs need no DLLs Windows lacks.
- `client.exe` is a windowed program: started from a terminal, it prints there; started from Explorer or a shortcut, errors show in the window (or a message box, if it can't open one). Give it the sharer's address in a shortcut's target, e.g. `client.exe --ru 203.0.113.5`.
- `server.exe` is self-contained too, with libopus (Opus 1.6.1, built the first time) and the C runtime linked in; it only needs the NVIDIA driver.

## Measuring
`scripts/measure.sh` runs the server and a viewer beside it on the sharing computer, a few times over, and sums up what they say: how far ahead of the finished frame frames start going out (against `--whole-frames`), encode times with and without `--warm-gpu` (with nvidia-smi's clocks alongside), and how long after the swap the viewer's pictures reach the screen, windowed and full screen. It takes about 3 minutes; run it in the desktop session, with no other server running.

## Testing the client on its own
The replay example stands in for the server: it streams a recorded HEVC file to the client over the same protocol, optionally dropping packets. Record a file with `server --dump`, or encode one on any NVIDIA GPU with the server's settings:
```sh
ffmpeg -f lavfi -i testsrc2=size=1920x1080:rate=60:duration=10 -vf format=bgr0 \
  -c:v hevc_nvenc -preset p1 -tune ull -rc cbr -b:v 20M -bufsize 333k -bf 0 -g 9999 \
  -f hevc test.h265
cargo run -p common --release --example replay -- test.h265 60 1 auto  # 60 fps, 1% packet loss, adaptive FEC
cargo run -p client --release -- --ru 127.0.0.1
```
It listens on 127.0.0.1:54287, or on the address given next (`0.0.0.0:54287`).

## Testing the way through routers
```sh
scripts/test-nat.sh
```
That's a sharer and a viewer behind routers (NATs) and firewalls of several kinds, routers that forward the port by hand, and routers that forward it when asked (`scripts/fake-router.py` stands in for their PCP, NAT-PMP and UPnP), in network namespaces on one Linux computer. It needs no root, and touches nothing outside of them; it needs iproute2, nftables and Python 3.

## Todo
- [ ] Server-to-Client video.
  - [x] UDP implementation.
  - [x] Hardware HEVC encoding (NVENC), zero-copy from the capture texture.
  - [x] The same with VA-API (Intel, AMD) on Linux: the stream's headers written by the server, and a compute shader that turns the captured RGB into YUV straight into the driver's pictures. `cargo test -p server --release -- --ignored vaapi` checks a GPU: with FFmpeg installed, it decodes what was encoded, and compares it with what FFmpeg's own encoder gets on the same GPU.
  - [x] MTU-sized (1200-byte) packets. They may overtake each other: a frame isn't given up for lost until a later one is complete. Each carries 36 bytes besides the stream: a 16-byte header, and 20 bytes of encryption (the low 4 bytes of the packet's number, which the client works the rest out from, and the authentication tag).
  - [x] Frames go out while they're encoded: NVENC hands over each of a frame's 4 slices as it's done (sub-frame readback, on GPUs that can), and the packets that fills go at once, while it encodes the rest. What went is checked against the finished frame: a frame that turned out otherwise goes no further, which the client repairs like a loss, and after 3 such frames, or 3 frames in a row whose slices NVENC didn't tell were done in time, frames go out whole. `--whole-frames` always waits for all of a frame. The server's per-second stats say what share of frames went out while encoding, and how far ahead of the finished frame their first packets went, on average ("sent while encoding 95%, 2.10 ms ahead"). On an RTX 3070 (driver 620) NVENC tells the frame's size so far as each slice is done, but the number of slices only at the end, and the poll that finds a frame done is the only one that gets all of it. There, 1440p frames start going about 2 ms before they're encoded: through a simulated 40 Mbps link (`--simulate-link 40`), the latency went from 13.0 to 11.0 ms, and on one computer, with no network in between, from 6.3 to 6.0 ms beside a 57 fps game (about the same at full clocks); with 5% loss, every frame was still shown.
  - [x] Client-side hardware decoding (FFmpeg: D3D11VA, CUDA, VA-API, VideoToolbox).
    - [x] On Linux, pictures stay on the GPU from the decoder to the window: CUDA's are copied into the window's textures there, and VA-API's are drawn from where they were decoded. Copying them to system memory and back took 1.5 ms per 1440p frame on an RTX 3070, and 10 ms on an Intel UHD 770. `--hwdec auto` prefers the decoder of the GPU that draws the window.
    - [x] The window's thread does little per picture, so it keeps up with resizing and input while the video plays: VA-API's pictures are exported on the decoding thread, which waits there for each to be decoded (that took the window's thread 2.5 ms of every 1080p frame on an Intel laptop GPU). A scaled picture drawn again (the sharer's pointer moving over a still screen, the window's controls changing) is scaled only once, then copied: 0.2 ms of that GPU's time instead of 2.3 ms, in a 1371x771 window.
    - [x] The same on Windows (D3D11VA): Direct3D copies each picture into textures that the window's OpenGL shares (WGL_NV_DX_interop2). The first picture shown that way is checked against the same one through system memory; if they differ, or the drivers can't share, pictures go through system memory, as before. Not yet run on real hardware.
  - [x] Keyframe requests and loss reports from the client. They go at once, and again 5 ms later in case that one is lost (the next report would come 50 ms later, and the repair would wait for it).
  - [x] Forward error correction (Reed-Solomon recovery packets with every frame, sized to the packet loss the client reports). On a network that loses nothing, the one recovery packet each frame still gets costs 3% of the bitrate at 60 fps and 12% at 240 fps: it stops once so many packets in a row arrived that a frame would be lost less than once in a thousand without it (10 seconds to a minute at 20 Mbps, longer for bigger frames). The first loss after that costs a repair, a round trip, and brings it back.
  - [x] Reference frame invalidation: when a frame is lost anyway, the client reports it and the server's next frame predicts from an older, intact one, so the picture is whole again a round trip later. Until then the client keeps showing the last whole picture. A frame is reported lost already when it looks lost: when a later frame's first packet comes (the packets left in order, so the rest of its own are likely lost), or when it misses more packets than its recovery packets make up for. That starts the repair up to a frame interval sooner than giving it up does, once a later frame is complete. Packets that overtook others make it look lost now and then: it's still shown when it turns out whole, and the server repaired what it needn't have.
  - [x] Still pictures: they are sent a few times more until they're sharp, then only twice a second: a screen that doesn't change costs almost nothing.
  - [x] Congestion control: the client reports how long packets queue on the way and how fast they arrive, every 50 ms; the server lowers the bitrate once a queue lasts (before packets are lost), then raises it again while none does. Internet delays jitter by a few milliseconds and frames come in bursts, so a queue counts once it stayed past 10 ms for 150 ms (300 ms, and not all of the video arriving, while the picture uses little of the bitrate). The bitrate drops to what got through over the last second, or, when the queue keeps growing while less arrives than is sent, to what got through while it grew.
  - [x] Several viewers at once, each at the quality it chooses: the server encodes once per quality (up to 4) and sends each stream to those who chose it, with error correction and congestion control per viewer (a stream's bitrate follows the slowest of its viewers).
  - [x] Options while watching: audio, resolution, frame rate, bitrate, full color, full screen.
- [x] Server-to-Client audio.
  - [x] UDP implementation: one Opus packet (10 ms, 128 kbps stereo) per datagram, plus a copy of the one before, so a lost packet costs nothing as long as the next one arrives.
  - [x] Opus in its lowest-delay mode; the client plays from a buffer that holds just enough to ride out network jitter (15 ms to start with, more after gaps, less after a quiet while).
- [x] Client-to-Server input (mouse and keyboard, with a one-time code; see Remote control).
  - [x] UDP implementation: each datagram tells where the pointer is (or how far the mouse moved in all, in game mode), how far the wheels turned in all, and the presses of the last second, so a lost one costs nothing: after a change, it's told again 5 ms later, then every 50 ms for a second.
  - [x] Game controllers: each datagram tells all that each holds, again every 50 ms while anything is held; rumble comes back the same way, again every 100 ms while it lasts.
- [x] Connecting through routers and firewalls.
  - [x] Everything through a single UDP port.
  - [x] Asking the router to forward the port (PCP, NAT-PMP, UPnP).
- [x] Password protection: key exchange with SPAKE2, 8 wrong guesses per address, one more every 6 hours.
- [x] Encrypt the stream (AES-256-GCM).
- [x] Client/Server window resizing.
  - [x] The server restarts the encoder at the new size; the client letterboxes to keep the aspect ratio.
- [x] Screen-capturing for Linux (ScreenCast portal + PipeWire, zero-copy DMA-BUF).
- [x] Atomic ordering: each atomic has the ordering its job needs (plain values and counters are `Relaxed`; the screen picker's one-at-a-time flag is taken with Acquire and given back with Release), values read together share one atomic or lock, and viewer input is checked against "control allowed" under the same lock that turning control off lets go of everything with.
- [ ] Complete documentation.
- [ ] Migrate to SDL3?
