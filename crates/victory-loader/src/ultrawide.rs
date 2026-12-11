//! Native ultrawide and custom aspect-ratio patching (`21:9`, `32:9`, `16:10`)
//! for retail build 1.0.2.1 (`VICTORY_ULTRAWIDE=1`).

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::sync::atomic::AtomicUsize;

use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualProtect,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

/// Returns `true` when `VICTORY_ULTRAWIDE` explicitly opts in (`1|true|on|yes`).
/// Default is off so standard 16:9 modes remain untouched.
pub fn enabled() -> bool {
    parse_enabled(std::env::var("VICTORY_ULTRAWIDE").ok().as_deref())
}

pub fn parse_enabled(spec: Option<&str>) -> bool {
    spec.map(|v| v.trim().to_ascii_lowercase())
        .is_some_and(|v| matches!(v.as_str(), "1" | "true" | "on" | "yes"))
}

/// Optional HUD scale factor (`VICTORY_HUD_SCALE`, clamped to `0.8..=1.5`, default `1.0`).
pub fn asked_hud_scale() -> f64 {
    std::env::var("VICTORY_HUD_SCALE")
        .ok()
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .map_or(1.0, |v| v.clamp(0.8, 1.5))
}

/// Parses a custom `<w>x<h>` output size for ultrawide / non-16:9 displays
/// (even dimensions within `640x360..=15360x8640`).
pub fn parse_custom_output(spec: &str) -> Option<(u32, u32)> {
    let (w, h) = spec.trim().split_once(['x', 'X'])?;
    let (w, h): (u32, u32) = (w.trim().parse().ok()?, h.trim().parse().ok()?);
    ((640..=15360).contains(&w) && (360..=8640).contains(&h) && w % 2 == 0 && h % 2 == 0)
        .then_some((w, h))
}

/// Whether `(w, h)` differs from 16:9.
pub fn is_ultrawide_size(w: u32, h: u32) -> bool {
    w > 0 && h > 0 && u64::from(w) * 9 != u64::from(h) * 16
}

mod rva {
    pub const PRESET_TABLE: usize = 0x615C0C0; // 5 entries of (w, h, fps, 1)
    pub const OUTPUT_BLOCK: usize = 0x224352B;
    pub const SCREEN_HEIGHT: usize = 0xA9438D0;
    pub const SET_SCREEN_SIZE: usize = 0x2478130;
    pub const HEIGHT_CHANGED: usize = 0x0D8C3A0;
    pub const POOL_ASSERT_JBE: usize = 0x247AF2B;
    pub const BACK_BUFFER_POOLS: usize = 0x247AD45;
    pub const RT_HEAP_TABLE: usize = 0x6186250;
    pub const RT_ALLOC_BRANCH1: usize = 0x193E1E3;
    pub const RT_ALLOC_BRANCH2: usize = 0x193E202;
    pub const PAGE_POOL_INIT: usize = 0x1D488AC;
    pub const PAGE_POOL_RESERVE: usize = 0x5EB2780;
    pub const PAGE_ARRAY_OLD: usize = 0x75EAEE0;
    pub const PAGE_ARRAY_USERS: [usize; 4] = [0x2473FA4, 0x247407C, 0x24740EF, 0x5EB2790];

    pub const UI_PROJ_HOOK: usize = 0x4FA3227;
    pub const UI_PROJ_BACK_CMP: usize = 0x4FA322C;
    pub const UI_PROJ_BACK_COPY: usize = 0x4FA3249;
    pub const UI_PROJ_CAVE: usize = 0x5F40966;
    pub const SERIES_S_UI_FLAG: usize = 0xA9438F4;
    pub const SETTINGS_APPLY: usize = 0x1D70C40;
    pub const UI_FALLBACK_SIZE: usize = 0x615A3EC;
    pub const UI_SIZE_SELECT: usize = 0x1DE411F;
    pub const SCREEN_RECT_DISP: usize = 0x58048D8;
    pub const UI_SCALE_W_DISP: usize = 0x1F77FC8;
    pub const UI_SCALE_H_DISP: usize = 0x1F77FD7;
    pub const UI_NARROW_CLAMP: usize = 0x32BE289;
    pub const UI_PLANE_H_MOV: usize = 0x5EB2614;
    pub const UI_PLANE_W_MOV: usize = 0x5EB261B;
    pub const SCREEN_W_GLOBAL: usize = 0xA9438CC;
    pub const SCREEN_H_GLOBAL: usize = 0xA9438D0;
    pub const UI_W_GLOBAL: usize = 0xA9438EC;
    pub const UI_H_GLOBAL: usize = 0xA9438F0;

    pub const ASPECT_TABLE: usize = 0x654FC80;
    pub const BASE_ASPECT_GETTER: usize = 0x073C0D0;
    pub const ASPECT_STUB: usize = 0x5F409EE;
    pub const CAMERA_ASPECT_CALLS: [usize; 5] = [0x417AB11, 0x4193A69, 0x418AAC9, 0x41798AA, 0x4163225];
    pub const FOV_ASPECT_DISP: usize = 0x4163244;
    pub const FOV_DEFAULT_ASPECT: usize = 0x615A1C0;

    pub const RENDERER_CMOV: usize = 0x07E9426;

    pub const FIT_HOOK: usize = 0x12A5002;
    pub const FIT_CAVE: usize = 0x5F40A00;
    pub const DESIGN_GETTER: usize = 0x07BCD50;

    pub const VIEW_UPDATE: usize = 0x13CC090;
    pub const SCALE_MODE_READ: usize = 0x13CC16F;
    pub const SHOWALL_CAVE: usize = FIT_CAVE + 0x6E;

    pub const SETVP: usize = 0x13CBCA0;
    pub const SETVP_CALLER: usize = 0x13CBB37;
    pub const GENERIC_INIT_RET: usize = 0x40421B0;
    pub const MENU_CAVE: usize = 0x5F40B00;
    pub const DEVICE_SLOT: usize = 0x5F40FF0;
    pub const SIDEBAR_ID: (u32, u32) = (0x10, 0x7B);

    pub const UI_SIZE: usize = 0x92D7924;
    pub const HUD_UPDATE: usize = 0x590C90;
    pub const HUD_HASHES: [u32; 2] = [0x944FA9D9, 0x3D88F3F5];
    pub const HUD_DEPTH: [(usize, &str); 2] = [
        (0x31A7DC, "0f858e08b504"),  // getter: native size -> scene depth
        (0x1EDBA18, "0f85d7130000"), // allocation: native size -> no HUD depth
    ];

