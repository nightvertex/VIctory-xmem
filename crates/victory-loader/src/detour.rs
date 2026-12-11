//! Detours: our code in place of a title function, which stays callable.
//!
//! ```text
//! function:  jmp relay              ; E9 rel32, over its first instructions
//! relay:     jmp [rip+0]; <hook>    ; FF 25 00000000, imm64
//! original:  <the instructions the jump displaced>
//!            jmp [rip+0]; <function + their length>
//! ```
//!
//! The relay and displaced copy live in an RX-sealed page within 32-bit jump
//! reach of `target` (via `crate::tls::near`), with instruction caches flushed
//! after every write. Displaced bytes are verified against the image before
//! patching so mismatched builds are rejected cleanly.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows_sys::Win32::System::Memory::{
    PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, VirtualProtect,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

const JUMP: [u8; 6] = [0xFF, 0x25, 0, 0, 0, 0];
const JUMP_LEN: usize = JUMP.len() + 8;
const MAX_DISPLACED: usize = 19;
const SLOT: usize = (JUMP_LEN + MAX_DISPLACED + JUMP_LEN).next_multiple_of(16);
const PAGE: usize = 0x1000;
const REACH: usize = 0x6000_0000;

static PAGES: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());

#[derive(Debug, thiserror::Error)]
pub enum DetourError {
    #[error(
        "a detour displaces 5 to {MAX_DISPLACED} bytes and a patch as many as it replaces, not {0}"
    )]
    Length(usize),
    #[error("a displacement at {0} is not inside the displaced bytes")]
    Displacement(usize),
    #[error("the code at {0:#x} is not the code the hook was written for")]
    OtherCode(usize),
    #[error("no free page near {0:#x}")]
    NoRoom(usize),
    #[error("{0:#x} is out of reach of a 32-bit displacement")]
    Reach(usize),
    #[error("the code at {0:#x} cannot be made writable")]
    Protect(usize),
}

fn alloc_slot(target: usize) -> Result<(usize, usize), DetourError> {
    let mut pages = PAGES.lock().unwrap_or_else(|e| e.into_inner());
    let serves =
        |&(page, used): &(usize, usize)| page.abs_diff(target) <= REACH && used + SLOT <= PAGE;
    let index = match pages.iter().position(serves) {
        Some(index) => index,
        None => {
            let page = crate::tls::near(target, 0).map_err(|_| DetourError::NoRoom(target))?;
            pages.push((page as usize, 0));
            pages.len() - 1
        }
    };
    let (page, used) = pages[index];
    pages[index].1 = used + SLOT;
    Ok((page, used))
}

/// Puts `hook` in place of the function at `target`, whose first bytes are
/// `displaced`, and stores in `original` what to call for the original
/// function before the jump goes in. `rip_relative` holds offsets within
/// `displaced` of 32-bit RIP-relative displacements to fix up.
///
/// # Safety
/// `target` is the start of a function in mapped code whose first
/// `displaced.len()` bytes are whole instructions without relative branches or
/// internal jump targets; `hook` matches the signature and lives for `'static`;
/// no thread is executing `target`.
pub unsafe fn detour(
    target: usize,
    displaced: &[u8],
    rip_relative: &[usize],
    hook: usize,
    original: &AtomicUsize,
) -> Result<(), DetourError> {
    let len = displaced.len();
    if !(5..=MAX_DISPLACED).contains(&len) {
        return Err(DetourError::Length(len));
    }
    if let Some(&at) = rip_relative.iter().find(|&&at| at + 4 > len) {
        return Err(DetourError::Displacement(at));
    }
    // SAFETY: mapped code, by contract.
    if unsafe { std::slice::from_raw_parts(target as *const u8, len) } != displaced {
        return Err(DetourError::OtherCode(target));
    }
    let (page, used) = alloc_slot(target)?;
    let relay = page + used;
    let copy = relay + JUMP_LEN;

    let mut code = Vec::with_capacity(SLOT);
    code.extend_from_slice(&JUMP);
    code.extend_from_slice(&(hook as u64).to_le_bytes());
    code.extend_from_slice(displaced);
    for &at in rip_relative {
        let field = JUMP_LEN + at;
        let old = i32::from_le_bytes(code[field..field + 4].try_into().expect("four bytes"));
        let aimed = (target + at + 4).wrapping_add_signed(old as isize);
        let new = i32::try_from(aimed as i64 - (copy + at + 4) as i64)
            .map_err(|_| DetourError::Reach(aimed))?;
        code[field..field + 4].copy_from_slice(&new.to_le_bytes());
    }
    code.extend_from_slice(&JUMP);
    code.extend_from_slice(&((target + len) as u64).to_le_bytes());
    let jump = i32::try_from(relay as i64 - (target + 5) as i64)
        .map_err(|_| DetourError::Reach(relay))?;

    // SAFETY: our relay page, then `target`, both sealed and icache-flushed.
    unsafe {
        let mut old = 0u32;
        if VirtualProtect(page as *const _, PAGE, PAGE_EXECUTE_READWRITE, &mut old) == 0 {
            return Err(DetourError::Protect(page));
        }
        std::ptr::copy_nonoverlapping(code.as_ptr(), relay as *mut u8, code.len());
        VirtualProtect(page as *const _, PAGE, PAGE_EXECUTE_READ, &mut old);
        FlushInstructionCache(GetCurrentProcess(), relay as *const _, code.len());
        original.store(copy, Ordering::Release);

        if VirtualProtect(target as *const _, len, PAGE_EXECUTE_READWRITE, &mut old) == 0 {
            return Err(DetourError::Protect(target));
        }
        let entry = std::slice::from_raw_parts_mut(target as *mut u8, len);
        entry[0] = 0xE9;
        entry[1..5].copy_from_slice(&jump.to_le_bytes());
        entry[5..].fill(0xCC);
        VirtualProtect(target as *const _, len, old, &mut old);
        FlushInstructionCache(GetCurrentProcess(), target as *const _, len);
    }
    Ok(())
}

