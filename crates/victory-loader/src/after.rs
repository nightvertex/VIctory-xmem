//! Post-call hooks on direct `call rel32` sites in title code: runs a Rust
//! callback right after the original callee returns, preserving standard Win64
//! x64 / vectorcall 128-bit registers (`rcx`, `rdx`, `r8`, `r9`, `r10`,
//! `xmm0`–`xmm5` on entry; `rax`, `xmm0`–`xmm3` on return).
//!
//! Upper YMM/ZMM lanes are not preserved across the Rust callback, the entry
//! stub clobbers `rax` and `r11` (so callees taking `rax` as an input cannot be
//! hooked), and no SEH/C++ exception may unwind across a hooked call at any
//! depth (the thunk replaces the return address on the stack).

use std::cell::RefCell;
use std::sync::Mutex;

use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READ, PAGE_READWRITE, VirtualAlloc, VirtualProtect,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

use crate::detour::{DetourError, call_site};

#[derive(Clone, Copy)]
struct Site {
    callee: usize,
    after: fn(usize, usize),
    cookie: usize,
}

static SITES: Mutex<Vec<Site>> = Mutex::new(Vec::new());

thread_local! {
    /// Active hooked calls on this thread: (site index, original return address, call's rcx).
    static UNDER_WAY: RefCell<Vec<(usize, usize, usize)>> = const { RefCell::new(Vec::new()) };
}

extern "C" fn enter(site: usize, back: usize, first: usize) -> usize {
    UNDER_WAY.with_borrow_mut(|calls| calls.push((site, back, first)));
    SITES.lock().unwrap_or_else(|e| e.into_inner())[site].callee
}

extern "C" fn leave() -> usize {
    let (site, back, first) = UNDER_WAY
        .with_borrow_mut(|calls| calls.pop())
        .expect("a call that was entered");
    let site = SITES.lock().unwrap_or_else(|e| e.into_inner())[site];
    (site.after)(first, site.cookie);
    back
}

unsafe extern "C" {
    fn victory_after_thunk();
}

std::arch::global_asm!(
    "
    .globl victory_after_thunk
    .def victory_after_thunk; .scl 2; .type 32; .endef
victory_after_thunk:
    push rcx
    push rdx
    push r8
    push r9
    sub rsp, 0x88
    movups [rsp + 0x20], xmm0
    movups [rsp + 0x30], xmm1
    movups [rsp + 0x40], xmm2
    movups [rsp + 0x50], xmm3
    movups [rsp + 0x60], xmm4
    movups [rsp + 0x70], xmm5
    mov [rsp + 0x80], r10
    mov r8, rcx
    mov rdx, [rsp + 0xa8]
    mov rcx, r11
    call {enter}
    movups xmm0, [rsp + 0x20]
    movups xmm1, [rsp + 0x30]
    movups xmm2, [rsp + 0x40]
    movups xmm3, [rsp + 0x50]
    movups xmm4, [rsp + 0x60]
    movups xmm5, [rsp + 0x70]
    mov r10, [rsp + 0x80]
    add rsp, 0x88
    pop r9
    pop r8
    pop rdx
    pop rcx
    lea r11, [rip + 2f]
    mov [rsp], r11
    jmp rax
2:
    sub rsp, 0x70
    mov [rsp + 0x20], rax
    movups [rsp + 0x30], xmm0
    movups [rsp + 0x40], xmm1
    movups [rsp + 0x50], xmm2
    movups [rsp + 0x60], xmm3
    call {leave}
    mov r11, rax
    mov rax, [rsp + 0x20]
    movups xmm0, [rsp + 0x30]
    movups xmm1, [rsp + 0x40]
    movups xmm2, [rsp + 0x50]
    movups xmm3, [rsp + 0x60]
    add rsp, 0x70
    jmp r11
    ",
    enter = sym enter,
    leave = sym leave,
);

