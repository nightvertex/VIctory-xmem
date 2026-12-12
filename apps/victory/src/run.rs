use std::path::Path;

use anyhow::{Context, Result};

use crate::{Console, Unimplemented};

#[cfg(windows)]
#[path = "fsr.rs"]
mod fsr;
#[cfg(windows)]
#[path = "hooks.rs"]
mod hooks;

#[cfg(any(windows, test))]
const SKIP_CPU_CHECK_ENV: &str = "VICTORY_SKIP_CPU_CHECK";

#[cfg(any(windows, test))]
fn skip_cpu_check(value: Option<&str>) -> bool {
    value == Some("1")
}

#[cfg(any(windows, test))]
fn check_cpu_features_with(has_avx2: bool, skip_env: Option<&str>) -> Result<()> {
    if has_avx2 || skip_cpu_check(skip_env) {
        return Ok(());
    }
    anyhow::bail!(
        "this CPU does not support AVX2, which Xbox Series titles require; \
         set {SKIP_CPU_CHECK_ENV}=1 to bypass this check (for example under CPU emulation such as Intel SDE)"
    );
}

/// The largest output the Series S profile's title takes. Its display
/// buffers come from a block it sizes for 1080p: at 2560x1440 the second
/// swap chain buffer (15 MiB) found 3.25 MiB left and the title stopped at
/// its own check during System Init (#66); 1920x1080 and 1280x720 start.
#[cfg(any(windows, test))]
const SERIES_S_LARGEST_OUTPUT: (u32, u32) = (1920, 1080);

/// Series S has no verified custom FidelityFX render scale.
#[cfg(any(windows, test))]
fn ignore_ffx_scale(console: Console, asked: Option<&str>) -> bool {
    matches!(console, Console::SeriesS) && asked.is_some_and(|s| !s.trim().is_empty())
}

/// Computes the internal render dimensions the title will create targets at,
/// used to expand Series X Pool 2 and transient page budgets automatically
/// whenever internal resolution exceeds `2560x1440` (`#1017`).
#[cfg(any(windows, test))]
fn configured_render_size(
    console: Console,
    fsr_scale: Option<f32>,
    output: Option<(u32, u32)>,
    upscaler: Option<u32>,
    render_scale: Option<f32>,
    ffx_scale: Option<f32>,
) -> (u32, u32) {
    let default_output = match console {
        Console::SeriesX => (3840, 2160),
        Console::SeriesS => SERIES_S_LARGEST_OUTPUT,
    };
    let output = output.unwrap_or(default_output);
    let scale = if let Some(scale) = fsr_scale {
        scale
    } else if upscaler == Some(7) {
        let default_ffx = match console {
            Console::SeriesX => 1.0,
            Console::SeriesS => 2.0 / 3.0,
        };
        ffx_scale.unwrap_or(default_ffx)
    } else {
        render_scale.unwrap_or(2.0 / 3.0)
    };
    victory_loader::pool_sizes::render_size(output, scale)
}

/// For the Series S profile: the output size to set when none was asked
/// for (`Ok(Some)`), nothing to change (`Ok(None)`), or why an asked size
/// will not start (`Err`).
#[cfg(any(windows, test))]
fn series_s_output(asked: Option<&str>) -> std::result::Result<Option<String>, String> {
    let (largest_w, largest_h) = SERIES_S_LARGEST_OUTPUT;
    let Some(asked) = asked.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(Some(format!("{largest_w}x{largest_h}")));
    };
    let size = asked
        .split_once(['x', 'X'])
        .and_then(|(w, h)| Some((w.trim().parse::<u32>().ok()?, h.trim().parse::<u32>().ok()?)));
    match size {
        Some((w, h)) if w > largest_w || h > largest_h => Err(format!(
            "VICTORY_OUTPUT={asked} is larger than the Series S profile takes ({largest_w}x{largest_h}).\n\
             The title's display buffers come from a block it sizes for 1080p, so at {asked} it\n\
             stops at its own check while it starts (usually as an exception, or a black window).\n\
             Use VICTORY_OUTPUT={largest_w}x{largest_h} (or 1280x720) with the Series S profile,\n\
             or CONSOLE=series-x for {asked}."
        )),
        _ => Ok(None),
    }
}

/// Pre-flight check before executing title code: Xbox Series binaries are
/// compiled for Zen 2 and require AVX2.
#[cfg(windows)]
fn check_cpu_features() -> Result<()> {
    #[cfg(target_arch = "x86_64")]
    let has_avx2 = std::arch::is_x86_feature_detected!("avx2");
    #[cfg(not(target_arch = "x86_64"))]
    let has_avx2 = true;
    let skip = std::env::var(SKIP_CPU_CHECK_ENV).ok();
    check_cpu_features_with(has_avx2, skip.as_deref())
}

