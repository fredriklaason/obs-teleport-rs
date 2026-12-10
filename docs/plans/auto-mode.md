# Plan: Auto mode and the direct cable

Status: Part A (A1, A2, the "blocked" line, A4) shipped in 1.3.0; "What
exists today" below describes the code before it.
macOS reads Wi-Fi from the `SIOCGIFFUNCTIONALTYPE` ioctl rather than
SystemConfiguration. Not yet tried on two real PCs with a cable. Parts B
and C (apart from the blocked line) are not started.

Goal: a streamer plugs one Ethernet cable between the two PCs, ticks
"send", picks the stream on the other side, and gets the best path and
codec without setting an IP address, a codec or a quality. When something
is wrong, the source says what in one sentence.

Three parts that ship separately: the direct cable without addresses,
HDR and codec choice, and the plain-English health line ("Link Doctor").

## What exists today

- The README tells users to give each end of a direct cable a fixed
  address and pin the sender's interface (README, "Which network?").
- mdns-sd announces on every up interface, link-local included
  (`my_ip_interfaces` in mdns-sd 0.22.1 filters only loopback and p2p).
  So on a cable with self-assigned IPv4 (169.254.x.x) the sender is
  probably already discoverable there. Not tested.
- The receiver tries a peer's addresses in `IpAddr` order, IPv4 first
  (`Peer::socket_addrs`, `crates/engine/src/discovery.rs:31`; sorted at
  line 211), and keeps the first that connects. 10.x < 169.254.x <
  192.168.x, so whether the direct cable wins is an accident of numbering.
- The sender listens on IPv4 only (`0.0.0.0`,
  `crates/engine/src/sender.rs:145`), and discovery drops IPv6 scope ids
  (`to_ip_addr()`), so IPv6 link-local (fe80::), which every OS assigns
  the moment a cable is plugged in, cannot be used.
- HDR: the program route's JPEG path asks OBS to convert formats it cannot
  read, P010 included, to I420 (`crates/plugin/src/program.rs:371`; Any
  Source the same at `crates/plugin/src/any_source.rs:136`), and
  `push_video` labels every JPEG frame SDR
  (`crates/engine/src/sender.rs:245`). The async filters drop frames in
  formats the JPEG path cannot read (`bridge::frame_ref` returns `None`).
  The HEVC path keeps the canvas's format and transfer
  (`encoding::start_encoder`).

Correction to the proposal: an HDR canvas on JPEG does send video, but
converted to 8-bit with the canvas's colour space and labelled SDR, so the
receiver most likely shows wrong colours rather than nothing. Verify
before deciding the fix (step B1).

Two facts that shape the direct-cable part:

- Windows waits for DHCP to fail before self-assigning 169.254.x.x, often
  close to a minute. IPv6 link-local is there at once.
- Windows files a network without a gateway as "Unidentified network",
  Public profile. The firewall prompt OBS raised on first run allowed
  Private networks by default, so the sender's listener may be blocked
  on exactly the cable we want to use. docs/DESIGN.md §10 rules out
  editing the firewall; we can detect it and say what to do.

## Part A: the direct cable with no addresses

A1. IPv6 link-local end to end.
- Sender: listen dual-stack (`[::]` with `IPV6_V6ONLY` off through
  `socket2`; fall back to two listeners where dual-stack is refused).
  With an interface pinned, bind that address as today.
- Discovery: keep the scope id mdns-sd parses for fe80:: addresses and
  store `SocketAddr` (`SocketAddrV6` with `scope_id`) in `Peer` instead of
  `IpAddr`. `interfaces()` keeps hiding link-local from the pin list.
- Tests: discovery unit test with a scoped fe80 record; loopback test that
  connects over `::1` (CI cannot make a real link-local pair).

A2. Pick the best path, not the first.
- New module `engine::netinfo`: for a local address, its interface's link
  speed and whether it is wired, wireless or virtual. Linux:
  `/sys/class/net/<if>/speed` and `/wireless`. Windows: `GetIfTable2`
  (`TransmitLinkSpeed`, `Type` 71 for Wi-Fi) through `windows-sys`.
  macOS: `getifaddrs` `if_data.ifi_baudrate`, and SystemConfiguration's
  interface type for Wi-Fi (macOS reports Wi-Fi as Ethernet type).
  Unknown is a valid answer everywhere.
- `resolve` becomes rank-and-race: connect to every candidate at once
  with the 1 s timeout, read each socket's local address, and rank by
  wired over wireless, then link speed, then connect time. Keep the best,
  close the rest before sending a Hello (the sender's `read_hello` sees
  EOF and returns quietly). The remembered address joins the race.