fn reach(target: usize, hook: usize) -> Result<i32, DetourError> {
    let aim = |to: usize| i32::try_from(to as i64 - (target + 5) as i64).ok();
    if let Some(jump) = aim(hook) {
        return Ok(jump);
    }
    let (page, used) = alloc_slot(target)?;
    let relay = page + used;
    let jump = aim(relay).ok_or(DetourError::Reach(relay))?;
    let mut code = Vec::with_capacity(JUMP_LEN);
    code.extend_from_slice(&JUMP);
    code.extend_from_slice(&(hook as u64).to_le_bytes());
    // SAFETY: our relay page, sealed RX and flushed.
    unsafe {
        let mut old = 0u32;
        if VirtualProtect(page as *const _, PAGE, PAGE_EXECUTE_READWRITE, &mut old) == 0 {
            return Err(DetourError::Protect(page));
        }
        std::ptr::copy_nonoverlapping(code.as_ptr(), relay as *mut u8, code.len());
        VirtualProtect(page as *const _, PAGE, PAGE_EXECUTE_READ, &mut old);
        FlushInstructionCache(GetCurrentProcess(), relay as *const _, code.len());
    }
    Ok(jump)
}

/// Replaces the function at `target` (verified against `entry`) with a jump to `hook`.
///
/// # Safety
/// Same as [`detour`], except displaced bytes are never executed again.
pub unsafe fn replace(target: usize, entry: &[u8], hook: usize) -> Result<(), DetourError> {
    let len = entry.len();
    if !(5..=MAX_DISPLACED).contains(&len) {
        return Err(DetourError::Length(len));
    }
    // SAFETY: mapped code, by contract.
    if unsafe { std::slice::from_raw_parts(target as *const u8, len) } != entry {
        return Err(DetourError::OtherCode(target));
    }
    let jump = reach(target, hook)?;
    // SAFETY: mapped code, protected/restored/flushed.
    unsafe {
        let mut old = 0u32;
        if VirtualProtect(target as *const _, len, PAGE_EXECUTE_READWRITE, &mut old) == 0 {
            return Err(DetourError::Protect(target));
        }
        let bytes = std::slice::from_raw_parts_mut(target as *mut u8, len);
        bytes[0] = 0xE9;
        bytes[1..5].copy_from_slice(&jump.to_le_bytes());
        bytes[5..].fill(0xCC);
        VirtualProtect(target as *const _, len, old, &mut old);
        FlushInstructionCache(GetCurrentProcess(), target as *const _, len);
    }
    Ok(())
}

/// Retargets a 5-byte `E8 rel32` call instruction at `target` to `hook`.
///
/// # Safety
/// `target` holds `old` (`E8 rel32`) in mapped code; no thread is executing it.
pub unsafe fn call_site(target: usize, old: &[u8; 5], hook: usize) -> Result<(), DetourError> {
    if old[0] != 0xE8 {
        return Err(DetourError::OtherCode(target));
    }
    // SAFETY: mapped code, by contract.
    if unsafe { std::slice::from_raw_parts(target as *const u8, 5) } != old {
        return Err(DetourError::OtherCode(target));
    }
    let to = reach(target, hook)?;
    let mut new = [0xE8u8; 5];
    new[1..].copy_from_slice(&to.to_le_bytes());
    // SAFETY: forwarded from caller.
    unsafe { patch(target, old, &new) }
}

