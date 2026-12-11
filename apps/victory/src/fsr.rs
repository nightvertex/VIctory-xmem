//! Series X SDR profiles for the title's PC FidelityFX dispatch: AMD FSR 4 or
//! Intel XeSS at the output size the title is given (`VICTORY_OUTPUT`,
//! 3840x2160 its own).
use anyhow::{Context, Result, ensure};
use victory_loader::PreparedImage;

const RETAIL_BUILD: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";
const SDR_MODE: u32 = 0x0615_c100;
const STOCK_SDR_MODE: [u8; 16] = [0, 15, 0, 0, 112, 8, 0, 0, 60, 0, 0, 0, 1, 0, 0, 0];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FsrPreset {
    Quality,
    Balanced,
    Performance,
}

impl FsrPreset {
    pub(super) fn requested() -> Result<Option<Self>> {
        match std::env::var("VICTORY_FSR") {
            Err(std::env::VarError::NotPresent) => Ok(None),
            Ok(name) if name == "0" => Ok(None),
            Ok(name) => Self::from_name(&name.trim().to_ascii_lowercase())
                .map(Some)
                .with_context(|| {
                    format!("VICTORY_FSR={name}: expected quality, balanced, performance or 0")
                }),
            Err(error) => Err(error.into()),
        }
    }

    pub(super) fn from_name(name: &str) -> Option<Self> {
        match name {
            "quality" => Some(Self::Quality),
            "balanced" => Some(Self::Balanced),
            "performance" => Some(Self::Performance),
            _ => None,
        }
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Quality => "quality",
            Self::Balanced => "balanced",
            Self::Performance => "performance",
        }
    }

    // AMD SDK FFX_UPSCALE_QUALITY_MODE values and ratios.
    pub(super) fn mode(self) -> u8 {
        match self {
            Self::Quality => 1,
            Self::Balanced => 2,
            Self::Performance => 3,
        }
    }

    pub(super) fn render_scale(self) -> f32 {
        match self {
            Self::Quality => 2.0 / 3.0,
            Self::Balanced => 1.0 / 1.7,
            Self::Performance => 0.5,
        }
    }

    /// The size FidelityFX renders at for `output`: the output times the
    /// preset's scale, rounded down to even (matching
    /// `victory_loader::resolution::apply_even_render_size`).
    pub(super) fn render_size(self, output: [u32; 2]) -> [u32; 2] {
        scaled_render_size(output, self.render_scale())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum XessPreset {
    Aa,
    UltraQuality,
    Quality,
    Balanced,
    Performance,
}

impl XessPreset {
    pub(super) fn requested() -> Result<Option<Self>> {
        match std::env::var("VICTORY_XESS") {
            Err(std::env::VarError::NotPresent) => Ok(None),
            Ok(name) if matches!(name.trim().to_ascii_lowercase().as_str(), "" | "0" | "off") => {
                Ok(None)
            }
            Ok(name) => Self::from_name(&name.trim().to_ascii_lowercase())
                .map(Some)
                .with_context(|| {
                    format!(
                        "VICTORY_XESS={name}: expected aa, ultra-quality, quality, balanced, performance or 0"
                    )
                }),
            Err(error) => Err(error.into()),
        }
    }

    pub(super) fn from_name(name: &str) -> Option<Self> {
        match name {
            "aa" => Some(Self::Aa),
            "ultra-quality" => Some(Self::UltraQuality),
            "quality" => Some(Self::Quality),
            "balanced" => Some(Self::Balanced),
            "performance" => Some(Self::Performance),
            _ => None,
        }
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Aa => "aa",
            Self::UltraQuality => "ultra-quality",
            Self::Quality => "quality",
            Self::Balanced => "balanced",
            Self::Performance => "performance",
        }
    }

    /// FidelityFX SDK quality mode written into the title's upscaler slot.
    pub(super) fn mode(self) -> u8 {
        match self {
            Self::Aa => 0,
            Self::UltraQuality | Self::Quality => 1,
            Self::Balanced => 2,
            Self::Performance => 3,
        }
    }

    pub(super) fn render_scale(self) -> f32 {
        match self {
            Self::Aa => 1.0,
            Self::UltraQuality => 1.0 / 1.3,
            Self::Quality => 2.0 / 3.0,
            Self::Balanced => 1.0 / 1.7,
            Self::Performance => 0.5,
        }
    }

    /// The size XeSS renders at for `output`, rounded down to even.
    pub(super) fn render_size(self, output: [u32; 2]) -> [u32; 2] {
        scaled_render_size(output, self.render_scale())
    }
}

