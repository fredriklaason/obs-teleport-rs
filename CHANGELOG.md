# Changelog

<!-- Each section becomes a GitHub release's notes as is. Keep each entry
to one or two lines: what a user sees change, and the one number that
matters. Leave out how it works and how it was measured; that belongs in
the commit message. -->

## 1.10.1 (2026-12-27)

- Fixed a brief webcam flicker when playback delay changes midstream.
  The local mic and camera now keep the delay picked at connection.
- Click **Resync** below **Delay mic and camera** to match the current
  playback delay. The camera may blink once when you do.
- Update the streaming PC for this fix. The gaming PC can stay on 1.10.0.

## 1.10.0 (2026-12-23)

- Fixed a short network stall sometimes restarting the stream and losing the
  picture and sound from the stall.
- A receiver now stays on one connection. If its cable is pulled it switches
  after 5 s instead of about 1 s, and it no longer moves from Wi-Fi to a cable
  mid-stream.
- The fix is on the receiving PC. 1.9 and 1.10 work together, but Teleport RS
  asks you to update the older one.

## 1.9.4 (2026-12-23)

- Fixed a short stall in the stream sometimes making OBS delay all its audio
  until OBS was restarted.
- Update the receiving PC for this fix. The sending PC can stay on 1.9.3.

## 1.9.3 (2026-12-23)

- **Tools → Teleport RS** now sets up both PCs. On the streaming PC, pick a
  stream and click **Add to current scene**: it fills the canvas.
- **Split into separate faders** adds a source for each audio track with one
  click, and stops the picture source from playing the same sound twice.
- Shorter settings: only what applies is shown. Security, the "avoid drops"
  options, On disconnect and Show frames immediately are in Show Advanced.
- If sending cannot start, for example because the port is taken, the
  sender now says why and what to change.
- A **Delay mic and camera** switch turns the local device delay off and
  on without clearing the chosen mic and camera.
- The receiver's status now starts with a **Check** line: what is wrong and
  how to fix it, such as a 100 Mbit/s cable or JPEG on Wi-Fi, or **Good**.
- Both PCs show the Teleport RS version on the other one, and say which to
  update when they are a release apart.
- Fixed **Teleport RS (Any Source)** sending sound but no picture.
- A filter's stream is now named after its source, like "Webcam (Gaming PC)",
  unless you set a Stream Name.
- Fixed a moment of old sound that a slow receiving PC could replay when
  it moved to a better connection.
- Fixed sound briefly waiting behind a video frame when the sender's audio
  timing changed.
- Update both PCs for all improvements. You can upgrade from 1.9.2 in
  either order.

## 1.9.2 (2026-12-20)

- Fixed an audio dropout that could last over half a second after a stall
  or a jump in audio timestamps.
- Update the receiving PC for this fix. The sending PC can stay on 1.9.1.

## 1.9.1 (2026-12-19)

- JPEG 90 keeps more detail in motion. At 1440p60, sending and receiving
  together used about a quarter less CPU on our test Mac.
- On a fast local connection, JPEG picture and sound start about
  0.4 seconds sooner.
- Sound gets through sooner during busy scenes. Separate audio tracks
  stay closer to the picture when OBS buffers sound on the sender.
- Fixed a dropout that could stretch from 21 to 64 ms after an earlier
  stall. The OBS log now shows when the mixer runs short of sound.
- Switching back to a better network connection frees the queued video
  as it plays, saving about 45 MiB in our 1440p60 test.
- Update the receiving PC for the dropout fix. Update both PCs for all
  improvements. You can upgrade from 1.9.0 in either order.

## 1.9.0 (2026-12-16)

- Lower delay: picture and sound now play about 37 ms after capture at
  1080p and 1440p over gigabit, down from 45-50 ms.
- Faster Frame Capture is now on by default, turns itself off if the GPU
  cannot keep up, and reports any fallback in Tools → Teleport RS. A
  setting you saved, on or off, is kept.
- The sender uses less CPU when the link sets the pace: about 20 % less at
  1080p and 10 % at 1440p and 4K over gigabit.