    pub const MAP_CAM: (usize, &str) = (0xACA563, "c4e36921c310");
    pub const MAP_OVERLAYS: (usize, &str) = (0x2A60E7D, "c4e34121f610");
    pub const MAP_WINDOW: (usize, &str) = (0x1833EA0, "5657534883ec50");
    pub const CURSOR_X: (usize, &str) = (0x2324701, "c5fa100b488db740010000");
    pub const CURSOR_Y: (usize, &str) = (0x2324714, "c5fa104b04");
    pub const CURSOR_DRAW: (usize, &str) = (0x232474A, "c5fb1006488d542440c5f82902");
    pub const CURSOR_READS: [(usize, &str, u8, bool); 5] = [
        (0x2324F1D, "c5fb108740010000", 0, true),
        (0x2322FEC, "c5fb108640010000", 0, true),
        (0x23240FA, "c5fb108740010000", 0, true),
        (0x232415D, "c5fb10b140010000", 6, true),
        (0x2324356, "c5fb108740010000", 0, false),
    ];
    pub const MAP_CAM_SIZE: [(usize, &str, &str); 5] = [
        (0x2A7D60B, "c5fb10b1449a0100", "c5fb10b100ac0100"),
        (0x2A7D664, "c5fb1081449a0100", "c5fb108100ac0100"),
        (0x2A7D822, "c5f25e89449a0100", "c5f25e8900ac0100"),
        (0x2A7D82E, "c5ea5e91489a0100", "c5ea5e9104ac0100"),
        (0x22C76D2, "488b80449a0100", "488b8000ac0100"),
    ];

    pub const HUD_SITES: [(usize, &str); 66] = [
        (0x323910E, "4c8d350fe80906"), (0x323911C, "4c8d2505e80906"),
        (0x5B6D756, "488d15cba17603"), (0x5B6D7BF, "488d0d5ea17603"),
        (0x1204CA, "c5fa2a0552741b09"), (0x1204E1, "c5f22a0d3f741b09"),
        (0x20B464, "c5f96e05bcc40c09"), (0x20B46C, "c4e3792205aec40c0901"),
        (0x73C7C0, "c5fa2a055cb1b908"), (0x73C7C8, "c5f22a0d58b1b908"),
        (0x961776, "8b05ac619708"), (0x96177C, "448b0da1619708"),
        (0xCAB820, "8b05fec06208"), (0xCAB828, "8b05fac06208"),
        (0x156B7A7, "c5fa2a0575c1d607"), (0x156B7D7, "c5f22a0d49c1d607"),
        (0x17C0BFA, "3b05246db107"), (0x17C0C08, "3b051a6db107"),
        (0x1833FE3, "c5f22a0d3d39aa07"), (0x1833FED, "c5fa2a052f39aa07"),
        (0x1A4B883, "c5f96e0599c08807"), (0x1A4B88F, "c4e37922058fc0880701"),
        (0x1EDB02D, "8b0df5c83f07"), (0x1EDB046, "8b05d8c83f07"),
        (0x1EDC2B4, "448b0d6db63f07"), (0x1EDC2BB, "448b0562b63f07"),
        (0x1FB4E38, "8b35e62a3207"), (0x1FB4E3E, "8b2de42a3207"),
        (0x23402DD, "c5f96e053f76f906"), (0x23402F3, "c4e37922352b76f90601"),
        (0x25D3945, "8b05dd3fd006"), (0x25D394B, "448b0dd23fd006"),
        (0x25EFAD0, "8b054e7ece06"), (0x25EFAE0, "8b05427ece06"),
        (0x2627EEF, "8b052ffaca06"), (0x2627EF5, "8b0d2dfaca06"),
        (0x27F6BC7, "8b35570dae06"), (0x27F6BCD, "8b3d550dae06"),
        (0x28C0794, "c5f22a058871a106"), (0x28C07B1, "c5f22a0d6f71a106"),
        (0x28EDCBB, "c5f96e05619c9e06"), (0x28EDD00, "c4e37922051e9c9e0601"),
        (0x28FDE4A, "8b1dd89a9d06"), (0x28FDE50, "8b2dce9a9d06"),
        (0x32BCF46, "c5fa2a05d6a90106"), (0x32BCF56, "c5f22a0dcaa90106"),
        (0x32BE26D, "c5f22a05af960106"), (0x32BE275, "c5f22a0dab960106"),
        (0x3A00051, "c5f96e05cb788d05"), (0x3A00086, "c4e379220598788d0501"),
        (0x3C2DD60, "c5fa2a05bc9b6a05"), (0x3C2DD68, "c5f22a0db89b6a05"),
        (0x4F21F00, "8b05225a3b04"), (0x4F21F10, "8b050e5a3b04"),
        (0x5B67ADC, "448b0d45fe7603"), (0x5B67AE3, "448b053afe7603"),
        (0x5B67BBA, "448b0d67fd7603"), (0x5B67BC1, "448b055cfd7603"),
        (0x5B6D9CA, "c5fa2a35529f7603"), (0x5B6D9D2, "c5fa2a3d4e9f7603"),
        (0x5BC2A2C, "8b1df24e7103"), (0x5BC2A32, "8b2df04e7103"),
        (0x5BFA640, "8b05ded26d03"), (0x5BFA648, "448b05d9d26d03"),
        (0x5EFBD20, "8b05febb3d03"), (0x5EFBD28, "8b05fabb3d03"),
    ];
}

const HUD_MEM: usize = 0x2000;
const PAGES_MEM: usize = 0x10_0000;

static MENU_STATE: [AtomicUsize; 4] = [const { AtomicUsize::new(0) }; 4];
static LIVE_UI_HEIGHT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Live scaled UI height in layout pixels (e.g. `2160` at `hud_scale=1.0`, `1600` at `hud_scale=1.35`).
pub fn live_ui_height() -> Option<f32> {
    let h = LIVE_UI_HEIGHT.load(std::sync::atomic::Ordering::Acquire);
    (h >= 360).then_some(h as f32)
}

type Patch = (usize, Vec<u8>, Vec<u8>);

fn f32b(v: f64) -> [u8; 4] {
    (v as f32).to_le_bytes()
}

fn rel(target: usize, next: usize) -> [u8; 4] {
    (target as i64 - next as i64).to_le_bytes()[..4]
        .try_into()
        .unwrap()
}

fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn ui_scale(w: u32, h: u32) -> f64 {
    (2160.0 / h as f64).max(3840.0 / w as f64).max(1.0)
}

fn compute_hud_k(w: u32, h: u32, user_hud_scale: f64) -> Option<f64> {
    let k = (ui_scale(w, h) / user_hud_scale.clamp(0.8, 1.5)).min(16384.0 / w.max(h) as f64);
    ((k - 1.0).abs() > 1e-3).then_some(k)
}