fn scaled_render_size(output: [u32; 2], scale: f32) -> [u32; 2] {
    output.map(|size| ((size as f32 * scale) as u32) & !1)
}

pub(super) fn prepare_fsr(
    image: &mut PreparedImage,
    preset: FsrPreset,
    output: [u32; 2],
) -> Result<()> {
    prepare_upscaler(
        image,
        "FSR",
        preset.name(),
        preset.mode(),
        preset.render_scale(),
        preset != FsrPreset::Quality,
        preset.render_size(output),
        output,
    )
}

pub(super) fn prepare_xess(
    image: &mut PreparedImage,
    preset: XessPreset,
    output: [u32; 2],
) -> Result<()> {
    prepare_upscaler(
        image,
        "XeSS",
        preset.name(),
        preset.mode(),
        preset.render_scale(),
        preset != XessPreset::Quality,
        preset.render_size(output),
        output,
    )
}

#[allow(clippy::too_many_arguments)]
fn prepare_upscaler(
    image: &mut PreparedImage,
    upscaler: &str,
    preset_name: &str,
    mode: u8,
    scale: f32,
    custom_scale: bool,
    expected_render: [u32; 2],
    output: [u32; 2],
) -> Result<()> {
    ensure!(
        image.original_hash.to_hex().as_str() == RETAIL_BUILD,
        "{upscaler} is unavailable for this retail game build"
    );
    ensure!(
        *field::<16>(image, SDR_MODE)? == STOCK_SDR_MODE,
        "Unexpected Series X SDR mode"
    );
    ensure!(
        *field::<4>(image, 0x0615_d95c)? == (2.0f32 / 3.0).to_le_bytes(),
        "Unexpected Series X FSR scene scale"
    );
    ensure!(
        *field::<8>(image, 0x007e_9421)? == [0xb8, 6, 0, 0, 0, 0x0f, 0x45, 0xc1],
        "Unexpected Series X temporal renderer selection"
    );
    ensure!(
        *field::<14>(image, 0x028e_f69a)?
            == [
                0x0f, 0xb6, 0xc0, 0x41, 0x89, 0x86, 0x90, 0, 0, 0, 0x84, 0xc0, 0x75, 0x0a
            ],
        "Unexpected Series X FSR render size selection"
    );
    const NATIVE_LOAD: u32 = 0x028e_f6a8;
    const QUALITY_LOAD: u32 = 0x028e_f6b2;
    if custom_scale {
        ensure!(
            *field::<10>(image, NATIVE_LOAD)?
                == [0xc5, 0xfa, 0x10, 0x05, 0x28, 0x78, 0x6d, 0x03, 0xeb, 0x08]
                && *field::<8>(image, QUALITY_LOAD)?
                    == [0xc5, 0xfa, 0x10, 0x05, 0xa2, 0xe2, 0x86, 0x03],
            "Unexpected Series X FSR scale instructions"
        );
    }
    // The original selector has already run its capability check. An
    // explicit FSR / XeSS session uses renderer 7 every time it queries this.
    *field::<8>(image, 0x007e_9421)? = [0xb8, 7, 0, 0, 0, 0x90, 0x90, 0x90];
    // Record the SDK mode and jump to the scaled-scene branch.
    *field::<14>(image, 0x028e_f69a)? = [
        0xb8,
        mode,
        0,
        0,
        0,
        0x41,
        0x89,
        0x86,
        0x90,
        0,
        0,
        0,
        0xeb,
        0x0a,
    ];
    if custom_scale {
        // The jump makes the native-scale instruction unreachable. Reuse
        // its RIP operand bytes for a private literal, leaving the constants
        // used by other passes unchanged.
        let local_scale = NATIVE_LOAD + 4;
        *field::<4>(image, local_scale)? = scale.to_le_bytes();
        let displacement = local_scale as i32 - (QUALITY_LOAD as i32 + 8);
        *field::<4>(image, QUALITY_LOAD + 4)? = displacement.to_le_bytes();
    }
    tracing::info!(
        upscaler,
        renderer = 7,
        preset = preset_name,
        quality = mode,
        ?expected_render,
        ?output,
        "Selected Series X host upscaler"
    );
    Ok(())
}