/// Makes the direct `call rel32` at `target` (matching `old`) run
/// `after(rcx, cookie)` right after the original callee returns.
///
/// # Safety
/// - `target` is a direct `call rel32` in mapped title code matching `old`, and
///   no title code runs yet.
/// - The callee follows standard Win64 x64 / vectorcall 128-bit XMM conventions
///   (does not take `rax` as an input and does not rely on upper YMM/ZMM lanes
///   surviving `after`).
/// - The callee returns normally to its caller and no SEH/C++ exception unwinds
///   across the hooked call at any depth.
pub unsafe fn call_after(
    target: usize,
    old: &[u8; 5],
    after: fn(usize, usize),
    cookie: usize,
) -> Result<(), DetourError> {
    const STUB: usize = 24;
    if old[0] != 0xE8 {
        return Err(DetourError::OtherCode(target));
    }
    // SAFETY: mapped code, by contract.
    if unsafe { std::slice::from_raw_parts(target as *const u8, 5) } != old {
        return Err(DetourError::OtherCode(target));
    }
    let callee = (target + 5)
        .wrapping_add_signed(i32::from_le_bytes([old[1], old[2], old[3], old[4]]) as isize);
    let site = {
        let mut sites = SITES.lock().unwrap_or_else(|e| e.into_inner());
        sites.push(Site {
            callee,
            after,
            cookie,
        });
        sites.len() - 1
    };
    // `mov r11, site; mov rax, thunk; jmp rax`
    let mut code = [0xCCu8; STUB];
    code[..2].copy_from_slice(&[0x49, 0xBB]);
    code[2..10].copy_from_slice(&(site as u64).to_le_bytes());
    code[10..12].copy_from_slice(&[0x48, 0xB8]);
    code[12..20].copy_from_slice(&(victory_after_thunk as *const () as u64).to_le_bytes());
    code[20..22].copy_from_slice(&[0xFF, 0xE0]);
    // SAFETY: fresh allocation written, sealed RX, and icache-flushed; call_site contract forwarded.
    unsafe {
        let stub = VirtualAlloc(
            std::ptr::null(),
            STUB,
            MEM_COMMIT | MEM_RESERVE,
            PAGE_READWRITE,
        ) as usize;
        if stub == 0 {
            return Err(DetourError::NoRoom(target));
        }
        std::ptr::copy_nonoverlapping(code.as_ptr(), stub as *mut u8, STUB);
        let mut was = 0u32;
        if VirtualProtect(stub as *const _, STUB, PAGE_EXECUTE_READ, &mut was) == 0 {
            return Err(DetourError::Protect(stub));
        }
        FlushInstructionCache(GetCurrentProcess(), stub as *const _, STUB);
        call_site(target, old, stub)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alloc_code(bytes: &[u8]) -> usize {
        // SAFETY: allocates a private RW page, writes test code, and seals it RX.
        unsafe {
            let page = VirtualAlloc(
                std::ptr::null(),
                0x1000,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_READWRITE,
            ) as usize;
            assert_ne!(page, 0);
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), page as *mut u8, bytes.len());
            let mut old = 0u32;
            assert_ne!(
                VirtualProtect(page as *const _, 0x1000, PAGE_EXECUTE_READ, &mut old),
                0
            );
            FlushInstructionCache(GetCurrentProcess(), page as *const _, bytes.len());
            page
        }
    }

    #[test]
    fn call_after_rejects_non_call_instruction() {
        let mut code = [0x90u8; 16];
        let old = [0x90u8; 5];
        // SAFETY: `old` is not a call, so `call_after` refuses before reading/writing `code`.
        let refused = unsafe { call_after(code.as_mut_ptr() as usize, &old, |_, _| {}, 1) };
        assert!(matches!(refused, Err(DetourError::OtherCode(_))));
    }

    #[test]
    fn call_after_preserves_xmm_args_and_return_across_callback() {
        let mut code = [0xCCu8; 0x60];
        let call_off = 4usize;
        let callee_off = 0x40usize;
        let rel = (callee_off as i32) - ((call_off + 5) as i32);
        code[0..4].copy_from_slice(&[0x48, 0x83, 0xEC, 0x28]);
        code[4] = 0xE8;
        code[5..9].copy_from_slice(&rel.to_le_bytes());
        code[9..14].copy_from_slice(&[0x48, 0x83, 0xC4, 0x28, 0xC3]);
        code[callee_off..callee_off + 13].copy_from_slice(&[
            0xF2, 0x0F, 0x58, 0xC1, // addsd xmm0, xmm1
            0xF2, 0x0F, 0x58, 0xC2, // addsd xmm0, xmm2
            0xF2, 0x0F, 0x58, 0xC3, // addsd xmm0, xmm3
            0xC3, // ret
        ]);

        let page = alloc_code(&code);
        fn clobber_xmm(first: usize, cookie: usize) {
            let x = std::hint::black_box((first as f64) * std::f64::consts::PI + (cookie as f64));
            std::hint::black_box(x.sqrt() + x * 2.0);
        }

        let old: [u8; 5] = code[call_off..call_off + 5].try_into().unwrap();
        // SAFETY: `page + call_off` is an idle direct call in our test code page.
        unsafe { call_after(page + call_off, &old, clobber_xmm, 0x55) }.unwrap();

        let call: unsafe extern "win64" fn(f64, f64, f64, f64) -> f64 =
            // SAFETY: `page` starts with a Win64 leaf caller returning f64 in xmm0.
            unsafe { std::mem::transmute(page) };
        let sum = unsafe { call(1.5, 2.25, 3.75, 4.5) };
        assert!((sum - 12.0).abs() < 1e-12, "xmm return clobbered: {sum}");
    }

    #[test]
    fn call_after_handles_recursive_reentry_in_lifo_order() {
        static REC_LOG: Mutex<Vec<usize>> = Mutex::new(Vec::new());
        fn log_depth(first: usize, _cookie: usize) {
            REC_LOG.lock().unwrap().push(first);
        }

        let mut code = [0xCCu8; 0x30];
        let call_off = 0x14usize;
        let rel = 0i32 - ((call_off + 5) as i32);
        code[0x00..0x14].copy_from_slice(&[
            0x48, 0x85, 0xC9, 0x75, 0x04, 0x31, 0xC0, 0xC3, 0x90, 0x53, 0x48, 0x83, 0xEC, 0x20,
            0x48, 0x89, 0xCB, 0x48, 0xFF, 0xC9,
        ]);
        code[call_off] = 0xE8;
        code[call_off + 1..call_off + 5].copy_from_slice(&rel.to_le_bytes());
        code[0x19..0x22].copy_from_slice(&[0x48, 0x01, 0xD8, 0x48, 0x83, 0xC4, 0x20, 0x5B, 0xC3]);

        let page = alloc_code(&code);
        let old: [u8; 5] = code[call_off..call_off + 5].try_into().unwrap();
        // SAFETY: `page + call_off` is an idle recursive call in our test code page.
        unsafe { call_after(page + call_off, &old, log_depth, 0) }.unwrap();

        REC_LOG.lock().unwrap().clear();
        let rec: unsafe extern "win64" fn(usize) -> usize =
            // SAFETY: `page` starts with a Win64 recursive function summing 0..=n.
            unsafe { std::mem::transmute(page) };
        let sum = unsafe { rec(6) };
        assert_eq!(sum, 21);
        assert_eq!(*REC_LOG.lock().unwrap(), vec![0, 1, 2, 3, 4, 5]);
    }
}