struct Asm {
    at: usize,
    c: Vec<u8>,
    labels: Vec<(&'static str, usize)>,
    fix: Vec<(usize, &'static str)>,
}

impl Asm {
    fn new(at: usize) -> Self {
        Self { at, c: Vec::new(), labels: Vec::new(), fix: Vec::new() }
    }
    fn b(&mut self, h: &str) -> &mut Self {
        self.c.extend(hex(h));
        self
    }
    fn d(&mut self, v: u32) -> &mut Self {
        self.c.extend(v.to_le_bytes());
        self
    }
    fn to(&mut self, target: usize) -> &mut Self {
        let next = self.at + self.c.len() + 4;
        self.c.extend(rel(target, next));
        self
    }
    fn rel_then_imm8(&mut self, target: usize) -> &mut Self {
        let next = self.at + self.c.len() + 5;
        self.c.extend(rel(target, next));
        self
    }
    fn cmp0(&mut self, target: usize) -> &mut Self {
        self.cmp_b(target, 0)
    }
    fn cmp_b(&mut self, target: usize, imm: u8) -> &mut Self {
        self.b("803d");
        let next = self.at + self.c.len() + 5;
        self.c.extend(rel(target, next));
        self.c.push(imm);
        self
    }
    fn j(&mut self, op: &str, label: &'static str) -> &mut Self {
        self.b(op);
        self.fix.push((self.c.len(), label));
        self.c.extend([0; 4]);
        self
    }
    fn l(&mut self, label: &'static str) -> &mut Self {
        self.labels.push((label, self.c.len()));
        self
    }
    fn rva(&self, label: &str) -> usize {
        self.at + self.labels.iter().find(|x| x.0 == label).unwrap().1
    }
    fn resolve(&mut self) {
        for (p, label) in std::mem::take(&mut self.fix) {
            let t = self.labels.iter().find(|x| x.0 == label).unwrap().1;
            self.c[p..p + 4].copy_from_slice(&rel(t, p + 4));
        }
    }
    fn hud_hash(&mut self, rcx: bool, yes: &'static str, no: &'static str) -> &mut Self {
        self.b(if rcx { "4c8b91b0000000" } else { "4c8b96b0000000" })
            .b("4981fa00000100").j("0f82", no)
            .b("49bbffffffffff7f0000").b("4d39da").j("0f87", no)
            .b("41f6c207").j("0f85", no)
            .b("458b12");
        for h in rva::HUD_HASHES {
            self.b("4181fa").d(h).j("0f84", yes);
        }
        self.j("e9", no)
    }
}

fn read_img(base: usize, rva: usize, n: usize) -> Option<Vec<u8>> {
    let addr = base.checked_add(rva)?;
    if addr < 0x10000 || n == 0 {
        return None;
    }
    let mut out = vec![0u8; n];
    // SAFETY: `base` is the mapped title PE image (or an RWX cave allocated near `base`).
    unsafe {
        std::ptr::copy_nonoverlapping(addr as *const u8, out.as_mut_ptr(), n);
    }
    Some(out)
}

fn write_img(base: usize, rva: usize, bytes: &[u8]) -> bool {
    let Some(addr) = base.checked_add(rva) else {
        return false;
    };
    if bytes.is_empty() {
        return true;
    }
    let mut old = 0u32;
    // SAFETY: `addr..addr+bytes.len()` lies inside the mapped title image or
    // an RWX cave allocated by `alloc_near_image`; original protection is
    // restored immediately after copying and icache is flushed.
    unsafe {
        if VirtualProtect(
            addr as *const c_void,
            bytes.len(),
            PAGE_EXECUTE_READWRITE,
            &mut old,
        ) == 0
        {
            return false;
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), addr as *mut u8, bytes.len());
        let _ = VirtualProtect(addr as *const c_void, bytes.len(), old, &mut old);
        let _ = FlushInstructionCache(GetCurrentProcess(), addr as *const c_void, bytes.len());
    }
    true
}

fn alloc_near_image(base: usize, bytes: usize) -> Option<usize> {
    let pe = u32::from_le_bytes(read_img(base, 0x3c, 4)?.try_into().ok()?) as usize;
    let size = u32::from_le_bytes(read_img(base, pe + 0x50, 4)?.try_into().ok()?) as usize;
    let page = 0x1000usize;
    let gran = 0x10000usize;
    let commit_len = (bytes + page - 1) & !(page - 1);
    let start = (base.checked_add(size)? + gran - 1) & !(gran - 1);
    (0..0x4000).map(|i| start + i * gran).find_map(|a| {
        if (a as isize - base as isize).abs() >= 0x7000_0000 {
            return None;
        }
        // SAFETY: reserving and committing private RWX memory at a candidate
        // address within 32-bit RIP-relative reach of `base` (`HUD_MEM` stores
        // both mutable thread slots and executable stubs).
        let p = unsafe {
            VirtualAlloc(
                a as *const c_void,
                commit_len,
                MEM_RESERVE | MEM_COMMIT,
                PAGE_EXECUTE_READWRITE,
            )
        } as usize;
        (p != 0 && (p as isize - base as isize).abs() < 0x7000_0000).then_some(p)
    })
}

fn output_code(rx: u32, ry: u32) -> Vec<u8> {
    let at = rva::OUTPUT_BLOCK;
    const LEN: usize = 61;
    let mut c = vec![0xb8];
    c.extend(rx.to_le_bytes());
    c.extend(hex("898604020000bf"));
    c.extend(ry.to_le_bytes());
    c.extend(hex("89be080200008b2d"));
    c.extend(rel(rva::SCREEN_HEIGHT, at + c.len() + 4));
    c.extend(hex("89c189fae8"));
    c.extend(rel(rva::SET_SCREEN_SIZE, at + c.len() + 4));
    c.extend([0x39, 0xfd, 0x74, (LEN - (c.len() + 4)) as u8, 0xb1, 0x01, 0xe8]);
    c.extend(rel(rva::HEIGHT_CHANGED, at + c.len() + 4));
    c.extend([0xeb, (LEN - (c.len() + 2)) as u8]);
    c.resize(LEN, 0xcc);
    c
}

fn ui_proj_cave(w: f64, h: f64) -> Vec<u8> {
    let (a, a2, b, b2) = (
        f32b(2.0 / 3840.0),
        f32b(2.0 / w),
        f32b(-2.0 / 2160.0),
        f32b(-2.0 / h),
    );
    let mut c = Vec::new();
    c.extend(hex("803d"));
    c.extend(rel(rva::SERIES_S_UI_FLAG, rva::UI_PROJ_CAVE + c.len() + 5));
    c.push(0x00);
    let j_skip = c.len();
    c.extend(hex("7500"));
    c.extend(hex("488d9424c000000031c9"));
    let lp = c.len();
    c.extend(hex("8b048a3d"));
    c.extend(a);
    c.extend(hex("7509c7048a"));
    c.extend(a2);
    c.extend(hex("eb183d"));
    c.extend(b);
    c.extend(hex("7511817c8aec"));
    c.extend(a2);
    c.extend(hex("7507c7048a"));
    c.extend(b2);
    c.extend(hex("ffc183f978"));
    c.extend([0x72, (lp as i64 - (c.len() as i64 + 2)) as u8]);
    let done = c.len();
    c[j_skip + 1] = (done - (j_skip + 2)) as u8;
    c.extend(hex("4584ff0f85"));
    c.extend(rel(rva::UI_PROJ_BACK_COPY, rva::UI_PROJ_CAVE + c.len() + 4));
    c.push(0xe9);
    c.extend(rel(rva::UI_PROJ_BACK_CMP, rva::UI_PROJ_CAVE + c.len() + 4));
    c
}

fn menu_cave(w: u32, h: u32, s: f64, state: usize) -> Vec<u8> {
    let (cw, ch) = ((w as f64 * s).round() as u32, (h as f64 * s).round() as u32);
    let mut c = Vec::new();
    let mut fix: Vec<(usize, &str)> = Vec::new();
    let mut jcc = |c: &mut Vec<u8>, op: &str, to: &'static str| {
        c.extend(hex(op));
        c.extend([0; 4]);
        fix.push((c.len() - 4, to));
    };
    c.extend(hex("4c8d15"));
    c.extend(rel(rva::SETVP_CALLER, rva::MENU_CAVE + 7));
    c.extend(hex("4c391424"));
    jcc(&mut c, "0f85", "done");
    c.extend(hex("49ba"));
    c.extend((state as u64).to_le_bytes());
    c.extend(hex("4c8d1d"));
    c.extend(rel(rva::GENERIC_INIT_RET, rva::MENU_CAVE + c.len() + 4));
    c.extend(hex("4c399c24b0000000"));
    jcc(&mut c, "0f85", "check");
    c.extend(hex("4d8b1a"));
    c.extend(hex("4d85db"));
    jcc(&mut c, "0f84", "root");
    c.extend(hex("41817b70"));
    c.extend(rva::SIDEBAR_ID.0.to_le_bytes());
    jcc(&mut c, "0f85", "root");
    c.extend(hex("41817b74"));
    c.extend(rva::SIDEBAR_ID.1.to_le_bytes());
    jcc(&mut c, "0f85", "root");
    c.extend(hex("4d8b9bc0000000"));
    c.extend(hex("4d3b5a08"));
    jcc(&mut c, "0f85", "root");
    c.extend(hex("49897210"));
    c.extend(hex("49894a18"));
    jcc(&mut c, "e9", "size");
    let l_root = c.len();
    c.extend(hex("498932"));
    c.extend(hex("49894a08"));
    c.extend(hex("49c7421000000000"));
    jcc(&mut c, "e9", "done");
    let l_check = c.len();
    c.extend(hex("49397210"));
    jcc(&mut c, "0f85", "done");
    c.extend(hex("49394a18"));
    jcc(&mut c, "0f85", "done");
    let l_size = c.len();
    c.extend(hex("817a10"));
    c.extend(w.to_le_bytes());
    jcc(&mut c, "0f85", "done");
    c.extend(hex("817a14"));
    c.extend(h.to_le_bytes());
    jcc(&mut c, "0f85", "done");
    for (off, v) in [
        (0x08u8, 0u32),
        (0x0c, 0),
        (0x10, cw),
        (0x14, ch),
        (0x2c, (s as f32).to_bits()),
        (0x00, cw),
        (0x04, ch),
    ] {
        if off == 0 {
            c.extend(hex("c702"));
        } else {
            c.extend([0xc7, 0x42, off]);
        }
        c.extend(v.to_le_bytes());
    }
    let l_done = c.len();
    for (at, to) in fix {
        let t = match to {
            "done" => l_done,
            "check" => l_check,
            "root" => l_root,
            _ => l_size,
        };
        c[at..at + 4].copy_from_slice(&rel(t, at + 4));
    }
    c.extend(hex("56574883ec68e9"));
    c.extend(rel(rva::SETVP + 6, rva::MENU_CAVE + c.len() + 4));
    assert!(c.len() <= rva::DEVICE_SLOT - rva::MENU_CAVE);
    c
}

