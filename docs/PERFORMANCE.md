# Performance log

The goal and the measured steps toward it. Every number is from `cargo
harness` on one machine (Apple M-series, 18 cores, macOS), `--seconds 8`,
with the load stated. Latency is from `push_video` to the receiver handing
the frame on, p95. Add a row for each change that moves a number, and keep
the old rows.

## Goal

Deliberately out of reach, to show where the limits are:

| Target | Start | Goal |
|---|---|---|
| 1080p60 latency p95 | 8.0 ms | ≤ 1 ms |
| 4K60 latency p95 | 28.6 ms | ≤ 3 ms |
| Bits at equal or better quality | 135 Mbit/s at 35.9 dB (1080p60) | −25 % |
| 10 minutes of 1080p60 | not measured | 0 lost, 0 reordered |

## Log

Load 1 (one core kept busy) unless stated.

| Step | 1080p60 p95 | 4K60 p95 | 1080p60 Mbit/s | 1080p60 CPU | Notes |
|---|---|---|---|---|---|
| 1.0.0 | 8.0 ms | 28.6 ms | 135 | 36 % | Each frame encoded and decoded whole on one core (4K60: the new code with strips off; 1.0.0 had no 4K60 scenario) |
| Strips | 2.4 ms | 7.0 ms | 135 | 45 % | 8 strips per frame, coded at once, stitched with restart markers; quality identical |
| Faster cuts, 16 strips | 1.7 ms | 5.4 ms | 135 | 45 % | The receiver finds restart markers with a vectorised search and copies strips on their own threads; up to 16 strips |

## Findings

- **Idle cores.** On an idle Mac, the cores slow down between frames. A
  frame cut into strips then wakes eight slow cores: each strip takes about
  twice as long, and CPU % roughly doubles for the same work. One busy core
  (as OBS's rendering provides) removes most of it. Measured with
  `--load 0`: strips give 1080p60 p95 5.0 ms at 79 % CPU, against 6.4 ms at
  35 % whole. Raising thread QoS did not help.
- **rayon** was tried first for the strips. It wakes helper threads one at
  a time and spins idle ones, so some frames ran on only five or six threads.
  `media::crew` wakes one thread per strip at once and blocks idle ones.
- **Where 1080p time goes** (after strips): encode about 0.7 ms, decode
  about 1.1 ms, queues and the network about 0.3 ms.
- **Decode cost follows compressed bytes.** Each strip spends nearly all its
  time in libjpeg-turbo's entropy decoder (4K: about 2 ms per 280 KB strip
  on one core). Finding the cuts took 0.7 ms at 4K with a byte loop; with
  `memchr` it is negligible.
- **Strip count.** On 12 performance cores, 12 and 16 strips beat 8 at the
  same CPU (1080p60 p95 2.2 → 1.8 ms, 4K60 6.5 → 5.2 ms); 16 is no worse
  than 12.