/// Allocates `len` zeroed writable bytes within 32-bit displacement reach of `target`.
pub fn near_data(target: usize, len: usize) -> Result<usize, DetourError> {
    crate::tls::near_block(target, 0, len)
        .map(|p| p as usize)
        .map_err(|_| DetourError::NoRoom(target))
}

/// Writes `new` over verified bytes `old` at `target` and flushes icache.
///
/// # Safety
/// `target` is mapped code matching `old`; no thread is executing those bytes.
pub unsafe fn patch(target: usize, old: &[u8], new: &[u8]) -> Result<(), DetourError> {
    let len = old.len();
    if len == 0 || new.len() != len {
        return Err(DetourError::Length(new.len()));
    }
    // SAFETY: mapped code, by contract.
    unsafe {
        if std::slice::from_raw_parts(target as *const u8, len) != old {
            return Err(DetourError::OtherCode(target));
        }
        let mut before = 0u32;
        if VirtualProtect(target as *const _, len, PAGE_EXECUTE_READWRITE, &mut before) == 0 {
            return Err(DetourError::Protect(target));
        }
        std::ptr::copy_nonoverlapping(new.as_ptr(), target as *mut u8, len);
        VirtualProtect(target as *const _, len, before, &mut before);
        FlushInstructionCache(GetCurrentProcess(), target as *const _, len);
    }
    Ok(())
}

/// Restores previously saved `original` bytes at `target` (used for rolling back
/// partial patch sequences on error).
///
/// # Safety
/// `target` is mapped code of at least `original.len()` bytes and no thread
/// executes those bytes during restoration.
pub unsafe fn restore_bytes(target: usize, original: &[u8]) -> Result<(), DetourError> {
    if original.is_empty() {
        return Ok(());
    }
    // SAFETY: mapped code, protection restored after copy.
    unsafe {
        let mut before = 0u32;
        if VirtualProtect(
            target as *const _,
            original.len(),
            PAGE_EXECUTE_READWRITE,
            &mut before,
        ) == 0
        {
            return Err(DetourError::Protect(target));
        }
        std::ptr::copy_nonoverlapping(original.as_ptr(), target as *mut u8, original.len());
        VirtualProtect(target as *const _, original.len(), before, &mut before);
        FlushInstructionCache(GetCurrentProcess(), target as *const _, original.len());
    }
    Ok(())
}

/// Places position-independent `stub` (ending in `ret` or tail-jumping to a
/// routine that returns) in a near page and overwrites `old` at `target` with
/// `call stub` padded with `0x90` NOPs.
///
/// # Safety
/// `target` holds whole instructions matching `old` that no branch targets
/// mid-sequence; `stub` preserves every register the title expects; no thread
/// executes those bytes yet.
pub unsafe fn call_stub(target: usize, old: &[u8], stub: &[u8]) -> Result<(), DetourError> {
    if old.len() < 5 {
        return Err(DetourError::Length(old.len()));
    }
    if stub.len() > SLOT {
        return Err(DetourError::Length(stub.len()));
    }
    // Verify the target bytes before claiming a near-page slot.
    // SAFETY: mapped code, by contract.
    if unsafe { std::slice::from_raw_parts(target as *const u8, old.len()) } != old {
        return Err(DetourError::OtherCode(target));
    }
    let (page, used) = alloc_slot(target)?;
    let at = page + used;
    // SAFETY: our near page, made writable for the write and restored to RX.
    unsafe {
        let mut was = 0u32;
        if VirtualProtect(page as *const _, PAGE, PAGE_EXECUTE_READWRITE, &mut was) == 0 {
            return Err(DetourError::Protect(page));
        }
        std::ptr::copy_nonoverlapping(stub.as_ptr(), at as *mut u8, stub.len());
        VirtualProtect(page as *const _, PAGE, PAGE_EXECUTE_READ, &mut was);
        FlushInstructionCache(GetCurrentProcess(), at as *const _, stub.len());
    }
    let to = i32::try_from(at as i64 - (target + 5) as i64).map_err(|_| DetourError::Reach(at))?;
    let mut new = vec![0x90u8; old.len()];
    new[0] = 0xE8;
    new[1..5].copy_from_slice(&to.to_le_bytes());
    // SAFETY: forwarded from caller.
    unsafe { patch(target, old, &new) }
}
