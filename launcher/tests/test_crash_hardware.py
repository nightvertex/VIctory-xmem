"""Regression coverage for AMD APU classification in crash diagnostics."""

import unittest

from victory_launcher.core.hardware import (
    DrmCardInfo, GpuArch, classify_amd_arch, select_primary_gpu,
)


class CrashHardwareTests(unittest.TestCase):
    def test_strix_ids(self):
        for device_id in ("0x150e", "0x1586"):
            with self.subTest(device_id=device_id):
                self.assertIs(classify_amd_arch(device_id), GpuArch.RDNA3)
                gpu = select_primary_gpu([DrmCardInfo("card0", "0x1002", device_id)])
                self.assertTrue(gpu.is_integrated)
                self.assertIs(gpu.arch, GpuArch.RDNA3)

    def test_phoenix_ids_and_generic_driver_name(self):
        for device_id in ("0x15bf", "0x15c8"):
            with self.subTest(device_id=device_id):
                self.assertIs(classify_amd_arch(device_id, "AMD Radeon Graphics"), GpuArch.RDNA3)
                gpu = select_primary_gpu(
                    [DrmCardInfo("card0", "0x1002", device_id)],
                    vulkan_names={("0x1002", device_id): "AMD Radeon Graphics"},
                )
                self.assertTrue(gpu.is_integrated)
                self.assertIs(gpu.arch, GpuArch.RDNA3)
                fallback = select_primary_gpu(
                    [], vulkan_names={("0x1002", device_id): "AMD Radeon Graphics"},
                )
                self.assertTrue(fallback.is_integrated)
                self.assertIs(fallback.arch, GpuArch.RDNA3)

    def test_phoenix_remains_integrated_when_discrete_card_exists(self):
        cards = [
            DrmCardInfo("card0", "0x1002", "0x15bf", 16 * 1024**3),
            DrmCardInfo("card1", "0x1002", "0x7480", 8 * 1024**3),
        ]
        gpu = select_primary_gpu(cards)
        self.assertEqual(gpu.device_id, "0x7480")
        self.assertFalse(gpu.is_integrated)

    def test_model_fallback(self):
        for model in ("AMD Radeon 890M", "AMD Radeon 8060S", "Strix Halo"):
            with self.subTest(model=model):
                self.assertIs(classify_amd_arch("0x0000", model), GpuArch.RDNA3)

    def test_prefer_discrete_over_strix_halo(self):
        cards = [
            DrmCardInfo("card0", "0x1002", "0x1586", 32 * 1024**3),
            DrmCardInfo("card1", "0x1002", "0x7590", 16 * 1024**3),
        ]
        self.assertEqual(select_primary_gpu(cards).device_id, "0x7590")


if __name__ == "__main__":
    unittest.main()
