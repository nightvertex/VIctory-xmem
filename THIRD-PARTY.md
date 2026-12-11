# Third-party notices

## ViceHook

Parts of `crates/victory-loader/src/bench_route.rs` follow ViceHook's script
hook, native-call guard, thread election and spawn implementation
(<https://github.com/0x000NULL/vicehook>, MIT).

MIT License

Copyright (c) 2026 Ethan Aldrich

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.

## Native database

The native ids, names and argument layouts in `bench_route.rs` follow the
GTA VI NativeDB from ScriptHook VI
(<https://github.com/modpapi/scripthook-vi>), licensed under CC BY 4.0
(<https://creativecommons.org/licenses/by/4.0/>), as carried by ViceHook's
`sdk/inc/natives.h`. The MIT text above covers ViceHook's own code; the
database is attributed here separately.

## PengVIn

Several fixes and optimizations in VIctory-xmem are ported from
[PengVIn](https://github.com/lobomfz/PengVIn) (GPL-3.0-or-later):

- **In-place weather schedule fix (`VICTORY_WEATHER=fix`, `crates/victory-loader/src/weather.rs`):**
  ported from PengVIn PR `#1209` (`5f1a28797`, `crates/pengvin-loader/src/weather.rs`),
  which builds on leads and title RVAs from `sov87/larp-weather-fix` (`4a675df`, GPL-3.0-or-later).
- **Pool 2 + transient page budget expansion & even render-size clamp (`crates/victory-loader/src/pool_sizes.rs`, `resolution.rs`, `near.rs`):**
  ported from PengVIn PRs `#1802` (`c3cb69085`), `#1772` (`ac79247f0`, `ac621102b`, `95231517e`), and `#1374` (`f92e14a69`).
- **FSR 4 pre-exposure scale (`crates/victory-hle/src/modules/fidelityfx.rs`):**
  ported from PengVIn PR `#1378` (`c56a53e7e`, `5ace38df1`, `40bdd0c30`).
- **FrameGen HDR swapchain resize & proxy recreation (`crates/victory-gpu/src/framegen.rs`, `host.rs`):**
  ported from PengVIn PR `#1957` (`1acbb7452`).
- **Early pipeline warming, crash-poison tracking, `.pso` RAM preloader, and RSS-gated heavy compiles (`apps/victory/src/warm.rs`, `crates/victory-gpu/src/pipeline/{prepared.rs,make.rs,library.rs}`, `run.sh`):**
  adapted from PengVIn PRs `#1896` (`4fa060ed0`), `#1982` (`d6777fd9a`), `#1562` (`9e8646001..06986b7e9`), and `#1179` (`bbb36c134`).
- **Indirect batch record limits (`crates/victory-gpu/src/indirect.rs`, `indirect/batch.rs`) and `radv_gfx12_hiz_wa=partial` (`run.sh`):**
  adapted from PengVIn PR `#1976` (`fdba55b68` / `2d803c155`) and commit `f0370ca6d`.

## Varied weather

`crates/victory-loader/src/weather.rs` also retains Darner's GPL-3.0 weather module
(<https://github.com/tyr0nsur/Darner/blob/bd9631f6f85b56dd69a0a4f77074162e67ec26cf/crates/darner-loader/src/weather.rs>), credited there to TrustNo1 / Darner,
CNF-Larp and ZiZc3's VI-Patch (<https://github.com/ZiZc3/VI-Patch>).
The six instruction rewrites and their weather arithmetic are retained under
`VICTORY_WEATHER=varied`; XMEM adds its configuration, benchmark exclusion and
explicit rollback checks.