fn pause_map(a: &mut Asm, p: &mut Vec<Patch>, (w, h): (u32, u32), (sw, sh): (u32, u32)) {
    let pair = |x: u32, y: u32| (x as f32).to_bits() as u64 | ((y as f32).to_bits() as u64) << 32;
    let mut hook = |a: &mut Asm, (site, bytes): (usize, &str)| {
        let mut j = vec![0xe9];
        j.extend(rel(a.at + a.c.len(), site + 5));
        j.resize(bytes.len() / 2, 0x90);
        p.push((site, hex(bytes), j));
    };
    for (site, x, sx, set, done) in [
        (rva::MAP_CAM, 0, "cam_s", "cam_set", "cam_done"),
        (rva::MAP_OVERLAYS, 6, "ovl_s", "ovl_set", "ovl_done"),
    ] {
        hook(a, site);
        a.b(site.1)
            .b("9c5051")
            .b(if x == 0 { "c4e1f97ec0" } else { "c4e1f97ef0" })
            .b("48b9")
            .c
            .extend(pair(sw, sh).to_le_bytes());
        a.b("4839c8")
            .j("0f85", done)
            .cmp0(rva::SERIES_S_UI_FLAG)
            .j("0f85", sx)
            .b("48b8")
            .c
            .extend(pair(w, h).to_le_bytes());
        a.j("e9", set)
            .l(sx)
            .cmp_b(rva::SETTINGS_APPLY, 0x41)
            .j("0f84", done)
            .b("48b8")
            .c
            .extend(pair(3840, 2160).to_le_bytes());
        a.l(set)
            .b(if x == 0 { "c4e3f922c000" } else { "c4e3c922f000" })
            .l(done)
            .b("59589d")
            .b("e9")
            .to(site.0 + site.1.len() / 2);
    }
    hook(a, rva::CURSOR_X);
    a.b("c5fa100b")
        .j("c5f25c0d", "map_ox")
        .j("c5f2590d", "map_is")
        .b("488db740010000")
        .b("e9")
        .to(rva::CURSOR_X.0 + 11);
    hook(a, rva::CURSOR_Y);
    a.b("c5fa104b04")
        .j("c5f25c0d", "map_oy")
        .j("c5f2590d", "map_is")
        .b("e9")
        .to(rva::CURSOR_Y.0 + 5);
    hook(a, rva::CURSOR_DRAW);
    a.b("c5fb1006")
        .j("c5f85905", "map_s")
        .j("c5f85805", "map_o")
        .b("9c")
        .cmp0(rva::SERIES_S_UI_FLAG)
        .j("0f85", "draw_s")
        .j("c5f85905", "map_f")
        .j("e9", "draw_done")
        .l("draw_s")
        .cmp_b(rva::SETTINGS_APPLY, 0x41)
        .j("0f84", "draw_done")
        .j("c5f85905", "map_fs")
        .l("draw_done")
        .b("9d")
        .b("488d542440c5f82902")
        .b("e9")
        .to(rva::CURSOR_DRAW.0 + 13);
    const READ_S: [(&str, &str); 5] = [
        ("rd_s0", "rd_d0"),
        ("rd_s1", "rd_d1"),
        ("rd_s2", "rd_d2"),
        ("rd_s3", "rd_d3"),
        ("rd_s4", "rd_d4"),
    ];
    for (i, (site, bytes, x, cam)) in rva::CURSOR_READS.into_iter().enumerate() {
        hook(a, (site, bytes));
        a.b(bytes)
            .j(if x == 0 { "c5f85905" } else { "c5c85935" }, "map_s")
            .j(if x == 0 { "c5f85805" } else { "c5c85835" }, "map_o");
        if cam {
            let mul = if x == 0 { "c5f85905" } else { "c5c85935" };
            a.b("9c")
                .cmp0(rva::SERIES_S_UI_FLAG)
                .j("0f85", READ_S[i].0)
                .j(mul, "map_f")
                .j("e9", READ_S[i].1)
                .l(READ_S[i].0)
                .cmp_b(rva::SETTINGS_APPLY, 0x41)
                .j("0f84", READ_S[i].1)
                .j(mul, "map_fs")
                .l(READ_S[i].1)
                .b("9d");
        }
        a.b("e9").to(site + 8);
    }
    hook(a, rva::MAP_WINDOW);
    a.b("53")
        .b("4889cb")
        .b("4883ec20")
        .j("e8", "mw_orig")
        .b("4c8b93349a0100")
        .b("49bb")
        .c
        .extend(pair(sw, sh).to_le_bytes());
    a.b("4d39da")
        .j("0f85", "mw_done")
        .b("48ba")
        .c
        .extend(pair(w, h).to_le_bytes());
    a.cmp0(rva::SERIES_S_UI_FLAG)
        .j("0f84", "mw_set")
        .cmp_b(rva::SETTINGS_APPLY, 0x41)
        .j("0f84", "mw_done")
        .b("48ba")
        .c
        .extend(pair(3840, 2160).to_le_bytes());
    a.l("mw_set");
    for (off, next) in [("28990100", "mw_n1"), ("80990100", "mw_done")] {
        a.b("488b8b")
            .b(off)
            .b("4885c9")
            .j("0f84", next)
            .b("4c3999a0000000")
            .j("0f85", next)
            .b("488991a0000000")
            .b("488991a8000000")
            .b("8089cc00000040");
        if next == "mw_n1" {
            a.l("mw_n1");
        }
    }
    a.l("mw_done")
        .b("4883c4205bc3")
        .l("mw_orig")
        .b(rva::MAP_WINDOW.1)
        .b("e9")
        .to(rva::MAP_WINDOW.0 + rva::MAP_WINDOW.1.len() / 2);
    p.extend(rva::MAP_CAM_SIZE.iter().map(|&(at, old, new)| (at, hex(old), hex(new))));
    let (ox, oy) = (
        ((sw as f64 - sh as f64 * 16.0 / 9.0) / 2.0).max(0.0),
        ((sh as f64 - sw as f64 * 9.0 / 16.0) / 2.0).max(0.0),
    );
    a.c.resize((a.c.len() + 15) & !15, 0xcc);
    a.l("map_o").l("map_ox").c.extend(f32b(ox));
    a.l("map_oy").c.extend(f32b(oy));
    a.c.extend([0; 8]);
    a.l("map_f");
    for v in [w as f64 / sw as f64, h as f64 / sh as f64, 1.0, 1.0] {
        a.c.extend(f32b(v));
    }
    a.l("map_fs");
    for v in [3840.0 / sw as f64, 2160.0 / sh as f64, 1.0, 1.0] {
        a.c.extend(f32b(v));
    }
    let s = (sw as f64).min(sh as f64 * 16.0 / 9.0) / 3840.0;
    a.l("map_s");
    for v in [s, s, 1.0, 1.0] {
        a.c.extend(f32b(v));
    }
    a.l("map_is").c.extend(f32b(1.0 / s));
}