#[cfg(windows)]
pub fn run(
    exe: &Path,
    unimplemented: Unimplemented,
    strict: bool,
    execute: bool,
    console: Console,
) -> Result<()> {
    use std::sync::Arc;
    use victory_hle::{HleResolver, HostPolicy};
    use victory_loader::{BindReport, UnimplementedPolicy, WithTitleDlls};

    // lsfg-vk (frame generation layer, on when run.sh was given LSFGVK_PROFILE or LSFG_PROCESS) for this
    // process alone. The Windows-side environment set here is what Wine hands our children (pipeline
    // workers, probes): their Vulkan devices have no swapchain (lsfg-vk 1.0 refuses those) and the layer
    // would change their native pipeline key (`native_id`). This process's own Unix environment, which the
    // Vulkan loader and the layer read, is left as it was.
    if ["LSFGVK_PROFILE", "LSFG_PROCESS"].iter().any(|k| std::env::var_os(k).is_some()) {
        // SAFETY: the first thing `run` does, before any thread of ours is started.
        unsafe {
            std::env::set_var("DISABLE_LSFGVK", "1");
            std::env::set_var("DISABLE_LSFG", "1");
            std::env::remove_var("LSFGVK_PROFILE");
            std::env::remove_var("LSFG_PROCESS");
            std::env::set_var("VICTORY_LSFG", "1");
        }
    }
    if execute {
        check_cpu_features()?;
        if matches!(console, Console::SeriesS) {
            match series_s_output(std::env::var("VICTORY_OUTPUT").ok().as_deref()) {
                Ok(Some(size)) => {
                    println!("output         {size} (the Series S profile's largest)");
                    // SAFETY: no thread of ours has started and no title
                    // code has run.
                    unsafe { std::env::set_var("VICTORY_OUTPUT", &size) };
                }
                Ok(None) => {}
                // Refused rather than carried on: the title would stop at its
                // own check while it starts, which reads as a crash.
                Err(why) => anyhow::bail!("{why}"),
            }
        }
    }
    // A title that relaunched itself: the old process must be gone first.
    victory_hle::modules::lifecycle::wait_for_previous();
    let cfg = victory_core::Config::load()?;
    victory_core::menu::clear_attention();
    let mut fsr = fsr::FsrPreset::requested()?;
    let mut xess = fsr::XessPreset::requested()?;
    // A switch that can't work here is turned off for this run, and the menu
    // marks it, instead of the game not starting.
    if xess.is_some() && !matches!(console, Console::SeriesX) {
        victory_core::menu::needs_attention(
            "VICTORY_XESS",
            "XeSS presets need the Series X profile (CONSOLE=series-x); use VICTORY_XESS_HOST=1 on Series S",
        );
        // SAFETY: nothing else is running yet; the title has not started.
        unsafe { std::env::set_var("VICTORY_XESS", "0") };
        xess = None;
    } else if xess.is_some() && cfg.xess_dir.is_none() {
        victory_core::menu::needs_attention(
            "VICTORY_XESS",
            "libxess.dll not found (run ./setup.sh xess)",
        );
        // SAFETY: as above.
        unsafe { std::env::set_var("VICTORY_XESS", "0") };
        xess = None;
    }
    // Quality presets (high/balanced/etc.) set VICTORY_FSR by default, so an
    // explicit valid VICTORY_XESS overrides VICTORY_FSR for this run.
    if xess.is_some() && fsr.is_some() {
        tracing::info!("VICTORY_XESS overrides VICTORY_FSR for this run");
        // SAFETY: as above.
        unsafe { std::env::set_var("VICTORY_FSR", "0") };
        fsr = None;
    }
    if fsr.is_some() && !matches!(console, Console::SeriesX) {
        victory_core::menu::needs_attention(
            "VICTORY_FSR",
            "FSR 4 needs the Series X profile (CONSOLE=series-x)",
        );
        // SAFETY: nothing else is running yet; the title has not started.
        unsafe { std::env::set_var("VICTORY_FSR", "0") };
        fsr = None;
    } else if fsr.is_some() && cfg.fidelityfx_dir.is_none() {
        victory_core::menu::needs_attention(
            "VICTORY_FSR",
            "amd_fidelityfx_upscaler_dx12.dll not found (run ./setup.sh fsr4)",
        );
        // SAFETY: as above.
        unsafe { std::env::set_var("VICTORY_FSR", "0") };
        fsr = None;
    }
    // Keep Lockhart's stock FidelityFX scale until custom sizes are verified.
    if ignore_ffx_scale(
        console,
        std::env::var("VICTORY_FFX_SCALE").ok().as_deref(),
    ) {
        victory_core::menu::needs_attention(
            "VICTORY_FFX_SCALE",
            "custom FidelityFX render scale is not supported on Series S",
        );
        // SAFETY: the title has not started.
        unsafe { std::env::remove_var("VICTORY_FFX_SCALE") };
    }
    // With FSR or XeSS the output size is the only resolution switch kept
    // (VICTORY_OUTPUT; `native` leaves the title's own 3840x2160).
    let preset_active = fsr.is_some() || xess.is_some();
    let preset_output = preset_active
        .then(victory_loader::resolution::asked_output)
        .flatten();
    let original = std::fs::read(exe).with_context(|| format!("reading {}", exe.display()))?;
    let mut prepared = victory_loader::prepare(&original)?;
    let hash = prepared.original_hash.to_hex();
    match victory_game::identify(&hash) {
        Some(build) => println!("build          {} ({hash})", build.label),
        None => println!("build          unknown ({hash})"),
    }

    let images = cfg.cache_subdir("images")?;
    victory_hle::modules::d3d12x::use_shader_cache(cfg.cache_subdir("shaders")?);
    if execute {
        // Resolve the default hardware RT mode against DXR 1.1 capability before
        // shader cache / pipeline warming or XboxBvhBuilder import binding read it.
        victory_hle::resolve_hw_rt_default();
        if victory_shader::emit::hw_rt() {
            if std::env::var_os("VICTORY_BVH_BUILDER").is_some_and(|v| v == "1") {
                tracing::info!(
                    "hardware ray tracing active (DXR 1.1; set VICTORY_HW_RT=0 for software RT fallback)"
                );
            }
        } else {
            tracing::info!("software ray tracing fallback active (VICTORY_HW_RT=0)");
        }
    }
    // VICTORY_WARM=0 starts at once and builds pipelines at first use instead.
    if execute && std::env::var("VICTORY_WARM").map_or(true, |v| v != "0") {
        victory_hle::known_pipelines::prepare_start()?;
    }
    // Stream early `.pso` blobs into RAM on a background thread while the image
    // maps and the title boots, hiding wineserver open/read latency.
    if execute {
        victory_hle::known_pipelines::start_preload();
    }
    let mut host_upscaler_serving = false;
    let image = if let Some(preset) = xess {
        let output = preset_output.map_or([3840, 2160], |(w, h)| [w, h]);
        fsr::prepare_xess(&mut prepared, preset, output)?;
        let dir = cfg.xess_dir.as_deref().context(
            "XeSS requires libxess.dll. Set VICTORY_XESS_DIR or [paths].xess_dir to its folder.",
        )?;
        // Select the provider before the first lookup builds the import registry.
        victory_hle::modules::fidelityfx::use_xess_dir(dir)
            .map_err(anyhow::Error::msg)
            .with_context(|| format!("loading Intel XeSS from {}", dir.display()))?;
        if std::env::var_os("VICTORY_FIDELITYFX_FRAMEGEN").is_some_and(|v| v == "1") {
            match cfg.fidelityfx_dir.as_deref() {
                Some(ffx_dir) => match victory_hle::modules::fidelityfx::use_frame_generation(ffx_dir)
                {
                    Ok(dll) => println!("frame gen      {dll}"),
                    Err(why) => eprintln!("VIctory: no frame generation: {why}"),
                },
                None => eprintln!(
                    "VIctory: no frame generation: amd_fidelityfx_framegeneration_dx12.dll not found (run ./setup.sh fsr4)"
                ),
            }
        }
        // SAFETY: Windows supports setting the environment across threads.
        // No title code has run or queried DXGI yet.
        unsafe { std::env::set_var("VICTORY_DISPLAY_MODE", "3840x2160") };
        let cache = cfg.cache_subdir(&format!("images/xess-{}-sdr", preset.name()))?;
        victory_loader::load(&prepared, &cache)?
    } else if let Some(preset) = fsr {
        let output = preset_output.map_or([3840, 2160], |(w, h)| [w, h]);
        fsr::prepare_fsr(&mut prepared, preset, output)?;
        let dir = cfg.fidelityfx_dir.as_deref().context(
            "FSR requires amd_fidelityfx_upscaler_dx12.dll. Set VICTORY_FIDELITYFX_DIR or [paths].fidelityfx_dir to its folder.",
        )?;
        // Select the provider before the first lookup builds the import registry.
        victory_hle::modules::fidelityfx::use_host_dir(dir)
            .map_err(anyhow::Error::msg)
            .with_context(|| format!("loading FSR 4.1 from {}", dir.display()))?;
        if std::env::var_os("VICTORY_FIDELITYFX_FRAMEGEN").is_some_and(|v| v == "1") {
            match victory_hle::modules::fidelityfx::use_frame_generation(dir) {
                Ok(dll) => println!("frame gen      {dll}"),
                Err(why) => eprintln!("VIctory: no frame generation: {why}"),
            }
        }
        // SAFETY: Windows supports setting the environment across threads.
        // No title code has run or queried DXGI yet.
        unsafe { std::env::set_var("VICTORY_DISPLAY_MODE", "3840x2160") };
        let cache = cfg.cache_subdir(&format!("images/fsr-{}-sdr", preset.name()))?;
        victory_loader::load(&prepared, &cache)?
    } else {
        // `VICTORY_XESS_HOST=1` / `VICTORY_FSR_HOST=1` (off by default): serve
        // the title's own FidelityFX upscaling at its own sizes on any console
        // profile; on Series S that is the title's 720p -> 1080p FSR, whose
        // console programs are translated otherwise.
        let host_xess = std::env::var("VICTORY_XESS_HOST").is_ok_and(|v| v.trim() == "1");
        let host_fsr = std::env::var("VICTORY_FSR_HOST").is_ok_and(|v| v.trim() == "1");
        if host_xess && cfg.xess_dir.is_none() {
            victory_core::menu::needs_attention(
                "VICTORY_XESS_HOST",
                "libxess.dll not found (run ./setup.sh xess)",
            );
            // SAFETY: no title code has run yet.
            unsafe { std::env::set_var("VICTORY_XESS_HOST", "0") };
        } else if host_xess {
            if host_fsr {
                tracing::info!("VICTORY_XESS_HOST overrides VICTORY_FSR_HOST for this run");
                // SAFETY: no title code has run yet.
                unsafe { std::env::set_var("VICTORY_FSR_HOST", "0") };
            }
            let dir = cfg.xess_dir.as_deref().context(
                "VICTORY_XESS_HOST requires libxess.dll. Set VICTORY_XESS_DIR or [paths].xess_dir to its folder.",
            )?;
            victory_hle::modules::fidelityfx::use_xess_dir(dir)
                .map_err(anyhow::Error::msg)
                .with_context(|| format!("loading Intel XeSS from {}", dir.display()))?;
            host_upscaler_serving = true;
            if std::env::var_os("VICTORY_FIDELITYFX_FRAMEGEN")
                .is_some_and(|v| v == "1" || v == "4")
                && let Some(ffx_dir) = cfg.fidelityfx_dir.as_deref()
            {
                match victory_hle::modules::fidelityfx::use_frame_generation(ffx_dir) {
                    Ok(dll) => println!("frame gen      {dll}"),
                    Err(why) => eprintln!("VIctory: no frame generation: {why}"),
                }
            }
        }
        if !host_upscaler_serving && host_fsr && cfg.fidelityfx_dir.is_none() {
            victory_core::menu::needs_attention(
                "VICTORY_FSR_HOST",
                "amd_fidelityfx_upscaler_dx12.dll not found (run ./setup.sh fsr4)",
            );
            // SAFETY: no title code has run yet.
            unsafe { std::env::set_var("VICTORY_FSR_HOST", "0") };
        } else if !host_upscaler_serving && host_fsr {
            let dir = cfg.fidelityfx_dir.as_deref().context(
                "VICTORY_FSR_HOST requires amd_fidelityfx_upscaler_dx12.dll. Set VICTORY_FIDELITYFX_DIR or [paths].fidelityfx_dir to its folder.",
            )?;
            victory_hle::modules::fidelityfx::use_host_dir(dir)
                .map_err(anyhow::Error::msg)
                .with_context(|| format!("loading FSR 4.1 from {}", dir.display()))?;
            host_upscaler_serving = true;
            if std::env::var_os("VICTORY_FIDELITYFX_FRAMEGEN")
                .is_some_and(|v| v == "1" || v == "4")
            {
                match victory_hle::modules::fidelityfx::use_frame_generation(dir) {
                    Ok(dll) => println!("frame gen      {dll}"),
                    Err(why) => eprintln!("VIctory: no frame generation: {why}"),
                }
            }
        }
        victory_loader::load(&prepared, &images)?
    };
    // The program is mapped from the copy `load` wrote: the file's bytes
    // and their patched copy are not read again, and were held for the
    // whole run (two blocks of 114.7 MB each for the title, in
    // physical memory: run 65's memory map).
    drop(prepared);
    drop(original);
    victory_hle::runtime::set_main_image(image.base());
    victory_hle::runtime::set_image_path(image.base(), exe);
    victory_loader::keyboard_events::start(image.base());
    println!(
        "mapped at      {:#x} (preferred {:#x})",
        image.base(),
        image.info().image_base
    );
    let resolver = HleResolver::new(if strict {
        HostPolicy::none()
    } else {
        HostPolicy::default()
    });
    let wanted = |dll: &str| title_dll(&resolver.host, dll);
    let title_dir = exe.parent().unwrap_or(Path::new("."));
    // A missing manifest leaves id 0 and no storage quota.
    let manifest =
        std::fs::read_to_string(title_dir.join("MicrosoftGame.config")).unwrap_or_default();
    let title = victory_hle::runtime::Title::from_manifest(&manifest);
    let storage = cfg.data_subdir(&format!("{:08X}/storage", title.id))?;
    println!(
        "title          {:08X}, storage {} ({} MB)",
        title.id,
        storage.display(),
        title.storage_bytes >> 20
    );
    // The console's fixed drives: the package as `G:`, temporary files `T:`.
    victory_hle::modules::files::mount_at('G', title_dir);
    let temp = cfg.data_subdir(&format!("{:08X}/temp", title.id))?;
    victory_hle::modules::files::mount_at('T', &temp);
    victory_hle::runtime::set_title(victory_hle::runtime::Title { storage, ..title });
    victory_hle::console::set(match console {
        Console::SeriesX => victory_hle::console::Console::SeriesX,
        Console::SeriesS => victory_hle::console::Console::SeriesS,
    });
    println!("console        {}", victory_hle::console::current().name());
    // Series S: the title's upscaler picker chooses its console FidelityFX
    // (`amd_fidelityfx_upscaler_xbox.dll`), which the host policy refuses, so
    // the FSR passes fail: the interface draws but the 3D scene stays black
    // (#39, #92). Keep the title's own upscaler (6; 720p -> 1080p at a 1080p
    // output) unless run.conf or the command line chose another.
    // `VICTORY_FSR_HOST=1` or `VICTORY_XESS_HOST=1` serves FidelityFX on the
    // host instead; `VICTORY_UPSCALER` always wins over this default.
    if matches!(console, Console::SeriesS)
        && !host_upscaler_serving
        && std::env::var("VICTORY_UPSCALER").map_or(true, |v| v.trim().is_empty())
    {
        // SAFETY: no title code has run yet.
        unsafe { std::env::set_var("VICTORY_UPSCALER", "6") };
        println!("series s       upscaler: the title's own (6); the console's FidelityFX is refused on the host");
    }
    let dlls = victory_loader::load_title_dlls(image.info(), title_dir, &images, &wanted)?;
    for (name, dll) in &dlls {
        println!("title dll      {name} at {:#x}", dll.base());
        victory_hle::runtime::set_image_path(dll.base(), &title_dir.join(name));
    }
    let imported: Vec<&str> = image
        .info()
        .imports
        .iter()
        .map(|m| m.dll.as_str())
        .collect();
    let mapped: Vec<&str> = dlls.iter().map(|(name, _)| name.as_str()).collect();
    let absent = absent_title_dlls(&imported, &mapped, &wanted);
    if !absent.is_empty() {
        let message = format!(
            "{} not in {}, and neither the host nor VIctory provides {}: the package is \
             incomplete; copy every file of the package next to the executable",
            absent.join(", "),
            title_dir.display(),
            if absent.len() == 1 { "it" } else { "them" },
        );
        println!("missing dlls   {message}");
        // None of their imports can be bound, so the title stops at its first
        // call into one (Grand Theft Auto VI 1.0.2.1 at +0x2237178 during
        // System Init, #930) with nothing saying why. Stubs only if asked for.
        if execute && matches!(unimplemented, Unimplemented::Trap) {
            anyhow::bail!(
                "the title's own DLLs are missing: {message} (`--unimplemented zero` runs it anyway)"
            );
        }
    }

    let policy = match unimplemented {
        Unimplemented::Trap => UnimplementedPolicy::Trap,
        Unimplemented::Zero => UnimplementedPolicy::ReturnZero,
    };
    let with_dlls = WithTitleDlls {
        inner: &resolver,
        dlls: &dlls,
    };
    // The title's Bink exports go through the movie skipper when
    // VICTORY_SKIP_BINK asks for it (bound as before otherwise); beneath
    // the FidelityFX interposer, which only looks at its own DLL.
    let with_dlls = victory_hle::modules::bink::SkipMovies { inner: &with_dlls };
    // With VICTORY_HW_RT=1 the title's structure builder's build, rehydrate
    // and copy calls run as before and are then handed to the host's
    // hardware ray tracing (bound as before otherwise).
    let with_dlls = victory_hle::modules::xboxbvh::TapBuilder { inner: &with_dlls };
    let show = |name: &str, report: BindReport| {
        println!(
            "bound          {name}: {} hle, {} host, {} title, {} missing",
            report.hle,
            report.host,
            report.title,
            report.missing.len()
        );
        for m in &report.missing {
            println!("  missing      {}!{}", m.dll, m.symbol);
        }
    };
    for (name, dll) in &dlls {
        show(name, dll.bind_imports(&with_dlls, policy)?);
    }
    let exe_name = exe.file_name().unwrap_or_default().to_string_lossy();
    show(&exe_name, image.bind_imports(&with_dlls, policy)?);
    #[cfg(windows)]
    if execute {
        victory_hle::require_unified_memory();
    }
    // Renderer port #2: the title's stores of
    // descriptor records tell the layer their slots.
    #[cfg(windows)]
    if execute {
        use victory_loader::descriptor_sites::{Hooked, SITES, apply};
        let size = image.info().size_of_image as usize;
        // SAFETY: the image stays mapped, nothing of it has run yet, and the
        // marks are a static.
        let done = unsafe {
            apply(
                image.base(),
                size,
                victory_hle::port_descriptors::marks_address(),
                &SITES,
            )
        };
        let patched = done.iter().filter(|d| **d == Hooked::Done).count();
        println!(
            "renderer port 2: {patched} of {} descriptor record stores of the title patched",
            SITES.len()
        );
        victory_hle::port_descriptors::hooked(image.base(), size, patched);
        // The frame allocator's table copies the six stores miss (its own
        // memcpy, a 128-byte copy) mark their slots too: a third fewer
        // records left to the fallback (runs pop-4/pop-5).
        use victory_loader::descriptor_sites::{TITLE_MEMCPY, apply_copies};
        let hook = victory_hle::port_descriptors::title_copy_hook(image.base() + TITLE_MEMCPY);
        // SAFETY: as above; the hook is a function of ours.
        let done = unsafe {
            apply_copies(
                image.base(),
                size,
                victory_hle::port_descriptors::marks_address(),
                hook,
            )
        };
        let copies = done.iter().filter(|d| **d == Hooked::Done).count();
        println!(
            "renderer port 2: {copies} of {} table copies of the title patched",
            done.len()
        );
    }
    // The frame rate (VICTORY_FRAME_INTERVAL_MS, off without it): our frame
    // clock ticks at that interval (victory-gpu), and the title is given
    // the matching rate in place of its setting's 30 (VICTORY_TITLE_FPS
    // overrides it; `off` leaves the title alone).
    #[cfg(windows)]
    if execute && let Some(ms) = victory_loader::frame_rate::asked_interval_ms() {
        use victory_loader::frame_rate::{Patched, SITES, apply, title_interval_us, title_rate};
        let asked = std::env::var("VICTORY_TITLE_FPS").ok();
        match title_rate(ms, asked.as_deref()) {
            Some(rate) => {
                let size = image.info().size_of_image as usize;
                // SAFETY: the image stays mapped and nothing of it has run yet.
                let done = unsafe { apply(image.base(), size, rate, &SITES) };
                let patched = done.iter().filter(|d| **d == Patched::Done).count();
                println!(
                    "frame rate: our clock {ms} ms; the title's rate {rate} ({patched} of {} reads of its setting patched; it asks for {} us at 60 Hz)",
                    SITES.len(),
                    title_interval_us(rate, false)
                );
            }
            None => {
                println!("frame rate: our clock {ms} ms; the title's own rate (30) left as it is")
            }
        }
    }
    // The output size and render scale (VICTORY_OUTPUT, VICTORY_RENDER_SCALE,
    // VICTORY_UPSCALER; each off without it). FSR's own patch has the
    // upscaler's sites: only the output size goes with it.
    // Must apply `apply_even_render_size` AFTER `apply_asked`/`apply_output`
    // (so `FFX_SCALE` matches before `FSR_SIZE` is overwritten), followed by
    // automatic Pool 2 + transient expansion for internal sizes > 2560x1440.
    #[cfg(windows)]
    if execute {
        let size = image.info().size_of_image as usize;
        let requested_output = if preset_active {
            preset_output
        } else {
            victory_loader::resolution::asked_output()
        };
        let uw_applied = if victory_loader::ultrawide::enabled()
            && let Some((rx, ry)) = requested_output
        {
            let native_render = !preset_active
                && victory_loader::resolution::asked_render_scale()
                    .is_some_and(|scale| scale >= 0.99);
            // SAFETY: the image stays mapped and nothing of it has run yet;
            // mutually exclusive with `resolution::apply_asked`/`apply_output`
            // and `pool_sizes::apply` below.
            let ok = unsafe {
                victory_loader::ultrawide::apply_boot_patches(
                    image.base(),
                    rx,
                    ry,
                    None,
                    victory_loader::ultrawide::asked_hud_scale(),
                    native_render,
                    preset_active,
                )
            };
            if ok {
                println!(
                    "ultrawide      {rx}x{ry} (aspect {:.4}, hud_scale {:.2})",
                    f64::from(rx) / f64::from(ry),
                    victory_loader::ultrawide::asked_hud_scale()
                );
            } else {
                victory_core::menu::needs_attention(
                    "VICTORY_ULTRAWIDE",
                    "native ultrawide patches did not match this title build; falling back to standard resolution path",
                );
            }
            ok
        } else {
            false
        };
        // SAFETY: the image stays mapped and nothing of it has run yet.
        let active_output = if uw_applied {
            requested_output
        } else if preset_active {
            unsafe { victory_loader::resolution::apply_output(image.base(), size, preset_output) };
            preset_output
        } else {
            unsafe { victory_loader::resolution::apply_asked(image.base(), size) };
            victory_loader::resolution::asked_output()
        };
        // SAFETY: the image stays mapped and nothing of it has run yet.
        unsafe {
            victory_loader::resolution::apply_even_render_size(image.base(), size, active_output);
        }
        if !uw_applied {
            let render = configured_render_size(
                console,
                xess.map(|preset| preset.render_scale())
                    .or_else(|| fsr.map(|preset| preset.render_scale())),
                active_output,
                victory_loader::resolution::asked_upscaler(),
                victory_loader::resolution::asked_render_scale(),
                victory_loader::resolution::asked_ffx_scale(),
            );
            // SAFETY: the image stays mapped and nothing of it has run yet.
            let pools_ok =
                unsafe { victory_loader::pool_sizes::apply(image.base(), size, Some(render)) };
            let pixels = u64::from(render.0) * u64::from(render.1);
            if pixels > victory_loader::pool_sizes::OWN_PIXELS {
                if pools_ok {
                    tracing::info!(
                        render_w = render.0,
                        render_h = render.1,
                        "expanded Pool 2 and transient page budgets for >1440p internal render (recommended: 16 GiB+ VRAM)"
                    );
                } else {
                    victory_core::menu::needs_attention(
                        "VICTORY_RENDER_SCALE",
                        "Pool 2 / transient page expansion did not match this title build; internal sizes above 2560x1440 may run out of GPU pool memory",
                    );
                }
            }
        }
    }
    // Optional weather fixes (`VICTORY_WEATHER=game|fix|varied`; stock default
    // `game` untouched; always disabled during benchmark runs and routes).
    #[cfg(windows)]
    if execute {
        use victory_loader::weather::{Patched, WeatherMode, apply_classic, apply_fix, asked};
        let size = image.info().size_of_image as usize;
        match asked() {
            Ok(WeatherMode::Off) => {}
            Err(value) => tracing::warn!(
                %value,
                "VICTORY_WEATHER: expected game, fix, or varied; weather unchanged"
            ),
            Ok(_) if victory_core::bench::running() || victory_core::bench::route().is_some() => {
                tracing::info!("VICTORY_WEATHER: weather patches disabled during benchmark runs and routes");
            }
            Ok(WeatherMode::Fix) => {
                // SAFETY: the title image is mapped and its code has not run.
                match unsafe { apply_fix(image.base(), size) } {
                    Patched::Done => println!(
                        "weather: schedule fix (PengVIn #1209); shifted release hold, day-0 wrap, and persist clear fixed in place"
                    ),
                    Patched::Differs => victory_core::menu::needs_attention(
                        "VICTORY_WEATHER",
                        "weather schedule fix sites do not match this title build",
                    ),
                    Patched::Failed | Patched::RollbackFailed => victory_core::menu::needs_attention(
                        "VICTORY_WEATHER",
                        "weather schedule fix failed to allocate stub or unwind table",
                    ),
                }
            }
            Ok(WeatherMode::Classic) => {
                // SAFETY: the title image is mapped and its code has not run.
                match unsafe { apply_classic(image.base(), image.info()) } {
                    Patched::Done => println!(
                        "weather: varied (Darner / VI-Patch); story and season restrictions disabled"
                    ),
                    Patched::Differs => victory_core::menu::needs_attention(
                        "VICTORY_WEATHER",
                        "weather sites do not match this title build",
                    ),
                    Patched::Failed => victory_core::menu::needs_attention(
                        "VICTORY_WEATHER",
                        "weather patch failed; original bytes restored",
                    ),
                    Patched::RollbackFailed => anyhow::bail!(
                        "weather patch rollback failed; refusing to run a partially patched title"
                    ),
                }
            }
        }
    }
    // The title's LOD and culling settings (VICTORY_LOD_SCALE,
    // VICTORY_SMALL_CULL, VICTORY_VEHICLE_LOD_BIAS; each off without it).
    #[cfg(windows)]
    if execute {
        let size = image.info().size_of_image as usize;
        // SAFETY: the image stays mapped and nothing of it has run yet.
        unsafe {
            victory_loader::detail::apply_asked(
                image.base(),
                size,
                matches!(console, Console::SeriesS),
            )
        };
    }
    // The title's pad effects on a DualSense or DualShock 4
    // (VICTORY_DUALSENSE, VICTORY_DUALSHOCK) and their log
    // (VICTORY_PAD_EFFECTS_LOG); off without them.
    #[cfg(windows)]
    if execute {
        let size = image.info().size_of_image as usize;
        // SAFETY: the image stays mapped and nothing of it has run yet.
        unsafe { victory_loader::pad_effects::apply_asked(image.base(), size) };
        // The PadHaptics submix on the DualSense's actuators (VICTORY_DUALSENSE).
        // SAFETY: as above.
        unsafe { victory_loader::haptics::apply_asked(image.base(), size) };
    }
    // The title's Series X streaming heap (VICTORY_TILE_HEAP_MB, off without
    // it): smaller, for 16 GB of RAM.
    #[cfg(windows)]
    if execute {
        let size = image.info().size_of_image as usize;
        // SAFETY: the image stays mapped and nothing of it has run yet.
        unsafe { victory_loader::memory_budget::apply_asked(image.base(), size) };
        // The title's 16-bit range allocator: serialize +0xbc0380 and reject
        // 0xffff in is_free_node (+0xad52e2).
        // SAFETY: as above.
        unsafe { victory_loader::range_allocator::apply(image.base(), size) };
        hooks::install(&hash, image.base(), size);
        // Direct 1:1 mouse camera, native world-map mouse, and vehicle seat /
        // camera auto-center hooks (build 1.0.2.1 only; every site verified).
        // SAFETY: mapped title image at `image.base()`; no title thread runs yet.
        unsafe {
            victory_hle::mousehook::install(image.base());
            victory_hle::mapmouse::install(image.base());
            victory_hle::vehicle::install(&hash, image.base());
        }
        victory_hle::install_presenter_window_handler();
    }
    // A fixed benchmark route (VICTORY_BENCH_ROUTE=downtown|drive, off
    // without it): the game's script tick hooked to take the player along.
    #[cfg(windows)]
    if execute {
        let size = image.info().size_of_image as usize;
        // SAFETY: the image stays mapped and nothing of it has run yet.
        unsafe { victory_loader::bench_route::apply_asked(image.base(), size) };
    }
    if !execute {
        println!("not executing (pass --execute to start the title)");
        return Ok(());
    }
    victory_loader::report_crashes();
    #[cfg(windows)]
    victory_hle::modules::kernel::report_host_aborts();
    #[cfg(windows)]
    victory_hle::modules::placement::start();
    victory_loader::set_before_thread_shutdown(|| {
        victory_loader::dualsense::shutdown();
        victory_hle::known_pipelines::flush();
    });
    struct DualSenseGuard;
    impl Drop for DualSenseGuard {
        fn drop(&mut self) {
            victory_loader::dualsense::shutdown();
        }
    }
    let _dualsense_guard = DualSenseGuard;
    victory_loader::log_crashes_to(temp.with_file_name("crashes.log"));
    #[cfg(windows)]
    hang_watch();
    victory_hle::runtime::use_console_timers();
    #[cfg(feature = "diagnostics")]
    diagnostics(&image, &cfg);
    let late = LateDlls {
        host: resolver.host.clone(),
        title_dir: title_dir.to_owned(),
        cache_dir: images,
        policy,
        mapped: std::sync::Mutex::new(dlls.clone()),
        lock: LoaderLock::default(),
    };
    victory_hle::runtime::set_title_dll_loader(Box::new(move |file| {
        late.load(file, show).map_err(|e| format!("{e:#}"))
    }));
    // SAFETY: imports are bound; from here on we run title code.
    #[cfg(windows)]
    let main = unsafe {
        Arc::new(image).spawn_main_with(dlls, victory_hle::modules::placement::title_thread)?
    };
    #[cfg(not(windows))]
    let main = unsafe { Arc::new(image).spawn_main(dlls)? };
    let code = main
        .join()
        .map_err(|_| anyhow::anyhow!("title main thread panicked"))??;
    victory_hle::known_pipelines::flush();
    println!("title exited with {code}");
    Ok(())
}

