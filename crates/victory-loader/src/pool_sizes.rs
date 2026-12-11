//! Pool 2 and transient page budget expansion for internal render resolutions
//! larger than `2560x1440` (e.g. native 4K `3840x2160` or `VICTORY_RENDER_SCALE`
//! above `0.67` at 4K), fixing the title's Pool 2 OOM `int3` (`#1017`).
//!
//! Ported from `PengVIn/crates/pengvin-loader/src/pool_sizes.rs` (`#1802`
//! `c3cb690855`, `#1772` `ac79247f`, GPL-3.0-or-later) with Windows near-image
//! relocation via `crate::near::alloc_near_range`.

#[cfg(windows)]
use crate::frame_rate::Patched;
use crate::resolution::Site;
#[cfg(windows)]
use crate::resolution::{matches, write};

const MIB: u64 = 1 << 20;

/// Pool 2 byte sizes for Series S (`1277 MiB`) and Series X (`2199 MiB`).
pub(crate) const POOL_2: [Site; 2] = [
    Site {
        at: 0x6186268,
        what: "Series S pool 2's size",
        bytes: &[0x00, 0x00, 0xd0, 0x4f, 0, 0, 0, 0],
    },
    Site {
        at: 0x61862b8,
        what: "Series X pool 2's size",
        bytes: &[0x00, 0x00, 0x70, 0x89, 0, 0, 0, 0],
    },
];

/// `mov eax, 0x1290 ; mov esi, 0x2c60`: 64 KiB transient pages for Series S
/// (`4752` = `297 MiB`) and Series X (`11360` = `710 MiB`).
pub(crate) const TRANSIENT: Site = Site {
    at: 0x1d488ac,
    what: "the transient pages (Series S, Series X)",
    bytes: &[0xb8, 0x90, 0x12, 0x00, 0x00, 0xbe, 0x60, 0x2c, 0x00, 0x00],
};

/// Pool 2's allocator hands out 32-bit offsets (`0xffffffff` for none): it takes less than 4 GiB.
pub const POOL_2_LARGEST_MB: u64 = 4095;
/// Title's stock Series X Pool 2 size in MiB.
pub const SERIES_X_POOL_2_MB: u64 = 2199;
/// Minimum expanded Pool 2 size in MiB (measured safe for native 4K).
const POOL_2_HELD_MB: u64 = 3223;
/// Title's stock Series X transient page budget in MiB.
pub const SERIES_X_TRANSIENT_MB: u64 = 710;
/// Maximum transient page budget in MiB.
pub const TRANSIENT_LARGEST_MB: u64 = 4095;

/// Capacity of the title's built-in transient page pointer array (`1024 MiB` of 64 KiB pages).
const ARRAY_PAGES: u64 = 16_384;

/// The four `lea` instructions referencing the built-in transient page array (`+0x75eaee0`).
pub(crate) const ARRAY_USES: [Site; 4] = [
    Site {
        at: 0x2473fa1,
        what: "the transient page array (lea r11)",
        bytes: &[0x4c, 0x8d, 0x1d, 0x38, 0x6f, 0x17, 0x05],
    },
    Site {
        at: 0x2474079,
        what: "the transient page array (lea r11)",
        bytes: &[0x4c, 0x8d, 0x1d, 0x60, 0x6e, 0x17, 0x05],
    },
    Site {
        at: 0x24740ec,
        what: "the transient page array (lea r11)",
        bytes: &[0x4c, 0x8d, 0x1d, 0xed, 0x6d, 0x17, 0x05],
    },
    Site {
        at: 0x5eb278d,
        what: "the transient page array (lea r8)",
        bytes: &[0x4c, 0x8d, 0x05, 0x4c, 0x87, 0x73, 0x01],
    },
];

/// Stock internal render pixel count (`2560x1440`): no expansion needed at or below this.
pub const OWN_PIXELS: u64 = 2560 * 1440;
const MEASURED_PIXELS: u64 = 3840 * 2160;