fn hud_stubs(w: u32, h: u32, k: f64, at: usize) -> (Vec<u8>, Vec<Patch>) {
    let (tids, gs, off) = (at, at + 0x20, at + 0x28);
    let r = |v: f64| v.round() as u32;
    let (sw, sh) = (r(w as f64 * k), r(h as f64 * k));
    let mut a = Asm { at, c: vec![0; 0x20], labels: Vec::new(), fix: Vec::new() };
    a.d(sw).d(sh).c.resize(0x80, 0);
    a.l("chk").b("50").b("658b042548000000");
    for i in 0..8 {
        a.b("3b05").to(tids + 4 * i).j("0f84", "chk_y");
    }
    a.b("58c3").l("chk_y").b("58c3");

    let upd = "5657534883ec30";
    let pair = |x: u32, y: u32| (x as f32).to_bits() as u64 | ((y as f32).to_bits() as u64) << 32;
    a.l("upd")
        .b("4c8b91a0000000")
        .b("49bb")
        .c
        .extend(pair(w, h).to_le_bytes());
    a.cmp0(rva::SERIES_S_UI_FLAG)
        .j("0f84", "upd_chk")
        .cmp_b(rva::SETTINGS_APPLY, 0x41)
        .j("0f84", "upd_hash")
        .b("49bb")
        .c
        .extend(pair(3840, 2160).to_le_bytes());
    a.l("upd_chk")
        .b("4d39da")
        .j("0f85", "upd_hash")
        .b("4c8b91c0000000")
        .b("4d85d2")
        .j("0f84", "upd_hash")
        .b("49bb")
        .c
        .extend((sw as u64 | (sh as u64) << 32).to_le_bytes());
    a.b("4d399aa8000000")
        .j("0f85", "upd_hash")
        .b("8089cc00000040");
    a.l("upd_hash")
        .hud_hash(true, "upd_hud", "upd_orig")
        .l("upd_orig")
        .b(upd)
        .b("e9")
        .to(rva::HUD_UPDATE + upd.len() / 2)
        .l("upd_hud")
        .b("534883ec20")
        .b("65448b0c2548000000")
        .b("488d1d")
        .to(tids)
        .b("4531db")
        .l("upd_s1")
        .b("31c0")
        .b("f0460fb10c9b")
        .j("0f84", "upd_s2")
        .b("41ffc3")
        .b("4183fb08")
        .j("0f82", "upd_s1")
        .b("31db")
        .j("e9", "upd_s3")
        .l("upd_s2")
        .b("4a8d1c9b")
        .l("upd_s3")
        .j("e8", "upd_orig")
        .b("4885db")
        .j("0f84", "upd_s4")
        .b("c70300000000")
        .l("upd_s4")
        .b("4883c4205bc3");

    let mut p: Vec<Patch> = Vec::new();
    for (site, bytes) in rva::HUD_SITES {
        let ins = hex(bytes);
        let n = ins.len();
        let d = if n == 10 { 5 } else { n - 4 };
        let target = (site + n)
            .wrapping_add_signed(i32::from_le_bytes(ins[d..d + 4].try_into().unwrap()) as isize);
        assert!(target == rva::UI_SIZE || target == rva::UI_SIZE + 4);
        let stub = at + a.c.len();
        a.b("9c");
        a.cmp0(off).b("0f84").d(0);
        let j0 = a.c.len();
        a.b("803d").rel_then_imm8(off).b("02").b("0f85").d(0);
        let j1 = a.c.len();
        let chk = a.rva("chk");
        a.b("e8").to(chk).b("0f85").d(0);
        let j2 = a.c.len();
        for (i, src) in [gs + target - rva::UI_SIZE, target].into_iter().enumerate() {
            let here = a.c.len();
            let set = |a: &mut Asm, j: usize| {
                a.c[j - 4..j].copy_from_slice(&((here - j) as u32).to_le_bytes())
            };
            if i == 0 {
                set(&mut a, j0);
            } else {
                set(&mut a, j1);
                set(&mut a, j2);
            }
            a.b("9d");
            let s = a.c.len();
            a.c.extend(&ins);
            let next = at + a.c.len();
            a.c[s + d..s + d + 4].copy_from_slice(&rel(src, next));
            a.b("e9").to(site + n);
        }
        let mut j = vec![0xe9];
        j.extend(rel(stub, site + 5));
        j.resize(n, 0x90);
        p.push((site, ins, j));
    }
    pause_map(&mut a, &mut p, (w, h), (sw, sh));
    a.resolve();
    assert!(a.c.len() <= HUD_MEM);
    let mut j = vec![0xe9];
    j.extend(rel(a.rva("upd"), rva::HUD_UPDATE + 5));
    j.resize(upd.len() / 2, 0x90);
    p.push((rva::HUD_UPDATE, hex(upd), j));
    (a.c, p)
}