/// Decides whether [`hang_watch`] should emit a stack dump.
///
/// During startup (`frame == 0`), uses a longer grace threshold (`after.max(20)`)
/// and emits at most one dump so normal boots stay quiet while a 30 s startup
/// black-screen stall still captures every thread's stack before the title's
/// watchdog aborts at `+0x2215c35`. Once frames are running (`frame > 0`),
/// dumps at `after` and `2 * after` seconds without a new frame.
fn hang_watch_should_dump(frame: u64, stood: u64, dumps: u32, after: u64) -> bool {
    if after == 0 {
        return false;
    }
    if frame == 0 {
        return dumps == 0 && stood >= after.max(20);
    }
    (dumps == 0 && stood >= after) || (dumps == 1 && stood >= after.saturating_mul(2))
}

#[cfg(windows)]
fn hang_watch() {
    let after = std::env::var("VICTORY_HANG_WATCH_S")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(10);
    if after == 0 {
        return;
    }
    let _ = std::thread::Builder::new().name("victory-hang-watch".into()).spawn(move || {
        let (mut last, mut since, mut dumps) = (0u64, std::time::Instant::now(), 0u32);
        loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
            let frame = victory_hle::frames_begun();
            if frame != last {
                (last, since, dumps) = (frame, std::time::Instant::now(), 0);
                continue;
            }
            let stood = since.elapsed().as_secs();
            if hang_watch_should_dump(frame, stood, dumps, after) {
                dumps += 1;
                if frame == 0 {
                    eprintln!(
                        "VIctory: hang watch: no first frame begun after {stood} s (startup stall); every thread's stack:"
                    );
                } else {
                    eprintln!(
                        "VIctory: hang watch: no frame begun for {stood} s (frame {frame}); every thread's stack:"
                    );
                }
                victory_loader::dump_stacks();
            }
        }
    });
}