- Unchanged parts of the picture are no longer resent: a desktop clip fell
  from 308 to 76 Mbit/s (scenes moving everywhere don't shrink), without
  skewing link-capacity estimates on sparse scenes.
- Silent audio tracks no longer send zero PCM bytes (~3 Mbit/s saved per
  quiet track on multi-track setups, bit-identical on the receiver).
- New sender setting **Skip still areas that only flicker (experimental)**
  under Show Advanced, off by default: a MOBA clip fell from 247 to
  108 Mbit/s; slowly moving soft gradients may trail by a level.
- A sender or receiver now ends a connection after 5 s with nothing from the
  other PC, the same on every system. On Windows both did after 2 s, and a
  Mac or Linux sender only once its writes backed up.
- Update both PCs for the lower delay and the smaller stream. Compatible
  with 1.8.x; you can update either PC first.

## 1.8.8 (2026-12-14)

- When OBS on the sending PC adds audio buffering mid-stream (for example
  when launching or switching games), the sender now reports it directly so
  the receiver adapts right away without waiting for dropped audio.
- With buffered playback, picture delay (and synced local mic/camera) now
  automatically re-syncs to match persistent sender OBS audio buffering up
  to 250 ms, keeping gameplay and sound in lip-sync without adding global
  audio buffering to the streaming PC's OBS.
- Both sender and receiver status views (and receiver minute logs) now
  clearly flag elevated sender OBS audio buffering and tell you when
  restarting OBS on the sender will return to baseline delay.
- Update both PCs for proactive telemetry and automatic A/V re-sync.
  Compatible with 1.8.x; you can update either PC first.

## 1.8.7 (2026-12-13)

- Added **Full colour (4:4:4)** under **Faster Frame Capture** (off by
  default) for sharper coloured HUD text and thin UI lines on 2.5 GbE
  (~640 Mbit/s at 1440p60 JPEG 90). Changing Faster Frame Capture settings
  now applies immediately.
- Faster JPEG decoding and lower CPU usage across 1080p, 1440p and 4K,
  with steadier delivery under load.
- **Keep Transparency** on Teleport RS (Any Source) no longer darkens
  semi-transparent edges.
- Cleaner audio under clock drift, broader padding removal on H.264 and
  HEVC streams, Linux VA-API and legacy NVENC encoder support, and
  adaptive bitrate can now step down to 4 Mbps on congested links.
- Improved hardware and connection resilience: automatic fallback when a
  hardware encoder fails to start, mid-stream hardware decode recovery,
  automatic fallback if Faster Frame Capture's format becomes unsupported,
  and cleaner reconnect teardown with no detached threads.
- Clarified labels, inline warnings and tooltips across sender settings so
  bandwidth, encoder fallback, adaptive floor, readback latency and 2.5 GbE
  **Full colour (4:4:4)** trade-offs are clearer right inside OBS.
- Update both PCs for all improvements. Compatible with 1.8.x; you can
  update either PC first.

## 1.8.6 (2026-12-13)

- On macOS, starting and stopping a virtual machine or container no
  longer interrupts a healthy Wi-Fi stream by switching it to a virtual bridge.
- Fixed a brief audio dropout that could occur after reconnecting when
  playback started partway through an OBS audio block.
- Fixed frames briefly showing the wrong colour range when changing
  display settings or switching network paths.
- Update both PCs for all fixes. You can update either one first.

## 1.8.5 (2026-12-12)

- With buffered playback, game audio now recovers from repeated stalls
  even when they happen a second apart.
- With immediate playback, sound returns sooner when OBS on the gaming
  PC adds audio buffering.
- A single backlog of late audio packets no longer sets the playback
  delay for the next several seconds.
- Update the streaming PC to get these fixes. The gaming PC can stay on
  its current version.

## 1.8.4 (2026-12-12)

- Fixed intermittent audio dropouts that could continue after switching
  games if OBS on the gaming PC added audio buffering.
- Update the streaming PC to get the fix. The gaming PC can stay on its
  current version.

## 1.8.3 (2026-12-12)

- Game audio now recovers automatically if OBS on the gaming PC adds
  audio buffering, for example when switching games.
- Update the streaming PC to get the fix. Sound may lag behind the picture
  while the extra buffering is needed.

## 1.8.2 (2026-12-12)

- Buffered HEVC and H.264 playback can show more frames when packets
  arrive in bursts, without increasing the playback delay.
- HEVC and H.264 senders use less bandwidth on still scenes when the
  encoder adds padding. Picture quality stays the same.
- On a variable connection, try **Lower bitrate to avoid drops** in
  Tools → Teleport RS. It starts off and requires a compatible encoder.
- You can update either PC first. JPEG quality 90 remains the default.

[Choose a bitrate](https://github.com/fredriklaason/obs-teleport-rs/blob/v1.8.2/docs/SETUP.md#choosing-a-bitrate)

## 1.8.1 (2026-12-12)

- With a separate microphone, camera sync now avoids brief freezes caused
  by jumps in webcam timestamps.
- Update the streaming PC to apply the fix. Teleport RS switches its camera
  filter automatically and keeps your timing adjustments.

[Set up camera and microphone sync](https://github.com/fredriklaason/obs-teleport-rs/blob/v1.8.1/docs/SETUP.md#separate-audio-on-the-streaming-pc)

## 1.8.0 (2026-12-12)

- JPEG at quality 90 keeps more colour detail in HUD text, trees and
  textures. Our two 1440p60 scenes used 3–4.5% less bandwidth than in 1.7.0.
- The streaming PC spent 6–10% less CPU time decoding and receiving those
  scenes on an M5 Pro. The faster decoder also works with 1.7.0 senders.
- OBS now groups the stream, video and audio settings by task. Click
  **Refresh status** to see who is connected and check for dropped frames.
- New streams start at JPEG 90 with buffered playback. Automatic quality
  reduction remains off by default. Upgrading keeps your saved settings.
- "Lower quality to avoid drops" reacts faster to sustained slowdowns
  at high JPEG quality and ignores stalls that have already cleared.
- Audio and video timestamps stay closer to the sender's clock when
  timing replies have to wait behind large frames.
- Buffered playback hands ready frames to OBS earlier to reduce stutter
  at the same playback delay.

[Set up both PCs](https://github.com/fredriklaason/obs-teleport-rs/blob/v1.8.0/README.md#quick-start) ·
[Compare gameplay screenshots](https://github.com/fredriklaason/obs-teleport-rs/blob/v1.8.0/README.md#picture)

## 1.7.0 (2026-12-11)

- Video keeps playing when a slow start gives way to a fast connection.
  If video stalls during startup, audio can start after 3 seconds.
- With "Show frames as soon as they arrive", the source's sound no longer
  makes OBS add 21–42 ms of audio buffering to every source.
- Extra canvases with long IDs are discoverable. Reconnecting to a saved
  stream skips addresses that now belong to a different sender.
- Audio tracks release a removed picture source’s delay. Camera sync follows
  its own filter even after a rename.
- H.264 and HEVC handle software fallback more reliably. JPEG workers stop
  when the plugin unloads.
- Playback reuses video and audio buffers. Audio-only sources start fewer
  threads, and Faster Frame Capture skips stale frames under load.
- Source properties show frames received, decoded, queued, dropped during
  playback and handed to OBS separately.

## 1.6.4 (2026-12-11)

- Sound no longer drifts against the picture over long streams when the
  two PCs' clocks differ; it used to slip up to 70 ms and glitch every few minutes.
- A network hiccup no longer leaves the sound 21 ms or more late for good, or
  adds audio buffering that delays every source in OBS.

## 1.6.3 (2026-12-11)

- Hiding a Teleport RS filter with its eye icon now stops sending, and
  receivers no longer list it until it is shown again.

## 1.6.2 (2026-12-11)

- Changes to a Teleport RS filter's settings, such as its Stream Name,
  now apply right away instead of after OBS restarts.

Thanks to [nuttylmao](https://x.com/nuttylmao) for the bug reports.

## 1.6.1 (2026-12-11)

- "Teleport RS (Any Source)" can now be added to scenes, Windows Display
  Capture and other sources without audio; it is under Effect Filters.

## 1.6.0 (2026-12-11)

- Faster Frame Capture now works with a scaled output and costs the
  sender less CPU: about 0.8 ms per frame at 1080p and 3 ms at 4K.

## 1.5.0 (2026-12-11)

- Sound keeps its timing when the network is too slow for the video: at
  4K60 over gigabit it arrived up to 250 ms late, now within about 30
  ms.
- Faster Frame Capture copies each frame once instead of twice, saving
  about 0.2 ms per frame at 1080p and 0.9 ms at 4K.
- NV12 frames, OBS's default, start encoding sooner: about 0.05 ms per
  frame at 1440p and 0.1 ms at 4K.
- Both ends copy and allocate less per frame. The stream on the wire is
  unchanged.
- With "Lower Quality When the Network Is Busy" on, a receiver that read
  the sender's first clock answer late no longer keeps the quality at
  its lowest.
- On macOS, a sender with an automatic port no longer takes a port
  another program listens on over IPv4, which kept IPv4 receivers from
  reaching it.
- A receiver whose path to the sender goes silent (a pulled cable) moves
  to the sender's other address within about 0.6 s instead of 5 s, and
  the status line says which path it lost.
- After such a move the picture is back in about 0.9 s instead of 1.6 s,
  and its timestamps are no longer skewed by the new path.
- A receiver on a worse kind of path than the sender offers (Wi-Fi or a
  VPN while a cable works) checks every 10 s for a better one and moves
  to it without a freeze.
- With "Lower Quality When the Network Is Busy" on, moving to another
  path no longer lowers the JPEG quality.
- On Windows, removing or changing a receiving source, or stopping a
  sender, no longer freezes OBS for up to 5 s when the path is dead (a
  pulled cable).
- The once-a-minute and connection-end log lines show TCP resends,
  retransmission timeouts and the round trip.
- A receiving source's properties no longer freeze OBS's UI for up to a
  second while the source reconnects.
- Discovery caps what it keeps per sender, so a flood of announcements
  cannot overwhelm a receiver, and a bad announcement no longer freezes
  the Stream list.
- A sender whose video and audio timestamps are far apart (a source
  whose clock restarted) holds a slow receiver's queue to 500 ms of
  video, like any other: 65 MiB where a test queued 235.
- A sender's "ms queued" per receiver is right when video and audio
  timestamps are far apart; it could read 0 ms or 10 s too many.
- Harness: `--chaos` judges memory by the heap in use on macOS, so grown
  frame pools no longer fail it.

## 1.4.2 (2026-12-10)

- A malformed JPEG can no longer write past a receiver's frame buffer
  and corrupt OBS's memory.
- H.264/HEVC pictures over 8K are refused, as JPEG ones were.
- A hardware decoder that fails, followed by a software one that cannot
  open, no longer crashes OBS.
- A receiver whose sender hangs reconnects after 5 s of silence instead
  of showing "Connected" forever.
- A panic in a connection, decoder, encoder or listener restarts that
  part instead of freezing the source.
- Removing a source or closing OBS no longer waits on a busy decoder.
- The picked delay is at most 1 s; a sender's timestamps stepping while
  a connection settles could lock in seconds of delay.
- A sender keeps at most 8 unanswered pings per receiver, and a receiver
  connected to an older sender no longer grows its statistics without
  bound.

## 1.4.1 (2026-12-10)

- "Delay Microphone to Match" and "Delay Camera to Match" list only
  devices. The microphone list showed every source with sound, images in
  browser and media sources included, and the camera list every media
  source. Now the microphone list has Mic/Aux, Audio Input Capture
  sources and cameras with sound, and the camera list Video Capture
  Device, capture card, Blackmagic and NDI sources. A source picked
  before stays picked and listed.

## 1.4.0 (2026-12-10)

- Picture and sound play a fixed delay after capture, the same on every
  connection over the same network, so a microphone on the streaming PC
  can be lined up with the gameplay once, with its Sync Offset. The
  source picks the delay in the first second of a connection and shows it
  in its status line, for example "Picture and sound play 45 ms after
  capture". Before, OBS set the picture's delay from whichever frame came
  first, and added a frame interval each time a frame was late: in real
  libobs it ranged 18 to 46 ms between connections and only ever grew,
  while the sound kept its own timing. Now the source hands OBS each frame
  just before the render tick nearest its capture time plus the delay, and
  stamps the sound with the same delay. Teleport RS Audio Track sources
  play at the delay of the picture source of the same sender, and follow
  it when it picks a new one.
- The fixed delay is 5 ms shorter (20 ms instead of 25 in the localhost
  smoke test at 1080p60, whose sender skips the ~21 ms a real OBS sender
  takes to hand over a frame). The sound now goes to OBS as soon as it arrives, so it
  plays at exactly the delay: handed over only when due, it could end up
  a mixing window (21 ms) late for the rest of the connection, which OBS
  does whenever it mixes before a source's audio is all there.
- A Teleport RS source can delay a microphone and a camera of the
  streaming PC by the same delay ("Delay Microphone to Match" and "Delay
  Camera to Match"), so voice, face and gameplay line up. The microphone's
  Sync Offset gets the delay on top of the user's own offset, and the
  camera a Video Delay (Async) filter named Teleport RS Delay; both follow
  a new delay, and deleting the source or choosing None takes them back.
- Faster Frame Capture (experimental, Tools → Teleport RS under Show
  Advanced, JPEG only): the program sender reads each frame straight
  from the canvas instead of waiting for OBS's raw output, which gets it
  a tick late. Frames reach a receiver about 14 ms sooner at 1080p60, so
  its fixed delay is that much shorter. It needs the output resolution
  equal to the canvas and an 8-bit colour format, falling back to OBS's
  output otherwise, and logs its timings once a minute.
- A source receiving a sender with no video (an audio filter) plays its
  sound at once; a receiver learns this from a new capability in the
  sender's greeting. Senders before this version are waited on for 3 s.

## 1.3.1 (2026-12-10)

- A sender restarted on a new port (as OBS does when its codec changes)
  is listed at its new port in a receiver's Stream list; a receiver could
  keep the old port and fail to connect. The new announcement reused the
  old one's names, so the old one's goodbye and the mDNS library's rate
  limit hid it. Each start of a sender now announces under its own name.

## 1.3.0 (2026-12-10)

- A cable straight between the two PCs works with nothing to set up. The
  sender now listens on IPv6 as well as IPv4, and the receiver reaches it
  over the address every OS gives a cable the moment it is plugged in
  (IPv6 link-local), instead of waiting up to a minute for Windows to
  self-assign 169.254.x.x or needing fixed addresses on both ends. The
  receiver tries every address of a sender at once and keeps the best
  path: wired before Wi-Fi, the faster link first, VPNs last. Before, it
  kept the first that connected, so whether the cable won depended on how
  the addresses sorted. The status line names the link, for example
  "wired 2.5 Gbit/s".
- When the cable is there but the sending PC's firewall blocks it (Windows
  treats a cable between two PCs as a public network), the receiving
  source says so and what to change on that PC.
- Windows: Teleport RS installs into a portable OBS Studio. Portable OBS
  (`--portable` or `portable_mode.txt`) never loads plugins from
  `C:\ProgramData`, so it could not find the plugin. The installer's first
  page now asks for installed OBS or a portable OBS's folder (picking its
  `bin\64bit` works too), and silent installs take `/PORTABLE="<folder>"`.
  A portable install is not added to Apps & features; its uninstaller is
  `plugins\obs-teleport-rs\uninstall.exe` in the OBS folder. The zip has a
  `portable-obs` folder to copy into the OBS folder by hand. Both carry the
  layout OBS 33 loads and the one OBS 32 does.
- A receiving source keeps the sender's last frame on screen when the
  connection drops, instead of going black. New setting "When the Sender
  Is Gone": keep the last frame for 5 s, then nothing (the default); keep
  it until the sender returns; or show nothing at once, as before.
  Changing a source's Audio Track, interface or pairing code no longer
  blanks its picture either. After a connection that streamed ends, the
  receiver retries every 200 ms for 5 s instead of every second, so a
  sender that restarts its output (a new codec or bitrate) is back sooner.
- Harness: `--chaos` fails a run whose receiver blanks the picture; every
  fault it fires ends within the 5 s hold.
- New source "Teleport RS Audio Track": plays one of the sender's audio
  tracks on its own mixer fader, over a connection that carries no video
  (about 3 Mbit/s). Add one per track to mix the gaming PC's game, voice
  chat and music separately on the streaming PC, in sync with the
  picture. The "Teleport RS" source's Audio Track gains "None (video
  only)". A sender of this version sends such a connection only the track
  it asks for, and captures no video for it; an older sender sends
  everything, and the source drops the video and says so. The README has
  a new section on separate audio and on hearing the streaming PC's
  alerts in the gaming PC's headset.
- Receivers of one sender in the same OBS share one estimate of its
  clock, so their audio and video line up within microseconds even when
  one connection's link is busy (it was 25 ms apart over a saturated
  link). Harness: `--sync` measures it.
- The Tools dialog marks audio-only receivers.
- Receiving sources gain "Play Only on This PC (Monitoring)", for alerts
  sent back from the streaming PC to the gaming PC's headset: it turns on
  the source's Audio Monitoring and unticks all its tracks, so nothing
  sends them back; unticking restores the tracks. It works on OBS 32 and
  on OBS 33, which dropped "Monitor Only (mute output)". When a receiving
  source would send its audio back to the PC it comes from, the stream
  hears it twice: the Tools dialog and the source's status line now warn.
- Receivers tell their sender twice a second how the link looks: how long
  frames take to arrive, the round trip, frames dropped and an estimate of
  the link's capacity. The Tools dialog shows the estimate per receiver
  ("link ~2.4 Gbit/s") and the sender's minute log includes it. It lands
  within 3 % of a 940 and a 2350 Mbit/s link in the harness, which now
  prints it per scenario. It is the input for adapting JPEG quality to the
  network, which comes next. Older peers neither send nor expect reports.
- New sender setting "Lower Quality When the Network Is Busy", off by
  default: JPEG Quality becomes the most the sender uses, and when the
  network can't keep up it lowers the quality a step at a time (to 70 at
  the lowest) instead of dropping frames, then raises it again once the
  network has been clear for 5 s. The Tools dialog shows the quality
  while it is lowered, and OBS's log says when it lowers and recovers. In
  the harness, halving a gigabit link under 1440p60 dropped about 200
  frames at fixed quality 90 and none with the setting on, at 26-41 ms p95
  latency. Harness: `--rate` measures it.
- Receivers measure how long a frame waits on the network from its first
  part, so a bigger frame no longer reads as a busier network.
- OBS's Plugin Manager (Tools → Plugin Manager) lists the plugin as
  "Teleport RS" instead of "obs-teleport-rs". Packages carry a
  `manifest.json` with the plugin's name, version and links, which OBS
  reads from the plugin's data folder.
- OBS 33 no longer flags the plugin as "Legacy" on Windows and Linux. OBS
  33 moved third-party plugins: on Windows the DLL sits in the plugin
  folder instead of `bin\64bit`, and on Linux plugins live in
  `~/.local/share/obs-studio/plugins` instead of `~/.config`. OBS 34 will
  stop loading the old locations. Packages install both layouts: OBS 33
  loads the new one and skips the old copy (logging that it did), and OBS
  32 still finds the old one.

## 1.2.3 (2026-12-09)

- A receiving source's properties lay out properly again while it is
  connected. The status line was the label of a row, which OBS does not
  wrap, so its length pushed every setting into a narrow column on the
  right. The latency explanation moved to the Refresh button's tooltip.
- Help tooltips (the "?" next to a setting) show again; on macOS they did
  not appear. They were plain text, which Qt shows as one line, wider than
  the screen for most of them; they are now rich text, which wraps.
- A sender restarted under the same name (as OBS does when its codec
  changes) is listed once in a receiver's Stream list, not twice. The
  new announcement was checked for a name clash while the old one was
  still answered, and the mDNS library renamed it "<id> (2)". Senders no
  longer probe (their names are random UUIDs), and receivers keep one
  entry per sender, from its newest record, so senders on 1.2.2 or
  earlier list once too.

## 1.2.2 (2026-12-09)

- Harness: two long-run modes (docs/HARNESS.md, "Long runs").
  `cargo harness --soak 8h` streams one scenario for hours and appends a
  row per minute to `soak.csv` (latency percentiles, lost and reordered
  frames, Mbit/s, memory, queue peak, clock offset, audio gaps and drift),
  then checks the run: no loss, the worst minute's p95 near the first
  minutes', no memory trend, a bounded clock offset and sample-exact
  audio. `cargo harness --chaos 20m --seed N` fires seeded faults every
  few seconds (link cut mid-frame, stalls, 30 % bandwidth, receiver and
  sender restarts, resolution and pixel format changes, timestamp
  restarts and jitter, a sender clock 100 ppm off) and checks that the
  stream recovers from each within 3 s and that order, audio and memory
  hold throughout. CI runs a one-minute soak; a nightly workflow runs an
  hour over a modelled gigabit link and does not gate pushes.
  `cargo harness --soak 2h --fast --cpu 50` pushes video as fast as the
  harness can while it uses at most half the machine's CPU, so a run puts
  hours of frames through the engine in less time; any frame lost that
  the engine did not report dropping fails it.
- Measured: a one-hour fast soak pushed 2.45 million 1080p60 frames (11 h
  20 min of video) with no frame lost unreported, none reordered, flat
  memory and sample-exact audio (README, docs/PERFORMANCE.md).

## 1.2.1 (2026-12-09)

- Receiving sources show video about 15-25 ms sooner. OBS paces a buffered
  async source from the first frame it gets, holding every later frame as
  long as that one was late, and the first frames after connecting are
  late while the decoder starts and the clock settles: OBS held frames
  28-42 ms, different per connection. The source now hands OBS video once
  a connection has streamed for 1 s, and OBS holds frames 12-19 ms. The
  picture appears up to a second later after connecting.
- `cargo xtask smoke` measures, on macOS, what OBS adds around Teleport RS:
  how long the receiving OBS holds a frame before rendering it, and how
  long the sending OBS takes to hand a rendered frame to an output (about
  21 ms). See docs/PERFORMANCE.md.
- Any Source with "Keep Transparency" no longer crushes blacks and clips
  whites. OBS renders the source at 0..255 but labelled it limited range
  (OBS's default), so the receiver stretched 16..235 to 0..255.
- Turning "Keep Transparency" on or off no longer freezes the Any Source
  filter's video for receivers already connected. Changing a setting that
  leaves the sender as it was dropped the filter's receiver count to 0, so
  it stopped rendering until they reconnected.
- When the H.264/HEVC decoder is busy and turns an access unit away, the
  receiver reads its pictures and sends the access unit again. It dropped
  it before, which spoiled the picture until the next keyframe.
- The receiver no longer counts a packet that decodes to no picture, such
  as repeated parameter sets, as a dropped frame.
- NV12 frames whose size is even go to the JPEG encoder without a copy of
  their luma: 0.04 ms to prepare a 1440p frame, from 0.11 ms.
- A receiver releases its H.264/HEVC decoder when the connection ends.
  It kept it, with a hardware decoder's GPU memory, until the next
  H.264/HEVC stream.
- Starting and stopping a canvas's capture no longer interleave. A
  receiver connecting while a setting changed could leave the output
  running with no receivers.

## 1.2.0 (2026-12-09)

- JPEG frames stream in strips. A receiver that supports it gets each frame
  as about 45 parts (at 1440p), each sent as soon as it is coded and
  decoded as soon as it arrives, so encoding, the network and decoding
  overlap instead of following each other. Measured with the harness's
  game scene on 18 cores: 1440p60 over gigabit Ethernet 10.0 ms p50 /
  10.4 p95 (was 11.0 / 11.9), over 2.5 GbE 4.5 / 4.8 (was 5.5 / 6.6),
  1080p60 over gigabit 6.4 / 6.6 (was 7.0 / 7.4), with the same bitrate,
  CPU and picture. Receivers list the new capability in their Hello and
  senders send parts only to receivers that do, so 1.1.x senders and
  receivers connect and work exactly as before, with no protocol version
  change. Both ends need 1.2.0 for strips. Sources with transparency
  still send whole frames.
- Senders without a Stream Name go by a name people recognize. Before,
  receivers listed the raw hostname: "Fredriks-MacBook-Pro-2.local" or
  "DESKTOP-4F7G2K1". Now a Mac shows its computer name as AirDrop does
  ("Fredrik's MacBook Pro"), Linux its pretty hostname if set, and Windows
  its device name, with a generated DESKTOP-/LAPTOP- name shown as
  "<first name>'s PC" or "laptop".
- HEVC and H.264 show the first picture without waiting for a second
  keyframe. Opening a hardware decoder can take a few hundred milliseconds
  (about 230 ms for NVIDIA's on Linux); the receiver dropped the frames
  that arrived meanwhile and then waited up to a whole keyframe interval,
  now 2 s. It now waits for the decoder until it has caught up with the
  frames that arrived meanwhile. It also opens the decoder as soon as the
  sender describes the stream, before the first frame arrives.
- Network advice: the README has a "Which network?" section (gigabit is
  plenty for 1080p; at 1440p 2.5 GbE halves the delay; 4K60 JPEG needs
  it; a direct cable needs no switch). The Codec and JPEG Quality tooltips
  and the sender's "receiver lagging" log line name 2.5 GbE and HEVC.
- Harness: sampled frames are copied as they arrive and compared after the
  run. Converting them in the receiver stalled it for about 17 ms three
  times a run, which showed as latency spikes at 2.5, 5 and 7.5 s.
- Harness: the middle PSNR sample is a keyframe, and the NVENC scenarios
  use a one-second rate buffer as OBS's NVENC does. With the harness's
  one-frame buffer each keyframe was capped at a normal frame's size and
  came out soft (about 30 dB at 1440p against 51 dB around it); the
  plugin, which uses OBS's encoder, never had that limit.

## 1.1.3 (2026-12-09)

- HEVC and H.264 send a keyframe every 2 s instead of every second, and a
  new Keyframe Interval setting (under Show Advanced) offers 1, 2 or 4 s.
  A 1440p keyframe takes 25 to 35 ms to cross gigabit Ethernet and delays
  the frames behind it; at 2 s, 1440p60 p95 over gigabit drops from 12.7
  to 10.6 ms with HEVC and from 25.5 to 16.5 ms with H.264, and the
  picture is 2 to 4 dB sharper at the same bitrate. Receivers that join or
  lose frames still catch up at once up to about 130 Mbps.
- Corrected bandwidth figures. The harness read the bitrate half a second
  after each stream ended, so every Mbit/s it reported was about half the
  true rate. At quality 90 JPEG needs about 300 Mbit/s at 1080p60 (not
  160), 500 at 1440p60 and 960 at 4K60, which is more than gigabit Ethernet
  carries. The README, the JPEG Quality and Codec tooltips and
  docs/PERFORMANCE.md now say so.
- `cargo harness --link <Mbit/s>` sends the stream through a link limited
  to that rate (940 for gigabit Ethernet), so wire time shows up in the
  latency. New scenarios jpeg-1440p60 and game-1440p60, H.264 and HEVC at
  1440p from Apple's encoder, and from NVIDIA's on Windows where FFmpeg
  has it (steps in docs/HARNESS.md).

## 1.1.2 (2026-12-09)

- The receiver's clock settles within a second of connecting. The first
  clock exchange sets the starting offset, and on a busy sender it could be
  several milliseconds off; at the normal 1 ms/s correction, frames were
  timed late and the latency readout showed about 0 ms for up to 10 s after
  each connect. While the first 8 s of exchanges come in, the offset may
  now move 20 ms/s (0.33 ms per 60 fps frame, so timestamps still only move
  forward), then 1 ms/s as before.
- Audio is checked end to end. The receiver's log line and session summary
  count audio gaps (lost or re-timed packets) and say when a stream has no
  audio. Every harness scenario now sends OBS-format audio and checks each
  packet arrives in order and sample-exact, including while video is
  dropping. The OBS smoke test sends a tone through a Teleport RS source and
  a Teleport RS (Audio) filter in real libobs and checks every sample comes
  back. All of it passed without code changes to the audio path.

## 1.1.1 (2026-12-09)

- Clearer settings in OBS. The Tools dialog says what it sends and opens
  with "Send this OBS's output" instead of "Teleport Enabled". Every setting
  has a tooltip that explains its trade-off: JPEG quality and bandwidth,
  when to pick HEVC or H.264, when Paired is worth it, and why buffered
  output suits streaming. Each settings window has a Help button that opens
  the guide. Saved settings are unchanged.
- A log for field tests. Senders now log one line a minute per receiver
  (frame rate, bitrate, encode time, peak queue, drops), and both sides log
  a summary when a connection ends: duration, frames, drops, worst minute
  latency p95 and average bitrate. About 13 KB per hour per side; share it
  with Help → Log Files → Upload Current Log File. The log also names the
  plugin version.

## 1.1.0 (2026-12-09)

**Behaviour change: senders now default to Open (unencrypted).** Most
streamers send between their own machines on a home LAN. A 1.0.0 sender
left on the default stops encrypting after the update, and receivers that
hold its pairing code refuse it until the code is cleared or the sender is
set back to Paired in its settings. The wire format is unchanged, so 1.0.0
and 1.1.0 senders and receivers work together.

- JPEG frames encode and decode in up to 16 strips at once. With one core
  busy (as on a streaming machine), 1080p60 latency p95 drops from 8.0 ms
  to 1.7 ms and 4K60 from about 29 ms to 5 ms. The stream is still one
  standard JPEG per frame, so 1.0.0 receivers decode it unchanged.
- One encode thread per sender and one decode thread per receiver send and
  show each frame as soon as it is ready, with no threads to restore order:
  two fewer hand-offs per frame. With every core busy (as under a game),
  1080p60 p95 drops from 11–23 ms to 10–15 ms.
- The sender keeps up to four frames in flight instead of two, so a burst
  of frames after a stall is sent rather than dropped (a 3-vCPU machine
  dropped 18 % of 1080p60 frames, now about 2 %).
- Paired mode encrypts with ring's ChaCha20-Poly1305 (same cipher and
  wire format): 1080p60 paired latency p95 2.8 → 2.2 ms.
- `cargo harness --load N` keeps N cores busy while measuring (default 1);
  new `jpeg-4k60` scenario. docs/PERFORMANCE.md logs the measurements.
- The harness has a game-like scene (`game-1080p60`, `game-4k60`): busy
  textures in a fast pan. 10 minutes of 1080p60 arrive with no frame lost,
  reordered or repeated.

## 1.0.0 (2026-12-09)

First release. Every phase below is built and tested, and the
release workflow installs and smokes each package. OBS's graphics paths (the
program sender, the Any Source filter, hardware encoders) have not been run
inside the OBS app or between two machines; please report problems.

### Test harness, receiver backpressure and FFmpeg 8 (2026-12-09)

- `cargo harness` streams a scrolling test card through the real sender and
  receiver over localhost in five scenarios. It writes `index.html` (charts
  and sampled frames with difference heat maps), `report.json` and
  `summary.md`, checks delivery, order, quality and latency bounds, and
  compares speed against a baseline report. CI runs it and uploads the
  report. See docs/HARNESS.md.
- A receiver that cannot decode or show frames as fast as they arrive drops
  late frames (H.264/HEVC to the next keyframe) instead of building up
  delay. Before, it waited on its decoders and socket buffers held seconds
  of backlog: in the `slow-receiver` scenario, latency p95 went from 2.6 s
  to 65 ms.
- H.264/HEVC receive works on OBS 33, which ships FFmpeg 8, as well as on
  OBS 32 with FFmpeg 7. Both share one set of bindings, and the build checks
  that everything the decoder uses is the same in both.

### Fixes from the P5/P6 review (2026-12-09)

- Any Source: deleting a source with the filter while a receiver watched
  could hang OBS's graphics thread. The filter now holds its own reference
  to the parent and releases it outside its lock, so the parent is never
  destroyed inside the view's render or under the filter's lock.
- Program and canvas senders: a resolution change or canvas reset left the
  JPEG output pointing at freed video, and the next receiver crashed OBS.
  The output now takes the current video on every start.
- Removing a sent canvas could free its video while the output's stop was
  still running. Outputs are now destroyed (which waits for the stop) before
  the canvas is released, and always on the settings thread, never inside an
  output callback.
- A receiver that connected while the previous one's stop was finishing got
  no video. Capture now follows the plugin's own request, not OBS's
  `active` flag.
- "Automatic" encoder on Intel Macs picks VideoToolbox's hardware H.264/HEVC
  instead of x264.
- A receiver that cannot decode the stream asks for keyframes at 1, 2, 4 …
  30 s intervals instead of every ping, and retries opening a failed decoder
  only on keyframes.

### P8 Release (2026-12-09)

- `cargo xtask package` builds the user packages in `dist/`: a universal
  macOS zip (arm64 + x86_64 bundle, ad-hoc signed, `install.command` and
  `uninstall.command`), Linux tarballs with `install.sh`, and Windows zips
  plus NSIS installers that install for all users and register an
  uninstaller.
- The `release` workflow builds all five packages, installs each one as a
  user would, loads the installed plugin into OBS's libobs on macOS, Windows
  x64 and Linux x86_64, uninstalls, and on a `v*` tag drafts a GitHub
  release with the packages, `SHA256SUMS` and this file's section as notes.
- `cargo xtask smoke --bundle <path>` smokes an installed or packaged plugin.
- README: install, use and status sections. `docs/SIGNING.md` covers
  Gatekeeper, SmartScreen and what publisher signing would take;
  `docs/RELEASING.md` lists the release steps.

### P7 Alpha (2026-12-09)

- JPEG senders keep transparency: frames in RGBA, BGRA, I40A, I42A or YUVA
  with any alpha below 255 also send their alpha plane as a greyscale JPEG
  at the same quality. Opaque frames send nothing extra.
- Receivers output BGRA for RGB sources and I40A, I42A or YUVA for YUV ones,
  so overlays key on the receiving side. A damaged alpha JPEG costs the
  transparency of that frame, not the frame.
- The Any Source filter has "Keep Transparency": it renders the source as
  BGRA so a browser overlay or a scene with transparent areas keeps its
  alpha. Semi-transparent edges may look darker (OBS renders premultiplied).
- Protocol 7: `Video` flag bit 2 carries the alpha JPEG after the colour one.
- Tests: alpha round trips in all five formats (about 50 dB), opaque frames
  send none, mismatched alpha is refused with the colour kept, a transparent
  frame and an opaque one over loopback, and a truncated alpha payload is
  malformed.

### P6 Any source, canvases and audio tracks (2026-12-09)

- New filter "Teleport RS (Any Source)": sends what its parent renders, so
  scenes, Game Capture and other sync sources can be sent. It renders the
  parent in an `obs_view` at the parent's size, only while a receiver is
  connected, and follows size changes. JPEG only for now; audio is the
  parent's own audio when it has any (scenes have none of their own).
- Tools → Teleport RS lists the other canvases (for example a vertical one).
  Each ticked canvas is sent as its own stream named "<identifier> (<canvas>)"
  with the program's codec and security settings. Canvases that appear or go
  while OBS runs are picked up.
- Audio tracks: the program and canvas senders send any of OBS's six mixes
  ("Send Audio Track 1–6", track 1 by default). Receivers have an "Audio
  Track" setting and play that track, or the sender's lowest track if it does
  not send it.
- Protocol 6: `Audio` carries a track index and `StreamInfo` the set of
  tracks, announced when the sender starts.
- Tests: track encoding and the seventh-track refusal, a receiver playing its
  chosen track or falling back, and the headless OBS smoke registers the new
  filter. Views and canvases are not exercised headless (no graphics); not
  yet run inside OBS.

### P5 Hardware codec (2026-12-09)

- The program sender has a Codec setting: JPEG (default), HEVC or H.264. HEVC
  and H.264 use an OBS encoder ("Automatic" prefers VideoToolbox, NVENC, AMF,
  QSV, then x264) at a constant bitrate (default 100 Mbps), with a keyframe
  every second, no B-frames and the lowest-latency settings each encoder
  offers. Audio stays uncompressed, tapped from the mix. The filters stay JPEG
  until P6.
- Protocol 5: `StreamInfo` carries the transfer function (SDR, PQ, HLG) and
  the codec's parameter sets; `Video` flags keyframes and catch-up frames; new
  `KeyframeRequest`.
- The sender keeps every packet since the last keyframe. A receiver that
  joins mid-stream decodes them without showing them and starts on the next
  live frame. A receiver that falls behind skips to the next keyframe instead
  of showing broken frames, and after a decode error it asks for the cached
  group again.
- Receivers decode H.264 and HEVC with FFmpeg 7, loaded at runtime from OBS's
  own libraries, in hardware (VideoToolbox, D3D11VA, VA-API) with one software
  fallback. 10-bit decodes to P010, and PQ/HLG reach OBS as HDR. Without
  FFmpeg 7 a receiver is JPEG-only, and a sender set to HEVC refuses it with
  "no common codec".
- The receiver status names the codec.
- Tests: FFmpeg decode of H.264, HEVC and 10-bit HEVC fixtures, including a
  mid-GOP join; HEVC loopback in order; a late joiner sees only live frames;
  codec refusal; protocol 5 golden fixtures. The headless OBS smoke checks the
  encoded output registers. Not yet run with a real encoder inside OBS.

### P4 Security (2026-12-09)

- Paired mode is the default. The sender shows a 26-character pairing code;
  receivers enter it in "Pairing Code". Clearing the sender's field makes a new
  code and drops connected receivers.
- Protocol 4: `Hello` carries the sender's mode. In Paired mode a Noise
  `NNpsk0_25519_ChaChaPoly_BLAKE2s` handshake (`snow`) follows, keyed by the
  code, with both Hellos as prologue. All later traffic is encrypted in Noise
  messages of at most 64 KiB.
- The receiver status says encrypted or unencrypted, asks for a code, or says
  the sender rejected it. A receiver with a code refuses an Open sender.
- Hardening from review: a receiver registers only after its first encrypted
  Ping (a replayed handshake gets nowhere); the first read must be a Hello
  within 64 KiB; one 5 s deadline covers the whole handshake; at most 16
  handshakes run at once; non-ASCII characters in a code are refused; an empty
  transport message no longer reads as end of stream.
- Tests: code parsing (case, dashes, look-alikes), wrong codes, tampered
  Hellos, flipped ciphertext bits, encrypted loopback, the downgrade refusal,
  and the headless OBS smoke now connects in Paired mode.

### P3 Networking (2026-12-09)

- Sender "Interface" (advanced): listen on one address and announce over mDNS
  only on that interface. Default: all interfaces.
- Receiver "Connect From" (advanced): connect from one local address.
- `engine::interfaces()` lists IPv4 and global IPv6 addresses, loopback and
  link-local excluded.
- Tests: a sender bound to loopback is unreachable on the LAN address; a bound
  receiver connects from its address. Not yet checked on a two-NIC host.

### P2 Latency (2026-12-09)

- Protocol 3: `Ping`/`Pong` clock exchange every 500 ms and `SenderStats` once
  a second. `proto::clock` takes the offset from the fastest exchange in an
  8 s window and slews at most 1 ms/s; tests cover skew, 80 ppm drift and
  jitter.
- The receiver syncs its clock before showing media and maps every sender
  timestamp onto OBS's clock (`os_gettime_ns`).
- Receiver properties show latency (capture on the sender to hand-off to OBS
  here, p50/p95 over a minute) split into transit, receive and decode, plus
  sender encode time, RTT, fps in/out, bitrate and drops. "Refresh" updates
  it; it is also logged every 60 s.
- "Low latency (unbuffered)" receiver toggle.
- Sender dialogs list connected receivers with queue depth and drops.
- Not yet measured against a phone camera.

### P1 Parity with upstream 0.8 in Open mode (2026-12-09)

- `proto`: wire protocol v2 (8-byte header, size limits, unknown message types
  skipped) and the mDNS TXT record, with golden fixtures in `fixtures/proto`.
- `media`: OBS pixel layouts with real row strides and JPEG encode/decode
  through statically linked libjpeg-turbo.
- `engine`: mDNS discovery, a sender with parallel encoders, per-receiver
  queues that drop video before audio, and a reconnecting receiver with
  parallel decoders. Loopback tests cover ordering, audio, fan-out, protocol
  mismatch and prompt shutdown.
- `obs`: data, properties with closure callbacks, async filters, raw outputs,
  frontend Tools menu and events, private settings source.
- Plugin: receiver source (discovered list, refresh, manual address,
  remembered address, status line), filters for audio+video, video and audio,
  the program sender under Tools → Teleport RS, settings saved to
  `obs-teleport-rs.json`.
- `cargo xtask smoke` now creates every type and connects a receiver source to
  a sender filter inside headless libobs.
- CI installs nasm (libjpeg-turbo SIMD) and libclang where needed.

### P0 Bootstrap (2026-12-09)

- Cargo workspace pinned to Rust 1.100.1, GPL-2.0-or-later.
- `obs-sys`: bindings generated at build time from vendored OBS 32.0.0 headers
  and simde 0.8.2 `sse2.h`; Windows links libobs with `raw-dylib`.
- `obs`: OBS log output (message passed as `%s`), FFI panic guard, module
  exports macro, input-source registration with `Box`-owned instances.
- Plugin refuses to load on OBS older than 32.0 and registers an empty
  "Teleport RS" source.
- `cargo xtask bundle` builds the macOS `.plugin` bundle (ad-hoc signed) or the
  Linux/Windows plugin folder; `cargo xtask smoke` loads it into a headless
  libobs from the installed OBS. Verified on macOS arm64 with OBS 32.1.1.
- GitHub Actions workflow for six targets.