fn fit_dialog_cave() -> Vec<u8> {
    let mut a = Asm::new(rva::FIT_CAVE);
    a.b("488b83e8000000").b("4885c0").j("0f84", "out")
        .b("83781c01").j("0f85", "out")
        .b("80b95501000000").j("0f84", "out")
        .b("48b8").d(3840f32.to_bits()).d(2160f32.to_bits())
        .b("48398198000000").j("0f85", "out")
        .b("837f0400").j("0f84", "out")
        .b("c5fa10819c000000c5fa5907c5fa5e4704")
        .b("c5fa5f8198000000c5fa118198000000")
        .l("out").b("e9").to(rva::DESIGN_GETTER);
    a.resolve();
    a.c
}

fn loading_art_cave() -> (Vec<u8>, usize) {
    const VIEW_ENTRY: &str = "565755534881ecc8000000";
    let mut a = Asm::new(rva::SHOWALL_CAVE);
    a.b("83b9f000000003").j("0f85", "out")
        .b("8b81bc000000").b("6bc010").b("99").b("41b809000000").b("41f7f8")
        .b("448b89b8000000").b("4439c8").j("0f8d", "out")
        .b("4129c1").b("41d1f9").b("440389b0000000")
        .b("448989c0000000").b("448b91b4000000").b("448991c4000000")
        .b("8981c8000000").b("448b91bc000000").b("448991cc000000")
        .b("8389d000000004")
        .l("out").b(VIEW_ENTRY).b("e9").to(rva::VIEW_UPDATE + VIEW_ENTRY.len() / 2);
    let mode_at = a.c.len();
    a.b("8b86f0000000")
        .b("83f803").b("7505").b("b801000000")
        .b("e9").to(rva::SCALE_MODE_READ + 6);
    a.resolve();
    (a.c, mode_at)
}