/// The debugging aids (README): scheduled stack dumps, watched values and
/// memory saved on a crash.
#[cfg(all(windows, feature = "diagnostics"))]
fn diagnostics(image: &victory_loader::LoadedImage, cfg: &victory_core::Config) {
    victory_loader::dump_stacks_on_schedule();
    victory_loader::profile_on_schedule(victory_hle::frame_phase);
    victory_hle::modules::audio::capture::start();
    watch(image.base(), image.info().size_of_image as usize);
    timers(image.base(), image.info().size_of_image as usize);
    poke(image.base(), image.info().size_of_image as usize);
    // Debugging aid: `VICTORY_CRASH_SAVE=<rva>:<len>,...` (hex) writes those
    // title ranges to `crash-<rva>.bin` in the cache dir on a crash.
    let size = image.info().size_of_image as usize;
    let ranges = std::env::var("VICTORY_CRASH_SAVE").unwrap_or_default();
    let hex = |s: &str| usize::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok();
    victory_loader::save_on_crash(
        ranges
            .split(',')
            .filter_map(|r| r.split_once(':'))
            .filter_map(|(rva, len)| Some((hex(rva)?, hex(len)?)))
            .filter(|&(rva, len)| rva.checked_add(len).is_some_and(|end| end <= size))
            .map(|(rva, len)| {
                let file = cfg.cache_dir.join(format!("crash-{rva:x}.bin"));
                (image.base() + rva, len, file)
            })
            .collect(),
    );
}

