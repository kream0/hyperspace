# hyperspace

A remote desktop built for one thing: the lowest possible latency between a
Windows machine and the Mac you are sitting at - on the same network or from
another one. No accounts, no VPN: by default the client talks straight to
the host over one encrypted UDP flow. For networks that let no UDP through,
an optional relay that you run yourself carries the same encrypted traffic
over plain HTTPS. Where a network blocks both UDP and the relay, ask whoever
manages that network to allow the relay (see
[what can still stop it](#connecting-from-outside-your-network)).

Text and images copied on one side can be pasted on the other (see
[Copy and paste](#copy-and-paste)).

- **Host**: Windows 10/11 (`hyperspace-host.exe`)
- **Client**: macOS 12+ on Apple Silicon or Intel (`hyperspace-client`)
- **Relay** (optional): Linux x64 (`hyperspace-relay`)

Both are written in Rust and talk directly to the platform APIs.

## Quick start

Grab both downloads from the [latest release](https://github.com/kream0/hyperspace/releases/latest).

**On the Windows machine**, unzip `hyperspace-host-windows-x64.zip` and run:

```powershell
.\hyperspace-host.exe
```

**If a window that runs as administrator is often in front on the PC** (an
administrator terminal, an installer), start the host as administrator
instead: right-click `hyperspace-host.exe` and choose *Run as administrator*,
or open an administrator terminal, `cd` to the unzipped folder (by Windows'
rules it may start in System32) and run the command above there. Otherwise the
remote mouse and keyboard cannot reach that window (seen in use; a Windows
rule). Started that way, the host no longer reports refused input when an
administrator window is in front (seen on a test PC); whether that window
responds from a Mac has not been checked yet. The host says at start which way
it runs. Started directly under another Windows account, `hyperspace-host.exe`
uses that account's own pairing key (made the first time it starts there) and
every client must pair again (from the code and by Windows' rules; not tried
with a second account; see [Limitations](#limitations)).

**Or double-click `Start hyperspace host.cmd`** (in the same zip): it asks
Windows for administrator rights (if Windows asks, someone at the PC answers
Yes), keeps its window open, and writes `host.log` next to it with the
pairing string masked. The full pairing string stays in `pairing.txt`, in
`%APPDATA%\hyperspace`. If Windows PowerShell is missing or does not run, the
launcher says so in its window and starts the host there, asking for no
administrator rights and writing no `host.log` (from the code and a test that
hides Windows PowerShell). Double-clicked, the launcher keeps the settings
folder of the account that double-clicks it, also when another account gives
the administrator rights; started itself with *Run as administrator* under
another account, it uses that account's folder, as `hyperspace-host.exe` does
(from the code and by Windows' rules; not tried with a second account). Since
the launcher asks for those rights for cmd.exe, a prompt from Windows should
name the program *Windows Command Processor* (from the code and by Windows'
rules; not yet seen). For a file from a downloaded zip, Windows may first ask
whether to run it.

The binaries are not code-signed, so SmartScreen may show "Windows protected
your PC" the first time: choose *More info → Run anyway*. Windows then asks
once whether to allow it through the firewall: allow it (tick both private
and public networks if you want to connect from outside).

After a few seconds the host prints a pairing command:

```
hyperspace-client pair hs1.Ayut2jKD...Qc8.192.168.1.50/45800,203.0.113.7/45800
```

**On the Mac**, download and unpack from a terminal (this avoids the
Gatekeeper quarantine a browser download would get):

```bash
curl -L https://github.com/kream0/hyperspace/releases/latest/download/hyperspace-client-macos-universal.tar.gz | tar -xz
```

Paste the pairing command once (prefix it with `./`). From then on, on the
same network or from another one (see
[what can still stop it](#connecting-from-outside-your-network)):

```bash
./hyperspace-client
```

If you downloaded the client with a browser instead, clear the quarantine
flag first:

```bash
xattr -d com.apple.quarantine hyperspace-client
```

The first connection makes macOS ask whether your terminal may access devices
on the local network: allow it.

Closing the window (or `Ctrl+Option+Cmd+Q`) disconnects cleanly: the host
stops capturing, releases any keys still held, and waits for the next
connection.

## Connecting from outside your network

The host makes itself reachable; there is nothing to install or configure in
between.

1. **It opens the door.** On start the host asks your router (UPnP) to forward
   its UDP port, and to open its IPv6 firewall where the router supports that.
   The host log says plainly whether this worked and which public address it
   got.
2. **The client knows every way in.** The pairing string carries the host's
   LAN address, its public address and its IPv6 addresses. The client tries
   all of them at once and uses whichever answers first - so the same command
   works at home and away.
3. **It survives address changes.** Home connections get a new public IP
   every so often. The host keeps its current addresses published in the
   BitTorrent DHT - a public, server-less lookup network - encrypted and signed
   with keys derived from your pairing key, so only your client can read or
   update them. When the known addresses do not answer, the client looks the
   current ones up and remembers them. (`--no-dht` on the host / `--no-lookup`
   on the client turn this off; `--public-host my.name.example` adds a DNS
   name instead.)
4. **It adapts to the link.** Across the internet the stream starts at
   10 Mbit/s with smaller packets, and the client continuously asks the host
   for more or less as the path allows, reacting to rising delay before it
   becomes visible.

What can still stop it:

| Situation | What the host log says | What to do |
| --- | --- | --- |
| Router has UPnP switched off | "automatic port forwarding is unavailable" | Enable UPnP, or forward UDP 45800 to the PC by hand |
| Provider uses carrier-grade NAT (no public IPv4) | "its own address is not public" | Connect over IPv6 (both ends need it), use a [relay](#through-a-relay), or ask the provider for a public IPv4 |
| Windows Firewall blocks public networks | (client gets no answer) | Allow hyperspace-host for public networks |
| Network you are on blocks UDP | (client gets no answer) | Use a [relay](#through-a-relay) |
| The Mac runs a VPN or a company security client | client error names the tunnel interface | Those route traffic through a tunnel that usually drops direct UDP. Use a [relay](#through-a-relay); if the relay is blocked too, ask whoever manages the device (the IT department) |

On start the host also sends a test packet to its own public address. If it
comes back in, the log says so and you know the router and Windows Firewall
both let clients through; if not, the log gives the firewall command to run.
When a connection fails, the client lists each address it tried with the
most likely reason that one stayed silent.

## Through a relay

Some networks let no UDP out at all, for example a locked-down work laptop.
For those, host and client can both connect out to a relay, which pairs them
and passes their datagrams along.

Each end opens a WebSocket over TLS to the relay on port 443. To the network
this is an ordinary outbound HTTPS connection to the relay's name, and nothing
has to reach the PC or the Mac from outside. The relay never holds the pairing
key and sees only ciphertext: the session is the same end-to-end encrypted one
as on a direct path (see [Security](#security)).

Direct stays first. The client tries the host's own addresses, and if none
answers within 0.6 s the relay joins the race: whichever path answers first
carries the session. When a relayed session is lost, the client reconnects on
its own and tries the relay from the start. A relayed session takes a longer
path, over TCP, so use a relay only when direct does not work.

To pair through a relay:

1. On the PC, print the host's relay id and give it to whoever runs the relay
   (see [Running your own relay](#running-your-own-relay)):

   ```powershell
   .\hyperspace-host.exe --relay-id
   ```

2. Start the host with the relay once. It remembers it until `--relay off`:

   ```powershell
   .\hyperspace-host.exe --relay wss://relay.example.com/v1
   ```

   The pairing string it prints now ends with the relay:
   `hs1.<key>.<addr>/<port>,…,relay=wss://relay.example.com/v1`. Pair the Mac
   with it as usual.

A pairing made before 0.3.0 has no relay in it. Pair again with the new
string, or run the client once with the relay; the client keeps that setting,
and it takes precedence over the pairing string's relay:

```bash
./hyperspace-client --relay wss://relay.example.com/v1
```

`--relay off` turns the relay off again on either end. On either end,
`--relay-check wss://relay.example.com/v1` checks from the network it is on
that the relay answers (DNS, TCP, TLS, WebSocket), then exits.

If a company network blocks the relay, ask the IT department to allow it.

## Running your own relay

Each release includes `hyperspace-relay-linux-x64.tar.gz`: a static Linux x64
binary with no dependencies. It needs a server with a DNS name and a TLS
certificate for it.

The relay admits only the hosts on its allow list: a text file with one room
id (64 hex characters) per line, where `#` starts a comment. The relay reads
it again on every connection, so adding a host needs no restart. The line for
a host is what `hyperspace-host --relay-id` prints. The host calls this value
the *relay id*, the relay's `--allow` help calls it the *room id*: it is the
same value. It is derived from the pairing key but is not the key, and it
cannot be used to connect. It changes only with `--new-key`, after which the
host's line must be replaced.

The relay speaks plain HTTP on `127.0.0.1:47800`. Run it as its own
unprivileged user:

```bash
hyperspace-relay --allow /etc/hyperspace-relay/allow
```

Put a TLS reverse proxy in front of it, on the same machine, that forwards
WebSocket upgrades on `/v1`. With nginx, inside the `server` block for
`relay.example.com`:

```nginx
location /v1 {
    proxy_pass http://127.0.0.1:47800;
    proxy_http_version 1.1;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection "upgrade";
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    proxy_read_timeout 3600s;
    proxy_send_timeout 3600s;
}
location / {
    proxy_pass http://127.0.0.1:47800;
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
}
```

Every location that reaches the relay must set `X-Forwarded-For`: the relay
logs that header's last entry as the peer's address, and shows its host and
client counts to any request that arrives without it. Through the proxy,
`https://relay.example.com/` is a status page that shows only the relay's
version, and `/health` answers `hyperspace relay ok`.

A minimal systemd unit:

```ini
[Service]
ExecStart=/usr/local/bin/hyperspace-relay --allow /etc/hyperspace-relay/allow
DynamicUser=yes
Restart=on-failure

[Install]
WantedBy=multi-user.target
```

Limits and timers:

- Each room (one host and its clients, 4 at most by default) is limited to
  60 Mbit/s in each direction by default (`--rate-mbit`).
- Hosts and clients ping the relay every 15 s. The relay pings every 20 s and
  closes a link after 60 s of silence, well within the proxy timeouts above.
- The relay closes a WebSocket itself with one of three codes: 1008 when it
  refuses the connection (for example, a room not on the allow list), 4001
  when another host with the same key replaced this host, and 1000 when a
  host ends a client's connection normally.

## Copy and paste

Text and images copied on one side can be pasted on the other, in both
directions, while a session is open. Copies travel inside the same encrypted
session as the picture and the input, directly or through a relay, on the
same port: there is nothing to set up.

- **What is shared:** plain text, up to 4 MiB, and one image, up to 16 MiB
  as PNG, per copy. An image the PC holds only as a bitmap is converted to
  PNG, and so is a TIFF on the Mac, if it has at most about 33 million
  pixels (and, for a TIFF, at most 128 MiB of data). Formatting is not
  shared, only the plain text.
- **Files** are never sent. When the app that copies files also puts text or
  an image on the clipboard, that goes: the Finder puts the file names as
  text (what the code expects of macOS; not yet tried on a Mac in use). From
  the Mac only that text goes, not an image. When files are copied on the
  PC, the host's log says so once per session.
- **Over a limit:** a text or an image over its limit is not sent, the rest
  of the same copy still is, and the log of the side that copied says which
  part was left out (for example `clipboard: not sent: image (PNG, N bytes)
  is over the 16 MiB limit`).
- **When a copy goes:** on the PC, shortly after it is made. On the Mac, the
  client reads the clipboard when its window comes to the front, and once
  when the session starts if the window is already in front (from the code;
  in real use, text copied on a Mac has reached a 0.4.0 host on a PC, per
  the host's log, but when the client reads the clipboard has not been
  checked on a Mac in use): copy in a Mac app, then click back into
  the hyperspace window. The client does not watch the Mac's clipboard in
  the background, so a copy made while its window stays in front goes the
  next time the window comes to the front.
- **An image the Mac holds only as TIFF** (no PNG, and no copied file) is
  converted to PNG when the client reads the clipboard, as its window comes
  to the front or as a session starts, before anything of that copy is
  sent. For a large, detailed image this can take a while, during which the
  client window does not respond: all input waits (keys, clicks, scrolls,
  pointer moves), then reaches the PC all together. If the PNG comes out
  over 16 MiB, it is not sent, and the text of the same copy still goes, if
  there is any (all from the code; not yet tried on a Mac in use). In a test
  on a macOS test machine, not a Mac in use, the picture kept coming during
  such a conversion and the session stayed up.
- **Copies made before connecting:** what the PC's clipboard holds when a
  session starts is not sent (unless it is a copy the previous session cut
  off, see below). The Mac's is, as above: at the start of the session if
  the client window is in front, otherwise when it comes to the front.
- **On arrival** a copy replaces the clipboard of the other side, and a newer
  copy replaces one still on its way. What one side receives is never sent
  back. A copy cut off by the end of a session goes again in the next one, if
  the clipboard still holds it.
- **On the PC,** a copy from the Mac is set as text, and an image both as
  PNG and as a bitmap (PNG only for a very large image, or when the PC
  cannot convert it). It is marked so that Windows keeps it out of cloud
  clipboard sync; when the PC's clipboard history is turned on, it still
  shows there (`Win+V`).
- **Pasting on the PC:** `Command` is the Windows key by default, so `Cmd+V`
  reaches the PC as `Win+V`, which opens Windows' clipboard history instead
  of pasting. Paste with `Control+V`, or start the client with
  `--cmd-as-ctrl` so that `Cmd+V` pastes (see
  [Client shortcuts](#client-shortcuts)). With `--cmd-as-alt`, `Cmd+V`
  reaches the PC as `Alt+V`, and the host holds only `Ctrl+V`,
  `Shift+Insert` and `Win+V` (see the next point): if that `Alt+V` pastes
  on the PC, the paste does not wait for a copy from the Mac still on its
  way.
- **Pasting right after copying:** copies are sent at about 8 Mbit/s in each
  direction, next to the video, so a large image takes a while to arrive.
  If you paste on the PC from the keyboard (`Ctrl+V`, `Shift+Insert` or
  `Win+V`) while a copy from the Mac is still on its way, the host holds
  that paste, and all input after it (keys, clicks, scrolls, pointer moves),
  in order, until the copy is on the PC's clipboard: 1 s at most. It does so
  only when the copy can arrive within that second. Each copy gets one hold:
  if the hold ends before the copy is written (after the second, or when too
  much input piles up), later pastes do not wait for it. A larger copy is
  not waited for, and the paste can give what the PC had before: wait a
  moment and paste again. Right after copying a large image on the Mac, a
  paste on the PC can also give the previous content, because the PC
  converts the image before writing it: paste again. Only pasting on the PC
  is held.
- **Which pastes wait:** the host recognises those three shortcuts by key
  position. A paste from a menu or a right-click does not wait, and neither
  does one on a PC keyboard layout that puts V on another key.
- **Private copies:** a copy that its app marks private is not shared, and
  the log says `clipboard: not sent (marked private by the app)`. On the PC
  that is a copy marked `ExcludeClipboardContentFromMonitorProcessing` or
  `Clipboard Viewer Ignore`, or with `CanIncludeInClipboardHistory` or
  `CanUploadToCloudClipboard` set to 0; on the Mac, a copy marked
  `org.nspasteboard.ConcealedType`, `TransientType` or `AutoGeneratedType`.
- **Turning it off:** `--no-clipboard` on the host or on the client turns
  sharing off for its sessions. That side's log says `clipboard: off
  (--no-clipboard)` and the other side's says `clipboard: off (not shared by
  the client)` (or `by the host`). `hyperspace-host --view-only` shares no
  clipboard either.
- **Logs** name only each copy's type and size (`clipboard: sent text (N
  bytes) and image (PNG, N bytes)`), never what it holds; the end of each
  session logs the totals.
- **Versions:** sharing needs the host and the client at 0.4.0 or later;
  with an older side the clipboard is off.
- **Through a relay,** copies are carried like the rest of the session,
  encrypted end to end; the relay needs no update.

## Microphone

What the Mac's microphone hears can be heard on the PC, as if a microphone
were plugged into the PC: apps there (a call, a voice chat, a recorder) hear
you speak into the Mac. The host plays it into a virtual microphone on the
PC, by default the one Steam installs, **Steam Streaming Microphone**. It
travels inside the same encrypted session, directly or through a relay.

- **Set it up once:** Steam installs that microphone with its recording side
  disabled. Either run `hyperspace-host --mic-setup` once: it shows both
  sides of the device, enables the recording side if it is disabled, sets
  the device's two volumes to 0 dB, and exits (it starts no session). Or do
  it by hand: Sound settings > Recording > show disabled devices >
  right-click Steam Streaming Microphone > Enable. Until then the host's log
  says `mic: not available: the recording side of 'Steam Streaming
  Microphone' is disabled: run --mic-setup or enable it in Sound settings`,
  and the session goes on without the microphone.
- **Why the volumes:** Windows applies the virtual microphone's two volumes
  (its playback side, which the host plays into, and its recording side,
  which apps record from) to the sound itself. On the PC it was tried on
  they added up to about +6 dB: apps heard the Mac louder than it sent, and
  loud sounds came out clipped. At 0 dB on both sides they hear it as it is
  sent. `--mic-setup` prints the volumes it found and the ones it set, and
  how to put the old ones back by hand; it changes nothing when both are at
  0 dB already, and touches no other device. It enables the recording side
  and sets both volumes of the device named by `--mic-device`, so naming a
  real headset would put its speaker at 100 %: only name a virtual
  microphone. The host itself never changes
  a volume: when the two together are more than 1 dB away from 0 dB, its
  log says so once per start, and to run `--mic-setup`.
- **While it is on,** the virtual microphone is the PC's recording default,
  so apps that record from the default hear it with nothing to change. The
  earlier defaults come back 3 s after the last sound the Mac sent, whether
  its microphone was switched off or the sound stopped coming; switched on
  again within those 3 s, it keeps them switched, with no second change.
  They come back at once at the end of the session, when the host exits,
  when its window is closed and when it stops on an internal error. A
  default changed in the meantime is left as it was set. If the host could
  not put them back (it was killed, the PC lost power), it tries again the
  next time it starts, and after 3 starts it says to set them by hand.
  `--mic-default keep` leaves the defaults alone: choose Steam Streaming
  Microphone in the app instead.
- **Turn the Mac microphone on before you press record:** an app that is
  already recording when the default changes may keep the earlier
  microphone.
- **Nothing of the sound is kept:** the host's log gives counts and a level
  each time the Mac microphone is switched on and off, never the sound. The
  client stops sending only when the microphone is switched off or the
  session ends, never at a pause in speech: a pause is sent as silence.
- **Options:** `--mic off` turns it off; `--mic-device <NAME>` plays into
  another virtual microphone (the name shown under it in Sound settings);
  `--view-only` turns it off too.
- **From the client:** the Mac switches its microphone on and off in the
  window's menu (see [The microphone](#the-microphone)).
  To check the PC side without a Mac,
  `hyperspace-client --headless --mic-tone 440` sends a test tone in place
  of the microphone.

## With the monitor off

With every monitor of the PC turned off or unplugged, Windows hands the host
no new pictures and the Mac would show a black screen. The host then streams a
virtual display instead, through the Parsec Virtual Display Driver. The driver
is not part of hyperspace: install it separately (the host talks to it as
described by [parsec-vdd](https://github.com/nomi-san/parsec-vdd)).
`hyperspace-host --list` says whether a monitor is connected and whether the
driver answers.

- **A session that starts with no monitor connected** adds one virtual
  display, 1920x1080 at 60 Hz (or the size of the screen Windows kept from
  the last monitor, when that is larger), and streams it; the GPU's hardware
  encoder works on it as on a monitor (seen on a test PC with an NVIDIA card).
  While it is there, Windows puts the whole desktop on it and `--display`
  does not apply. A session that starts at the lock screen or under a UAC
  prompt, which Windows lets nothing capture, ends after 3 seconds of trying
  to capture it: the host removes its virtual display at once and logs why,
  and the client says the host failed to start capture. If that screen comes up during a session,
  the host keeps its virtual display and waits for the screen to close (from
  the code).
- **With a monitor on,** nothing changes. The host only looks for the
  monitor when the picture has been still for 2 seconds, and only acts when
  two looks in a row, 2 seconds apart, agree: a monitor that blinks while
  waking from standby switches nothing (from the code and tests).
- **If the monitor goes off during a session,** the host switches, about 4
  seconds later, to a virtual display of the same size as the picture so
  far. **When a monitor is connected again,** it removes the virtual display
  and streams the monitor. If Windows takes the virtual display away itself
  and the monitor goes off again, the host adds a new one (from the code and
  tests; not yet tried on a PC).
- **The virtual display is removed** when the session ends. If the host stops
  without warning, the driver removes it about 2 seconds later (seen on a
  test PC). A session that starts right after another waits up to 13 seconds
  for the previous virtual display to leave and for the screen it stood in
  for to get its mode back (from the code).
- Without the driver, or if it refuses, the host logs one line and streams as
  before: when the monitor goes off during a session, it waits for a monitor
  for as long as the session lasts. Meanwhile, while no monitor is connected,
  it tries a virtual display again, 5 seconds later at first, then less and
  less often, down to once a minute, and streams whichever comes first (from
  the code and tests). `--virtual-display off` turns all of this off.
- When a virtual display leaves with the monitor still off, Windows brings
  back the screen it kept at a smaller size (1024x768 on a test PC). The host
  then gives that screen the mode it had before the virtual display came
  (1920x1080 at 60 Hz again on the same test PC). This lasts until Windows
  changes its displays again; nothing is written to its settings. If the
  host stops without warning, the smaller size stays (from the code). A
  monitor turned on again is expected to come back at its own size (not yet
  checked).

## Security

Only a paired client can connect, and everything is encrypted.

- The pairing string contains a random 256-bit key. Host and client run a
  Noise `NNpsk0` handshake (ephemeral X25519 mixed with that key), then seal
  every packet - video, input, cursor, clipboard - with ChaCha20-Poly1305,
  with replay protection. Each session has fresh keys; recorded traffic
  stays private even if the pairing key leaks later.
- The host answers nothing it cannot authenticate. To a port scanner it looks
  exactly like a closed port.
- There is no password to type, and none to guess: **the pairing string is
  the credential.** Treat it like an SSH private key. It is stored in
  `%APPDATA%\hyperspace` on the host and `~/.config/hyperspace` on the client.
  If it leaks, run `hyperspace-host --new-key` and pair again.
- A relay sees only ciphertext, the room id and the IP addresses of both
  ends, never the pairing key: the pairing string stays the only secret.
- Logs name each copy shared through the clipboard by its type and size
  only. Copies an app marks private are not shared, and `--no-clipboard`
  turns sharing off (see [Copy and paste](#copy-and-paste)).
- The microphone is off at every start. Its sound is sealed like every other
  packet, and neither end writes it anywhere: the host logs only its level
  and packet counts, at the start and end of each burst (see
  [The microphone](#the-microphone)).

### Client shortcuts

| Shortcut | Action |
| --- | --- |
| `Ctrl+Option+Cmd+Q` | Disconnect and quit |
| `Ctrl+Option+Cmd+F` | Toggle fullscreen |
| `Ctrl+Option+Cmd+S` | Toggle the statistics in the title bar |
| `Ctrl+Option+Cmd+M` | Open or close the settings menu |
| `Escape` twice | Show the menu button (the first press still reaches the PC) |

Keys are forwarded by physical position: `Control` is Ctrl, `Option` is Alt
and `Command` is the Windows key. So by default `Cmd+V` reaches the PC as
`Win+V`, which opens Windows' clipboard history: paste on the PC with
`Control+V`. Pass `--cmd-as-ctrl` if you would rather have `Cmd+C` /
`Cmd+V` act as `Ctrl+C` / `Ctrl+V`. Pass `--cmd-as-alt` instead to send both
`Command` keys as the left Alt and the `Option` keys as the Windows keys, so
that `Cmd+V` reaches the PC as `Alt+V` (see
[Copy and paste](#copy-and-paste) for what that means while a copy is on
its way). With either option, `Control`, `Shift` and `Caps Lock` are sent
as without it; `Fn` is never sent. The client refuses `--cmd-as-alt`
together with `--cmd-as-ctrl`. Both are off by default. The menu's *Command
key sends* setting makes the same choice and remembers it; an option given at
launch wins for that run. System shortcuts that macOS handles itself
(`Cmd+Tab`, Mission Control, …) stay on the Mac.

### The menu

The window has a small settings menu that floats over the video and stays
out of the way while you control the PC.

- **Calling it up:** press `Escape` twice quickly (within 0.35 s). The first
  press reaches the PC without delay, so `Escape` works on the PC as before;
  the second only calls up the menu, so the PC sees one `Escape`. To send the
  PC two quick `Escape`s, set *Menu shortcut* to Off. A faint *Menu* button
  appears at the top of the video; with the pointer over it, it turns opaque,
  and a click (or `Enter`) opens the settings. Left alone, the button goes
  away after 5 seconds.
  `Ctrl+Option+Cmd+M` opens and closes the settings directly, always.
- **While the pointer is over the menu,** the mouse and keyboard stay on the
  Mac: nothing reaches the PC. When the pointer comes over the menu, or the
  settings open, any key or button still held on the PC is released. A drag
  that starts in the video stays the PC's until you let go, even across the
  menu.
- **Closing it:** `Escape`, the `×`, `Ctrl+Option+Cmd+M`, or a click in the
  video. A click in the video only closes the settings; with only the button
  showing, the click also reaches the PC. Typing with the pointer away from
  the settings closes them and the key goes to the PC. A key that opened or
  closed the menu stays on the Mac until you let it go.
- **Moving it:** drag the button or the settings' title. The menu keeps its
  place, also in full screen and from one launch to the next.
- **In the settings,** click a value to go to the next one (the arrow on its
  left goes back), or, with the pointer over the settings, use the arrow keys
  and `Enter`. The top line shows the
  latency, frame rate, bitrate and packet loss, every second.

| Setting | Values | Takes effect |
| --- | --- | --- |
| Video bitrate | Auto, 5, 10, 20, 40, 80 Mbit/s | At once, up to the ceiling the session started with; otherwise by reconnecting |
| Frame rate | Display (this screen's refresh rate), 30, 60 | By reconnecting |
| Codec | Auto, HEVC, H.264 | By reconnecting |
| Command key sends | Windows, Ctrl, Alt (see above) | At once |
| Shared clipboard | On, Off | By reconnecting |
| Full screen | On, Off | At once |
| Stats in the title | On, Off | At once |
| Menu shortcut | Double Esc, Off (`Ctrl+Option+Cmd+M` only) | At once |
| Microphone | Off, On (see [The microphone](#the-microphone)); off at every start | At once |
| Disconnect | Ends the session and closes the window (by a click only) | At once |

To apply such a setting, the client reconnects: a new session starts at
once with the new setting, the picture stops until it is up, and the
settings' top line says *Applying the new settings…* meanwhile. Changes
made close together go in one reconnect. Such a setting is saved only once the new session uses
it. If the PC refuses it (a host started with `--codec hevc`, asked for
H.264), the client connects again with the settings it had, the row goes
back to its old value, nothing is saved, and the top line says *The PC
refused the change: settings put back.* until the next change or until the
settings close. If the PC never answers with the change (the link is down
for all its tries), the same happens, and the line says *No answer from the
PC: settings put back.* A refusal at launch goes the same way: if the PC cannot start a stream
with the saved bitrate, frame rate, codec or clipboard setting, the client
connects again with the defaults for those four (an option on the command
line still wins), and the settings open on the refused line. The file is not
changed, so the next launch tries the saved values again; picking a value
the PC takes saves it. All of this is from the code; not yet tried on a Mac.
`Ctrl+Option+Cmd+F` and `Ctrl+Option+Cmd+S` change *Full screen* and *Stats
in the title* for the current run only; the menu's rows remember them.
Settings are remembered in `settings.txt` in `~/.config/hyperspace`, next to
the remembered host. Only the menu writes it, one `key = value` per line,
and it never holds the pairing key. An option on the command line (`--fps`,
`--bitrate`, `--codec`, `--fullscreen`, `--cmd-as-ctrl`, `--cmd-as-alt`,
`--no-clipboard`) wins over the saved value for that run: its row says so
and cannot be changed, except *Full screen*, which can be toggled but is not
saved then. With no `settings.txt`, the client behaves exactly as without
the menu.

### The microphone

The menu's *Microphone* row sends this Mac's microphone to the PC, where
programs can record it as a microphone, for a voice message or a call. It
is off at every start and the menu never remembers it. While it is off, the
client opens no audio device and asks macOS nothing. The only difference on
the wire is one more bit in its hello, which says it can send a microphone;
the host's answer says whether it takes one. The Mac side is compiled for
macOS and its logic tested on Linux, but it has not yet run on a Mac.

To use it:

1. On the PC, run `hyperspace-host --mic-setup` once (see
   [Microphone](#microphone)).
2. On the Mac, open the menu: `Escape` twice then the *Menu* button, or
   `Ctrl+Option+Cmd+M`.
3. Click *Microphone* to switch it on, before you press record in the
   program on the PC: a program that is already recording keeps the
   microphone it started with.
4. The first time, macOS asks the terminal app that started the client for
   the microphone permission (see below).

- **The switch:** a bar next to it shows the level, so you can see that it
  hears you. Click again to turn it off: capture stops at once; the last
  100-150 ms already captured still go out.
- **While it is on,** it always shows: with the menu hidden, a small red
  dot stays where the *Menu* button sits (the pointer over it stays on the
  Mac, like over the button, and a click opens the settings), and the
  window's title ends with *- microphone on*.
- **The first time,** macOS asks whether the microphone may be used. The
  answer goes to the terminal app that started the client, not to
  hyperspace, and macOS remembers it. Terminal and iTerm2 are known to carry
  the text macOS needs to ask; another terminal may refuse the microphone.
  When no terminal app started it, macOS asks for hyperspace itself, with
  the text the client carries for that. To change the answer later: System
  Settings > Privacy & Security > Microphone.
- **What is sent:** the Mac's default input, mixed down to mono, as 48 kHz
  16-bit samples: under 1 Mbit/s, only while the switch is on. Of an
  interface with several inputs, only those that carried sound in the last
  2 seconds are mixed, so one microphone on a many-input interface is not
  made quieter. If that input goes away (a headset unplugged) or another
  becomes the default, the client starts again on the new default input,
  and silence goes to the PC meanwhile, so its recording default stays
  switched. After 3 such restarts in 30
  seconds, or when one fails, the switch goes off and the line says the
  microphone could not start (from the code; not yet tried on a Mac).

When the microphone cannot go to the PC, the switch goes back off and a
line under the rows says why:

| Line | What it means |
| --- | --- |
| *Answer the macOS dialog…* | macOS is asking; the sound starts once you allow it |
| *macOS refused microphone access…* | macOS said no, now or before: allow the terminal app in System Settings, then turn the switch on again |
| *This Mac does not allow the microphone…* | The Mac's administrator forbids it (a managed Mac): no setting of yours changes that |
| *The PC did not take the microphone…* | Nothing to play it into (run `hyperspace-host --mic-setup` on the PC), its hyperspace is older than 0.6.0 (update it), or it runs with `--mic off` or `--view-only` |
| *This Mac's microphone could not start.* | No input on this Mac, macOS could not open it, or its input changed too often; the client's log says why |

On the PC, the host plays the sound into a virtual microphone (by default
*Steam Streaming Microphone*) and, unless told `--mic-default keep`, makes
it the recording default while the sound comes, through pauses in speech
too (silence is sent as silence). For the host's options, and when the
earlier defaults come back, see [Microphone](#microphone).

### Options

```
hyperspace-client pair <PAIRING-STRING>
hyperspace-client [HOST[:PORT]] [--fps N] [--bitrate MBIT] [--codec h264|hevc]
                  [--fullscreen] [--cmd-as-ctrl|--cmd-as-alt]
                  [--no-clipboard] [--stats]
                  [--no-lookup] [--relay URL|off] [--relay-check URL]

hyperspace-host [--port N] [--bind ADDR:PORT] [--display N] [--codec h264|hevc]
                [--encoder auto|hw|sw] [--bitrate MBIT] [--max-fps N]
                [--view-only] [--no-clipboard] [--once]
                [--virtual-display auto|off]
                [--mic auto|off] [--mic-device NAME] [--mic-default switch|keep]
                [--public-host NAME] [--no-upnp] [--no-dht] [--new-key]
                [--relay URL|off] [--relay-id] [--relay-check URL]
                [--list] [--self-test] [--mic-setup]

hyperspace-relay --allow FILE [--listen ADDR:PORT] [--max-rooms N]
                 [--max-clients N] [--rate-mbit N]
```

- The client asks for its display's refresh rate (120 fps on a ProMotion
  panel); the host caps it at its own monitor's refresh rate.
- On the LAN the default bitrate scales with resolution (about 31 Mbit/s for
  1440p60, 70 Mbit/s for 4K60) and that is also the ceiling the automatic
  adaptation works under. `--bitrate` pins it.
- `hyperspace-client 192.168.1.50` connects to the paired host at one
  specific address.
- The client's `--fps`, `--bitrate`, `--codec`, `--fullscreen`,
  `--cmd-as-ctrl`, `--cmd-as-alt` and `--no-clipboard` win over the settings
  saved by [the menu](#the-menu) for that run, and leave them as they are.
- `hyperspace-host --list` shows displays and available encoders;
  `hyperspace-host --self-test` checks capture and encoding locally and
  prints how long a frame takes to encode.
- `--bind ADDR:PORT` makes the host listen on one address only (by default
  it listens on all, IPv4 and IPv6); `--once` makes it exit when the first
  session ends.
- `--no-clipboard`, on the host or the client, turns clipboard sharing off;
  `--view-only` makes the host ignore the remote mouse and keyboard and
  share no clipboard either.
- `--virtual-display off` stops the host from adding a virtual display when
  no monitor is connected (default `auto`, see
  [With the monitor off](#with-the-monitor-off)).
- `--mic`, `--mic-device`, `--mic-default` and `--mic-setup`: see
  [Microphone](#microphone).
- `--relay URL` (`wss://...`) is remembered on both ends until `--relay off`;
  on the client it is used when the host's addresses do not answer.
  `--relay-check URL` checks that a relay can be reached, then exits.
  `hyperspace-host --relay-id` prints the line for the relay's allow list,
  then exits.
- `hyperspace-relay` listens on `127.0.0.1:47800` by default. `--max-rooms`
  (default 16) and `--max-clients` (clients per room, default 4) bound its
  memory: about 1 MiB per seat in the worst case, which it prints as it
  starts. `--rate-mbit` limits each room per direction (default 60, 0 = none).
  `--open` admits every room instead of an allow list, for tests only.

## Why it is fast

Every stage is the shortest path the platform offers, and nothing waits in a
queue.

| Stage | How | Cost |
| --- | --- | --- |
| Capture | DXGI Desktop Duplication: the compositor hands over its own GPU texture the moment a frame is presented. Event-driven, no polling. | ~0 |
| Colour conversion | BGRA→NV12 on the GPU's fixed-function video processor. The frame never leaves VRAM. | < 1 ms |
| Encode | The GPU vendor's hardware encoder (NVENC / AMF / Quick Sync) through Media Foundation, fed D3D11 textures directly. Low-latency mode, CBR, no B-frames, no lookahead, infinite GOP. A dedicated thread ships each frame the instant it is produced. | 2–6 ms |
| Transport | One UDP flow, no head-of-line blocking. Frames are split into MTU-sized datagrams, sealed (about a microsecond each) and sent immediately. Lost datagrams are re-requested at once; if that fails a keyframe is requested. No jitter buffer: the bitrate follows the path instead. | network |
| Decode | VideoToolbox hardware decoder, called synchronously on the receive thread. | 2–5 ms |
| Present | The decoded IOSurface is sampled by a Metal shader with no copies and presented with display sync off: no swap-chain queue. | < 1 vsync |
| Pointer | The Mac draws its own cursor (using the host's cursor image), so pointer motion has zero added latency. | 0 |
| Input | Sent the moment the event arrives; every datagram repeats unacknowledged events, so a lost packet never costs a retransmit timeout. Injected with `SendInput`. | network |

The title bar shows the measured capture→presented latency (host and client
clocks are synchronised over the same connection), frame rate, bitrate and
round-trip time.

Input waits in three cases, all for the clipboard (see
[Copy and paste](#copy-and-paste)):

- The first input from the Mac (a key, a click, a scroll or a pointer move)
  after the client reads a new copy, when its window comes to the front or
  as the session starts, waits up to 50 ms, so that the copy starts going
  out first.
- A paste on the PC can wait up to 1 s for a copy still on its way.
- While the client converts an image the Mac holds only as TIFF, which can
  take a while for a large, detailed image, all input waits (keys, clicks,
  scrolls, pointer moves), then reaches the PC all together (from the code;
  not yet tried on a Mac in use).

When nothing on screen changes, little is sent: mostly small status and ping
packets, about five to ten a second each way, and any copy made on either
side. The pipeline only runs while a client is connected.

## Limitations

- No sound from the PC, file transfer or multi-monitor switching
  (`--display N` picks which monitor to stream). The clipboard carries text
  and images only (see [Copy and paste](#copy-and-paste)).
- With every monitor of the PC off, the picture needs the Parsec Virtual
  Display Driver, installed separately; without it the Mac shows a black
  screen (see [With the monitor off](#with-the-monitor-off)).
- On the PC, only a paste typed on the keyboard (`Ctrl+V`, `Shift+Insert` or
  `Win+V`, recognised by key position) waits for a copy still on its way from
  the Mac: a paste from a menu or a right-click does not, and neither does
  one on a PC keyboard layout that puts V on another key.
- Outside access needs one of: UPnP on the router, a manually forwarded
  port, IPv6 at both ends, or a relay. Without a relay, a host behind
  carrier-grade NAT without IPv6 cannot be reached.
- Through a relay, each room is limited to 60 Mbit/s in each direction by
  default, and the longer path over TCP adds delay.
- If the relay stops answering during a relayed session, host and client
  both go back to it on their own, and a cut of a second or two can pass
  unnoticed. After 5 s without data from the host, the session ends and the
  client connects again, directly and through the relay: 3 attempts, after
  waits of about 0.5, 1 and 2 s, each lasting up to `--connect-timeout`
  (15 s by default). So about 50 s after the relay went silent, the client stops with
  an error that lists each address it tried and what the relay answered.
  The host keeps trying, but after a long outage only every 30 s or so, so
  it can be back after the client has stopped: run `hyperspace-client` again
  once the relay is back.
- A pairing made before 0.3.0 has no relay in it: run the client once with
  `--relay URL`, or pair again.
- Two hosts with the same pairing key replace each other on the relay, and
  the host log says so. Run one host per key.
- An explicit HTTP proxy is not supported: the relay connection goes
  straight out over TLS, on port 443 for a `wss://` URL.
- One paired key per host; anyone holding the pairing string has full
  control of the PC.
- UAC prompts and the lock/login screen run on Windows' secure desktop, which
  a normal process can neither capture nor control: the stream pauses until
  it is dismissed locally.
- Remote input aimed at a window that runs as administrator (an
  administrator terminal, an installer) does not reach it, while the picture
  keeps coming (seen in use; a Windows rule): keys typed while such a window
  is in front, and clicks and wheel turns on it. Clicking a normal window or
  the taskbar gives control back (by the same rule). By Windows' rules, a
  `hyperspace-host` started as administrator should reach such windows too:
  right-click it and choose *Run as administrator*, or start it from an
  administrator terminal. Started that way, the host no longer reports
  refused input when such a window is in front (seen on a test PC); whether
  that window responds from a Mac has not been checked yet. The host says at
  startup whether it runs as administrator, and its log says when such a
  window refuses the input. The Mac client shows it too, in its window title
  while it lasts and in its log (not yet seen on a Mac). In full screen the
  title bar is mostly out of view, so look for the notice in the client log
  (from the code; not yet seen on a Mac). The notice needs both the host and
  the client at 0.3.2 or later: an older client shows nothing new, and an
  older host never sends it (from the code and a test that imitates the old
  client). The pairing key and the relay setting are kept per account, in
  `%APPDATA%\hyperspace`: started directly (right-click or an administrator
  terminal) under another Windows account, the host finds no key, makes a
  new one (its log says "generated a new pairing key") and every client must
  pair again, while the launcher `Start hyperspace host.cmd`, double-clicked,
  keeps the folder of the account that double-clicks it (both from the code
  and by Windows' rules; not tried with a second account).
- Absolute pointer only: games that capture the mouse for camera control will
  not work properly yet.
- Video is 4:2:0 8-bit SDR.
- The cursor image is resampled to match the video scale, so it can look
  slightly soft on Retina displays.
- The protocol version has not changed since 0.3.0: host and client
  versions 0.3.0 to 0.6.0 should connect to each other, but this has not
  been tried with older binaries, apart from a 0.5.0 test client with the
  published 0.4.0 host in an automated test. Updating both brings every
  fix; the notice of refused mouse and keyboard needs both at 0.3.2 or
  later, and clipboard sharing needs both at 0.4.0 or later (with an older
  side the clipboard is off). The microphone needs both at 0.6.0 or later
  (with an older host, the client's Microphone switch turns off). For any
  other pair, keep the host and the client on the same version.

## Building

```bash
cargo build --release            # host on Windows, client on macOS, relay on Linux
cargo test --workspace           # protocol, loss recovery, colour conversion
bash scripts/e2e.sh              # real binaries: pairing, wrong key, port forwarding, packet loss, relay fallback, clipboard
```

The host and a headless client build on every platform: `hyperspace-host
--file stream.h264` replays an encoded stream instead of capturing a desktop,
which lets the whole transport be tested without Windows or a GPU.

```
crates/proto    wire format, encryption, pairing, address lookup, loss recovery, rate control, clipboard transfer
crates/host     session server, router port mapping; Windows capture → convert → encode → inject, clipboard
crates/client   session loop; macOS window, VideoToolbox, Metal, input capture, pasteboard
crates/bridge   the host's and the client's link to a relay
crates/relay    the relay server (hyperspace-relay)
```

Releases are built and published by GitHub Actions: bump `version` in the
root `Cargo.toml` and push the default branch (or push a `v*` tag).