/// Internal render dimensions for `output` at `scale`, rounded down to even
/// matching `resolution::apply_even_render_size`.
pub fn render_size((width, height): (u32, u32), scale: f32) -> (u32, u32) {
    let side = |n: u32| ((n as f32 * scale) as u32) & !1;
    (side(width), side(height))
}

/// Required `(pool_2_mb, transient_mb)` for `pixels`, or `None` when `pixels <= 2560*1440`.
pub fn sized(pixels: u64) -> Option<(u64, u64)> {
    if pixels <= OWN_PIXELS {
        return None;
    }
    let delta = u128::from(pixels - OWN_PIXELS);
    let pool_2 = (u128::from(SERIES_X_POOL_2_MB)
        + u128::from(POOL_2_HELD_MB - SERIES_X_POOL_2_MB) * delta
            / u128::from(MEASURED_PIXELS - OWN_PIXELS))
    .clamp(u128::from(POOL_2_HELD_MB), u128::from(POOL_2_LARGEST_MB)) as u64;
    let need = 183 + 135 * u128::from(pixels) / 1_000_000;
    let transient = (need * 115)
        .div_ceil(100)
        .clamp(u128::from(SERIES_X_TRANSIENT_MB), u128::from(TRANSIENT_LARGEST_MB))
        as u64;
    Some((pool_2, transient))
}

pub(crate) fn parse_mb(spec: &str, min: u64, max: u64) -> Option<u64> {
    spec.trim()
        .parse::<u64>()
        .ok()
        .filter(|mb| (min..=max).contains(mb))
}

fn env_override(name: &str, min: u64, max: u64) -> Option<u64> {
    let spec = std::env::var(name).ok()?;
    if spec.trim().is_empty() {
        return None;
    }
    let parsed = parse_mb(&spec, min, max);
    if parsed.is_none() {
        eprintln!("VIctory: {name}={spec}: expected MiB from {min} to {max}");
    }
    parsed
}

/// Resolves `(pool_2_mb, transient_mb)` from `render` and optional env
/// overrides `VICTORY_POOL2_MB` / `VICTORY_TRANSIENT_MB`.
pub(crate) fn resolve_sizes(
    render: Option<(u32, u32)>,
    pool2_override: Option<u64>,
    transient_override: Option<u64>,
) -> Option<(u64, u64)> {
    let auto = render.and_then(|(w, h)| sized(u64::from(w) * u64::from(h)));
    match (auto, pool2_override, transient_override) {
        (None, None, None) => None,
        (auto, p2, tr) => {
            let (base_p2, base_tr) = auto.unwrap_or((SERIES_X_POOL_2_MB, SERIES_X_TRANSIENT_MB));
            Some((p2.unwrap_or(base_p2), tr.unwrap_or(base_tr)))
        }
    }
}

pub(crate) fn pool_2_code(mb: u64) -> Vec<u8> {
    (mb * MIB).to_le_bytes().to_vec()
}

pub(crate) fn transient_code(mb: u64) -> Vec<u8> {
    let pages = u32::try_from(mb * 16).expect("a size in range is under 2^32 pages");
    let mut code = vec![0xb8];
    code.extend(pages.to_le_bytes());
    code.push(0xbe);
    code.extend(pages.to_le_bytes());
    code
}

pub(crate) fn lea_code(site: &Site, base: usize, to: usize) -> Option<Vec<u8>> {
    let end = (base + site.at + site.bytes.len()) as i128;
    let disp = i32::try_from(to as i128 - end).ok()?;
    let mut code = site.bytes[..3].to_vec();
    code.extend(disp.to_le_bytes());
    Some(code)
}