/// Debugging aid: `VICTORY_WATCH=<rva>,...` (hex) logs the u32 at each
/// title+rva whenever it changes, polled every 5 ms (an engine's state, say).
#[cfg(all(windows, feature = "diagnostics"))]
fn watch(base: usize, size: usize) {
    let Ok(list) = std::env::var("VICTORY_WATCH") else {
        return;
    };
    let rvas: Vec<usize> = list
        .split(',')
        .filter_map(|r| usize::from_str_radix(r.trim().trim_start_matches("0x"), 16).ok())
        .filter(|&rva| rva + 4 <= size)
        .collect();
    std::thread::spawn(move || {
        let mut seen = vec![None; rvas.len()];
        loop {
            for (&rva, seen) in rvas.iter().zip(&mut seen) {
                // SAFETY: four bytes inside the mapped image, checked above.
                let value = unsafe { ((base + rva) as *const u32).read_volatile() };
                if *seen != Some(value) {
                    eprintln!("VIctory: title+{rva:#x} = {value:#x}");
                    *seen = Some(value);
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    });
}

/// Debugging aid: `VICTORY_TIMER_LOG=1` logs the title's timers once a
/// second (`victory_loader::frame_rate`): its frame time and limiter flag,
/// and each timer's two times, step in seconds and in milliseconds. Whether
/// game time keeps to the wall clock at any frame rate is read from these.
#[cfg(all(windows, feature = "diagnostics"))]
fn timers(base: usize, size: usize) {
    use victory_loader::frame_rate::{FRAME_US, LIMITER_ON, TIMERS};
    if std::env::var("VICTORY_TIMER_LOG").ok().as_deref() != Some("1") {
        return;
    }
    if TIMERS
        .iter()
        .chain([&FRAME_US, &LIMITER_ON])
        .any(|&rva| rva + 0x14 > size)
    {
        return;
    }
    std::thread::spawn(move || {
        let start = std::time::Instant::now();
        let u32_at = |rva: usize| {
            // SAFETY: inside the mapped image (checked above), title data.
            unsafe { ((base + rva) as *const u32).read_volatile() }
        };
        loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
            let timers: Vec<String> = TIMERS
                .iter()
                .map(|&t| {
                    let step = f32::from_bits(u32_at(t + 0xc));
                    format!(
                        "{} {} {step:.4} {}",
                        u32_at(t),
                        u32_at(t + 4),
                        u32_at(t + 0x10)
                    )
                })
                .collect();
            eprintln!(
                "VIctory: the title's timers at {} ms: frame_us {} limiter {} frames {}; timers (time ms, frames, step s, step ms): {}",
                start.elapsed().as_millis(),
                u32_at(FRAME_US),
                u32_at(LIMITER_ON) & 0xff,
                victory_hle::frames_begun(),
                timers.join(" | ")
            );
        }
    });
}

/// Debugging aid: `VICTORY_POKE=<rva>:<byte>,...` (hex) writes the byte at
/// each title+rva twice a second. A title that ends itself when its main
/// loop has not ticked for a while (Grand Theft Auto VI: 30 s) runs on
/// through slower frames with its tick flag poked. The address must be
/// writable title data.
#[cfg(all(windows, feature = "diagnostics"))]
fn poke(base: usize, size: usize) {
    let Ok(list) = std::env::var("VICTORY_POKE") else {
        return;
    };
    let hex = |s: &str| usize::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok();
    let pokes: Vec<(usize, u8)> = list
        .split(',')
        .filter_map(|p| p.split_once(':'))
        .filter_map(|(rva, byte)| Some((hex(rva)?, u8::try_from(hex(byte)?).ok()?)))
        .filter(|&(rva, _)| rva < size)
        .collect();
    std::thread::spawn(move || {
        loop {
            for &(rva, byte) in &pokes {
                // SAFETY: a byte inside the mapped image, checked above.
                unsafe { ((base + rva) as *mut u8).write_volatile(byte) };
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
    });
}

/// DLLs the host or our runtime provide are never taken from the title.
#[cfg(windows)]
fn title_dll(host: &victory_hle::HostPolicy, dll: &str) -> bool {
    !host.allows(dll) && !victory_hle::registry().iter().any(|m| m.serves(dll))
}

/// The DLLs among `imported` (the main image's static imports) that must
/// come from the title's folder (`wanted`) but were not mapped from it:
/// none of their imports can be bound. Each named once, case ignored.
#[cfg(any(windows, test))]
fn absent_title_dlls(
    imported: &[&str],
    mapped: &[&str],
    wanted: &dyn Fn(&str) -> bool,
) -> Vec<String> {
    let mut absent: Vec<String> = Vec::new();
    for &dll in imported {
        let known = |list: &[&str]| list.iter().any(|m| m.eq_ignore_ascii_case(dll));
        if wanted(dll) && !known(mapped) && !absent.iter().any(|a| a.eq_ignore_ascii_case(dll)) {
            absent.push(dll.to_owned());
        }
    }
    absent
}

/// Title DLLs the title loads itself (`LoadLibrary`) that nothing imports,
/// e.g. The title's upscaler behind its FidelityFX loader.
#[cfg(windows)]
struct LateDlls {
    host: victory_hle::HostPolicy,
    title_dir: std::path::PathBuf,
    cache_dir: std::path::PathBuf,
    policy: victory_loader::UnimplementedPolicy,
    /// Every title DLL mapped so far, to bind new ones against.
    mapped: std::sync::Mutex<Vec<(String, victory_loader::LoadedImage)>>,
    lock: LoaderLock,
}

#[cfg(windows)]
impl LateDlls {
    /// Every `LoadLibrary` of the title comes here first. Returns a title
    /// image called `file`, mapping it and the title DLLs it needs first,
    /// binding them and running their `DllMain` on the calling thread, as
    /// the Windows loader would; `None` if `file` is no title image.
    fn load(
        &self,
        file: &str,
        show: impl Fn(&str, victory_loader::BindReport),
    ) -> Result<Option<usize>> {
        use victory_hle::runtime::{forget_image, image_named, set_image_path};
        // Waits while another thread initialises a DLL; a `DllMain` that
        // loads another DLL re-enters.
        self.lock.hold(|| {
            if let Some(base) = image_named(file) {
                return Ok(Some(base));
            }
            let new = {
                let mut mapped = self.mapped.lock().unwrap_or_else(|e| e.into_inner());
                let wanted = |dll: &str| title_dll(&self.host, dll) && image_named(dll).is_none();
                let new = victory_loader::load_title_dll(
                    file,
                    &self.title_dir,
                    &self.cache_dir,
                    &wanted,
                )?;
                let hle = victory_hle::HleResolver::new(self.host.clone());
                let old = victory_loader::WithTitleDlls {
                    inner: &hle,
                    dlls: &mapped,
                };
                let resolver = victory_loader::WithTitleDlls {
                    inner: &old,
                    dlls: &new,
                };
                // As at startup: Bink imports of DLLs loaded later too
                // (VICTORY_SKIP_BINK; bound as before otherwise).
                let resolver = victory_hle::modules::bink::SkipMovies { inner: &resolver };
                // And the structure builder's tap (VICTORY_HW_RT=1).
                let resolver = victory_hle::modules::xboxbvh::TapBuilder { inner: &resolver };
                for (name, dll) in &new {
                    println!(
                        "title dll      {name} at {:#x} (loaded by the title)",
                        dll.base()
                    );
                    show(name, dll.bind_imports(&resolver, self.policy)?);
                    set_image_path(dll.base(), &self.title_dir.join(name));
                }
                // Visible before their `DllMain`s run, which may load more.
                mapped.extend(new.iter().cloned());
                new
            };
            let failed = new.iter().enumerate().find_map(|(i, (name, dll))| {
                // SAFETY: bound above, dependencies attached first.
                let attached = unsafe { dll.attach() };
                attached
                    .err()
                    .map(|e| (i, e.context(format!("attaching {name}"))))
            });
            let Some((i, error)) = failed else {
                return Ok(new.last().map(|(_, dll)| dll.base()));
            };
            // As `LoadLibrary` does when a `DllMain` fails: detach what this
            // load attached (the failed one too) and unmap all of it.
            let bases: Vec<_> = new.iter().map(|(_, d)| d.base()).collect();
            self.mapped
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|(_, d)| !bases.contains(&d.base()));
            for (_, done) in new[..=i].iter().rev() {
                // SAFETY: attached (or failing to) on this thread just now.
                unsafe { done.detach() };
            }
            for (_, dll) in new {
                forget_image(dll.base());
                // SAFETY: detached, and no title code holds it yet.
                unsafe { dll.unload() };
            }
            Err(error)
        })
    }
}

/// The Windows loader lock's shape: one thread at a time, re-entered by
/// the thread that holds it.
#[cfg(windows)]
#[derive(Default)]
struct LoaderLock {
    owner: std::sync::Mutex<(Option<std::thread::ThreadId>, usize)>,
    free: std::sync::Condvar,
}

#[cfg(windows)]
impl LoaderLock {
    fn hold<T>(&self, f: impl FnOnce() -> T) -> T {
        let me = std::thread::current().id();
        let lock = || self.owner.lock().unwrap_or_else(|e| e.into_inner());
        {
            let mut owner = lock();
            while owner.0.is_some_and(|o| o != me) {
                owner = self.free.wait(owner).unwrap_or_else(|e| e.into_inner());
            }
            *owner = (Some(me), owner.1 + 1);
        }
        let result = f();
        let mut owner = lock();
        owner.1 -= 1;
        if owner.1 == 0 {
            owner.0 = None;
            self.free.notify_one();
        }
        result
    }
}

#[cfg(test)]
mod absent_tests {
    use super::absent_title_dlls;

    #[test]
    fn title_dlls_missing_from_the_folder_are_named_once() {
        // The host provides kernel32, our runtime d3d12_xs; the rest are the
        // title's own (#930: the four DLLs beside the executable missing).
        let wanted = |dll: &str| {
            !["KERNEL32.dll", "d3d12_xs.dll"]
                .iter()
                .any(|h| h.eq_ignore_ascii_case(dll))
        };
        let imported = [
            "KERNEL32.dll",
            "d3d12_xs.dll",
            "XboxBvhBuilder.dll",
            "MSVCP140.dll",
            "Bink2Scarlett.dll",
            "xboxbvhbuilder.dll",
        ];
        let mapped = ["msvcp140.dll"];
        assert_eq!(
            absent_title_dlls(&imported, &mapped, &wanted),
            ["XboxBvhBuilder.dll", "Bink2Scarlett.dll"]
        );
    }

    #[test]
    fn a_complete_package_has_nothing_absent() {
        let wanted = |dll: &str| dll.starts_with("Title");
        assert!(absent_title_dlls(&["Title.dll", "Host.dll"], &["TITLE.DLL"], &wanted).is_empty());
        assert!(absent_title_dlls(&[], &[], &wanted).is_empty());
    }
}

#[cfg(all(test, windows))]
mod tests {
    use std::sync::{Arc, Mutex};

    #[test]
    fn loader_lock_is_reentrant_and_exclusive() {
        let lock = Arc::new(super::LoaderLock::default());
        assert_eq!(lock.hold(|| lock.hold(|| 7)), 7);
        let order = Arc::new(Mutex::new(Vec::new()));
        let other = lock.hold(|| {
            let (theirs, their_order) = (lock.clone(), order.clone());
            let other = std::thread::spawn(move || {
                theirs.hold(|| their_order.lock().unwrap().push(2));
            });
            std::thread::sleep(std::time::Duration::from_millis(50));
            order.lock().unwrap().push(1);
            other
        });
        other.join().unwrap();
        assert_eq!(*order.lock().unwrap(), [1, 2]);
    }

    #[test]
    fn cpu_feature_check_matches_host() {
        let skip = std::env::var(super::SKIP_CPU_CHECK_ENV).ok();
        #[cfg(target_arch = "x86_64")]
        let expected_ok =
            std::arch::is_x86_feature_detected!("avx2") || skip.as_deref() == Some("1");
        #[cfg(not(target_arch = "x86_64"))]
        let expected_ok = true;
        assert_eq!(super::check_cpu_features().is_ok(), expected_ok);
    }
}

#[cfg(test)]
mod cpu_check_tests {
    use super::{SKIP_CPU_CHECK_ENV, check_cpu_features_with};

    #[test]
    fn avx2_present_passes() {
        assert!(check_cpu_features_with(true, None).is_ok());
        assert!(check_cpu_features_with(true, Some("0")).is_ok());
        assert!(check_cpu_features_with(true, Some("1")).is_ok());
    }

    #[test]
    fn avx2_missing_fails_with_clear_error() {
        for skip in [None, Some(""), Some("0"), Some("true")] {
            let err = check_cpu_features_with(false, skip).unwrap_err();
            let msg = err.to_string();
            assert!(msg.contains("AVX2"), "unexpected error: {msg}");
            assert!(msg.contains("Xbox Series"), "unexpected error: {msg}");
            assert!(msg.contains(SKIP_CPU_CHECK_ENV), "unexpected error: {msg}");
        }
    }

    #[test]
    fn skip_env_var_bypasses_missing_avx2() {
        assert!(check_cpu_features_with(false, Some("1")).is_ok());
    }
}

#[cfg(not(windows))]
pub fn run(_: &Path, _: Unimplemented, _: bool, _: bool, _: Console) -> Result<()> {
    anyhow::bail!("running titles requires Windows")
}

#[cfg(test)]
mod series_s_output_tests {
    use super::{
        configured_render_size, hang_watch_should_dump, ignore_ffx_scale, series_s_output, Console,
    };

    #[test]
    fn hang_watch_catches_startup_stalls_before_watchdog_without_normal_boot_noise() {
        // Default 10 s hang watch waits 20 s at frame 0 (quiet during normal boots,
        // dumps once before the 30 s title watchdog kills at +0x2215c35).
        assert!(!hang_watch_should_dump(0, 10, 0, 10));
        assert!(!hang_watch_should_dump(0, 19, 0, 10));
        assert!(hang_watch_should_dump(0, 20, 0, 10));
        assert!(!hang_watch_should_dump(0, 25, 1, 10));
        // Higher configured threshold is respected at startup too.
        assert!(!hang_watch_should_dump(0, 20, 0, 25));
        assert!(hang_watch_should_dump(0, 25, 0, 25));
        // Disabled hang watch stays quiet everywhere.
        assert!(!hang_watch_should_dump(0, 30, 0, 0));
        assert!(!hang_watch_should_dump(42, 30, 0, 0));
        // Once frames are advancing, dumps at `after` and `2 * after`.
        assert!(!hang_watch_should_dump(1, 9, 0, 10));
        assert!(hang_watch_should_dump(1, 10, 0, 10));
        assert!(!hang_watch_should_dump(1, 19, 1, 10));
        assert!(hang_watch_should_dump(1, 20, 1, 10));
        assert!(!hang_watch_should_dump(1, 30, 2, 10));
    }

    #[test]
    fn configured_render_size_matches_active_upscaler_and_rounds_even() {
        // Default Series X 4K uses 2/3 -> 2560x1440 (no Pool 2 expansion).
        assert_eq!(
            configured_render_size(Console::SeriesX, None, Some((3840, 2160)), None, None, None),
            (2560, 1440)
        );
        // Native 4K with VICTORY_RENDER_SCALE=1.0 -> 3840x2160 (triggers Pool 2 + transient).
        assert_eq!(
            configured_render_size(Console::SeriesX, None, None, None, Some(1.0), None),
            (3840, 2160)
        );
        assert_eq!(
            configured_render_size(Console::SeriesX, None, Some((3840, 2160)), None, Some(0.85), None),
            (3264, 1836)
        );
        assert_eq!(
            configured_render_size(Console::SeriesX, None, Some((3840, 2160)), None, Some(0.67), None),
            (2572, 1446)
        );
        // Active FSR overrides VICTORY_RENDER_SCALE (e.g. Balanced at 1440p -> 1504x846 even).
        assert_eq!(
            configured_render_size(
                Console::SeriesX,
                Some(1.0 / 1.7),
                Some((2560, 1440)),
                None,
                Some(1.0),
                None,
            ),
            (1504, 846)
        );
        // Upscaler 7 (FidelityFX) defaults to 1.0 on Series X and 2/3 on Series S.
        assert_eq!(
            configured_render_size(Console::SeriesX, None, Some((3840, 2160)), Some(7), None, None),
            (3840, 2160)
        );
        assert_eq!(
            configured_render_size(Console::SeriesS, None, None, Some(7), None, None),
            (1280, 720)
        );
    }

    #[test]
    fn series_s_keeps_stock_ffx_scale() {
        for scale in ["0.5", "0.6666667", "0.75", "0.83", "1.0", " 0.75 ", "invalid"] {
            assert!(ignore_ffx_scale(Console::SeriesS, Some(scale)));
            assert!(!ignore_ffx_scale(Console::SeriesX, Some(scale)));
        }
        for console in [Console::SeriesS, Console::SeriesX] {
            for scale in [None, Some(""), Some(" ")] {
                assert!(!ignore_ffx_scale(console, scale));
            }
        }
    }

    #[test]
    fn unset_gets_1080p() {
        assert_eq!(series_s_output(None), Ok(Some("1920x1080".into())));
        assert_eq!(series_s_output(Some(" ")), Ok(Some("1920x1080".into())));
    }

    #[test]
    fn sizes_up_to_1080p_are_left_alone() {
        for asked in ["1920x1080", "1664x936", "1280x720"] {
            assert_eq!(series_s_output(Some(asked)), Ok(None), "{asked}");
        }
    }

    #[test]
    fn larger_sizes_are_named() {
        for asked in ["2560x1440", "3840x2160"] {
            assert!(series_s_output(Some(asked)).is_err(), "{asked}");
        }
    }

    /// The refusal says what to do about it: the size to use on this profile,
    /// and the profile to use for the size that was asked for.
    #[test]
    fn a_refusal_names_the_way_out() {
        let why = series_s_output(Some("2560x1440")).unwrap_err();
        assert!(why.contains("VICTORY_OUTPUT=1920x1080"), "{why}");
        assert!(why.contains("CONSOLE=series-x"), "{why}");
        assert!(why.contains("stops at its own check"), "{why}");
    }
}