- Do not switch paths mid-stream: a better path appearing later is used
  on the next connection. With the hold-frame plan, a deliberate switch
  later is cheap, but not part of this plan.
- Tests: a ranking unit test over synthetic candidates; loopback test
  with two listeners where the "slower" one answers first.

A3. Tell the user when the cable is there but blocked: see Part C.

A4. README: "A cable straight between the two PCs works. No addresses to
set." Keep the fixed-address recipe under Troubleshooting for networks
where link-local is filtered.

## Part B: HDR and codec choice

B1. Find out what HDR on JPEG does now. OBS on Windows with an HDR canvas
(Rec. 2100 PQ, P010), program sender on JPEG: record what the receiver
shows and what `video_output_info` says about the converted colour space.
Then pick one:
- If OBS can convert the output to Rec. 709 SDR for us (conversion with
  `colorspace = VIDEO_CS_709`), do that for JPEG and label SDR: correct
  picture, no HDR.
- If not, refuse with a clear status ("this canvas is HDR: use HEVC")
  instead of sending wrong colours.

B2. Filters: the async filters (`Teleport RS`, `(Video)`) on a P010 or
I010 source drop every frame silently today. Log once and show it in the
filter's properties; converting 10-bit to 8-bit planar in `media::convert`
is cheap and fixes it for SDR sources that happen to be 10-bit.

B3. "Automatic" codec. New first item in the Codec list, default for new
settings only (existing settings keep their codec).
- HDR canvas → HEVC (10-bit, PQ/HLG carried already).
- Otherwise JPEG at first. If, after a receiver connects, its
  `ReceiverReport` capacity (rate-control plan, phase 1) is under the
  measured JPEG bitrate × 1.3 for 10 s, or the sender drops for it as
  lagging, switch to HEVC (H.264 if a receiver lacks HEVC; stay JPEG with
  the adaptive quality if a receiver has no FFmpeg at all).
- Switching codec restarts the route (`Route::apply` stops and starts the
  output) and the receivers reconnect, so ship this after the hold-frame
  plan: the switch is then a short freeze, not black.
- Never switch back within a session: no flapping. A new session starts
  from JPEG again, so a fixed network is picked up next time.
- Show the choice in the Tools dialog: "Automatic: HEVC (link 300 Mbit/s,
  JPEG needs 510)".

The receiver needs no change for B3: it already follows `StreamInfo`.

## Part C: the health line

One line at the top of the receiver's status, from facts the engine
already has or gains above, worst first:

| Condition | Source | Says |
|---|---|---|
| Discovered address that never connects while another works | `resolve` race | "The direct cable to 'Gaming PC' is blocked. On that PC, set the network to Private or allow OBS on public networks." (Windows sender) |
| Interface at 10/100 Mbit/s | `netinfo` | "This link runs at 100 Mbit/s: check the cable or port." |
| Path is Wi-Fi with JPEG | `netinfo` | "Connected over Wi-Fi: use HEVC or Automatic." |
| Sender lagging or receiver behind this minute | stats | "Frames dropped: the link or this PC can't keep up." |
| Sender's internet and stream share one NIC (sender side, see below) | sender | "The stream shares the gaming PC's internet connection; a direct cable keeps game traffic apart." |
| Version mismatch | Hello | exists today in the log; surface it |
| All good | stats | "Good: 4.2 ms, no drops, wired 2.5 Gbit/s" |

Shared NIC check on the sender: the local address of a receiver's socket
against the address the OS would use for the internet (bind a UDP socket
and `connect` it to a public address, which sends nothing, then read its
local address). Same interface → shared. Show it in the sender's Tools
dialog, where the gaming PC's owner can act on it, rather than sending it
to the receiver.

Rules: plain sentences, one at a time, the same text in the minute log.
Every condition gets a unit test over synthetic stats, and the wording
goes in the README's Troubleshooting.

## Order

1. A1, A2 (cable works and wins) and the "blocked" line from C.
2. B1, B2 (HDR correctness).
3. The rest of C.
4. B3 after the hold-frame plan and rate-control phase 1.

## Done when

- Two PCs on one cable with no configuration on either side connect over
  that cable within 5 s of plugging it in, on macOS and Windows, while a
  LAN path to the same sender also exists.
- An HDR canvas never sends wrong colours: correct SDR, HEVC, or a clear
  refusal.
- Automatic picks HEVC on a link that cannot carry JPEG within 15 s,
  shows why, and never switches twice in one session.
- Each health condition is covered by a test and appears in the README.
