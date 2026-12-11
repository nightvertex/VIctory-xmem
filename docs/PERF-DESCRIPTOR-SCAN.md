# Descriptor scan traversal

`State::scan` selects the UAV-only or full-table traversal before
visiting records. Both branches use the same per-record operation
and preserve slot order, descriptor reads, alias handling and
resource transitions. This removes optional iterator chaining from
a loop that accounted for 4.8% to 5.6% of sampled list-worker cycles.
The existing UAV-only scan path came from [#510](https://github.com/lobomfz/VIctory-xmem/pull/510).

On a Ryzen 7 3700X and RX 7800 XT, the integrated porch `nort`
benchmark counted world frames for 120 seconds from the first 3D
frame. Both pairs used the same saved starting state, Fedora Wine
11.22 Staging, patched RADV 26.3.1, Series X mode, 1920×1080 with
FSR 3.1.6 Quality, four translation workers and the descriptor
compatibility path. Ray tracing and frame generation were off.
The local comparison was `ef7af288` against `94b9aba1`. Its
`draw.rs` blobs match the upstream base and this change.

| Replay order | Actual FPS, control → change | 1% low FPS | Slowest rolling 10 s FPS | List CPU ms per frame | Late median GFX MHz |
| --- | ---: | ---: | ---: | ---: | ---: |
| Control then change, 2026-12-09 07:38–07:43 UTC | 26.45 → 27.38 | 18.1 → 18.7 | 18.8 → 19.6 | 76.83 → 75.12 | 2410 → 2515 |
| Change then control, 2026-12-09 07:45–07:50 UTC | 27.42 → 27.84 | 18.7 → 19.2 | 19.6 → 20.2 | 74.25 → 73.51 | 2489 → 2481 |

List CPU time is summed across the four translation threads in
world seconds 45–105. The smaller second-pair FPS gain coincided
with closer clocks and draw counts. The camera late in the first
pair drew different numbers of calls. Shader pipeline queues were
empty in sampled world intervals and all GPU kernel logs were clear.
The diagnostics build check and alias, sparse descriptor copy and
physical placed-texture tests passed under Fedora Wine.