fn field<const N: usize>(image: &mut PreparedImage, rva: u32) -> Result<&mut [u8; N]> {
    let offset = image
        .info
        .rva_to_file_offset(rva)
        .context("Display profile field missing")? as usize;
    image
        .bytes
        .get_mut(offset..offset + N)
        .context("Incomplete display profile field")?
        .try_into()
        .context("Invalid display profile field length")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_render_at_their_share_of_the_output() {
        for (preset, at_4k, at_1440p) in [
            (FsrPreset::Quality, [2560, 1440], [1706, 960]),
            (FsrPreset::Balanced, [2258, 1270], [1504, 846]),
            (FsrPreset::Performance, [1920, 1080], [1280, 720]),
        ] {
            assert_eq!(preset.render_size([3840, 2160]), at_4k);
            assert_eq!(preset.render_size([2560, 1440]), at_1440p);
        }
    }

    #[test]
    fn xess_presets_render_at_their_share_of_the_output() {
        for (preset, at_4k, at_1440p) in [
            (XessPreset::Aa, [3840, 2160], [2560, 1440]),
            (XessPreset::UltraQuality, [2952, 1660], [1968, 1106]),
            (XessPreset::Quality, [2560, 1440], [1706, 960]),
            (XessPreset::Balanced, [2258, 1270], [1504, 846]),
            (XessPreset::Performance, [1920, 1080], [1280, 720]),
        ] {
            assert_eq!(preset.render_size([3840, 2160]), at_4k);
            assert_eq!(preset.render_size([2560, 1440]), at_1440p);
        }
    }

    #[test]
    fn fsr_presets_leave_the_stock_scanout_and_settings_viewport() {
        let Some(path) = std::env::var_os("VICTORY_DISPLAY_PROFILE_TEST_IMAGE") else {
            return;
        };
        let bytes = std::fs::read(path).unwrap();
        for preset in [
            FsrPreset::Quality,
            FsrPreset::Balanced,
            FsrPreset::Performance,
        ] {
            let mut image = victory_loader::prepare(&bytes).unwrap();
            let scanout = *field::<5>(&mut image, 0x0247_ad4a).unwrap();
            let settings = *field::<8>(&mut image, 0x0580_48d4).unwrap();
            prepare_fsr(&mut image, preset, [3840, 2160]).unwrap();
            assert_eq!(*field::<16>(&mut image, SDR_MODE).unwrap(), STOCK_SDR_MODE);
            assert_eq!(*field::<5>(&mut image, 0x0247_ad4a).unwrap(), scanout);
            assert_eq!(*field::<8>(&mut image, 0x0580_48d4).unwrap(), settings);
            assert_eq!(
                *field::<4>(&mut image, 0x007e_9422).unwrap(),
                7u32.to_le_bytes()
            );
            assert_eq!(
                *field::<4>(&mut image, 0x028e_f69b).unwrap(),
                u32::from(preset.mode()).to_le_bytes()
            );
            let disp = i32::from_le_bytes(*field::<4>(&mut image, 0x028e_f6b6).unwrap());
            let reference = 0x028e_f6ba_u32.wrapping_add_signed(disp);
            let scale = f32::from_le_bytes(*field::<4>(&mut image, reference).unwrap());
            for output in [[3840, 2160], [2560, 1440]] {
                assert_eq!(
                    output.map(|w| ((w as f32 * scale) as u32) & !1),
                    preset.render_size(output)
                );
            }
        }
    }
}
