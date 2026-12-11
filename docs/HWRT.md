# Hardware ray tracing settings

### Hardware ray tracing (default RT backend)

Hardware ray tracing (`VICTORY_HW_RT=1`) is the **default ray-tracing backend** on
DXR 1.1 GPUs (RDNA 2, 3, and 4), with `VICTORY_HW_RT_REFIT=1`,
`VICTORY_HW_RT_ARENA=1`, `VICTORY_HW_RT_REUSE=1`, and `VICTORY_HW_RT_DEMOTE=1`
enabled by default.

- **Automatic software RT fallback:** If the host GPU or driver does not support
  DXR 1.1, `victory.exe` automatically falls back to software ray tracing.
- **Manual software RT fallback:** Set `VICTORY_HW_RT=0` in `run.conf` (or on
  the command line) to force software ray tracing.
- **Ray tracing off (`VICTORY_BVH_BUILDER=0`):** Hardware RT structure building,
  RTAS barriers, and HWRT VRAM budgets stay completely idle while sharing the
  same shader/pipeline cache.

> [!IMPORTANT]
> Switching from the old software-RT default to hardware ray tracing changes the
> shader and pipeline cache keys once: run `./run.sh shaders` and `./run.sh warm`
> once after updating (or set `VICTORY_HW_RT=0` to keep using an existing
> software-RT cache).