#[cfg(windows)]
unsafe fn write_all(base: usize, size: usize, name: &str, asked: &[(&Site, Vec<u8>)]) -> bool {
    for (site, _) in asked {
        // SAFETY: caller's promise.
        let found = unsafe { matches(base, size, site) };
        if found != Patched::Done {
            tracing::warn!(
                site = format_args!("{:#x}", site.at),
                what = site.what,
                ?found,
                "{name}: not applied, unexpected title bytes"
            );
            println!(
                "{name}: not applied: {} at title+{:#x}: {found:?}",
                site.what, site.at
            );
            return false;
        }
    }
    for (site, code) in asked {
        // SAFETY: caller's promise.
        let done = unsafe { write(base, size, site, code) };
        tracing::info!(
            site = format_args!("{:#x}", site.at),
            what = site.what,
            ?done,
            "{name}: patched"
        );
        if done != Patched::Done {
            println!(
                "{name}: not applied: {} at title+{:#x}: {done:?}",
                site.what, site.at
            );
            return false;
        }
    }
    true
}

/// Expands Pool 2 and the transient page pool when `render` exceeds `2560x1440`
/// (or when `VICTORY_POOL2_MB` / `VICTORY_TRANSIENT_MB` are set). Returns `true`
/// if no expansion was needed or all required sites patched cleanly.
///
/// # Safety
/// The image of `size` bytes at `base` stays mapped and no thread runs its code yet.
#[cfg(windows)]
pub unsafe fn apply(base: usize, size: usize, render: Option<(u32, u32)>) -> bool {
    let pool2_override = env_override("VICTORY_POOL2_MB", SERIES_X_POOL_2_MB, POOL_2_LARGEST_MB);
    let transient_override = env_override(
        "VICTORY_TRANSIENT_MB",
        SERIES_X_TRANSIENT_MB,
        TRANSIENT_LARGEST_MB,
    );
    let Some((pool_2_mb, transient_mb)) =
        resolve_sizes(render, pool2_override, transient_override)
    else {
        return true;
    };
    let why = match render {
        Some((w, h)) => format!("for {w}x{h} internal render"),
        None => "by environment override".to_owned(),
    };
    let mut ok = true;
    if pool_2_mb > SERIES_X_POOL_2_MB {
        let code = pool_2_code(pool_2_mb);
        // SAFETY: caller's promise.
        if unsafe {
            write_all(
                base,
                size,
                "pool 2",
                &[(&POOL_2[0], code.clone()), (&POOL_2[1], code)],
            )
        } {
            println!(
                "pool 2: {pool_2_mb} MiB on either console {why}, in place of 2199 (Series X) and 1277 (Series S)"
            );
        } else {
            ok = false;
        }
    }
    if transient_mb > SERIES_X_TRANSIENT_MB {
        let pages = transient_mb * 16;
        let mut asked = vec![(&TRANSIENT, transient_code(transient_mb))];
        let mut moved: Option<*mut u8> = None;
        if pages > ARRAY_PAGES {
            let first = base + ARRAY_USES[0].at;
            let last = base + ARRAY_USES[3].at + ARRAY_USES[3].bytes.len();
            let Ok(array) = crate::near::alloc_near_range(first..last, (pages * 8) as usize) else {
                tracing::warn!(pages, "transient pages: no near memory for relocated array");
                println!(
                    "transient pages: not applied: no memory in reach of the array's users for {pages} pages"
                );
                return false;
            };
            let to = array as usize;
            let codes: Option<Vec<_>> = ARRAY_USES
                .iter()
                .map(|site| lea_code(site, base, to))
                .collect();
            let Some(codes) = codes else {
                println!("transient pages: not applied: the array at {to:#x} is out of reach");
                // SAFETY: `array` was just allocated by `alloc_near_range`.
                unsafe { crate::near::free_near(array) };
                return false;
            };
            asked.extend(ARRAY_USES.iter().zip(codes));
            moved = Some(array);
        }
        // SAFETY: caller's promise.
        if unsafe { write_all(base, size, "transient pages", &asked) } {
            let array = moved.map_or("the title's array".to_string(), |array| {
                format!("{pages} pages' array at {:#x}", array as usize)
            });
            println!(
                "transient pages: {transient_mb} MiB on either console {why}, in place of 710 (Series X) and 297 (Series S); {array}"
            );
        } else {
            if let Some(array) = moved {
                // SAFETY: write_all failed before patching ARRAY_USES or left them unusable.
                unsafe { crate::near::free_near(array) };
            }
            ok = false;
        }
    }
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn site_bytes_match_title_defaults() {
        assert_eq!(pool_2_code(1277), POOL_2[0].bytes);
        assert_eq!(pool_2_code(SERIES_X_POOL_2_MB), POOL_2[1].bytes);
        let stock_transient = [
            0xb8, 0x90, 0x12, 0x00, 0x00, // 4752 = 297 MiB * 16
            0xbe, 0x60, 0x2c, 0x00, 0x00, // 11360 = 710 MiB * 16
        ];
        assert_eq!(TRANSIENT.bytes, stock_transient);
        assert_eq!(transient_code(710)[5..], stock_transient[5..]);
    }

    #[test]
    fn scaling_math_for_1440p_and_4k_scales() {
        // 1440p and stock 4K 2/3 (2560x1440 internal) need no expansion.
        assert_eq!(sized(2560 * 1440), None);
        assert_eq!(sized(1920 * 1080), None);
        assert_eq!(render_size((3840, 2160), 2.0 / 3.0), (2560, 1440));
        assert_eq!(render_size((2560, 1440), 1.0 / 1.7), (1504, 846));

        // 4K 0.67 = 2572x1446 -> just over 1440p; expands Pool 2 to held floor (3223 MiB).
        let (w67, h67) = render_size((3840, 2160), 0.67);
        assert_eq!((w67, h67), (2572, 1446));
        let (p2_67, tr_67) = sized(u64::from(w67) * u64::from(h67)).unwrap();
        assert_eq!(p2_67, POOL_2_HELD_MB);
        assert!(tr_67 >= SERIES_X_TRANSIENT_MB && tr_67 * 16 <= ARRAY_PAGES);

        // 4K 0.85 = 3264x1836 -> transient exceeds 16,384 pages (1024 MiB) -> triggers relocation.
        let (w85, h85) = render_size((3840, 2160), 0.85);
        assert_eq!((w85, h85), (3264, 1836));
        let (p2_85, tr_85) = sized(u64::from(w85) * u64::from(h85)).unwrap();
        assert_eq!(p2_85, POOL_2_HELD_MB);
        assert!(tr_85 * 16 > ARRAY_PAGES);

        // Native 4K (3840x2160): Pool 2 = 3223 MiB, transient = 1498 MiB (23,968 pages > 16,384).
        let (p2_4k, tr_4k) = sized(3840 * 2160).unwrap();
        assert_eq!(p2_4k, 3223);
        assert_eq!(tr_4k, 1498);
        assert!(tr_4k * 16 > ARRAY_PAGES);

        // Manual overrides apply cleanly even at 1440p.
        assert_eq!(resolve_sizes(Some((2560, 1440)), None, None), None);
        assert_eq!(
            resolve_sizes(Some((2560, 1440)), Some(3500), None),
            Some((3500, SERIES_X_TRANSIENT_MB))
        );
        assert_eq!(
            resolve_sizes(Some((3840, 2160)), Some(3600), Some(1600)),
            Some((3600, 1600))
        );
    }

    #[test]
    fn the_array_uses_aim_at_the_array_and_can_be_aimed_elsewhere() {
        const IMAGE: usize = 0x1_4000_0000;
        for site in &ARRAY_USES {
            assert_eq!(
                lea_code(site, IMAGE, IMAGE + 0x75eaee0).as_deref(),
                Some(site.bytes),
                "{:#x}",
                site.at
            );
            let moved = lea_code(site, IMAGE, IMAGE + 0x7000_0000).unwrap();
            assert_eq!(moved[..3], site.bytes[..3]);
            let disp = i32::from_le_bytes(moved[3..].try_into().unwrap()) as i64;
            assert_eq!(
                (IMAGE + site.at + 7) as i64 + disp,
                (IMAGE + 0x7000_0000) as i64
            );
        }
        assert_eq!(
            lea_code(&ARRAY_USES[0], IMAGE, IMAGE + 0x2473fa8 + (1 << 31)),
            None
        );
    }
}