/// Patches build 1.0.2.1 in place for custom / ultrawide output resolution.
///
/// # Safety
/// `base` points to the mapped title image and no title code has run yet.
pub unsafe fn apply_boot_patches(
    base: usize,
    rx: u32,
    ry: u32,
    aspect_override: Option<f32>,
    hud_scale: f64,
    native_render: bool,
    fsr_active: bool,
) -> bool {
    let mut patches: Vec<Patch> = Vec::new();
    let (w, h) = (rx as f64, ry as f64);
    let hud_k = compute_hud_k(rx, ry, hud_scale);
    let (uw, uh) = hud_k.map_or((rx, ry), |k| {
        ((w * k).round() as u32, (h * k).round() as u32)
    });
    LIVE_UI_HEIGHT.store(uh, std::sync::atomic::Ordering::Release);

    for i in 0..5usize {
        let at = rva::PRESET_TABLE + 16 * i;
        let Some(cur) = read_img(base, at, 16) else { return false };
        let d = |k: usize| u32::from_le_bytes(cur[k..k + 4].try_into().unwrap());
        if i == 4 || (d(0) as u64) * (d(4) as u64) >= (rx as u64) * (ry as u64) {
            let mut new = cur.clone();
            new[..4].copy_from_slice(&rx.to_le_bytes());
            new[4..8].copy_from_slice(&ry.to_le_bytes());
            patches.push((at, cur, new));
        }
    }

    if read_img(base, rva::POOL_ASSERT_JBE, 2) != Some(hex("eb01")) {
        patches.push((rva::POOL_ASSERT_JBE, hex("7601"), hex("eb01")));
    }

    let orig_output = hex("8b0d9b0370088b860402000039c1750d8b9608020000e8ea4b2300eb208bbe080200008b2d7c03700889c189fae8d34b230039fd7407b101e8388eb4fe");
    let new_output = output_code(rx, ry);
    let Some(cur_output) = read_img(base, rva::OUTPUT_BLOCK, 61) else { return false };
    if cur_output != new_output {
        patches.push((rva::OUTPUT_BLOCK, orig_output, new_output));
    }

    let render_px = (rx as u64) * (ry as u64) * if native_render { 9 } else { 4 } / 4;
    let ui_px = hud_k.map_or(0, |k| (w * k * h * k) as u64);
    let pool_px = (render_px > 3840 * 2160 || ui_px > 6450 * 2700).then_some(render_px.max(ui_px));

    let heap = |row: usize| rva::RT_HEAP_TABLE + row + 8 + 2 * 8;
    let Some(x_cur) = read_img(base, heap(0x50), 8) else { return false };
    let mut x_size = u64::from_le_bytes(x_cur.clone().try_into().unwrap());
    if let Some(px) = pool_px {
        let raw_size = (x_size * px / (3840 * 2160) + 0xfffff) & !0xfffff;
        x_size = raw_size.min(0xfff0_0000);
        patches.push((heap(0x50), x_cur, x_size.to_le_bytes().to_vec()));
        // Only redirect RT allocator directly to title memory when > 4 GB (e.g. native 8K)
        if raw_size >= 0xfff0_0000 {
            patches.push((rva::RT_ALLOC_BRANCH1, hex("7514"), hex("eb14")));
            patches.push((rva::RT_ALLOC_BRANCH2, hex("742c"), hex("9090")));
        }
    }
    let Some(s_cur) = read_img(base, heap(0), 8) else { return false };
    if u64::from_le_bytes(s_cur.clone().try_into().unwrap()) < x_size {
        patches.push((heap(0), s_cur, x_size.to_le_bytes().to_vec()));
    }

    if let Some(px) = pool_px {
        if let Some(pages_addr) = alloc_near_image(base, PAGES_MEM) {
            let pages_rva = pages_addr.wrapping_sub(base);
            let pages = (0x2c60u64 * px / (3840 * 2160)).min(PAGES_MEM as u64 / 8) as u32;
            let mut c = vec![0x90; 7];
            c.push(0xbe);
            c.extend(pages.to_le_bytes());
            c.extend(hex("4889f148c1e110e8"));
            c.extend(rel(rva::PAGE_POOL_RESERVE, rva::PAGE_POOL_INIT + c.len() + 4));
            patches.push((
                rva::PAGE_POOL_INIT,
                hex("b890120000be602c0000480f45f089f1c1e110e8bc9e1604"),
                c,
            ));
            for d in rva::PAGE_ARRAY_USERS {
                patches.push((
                    d,
                    rel(rva::PAGE_ARRAY_OLD, d + 4).to_vec(),
                    rel(pages_rva, d + 4).to_vec(),
                ));
            }
            tracing::info!(
                "ultrawide: grew 64K page pool to {pages} pages ({} MB) @ {pages_addr:#x}",
                (pages as u64 * 64) / 1024
            );
        } else {
            tracing::warn!("ultrawide: alloc_near_image failed for page pool expansion");
            return false;
        }
    } else if read_img(base, rva::PAGE_POOL_INIT, 5) == Some(hex("b890120000")) {
        patches.push((rva::PAGE_POOL_INIT, hex("b890120000"), hex("b8602c0000")));
    }

    // 5. Series S FSR4 1080p guard (skip if our AMD Vulkan FSR4/3.1 will patch renderer 7)
    if !fsr_active && (rx, ry) != (1920, 1080) && read_img(base, rva::RENDERER_CMOV, 3) != Some(hex("909090")) {
        patches.push((rva::RENDERER_CMOV, hex("0f45c1"), hex("909090")));
    }

    let pool = (((rx as u64) * (ry as u64) * 8 + 0x200000 + 0xffff) & !0xffff) as u32;
    let mut pool_s = ((((rx as u64) * (ry as u64) + (uw as u64) * (uh as u64)) * 12 + 0x200000 + 0xffff) & !0xffff)
        .max(0x5200000) as u32;
    let mut pool_x = if pool > 0x4000000 { pool.max(0x5200000) } else { 0x4000000 };
    let Some(cur_pool) = read_img(base, rva::BACK_BUFFER_POOLS, 10) else { return false };
    let expected_pool = if cur_pool[0] == 0xb8 && cur_pool[5] == 0xb9 {
        let cur_x = u32::from_le_bytes(cur_pool[6..10].try_into().unwrap());
        pool_s = pool_s.max(u32::from_le_bytes(cur_pool[1..5].try_into().unwrap()));
        pool_x = pool_x.max(cur_x);
        if cur_x > 0x4000000 {
            pool_x = pool_x.max(pool_s);
        }
        cur_pool
    } else {
        hex("b800002005b900000004")
    };
    let new_pool = [&[0xb8], &pool_s.to_le_bytes()[..], &[0xb9], &pool_x.to_le_bytes()[..]].concat();
    if new_pool != expected_pool {
        patches.push((rva::BACK_BUFFER_POOLS, expected_pool, new_pool));
    }

    patches.push((rva::UI_SIZE_SELECT, hex("490f44c7490f44f6"), hex("4c89f8904c89f690")));
    let ui_cave = ui_proj_cave(w, h);
    patches.push((rva::UI_PROJ_CAVE, vec![0xcc; ui_cave.len()], ui_cave));
    let mut j_ui = vec![0xe9];
    j_ui.extend(rel(rva::UI_PROJ_CAVE, rva::UI_PROJ_HOOK + 5));
    patches.push((rva::UI_PROJ_HOOK, hex("4584ff751d"), j_ui));
    patches.push((
        rva::UI_FALLBACK_SIZE,
        [3840f32.to_le_bytes(), 2160f32.to_le_bytes()].concat(),
        [(w as f32).to_le_bytes(), (h as f32).to_le_bytes()].concat(),
    ));
    let Some(cur_sr) = read_img(base, rva::SCREEN_RECT_DISP, 4) else { return false };
    let expected_sr = if cur_sr == rel(0x0615C100, rva::SCREEN_RECT_DISP + 4) {
        cur_sr
    } else {
        rel(rva::UI_W_GLOBAL, rva::SCREEN_RECT_DISP + 4).to_vec()
    };
    patches.push((
        rva::SCREEN_RECT_DISP,
        expected_sr,
        rel(rva::SCREEN_W_GLOBAL, rva::SCREEN_RECT_DISP + 4).to_vec(),
    ));
    patches.push((
        rva::UI_SCALE_W_DISP,
        rel(rva::SCREEN_W_GLOBAL, rva::UI_SCALE_W_DISP + 4).to_vec(),
        rel(rva::UI_W_GLOBAL, rva::UI_SCALE_W_DISP + 4).to_vec(),
    ));
    patches.push((rva::UI_NARROW_CLAMP, hex("762c"), hex("eb2c")));
    patches.push((
        rva::UI_SCALE_H_DISP,
        rel(rva::SCREEN_H_GLOBAL, rva::UI_SCALE_H_DISP + 4).to_vec(),
        rel(rva::UI_H_GLOBAL, rva::UI_SCALE_H_DISP + 4).to_vec(),
    ));
    let mov = |op: &str, v: u32| [hex(op), v.to_le_bytes().to_vec(), vec![0x90]].concat();
    patches.push((
        rva::UI_PLANE_H_MOV,
        [hex("448b0d"), rel(rva::UI_H_GLOBAL, rva::UI_PLANE_H_MOV + 7).to_vec()].concat(),
        mov("41b9", uh),
    ));
    patches.push((
        rva::UI_PLANE_W_MOV,
        [hex("448b05"), rel(rva::UI_W_GLOBAL, rva::UI_PLANE_W_MOV + 7).to_vec()].concat(),
        mov("41b8", uw),
    ));

    let Some(tbl_raw) = read_img(base, rva::ASPECT_TABLE, 32) else { return false };
    let tbl: Vec<f32> = tbl_raw
        .chunks(4)
        .map(|c| f32::from_le_bytes(c.try_into().unwrap()))
        .collect();
    let aspect = aspect_override.unwrap_or((w / h) as f32);
    let mut tbl2 = tbl.clone();
    if !tbl.iter().any(|t| (t - aspect).abs() < 0.005) {
        patches.push((
            rva::ASPECT_TABLE + 0x14,
            1.25f32.to_le_bytes().to_vec(),
            aspect.to_le_bytes().to_vec(),
        ));
        tbl2[5] = aspect;
    }
    let best_i = (0..8)
        .min_by(|&a, &b| (tbl2[a] - aspect).abs().total_cmp(&(tbl2[b] - aspect).abs()))
        .unwrap();
    let entry = rva::ASPECT_TABLE + 4 * best_i;
    let mut stub = hex("c5fa1005");
    stub.extend(rel(entry, rva::ASPECT_STUB + 8));
    stub.push(0xc3);
    patches.push((rva::ASPECT_STUB, vec![0xcc; 9], stub));
    for c in rva::CAMERA_ASPECT_CALLS {
        patches.push((
            c + 1,
            rel(rva::BASE_ASPECT_GETTER, c + 5).to_vec(),
            rel(rva::ASPECT_STUB, c + 5).to_vec(),
        ));
    }
    patches.push((
        rva::FOV_ASPECT_DISP,
        rel(rva::FOV_DEFAULT_ASPECT, rva::FOV_ASPECT_DISP + 4).to_vec(),
        rel(entry, rva::FOV_ASPECT_DISP + 4).to_vec(),
    ));

    let fit = fit_dialog_cave();
    patches.push((rva::FIT_CAVE, vec![0; fit.len()], fit));
    let call_ins = |to: usize| [vec![0xe8], rel(to, rva::FIT_HOOK + 5).to_vec()].concat();
    patches.push((rva::FIT_HOOK, call_ins(rva::DESIGN_GETTER), call_ins(rva::FIT_CAVE)));

    const VIEW_ENTRY: &str = "565755534881ecc8000000";
    let (showall, mode_at) = loading_art_cave();
    let jmp = |from: usize, to: usize, len: usize| {
        let mut j = vec![0xe9];
        j.extend(rel(to, from + 5));
        j.resize(len, 0x90);
        j
    };
    patches.push((rva::SHOWALL_CAVE, vec![0; showall.len()], showall));
    patches.push((
        rva::VIEW_UPDATE,
        hex(VIEW_ENTRY),
        jmp(rva::VIEW_UPDATE, rva::SHOWALL_CAVE, VIEW_ENTRY.len() / 2),
    ));
    patches.push((
        rva::SCALE_MODE_READ,
        hex("8b86f0000000"),
        jmp(rva::SCALE_MODE_READ, rva::SHOWALL_CAVE + mode_at, 6),
    ));

    // 11. Always allocate dedicated clean HUD depth/stencil buffer (NEVER reuse 3D scene depth
    //     when render_size == output_size on a 1-plane ultrawide output — prevents Scaleform
    //     stencil/depth masks from rejecting UI backgrounds & prompts!).
    if native_render || hud_k.is_some() {
        patches.extend(rva::HUD_DEPTH.map(|(at, old)| (at, hex(old), vec![0x90; 6])));
    }

    if let Some(k) = hud_k {
        if let Some(hud_addr) = alloc_near_image(base, HUD_MEM) {
            let hud_rva = hud_addr.wrapping_sub(base);
            let (code, mut sites) = hud_stubs(rx, ry, k, hud_rva);
            patches.push((hud_rva, vec![0; code.len()], code));
            patches.append(&mut sites);

            if k > 1.001 {
                let mc = menu_cave(rx, ry, k, MENU_STATE.as_ptr() as usize);
                patches.push((rva::MENU_CAVE, vec![0; mc.len()], mc));
                let mut j = vec![0xe9];
                j.extend(rel(rva::MENU_CAVE, rva::SETVP + 5));
                j.push(0x90);
                patches.push((rva::SETVP, hex("56574883ec68"), j));
            }
            tracing::info!(
                "ultrawide: armed 4K-proportion HUD/menu scaling k={k:.4} (ui={uw}x{uh}) @ {hud_addr:#x}"
            );
        } else {
            tracing::warn!("ultrawide: alloc_near_image failed for HUD scale stubs");
        }
    }

    // Note: `.text` tail padding beyond VirtualSize (0x5F40966..0x5F409FF) is 0xCC on Windows
    // PE loaders (which copy SizeOfRawData) and 0x00 on raw-VirtualSize loaders; accept all-0x00
    // when the expected cave is all-0xCC padding.
    let mut bad = Vec::new();
    for (site, expected, _) in &patches {
        let actual = read_img(base, *site, expected.len());
        let ok = actual.as_deref() == Some(expected.as_slice())
            || (!expected.is_empty()
                && expected.iter().all(|&b| b == 0xcc)
                && actual.as_deref().is_some_and(|a| a.iter().all(|&b| b == 0)));
        if !ok {
            bad.push(*site);
        }
    }
    if !bad.is_empty() {
        tracing::warn!(
            "ultrawide: skipped ({rx}x{ry} aspect={aspect:.3}) — byte mismatch at {} site(s): {:x?}",
            bad.len(),
            &bad[..bad.len().min(8)]
        );
        return false;
    }

    for (site, _, new_bytes) in &patches {
        if !write_img(base, *site, new_bytes) {
            tracing::warn!("ultrawide: VirtualProtect failed at +{site:#x}");
            return false;
        }
    }
    tracing::info!(
        "ultrawide: applied {} patches for {rx}x{ry} (aspect={aspect:.4}, ui={uw}x{uh}, hud_k={hud_k:?}, native_pool={}, fsr={fsr_active})",
        patches.len(),
        pool_px.is_some()
    );
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enabled_defaults_off_and_accepts_truthy_values() {
        assert!(!parse_enabled(None));
        assert!(!parse_enabled(Some("")));
        assert!(!parse_enabled(Some("0")));
        assert!(!parse_enabled(Some("off")));
        assert!(!parse_enabled(Some("false")));
        assert!(parse_enabled(Some("1")));
        assert!(parse_enabled(Some("true")));
        assert!(parse_enabled(Some("ON")));
        assert!(parse_enabled(Some("yes")));
    }

    #[test]
    fn custom_output_and_aspect_detection() {
        assert_eq!(parse_custom_output("3440x1440"), Some((3440, 1440)));
        assert_eq!(parse_custom_output("5120X1440"), Some((5120, 1440)));
        assert_eq!(parse_custom_output("2560x1080"), Some((2560, 1080)));
        assert_eq!(parse_custom_output("2560x1600"), Some((2560, 1600)));
        assert_eq!(parse_custom_output("2561x1440"), None);
        assert_eq!(parse_custom_output("320x240"), None);
        assert_eq!(parse_custom_output("native"), None);

        assert!(!is_ultrawide_size(2560, 1440));
        assert!(!is_ultrawide_size(3840, 2160));
        assert!(is_ultrawide_size(3440, 1440));
        assert!(is_ultrawide_size(2560, 1080));
        assert!(is_ultrawide_size(5120, 1440));
        assert!(is_ultrawide_size(2560, 1600));
    }

    #[test]
    fn hud_scale_and_write_img_round_trip() {
        assert!(compute_hud_k(3440, 1440, 1.0).is_some_and(|k| (k - 1.5).abs() < 1e-3));
        assert!(compute_hud_k(3840, 2160, 1.0).is_none());
        let mut buf = [0x90u8; 16];
        let base = buf.as_mut_ptr() as usize;
        assert!(write_img(base, 4, &[0xAA, 0xBB, 0xCC, 0xDD]));
        assert_eq!(&buf[4..8], &[0xAA, 0xBB, 0xCC, 0xDD]);
    }
}