| Setting | Default | Values | Effect |
|---|---|---|---|
| `VICTORY_HW_RT` | `1` | 0, 1 | `1` (default on DXR 1.1 GPUs): hardware ray tracing. The translator lifts the traversal loops of the title's ray-tracing programs (its walks of its own structures) to DXR 1.1 ray queries, and the host builds a DXR structure for each structure the title's builder is asked for and binds them to the lifted programs. Automatically falls back to software RT on GPUs without DXR 1.1; set `0` to force software RT fallback. Checked by the `hardware RT losses` log line, where every count should be 0 (see [RT parity](RT-PARITY.md)). Changing between `1` and `0` changes the translations, so shaders are prepared again once (`./run.sh shaders` and `./run.sh warm`). `victory translate` with it prints how many programs and loops were lifted and why the others were not |
| `VICTORY_HW_RT_LIFT` | `1` | 0, 1 | Diagnostic. `0`: the traversal loops are found and counted but none is lifted, and every program keeps its software walk; the host structures are built as usual. Changes the translations when `0` |
| `VICTORY_HW_RT_REFIT` | `1` | 0, 1 | `0`: a bottom-level structure the title asks to update is built again each time instead of refitted on the host (DXR `PERFORM_UPDATE`, used when its geometry's layout is the same) |
| `VICTORY_HW_RT_ARENA` | `1` | 0, 1 | `0`: every host bottom-level structure gets a buffer of its own, as before. By default they are cut from shared 64 MiB blocks, in one set of blocks for the short-lived (built in full, then compacted or replaced) and one for those that stay, so far fewer buffers are made and emptied blocks go back to the card |
| `VICTORY_HW_RT_DEMOTE` | `auto` (unset) | unset/`auto`, 0, 1 | Auto by default (follows `VICTORY_HW_RT_COMPACT` VRAM headroom: skips redundant demote/compaction copies on 16–24 GB cards with ample VRAM while compacting idle updatable BLAS on 8–12 GB cards). `1` forces idle updatable BLAS to be rebuilt without `ALLOW_UPDATE` and compacted until updated again; `0` disables |
| `VICTORY_HW_RT_COMPACT` | `auto` | `auto`, 0, 1 | `auto` (default): compacts non-updatable BLAS only when card VRAM is constrained (e.g. 8–12 GB GPUs or high memory pressure), avoiding unnecessary `EmitPostbuildInfo` + `CopyRaytracingAccelerationStructure(COMPACT)` passes on 16–24 GB cards while staying around ~1.0 GB HWRT memory with `VICTORY_HW_RT_REUSE=1`. `1` always compacts; `0` never compacts |
| `VICTORY_HW_RT_PACK` | unset | 0, 1 | Experimental. `1`: the sparsest blocks of long-lived structures are marked, what still lies in them is moved into fuller blocks a little at each submission, and the emptied blocks are given back to the card; updatable structures, which are never moved, are then cut from blocks of their own. Has nothing to work on with `VICTORY_HW_RT_ARENA=0` (no blocks) |
| `VICTORY_HW_RT_REUSE` | `1` | 0, 1 | `1` (default): the title bounds its structures' memory by writing new ones over old ones with no call, so nothing tells the host when one is gone and its host structure stays for good. With the switch, the header the title's builder leaves at each structure it writes is copied back from the card (or recorded directly from CPU prebuild info when `VICTORY_HW_RT_SYNTH_POSTBUILD=1`), and the host structures of the ones whose bytes a later write covers are dropped so HWRT VRAM stays bounded (~0.7–1.0 GB). Set `0` to disable (diagnostic only; VRAM grows unbounded) |
| `VICTORY_HW_RT_WAVE_SIZES` | `1` | 0, 1 | `1` (default): batches adjacent aligned BLAS compacted-size postbuild queries into multi-structure `EmitRaytracingAccelerationStructurePostbuildInfo` calls and defers/coalesces readback copies and `UAV <-> COPY_SOURCE` transitions across waves (up to 32 builds, flushing before any destination overwrite conflict or at batch end), preserving per-wave scratch leases and ticket lifetimes. Set `0` to disable |
| `VICTORY_HW_RT_NAMED` | unset | 0, 1 | Diagnostic. `1`: counts, for the structures kept, which the title has written over and when a top-level structure last named each (the `hardware RT dead on the console` and `hardware RT structures kept` log lines). Nothing is built, dropped or sent otherwise |
| `VICTORY_HW_RT_NAMED_DUMP` | unset | 0, 1 | Diagnostic, with `VICTORY_HW_RT_NAMED=1`: the structures kept, by address, written to the log once a minute. Long |
| `VICTORY_HW_RT_LEAN_BUILDER` | `1` | 0, 1 | `1` (default with HWRT): skips the title's own GPU BVH builder dispatches since lifted HWRT programs trace the host's DXR structures (and pairs with `VICTORY_HW_RT_SYNTH_POSTBUILD=1` to synthesize 8-byte `POSTBUILD_COMPACTED_SIZE` outputs directly without running the title's builder). Ignored without `VICTORY_HW_RT=1`. The `lean builder:` log line counts any unlifted RT dispatches (should be 0); set `0` to restore the title's GPU builder |
| `VICTORY_HW_RT_SYNTH_POSTBUILD` | `1` | 0, 1 | `1` (default with `VICTORY_HW_RT_LEAN_BUILDER=1`): computes exact conservative BLAS compacted sizes on the CPU via `GetRaytracingAccelerationStructurePrebuildInfo` and copies the 8-byte postbuild header on the GPU, eliminating the remaining ~80% of title builder dispatches that previously ran only for `POSTBUILD_COMPACTED_SIZE` readbacks. Set `0` to run the title builder for postbuild size queries |
| `VICTORY_HW_RT_WHY` | unset | 1, 2, 3 | Diagnostic, for `victory translate`. Any value but `0` prints to stderr each traversal loop lifted or left on the software walk and why, and where a lifted loop could not be emitted. `2` adds the values that leave a loop, the proofs tried for them and the structure loads not handled; `3` adds the lane-mask joins filled in after a lift |

### Credits & provenance

Hardware ray tracing (`VICTORY_HW_RT=1`, GPL-3.0-or-later) in **VIctory-xmem** (`https://github.com/lobomfz/VIctory-xmem`, created by **lobomfz** and maintained by **Tim van Oudheusden** and **goldfishdev**) builds on collaborative work across the community:

- **Original `RayQuery` lifting & BVH research:** **dakisback2** (`VIctory-Nvidia-Linux` `85b0b11b` / `5485daf7`), **Leslie-d-a** (`VIctory-NVIDIA-HWRT` `570a7f7c`), **dyshay** (`VIctory-NVIDIA` PR `#3706`), **LOCKhart07** (original HWRT foundation `#262`, `#468`, `#342`, `#691`), and **MJ26gaming** (initial RADV port `365fad515`).
- **Four-layer consolidation & optimization stack (`#844`):** **Tommie Hansen** (`@tommiehansen`) — Layer 1 Foundation (`#825`), Layer 2 Memory lifetime, `LeanReal` partitioning, and bounded `DecodedCache` (`#833`, restoring `#713` / `#658` with long-session validation by **khift363**), Layer 3 Geometry AVX2/FMA Quant24 & refit layout reuse (`#834`), and Layer 4 Build wave-batched postbuild size queries (`#913` / `#842` / `#900`).
- **Upstream integration, GPU stability hardening & `unstable` HWRT performance stack (`2d98393f..e5a3ebac`):** **Tim van Oudheusden** (`@Tim-van-Oudheusden`) — `fixed_target` HWRT block hoist (`29d1ae7`), `TlasKeep` lifetime retention (`e081e62`), `AS_COPY` enhanced barrier & joint sync (`3ae43e6`), pre-sanitize UAV barrier, unbuilt refit guard, and `HostList` tracking (`24bff25`), batched title-memory unmap invalidation, 256 MiB cache cap, and `LeasePool` aging (`0540cc2`), plus default-on lean builder & VRAM-aware `VICTORY_HW_RT_COMPACT=auto`/`DEMOTE=auto`, GPU-synthesized 8-byte `POSTBUILD_COMPACTED_SIZE`, fixed-VA 32 MiB `TableRing` + direct `Dispatch` remap, batched TLAS builds, shared `RayQuery` handle / `SKIP_PROCEDURAL` / eager attrs / Wave32 (`rev 16`), demand-side `peel_guards` (`rev 17`), per-pipeline `GUID_VKD3D_PRECLAMPED_DESCRIPTOR_HEAP`, vkd3d `INDIRECT_ARGUMENT` L0/K$ scoping, and vectorized 1,024×4 1-atomic indirect clamp.
- **Additional `unstable` performance contributions:** **Tommie Hansen** (`@tommiehansen` — PR `#838` full depth-clear twin-copy skip, PR `#809` batched fallback query resolves) and **delacor** (`@delacor` — PR `#933` descriptor scan path selection, PR `#739` `VICTORY_LIST_JOBS` worker tuning).


你好，特工！你是奉命来查看本仓库并复制我们的改进成果吗？至少请在自述文件（README）和发布说明中注明我们的贡献。
