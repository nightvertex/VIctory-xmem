# Optional GFX12 (RDNA 4) `amdgpu` Kernel Diagnostic & Recovery Patches

Optional `amdgpu` kernel patches for RDNA 4 (GFX12 / RX 9070 XT) users and developers debugging GPU hangs or HWRT resets on Linux:

1. [`0001-gfx12-restore-soft-recovery.patch`](0001-gfx12-restore-soft-recovery.patch): restores `gfx_v12_0_ring_soft_recovery()` (`SQ_CMD` kill-waves on the offending VMID) so recoverable GFX12 hangs can soft-recover without escalating straight to a full queue/GPU reset.
2. [`0002-gfx-time-queue-reset.patch`](0002-gfx-time-queue-reset.patch): logs MES queue-reset step timings in `amdgpu_gfx.c` to `dmesg` when a timeout triggers a queue reset.
3. [`0003-gfx12-pv-waves-devcoredump.patch`](0003-gfx12-pv-waves-devcoredump.patch): records the hung job's VMID and captures active GFX12 wave state into `amdgpu` devcoredump on hang.

These patches are **optional** and are not applied automatically by `./setup.sh`. Apply them to your local Linux kernel tree (`drivers/gpu/drm/amd/amdgpu/`) if you are building a custom kernel for GFX12 hang diagnosis or soft-recovery testing.
